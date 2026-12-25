//! The service: serves the API, restores networks, starts containers at boot
//! and repairs what other programs break. It holds no state of its own, so it
//! can stop, crash or be upgraded at any time without affecting containers.

use kanguro_image::error::Ctx;
use kanguro_runtime::{Engine, Error, Paths, Result, Status};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener as StdListener;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

pub struct Options {
    /// Sockets to listen on besides the ones passed by systemd.
    pub sockets: Vec<PathBuf>,
    /// Group allowed to use the API. Equivalent to giving it root.
    pub group: Option<String>,
    /// Do not start containers with a restart policy.
    pub no_boot: bool,
}

/// Sockets handed over by systemd (`kanguro.socket`). Clients that connect while
/// the daemon restarts wait in that queue instead of failing.
fn activated() -> Vec<StdListener> {
    let ours = std::env::var("LISTEN_PID").ok().and_then(|p| p.parse::<u32>().ok()) == Some(std::process::id());
    let n: i32 = std::env::var("LISTEN_FDS").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    if !ours {
        return vec![];
    }
    (3..3 + n)
        .map(|fd| {
            // SAFETY: systemd passes these descriptors to this process and nothing
            // else has touched them.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let _ = nix::fcntl::fcntl(&fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC));
            fd.into()
        })
        .collect()
}

fn listen(p: &PathBuf, group: Option<&str>) -> Result<StdListener> {
    if p == std::path::Path::new("/var/run/docker.sock") || p == std::path::Path::new("/run/docker.sock") {
        if std::os::unix::net::UnixStream::connect(p).is_ok() {
            return Err(Error::Conflict(format!("{} belongs to a running Docker; stop it first", p.display())));
        }
    } else if std::os::unix::net::UnixStream::connect(p).is_ok() {
        return Err(Error::Conflict(format!("another Kanguro daemon is already listening on {}", p.display())));
    }
    let _ = std::fs::remove_file(p);
    let l = StdListener::bind(p).ctx(format!("listening on {}", p.display()))?;
    // Only root unless a group was chosen on purpose.
    let gid = group.and_then(|g| nix::unistd::Group::from_name(g).ok().flatten()).map(|g| g.gid);
    if let Some(g) = gid {
        nix::unistd::chown(p, None, Some(g))?;
    }
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(if gid.is_some() { 0o660 } else { 0o600 }))?;
    Ok(l)
}

fn notify(msg: &str) {
    if let Some(s) = std::env::var_os("NOTIFY_SOCKET")
        && let Ok(u) = std::os::unix::net::UnixDatagram::unbound()
    {
        let _ = match s.to_str().and_then(|s| s.strip_prefix('@')) {
            Some(a) => {
                use std::os::linux::net::SocketAddrExt;
                std::os::unix::net::SocketAddr::from_abstract_name(a).and_then(|a| u.send_to_addr(msg.as_bytes(), &a))
            }
            None => u.send_to(msg.as_bytes(), &s),
        };
    }
}

pub fn run(o: Options) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(128)
        .thread_keep_alive(Duration::from_secs(5))
        .enable_all()
        .build()?;
    rt.block_on(serve(o))
}

async fn serve(o: Options) -> Result<()> {
    let e = Engine::open(Paths::from_env())?;
    let mut ls = activated();
    if ls.is_empty() && o.sockets.is_empty() {
        ls.push(listen(&e.paths.api_socket(), o.group.as_deref())?);
    }
    for s in &o.sockets {
        ls.push(listen(s, o.group.as_deref())?);
    }
    if let Some(g) = &o.group {
        tracing::warn!("members of group {g:?} can use the API socket, which is equivalent to root access");
    }
    let e2 = e.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(x) = e2.nets.restore() {
            tracing::error!("restoring networks: {x}");
        }
    })
    .await
    .map_err(Error::other)?;

    for l in ls {
        l.set_nonblocking(true)?;
        let l = UnixListener::from_std(l)?;
        let e = e.clone();
        tokio::spawn(async move {
            loop {
                match l.accept().await {
                    Ok((c, _)) => drop(tokio::spawn(kanguro_api::serve_connection(e.clone(), c))),
                    Err(x) => {
                        tracing::warn!("accept: {x}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
    }
    notify("READY=1\nSTATUS=Serving the API");
    tracing::info!("Kanguro {} ready", env!("CARGO_PKG_VERSION"));

    if !o.no_boot {
        let e = e.clone();
        tokio::task::spawn_blocking(move || {
            // A switch cut short by a power failure is settled before anything
            // starts, so no service can run in both engines.
            if let Err(x) = kanguro_migrate::recover_at_boot(&e) {
                tracing::error!("{x}");
            }
            boot(&e)
        });
    }
    let e2 = e.clone();
    tokio::spawn(async move {
        let mut n = 0u32;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let e = e2.clone();
            n += 1;
            let _ = tokio::task::spawn_blocking(move || watch(&e, n)).await;
        }
    });

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    notify("STOPPING=1");
    tracing::info!("stopping; containers keep running");
    // Consoles already belong to the supervisors: just leave.
    std::process::exit(0)
}

fn boot(e: &Engine) {
    match e.boot() {
        Ok(v) => {
            for (n, r) in v {
                match r {
                    Ok(()) => tracing::info!("started {n}"),
                    Err(x) => tracing::error!("cannot start {n}: {x}"),
                }
            }
        }
        Err(x) => tracing::error!("starting containers: {x}"),
    }
}

/// Every five seconds: containers whose supervisor was killed are settled and,
/// if their policy says so, started again. Every fifteen: firewall check.
fn watch(e: &Engine, n: u32) {
    for c in e.containers().unwrap_or_default() {
        let before = e.raw_state(&c.id);
        // A disk that was mounted late: try again every minute.
        if n.is_multiple_of(12)
            && !before.status.is_up()
            && before.error.contains("is not mounted")
            && matches!(c.host_config.restart_policy.name.as_str(), "always" | "unless-stopped")
            && !c.user_stopped
        {
            match e.start(&c.id) {
                Ok(()) => tracing::info!("the disk of {} is back; started", c.name),
                Err(x) => tracing::warn!("{}: {x}", c.name),
            }
            continue;
        }
        if !(before.status.is_up() || before.status == Status::Restarting) {
            continue;
        }
        if e.state(&c.id).status == Status::Exited
            && !e.raw_state(&c.id).error.is_empty()
            && matches!(c.host_config.restart_policy.name.as_str(), "always" | "unless-stopped" | "on-failure")
        {
            tracing::warn!("{} lost its supervisor; starting it again", c.name);
            if let Err(x) = e.start(&c.id) {
                tracing::error!("cannot start {}: {x}", c.name);
            }
        }
    }
    if n.is_multiple_of(3) {
        match e.nets.repair_firewall() {
            Ok(true) => tracing::warn!("another program removed Kanguro's firewall rules; they are back"),
            Ok(false) => {}
            Err(x) => tracing::error!("firewall: {x}"),
        }
    }
}
