//! Rootless mode: everything runs inside one user namespace owned by the user.
//!
//! The first command starts two small processes. The *keeper* lives inside the
//! new user, mount and network namespaces, keeps them alive and starts container
//! supervisors in a cgroup delegated by systemd. The *porter* stays outside and
//! opens host ports on request. `pasta` connects the inner network to the host.
//! Every later command just enters the namespaces and works as if it were root.

use crate::client::{Decoder, Reply, send};
use crate::{Error, Paths, Result};
use kanguro_image::error::Ctx;
use kanguro_net::Proto;
use kanguro_net::proxy::bind_socket;
use nix::sched::{CloneFlags, setns, unshare};
use nix::unistd::{ForkResult, Pid, fork, getegid, geteuid};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Address `pasta` answers DNS on, forwarding to the host's resolver.
pub const DNS: Ipv4Addr = Ipv4Addr::new(169, 254, 1, 1);

#[derive(Serialize, Deserialize)]
struct BindReq {
    addr: SocketAddr,
    proto: Proto,
}

fn dir(run: &Path) -> PathBuf {
    run.join("rootless")
}

/// Make sure the namespaces exist and move this process into them. Must run
/// before any thread is created.
pub fn enter() -> Result<()> {
    if geteuid().is_root() || std::env::var_os("KANGURO_ROOTLESS_UID").is_some() {
        return Ok(());
    }
    let p = Paths::from_env();
    let d = dir(&p.run);
    fs::create_dir_all(&d).ctx(format!("creating {}", d.display()))?;
    for attempt in 0..2 {
        if let Some(pid) = keeper_pid(&d) {
            let open = |n: &str| File::open(format!("/proc/{pid}/ns/{n}"));
            let (u, m, n) = (open("user")?, open("mnt")?, open("net")?);
            let (uid, _) = (geteuid(), getegid());
            setns(u, CloneFlags::CLONE_NEWUSER).ctx("entering the user namespace")?;
            setns(n, CloneFlags::CLONE_NEWNET).ctx("entering the network namespace")?;
            setns(m, CloneFlags::CLONE_NEWNS).ctx("entering the mount namespace")?;
            nix::unistd::setgroups(&[]).ok();
            nix::unistd::setgid(0.into())?;
            nix::unistd::setuid(0.into())?;
            let cg = fs::read_to_string(d.join("cgroup")).unwrap_or_default();
            // SAFETY: no other thread exists yet.
            unsafe {
                std::env::set_var("KANGURO_ROOTLESS_UID", uid.to_string());
                if !cg.is_empty() {
                    std::env::set_var("KANGURO_CGROUP", cg);
                }
            }
            return Ok(());
        }
        if attempt == 0 {
            launch(&p, &d)?;
        }
    }
    Err(Error::Other("the rootless environment did not start; run `kanguro doctor`".into()))
}

fn keeper_pid(d: &Path) -> Option<i32> {
    // The keeper holds this lock for as long as it lives.
    let f = File::options().write(true).open(d.join("lock")).ok()?;
    match nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockSharedNonblock) {
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => fs::read_to_string(d.join("pid")).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn launch(p: &Paths, d: &Path) -> Result<()> {
    let _l = kanguro_image::fsutil::FileLock::exclusive(&d.join("launch.lock"))?;
    if keeper_pid(d).is_some() {
        return Ok(());
    }
    for f in ["pid", "cgroup", "error", "porter.sock", "keeper.sock"] {
        let _ = fs::remove_file(d.join(f));
    }
    let exe = std::env::current_exe().ctx("locating kanguro")?;
    // Under a systemd user unit we get a delegated cgroup, and containers
    // outlive the terminal.
    let path = std::env::var("PATH").unwrap_or_default();
    let mut c = Command::new("systemd-run");
    c.args([
        "--user",
        "--quiet",
        "--collect",
        "--unit=kanguro-rootless",
        "-p",
        "Delegate=yes",
        "-p",
        "KillMode=process",
        "-p",
        "Type=exec",
    ]);
    c.arg(format!("--setenv=PATH={path}"));
    for (k, v) in p.as_env() {
        c.arg(format!("--setenv={k}={}", v.display()));
    }
    let by_systemd =
        c.arg(&exe).arg("__rootless").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !by_systemd {
        let mut c = Command::new(&exe);
        c.arg("__rootless").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        for (k, v) in p.as_env() {
            c.env(k, v);
        }
        use std::os::unix::process::CommandExt;
        c.process_group(0).spawn().ctx("starting the rootless environment")?;
    }
    for _ in 0..500 {
        if keeper_pid(d).is_some() {
            return Ok(());
        }
        if let Ok(e) = fs::read_to_string(d.join("error"))
            && !e.is_empty()
        {
            return Err(Error::Other(e));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(Error::Other("the rootless environment did not start in 10 seconds; run `kanguro doctor`".into()))
}

/// First subordinate id range of the user in `/etc/subuid` or `/etc/subgid`.
fn sub_range(file: &str, uid: u32) -> Option<(u32, u32)> {
    let name = nix::unistd::User::from_uid(uid.into()).ok().flatten().map(|u| u.name).unwrap_or_default();
    fs::read_to_string(file).ok()?.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() == 3 && (f[0] == name || f[0] == uid.to_string())).then(|| Some((f[1].parse().ok()?, f[2].parse().ok()?))).flatten()
    })
}

/// `kanguro __rootless`: becomes the porter, with the keeper as its child.
pub fn main() -> i32 {
    let p = Paths::from_env();
    let d = dir(&p.run);
    match host_side(&p, &d) {
        Ok(()) => 0,
        Err(e) => {
            let _ = fs::write(d.join("error"), e.to_string());
            1
        }
    }
}

fn host_side(p: &Paths, d: &Path) -> Result<()> {
    let _ = nix::unistd::setsid();
    let (uid, gid) = (geteuid().as_raw(), getegid().as_raw());
    let mut cg = String::new();
    // Inside the delegated unit: step into a leaf so the unit's own cgroup can
    // hand controllers down.
    if let Some(own) =
        fs::read_to_string("/proc/self/cgroup").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("0::").map(str::to_string)))
        && own.ends_with("/kanguro-rootless.service")
    {
        let leaf = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')).join("_helpers");
        if fs::create_dir_all(&leaf).is_ok() && fs::write(leaf.join("cgroup.procs"), "0").is_ok() {
            cg = own;
        }
    }
    let (mut a, mut b) = UnixStream::pair()?;
    // SAFETY: single-threaded process.
    let child = match unsafe { fork() }? {
        ForkResult::Child => {
            drop(a);
            let r = keeper(p, d, &mut b);
            if let Err(e) = r {
                let _ = fs::write(d.join("error"), e.to_string());
            }
            std::process::exit(1);
        }
        ForkResult::Parent { child } => child,
    };
    drop(b);
    let mut one = [0u8; 1];
    a.read_exact(&mut one).map_err(|_| {
        Error::Other(
            fs::read_to_string(d.join("error")).ok().filter(|e| !e.is_empty()).unwrap_or_else(|| "cannot create user namespaces".into()),
        )
    })?;
    map_ids(child, uid, gid)?;
    a.write_all(b"m")?;
    a.read_exact(&mut one).map_err(|_| Error::Other("the namespace keeper failed to start".into()))?;

    // `pasta` gives the inner namespace the host's addresses and routes.
    let out = Command::new("pasta")
        .args([
            "--config-net",
            "--quiet",
            "--no-map-gw",
            "--dns-forward",
            &DNS.to_string(),
            "-t",
            "none",
            "-u",
            "none",
            "-T",
            "none",
            "-U",
            "none",
        ])
        .arg(child.as_raw().to_string())
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => tracing::warn!("pasta: {}", String::from_utf8_lossy(&o.stderr).trim()),
        Err(_) => fs::write(d.join("no-network"), "install the `passt` package to give rootless containers network access")?,
    }
    fs::write(d.join("cgroup"), &cg)?;
    let l = UnixListener::bind(d.join("porter.sock"))?;
    fs::write(d.join("pid"), child.to_string())?;
    a.write_all(b"g")?;
    // Porter loop: open host sockets on behalf of the containers.
    for c in l.incoming().flatten() {
        let mut dec = Decoder::default();
        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
        while let Ok(true) = dec.fill(c.as_raw_fd()) {
            if let Ok(Some(r)) = dec.message::<BindReq>() {
                match bind_socket(r.addr, r.proto) {
                    Ok(fd) => drop(send(&c, &0i32, &[fd.as_raw_fd()])),
                    Err(e) => drop(send(&c, &e.raw_os_error().unwrap_or(libc::EIO), &[])),
                }
                break;
            }
        }
    }
    Ok(())
}

fn map_ids(child: Pid, uid: u32, gid: u32) -> Result<()> {
    let run = |tool: &str, id: u32, file: &str| -> Result<bool> {
        let Some((start, n)) = sub_range(file, uid) else { return Ok(false) };
        let o = Command::new(tool)
            .args([child.as_raw().to_string(), "0".into(), id.to_string(), "1".into(), "1".into(), start.to_string(), n.to_string()])
            .output();
        match o {
            Ok(o) if o.status.success() => Ok(true),
            Ok(o) => Err(Error::Other(format!("{tool}: {}", String::from_utf8_lossy(&o.stderr).trim()))),
            Err(_) => Ok(false),
        }
    };
    if run("newuidmap", uid, "/etc/subuid")? && run("newgidmap", gid, "/etc/subgid")? {
        return Ok(());
    }
    Err(Error::Other(
        "rootless mode needs subordinate user ids. As root run: `apt install uidmap` and `usermod --add-subuids 100000-165535 --add-subgids 100000-165535 <your user>`, then try again".into(),
    ))
}

/// Child side: owns the namespaces and spawns supervisors on request.
fn keeper(p: &Paths, d: &Path, sync: &mut UnixStream) -> Result<()> {
    let uid = geteuid();
    unshare(CloneFlags::CLONE_NEWUSER).map_err(|e| {
        Error::Other(format!(
            "this kernel does not let users create namespaces ({}). On Ubuntu 23.10 or newer install the AppArmor profile from the Kanguro package, or run Kanguro as root",
            e.desc()
        ))
    })?;
    sync.write_all(b"u")?;
    let mut one = [0u8; 1];
    sync.read_exact(&mut one)?;
    nix::unistd::setgid(0.into())?;
    nix::unistd::setuid(0.into())?;
    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWNET).map_err(|e| {
        Error::Other(format!(
            "cannot create namespaces ({}). On Ubuntu 23.10 or newer unprivileged user namespaces are restricted by AppArmor: install the Kanguro package (it ships a profile) or run Kanguro as root",
            e.desc()
        ))
    })?;
    use nix::mount::{MsFlags, mount};
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_SLAVE, None::<&str>).ctx("mount namespace")?;
    kanguro_net::netlink::Netlink::new()?.set_up("lo")?;
    // SAFETY: integer-only prctl; and single-threaded environment change.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"kanguro-keeper".as_ptr());
        std::env::set_var("KANGURO_ROOTLESS_UID", uid.to_string());
    }
    let l = UnixListener::bind(d.join("keeper.sock"))?;
    sync.write_all(b"n")?;
    sync.read_exact(&mut one)?;
    let cg = fs::read_to_string(d.join("cgroup")).unwrap_or_default();
    if !cg.is_empty() {
        // SAFETY: still single-threaded.
        unsafe { std::env::set_var("KANGURO_CGROUP", &cg) };
    }
    let lock = File::create(d.join("lock"))?;
    let _held = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusive).map_err(|(_, e)| Error::from(e))?;
    for c in l.incoming().flatten() {
        let mut dec = Decoder::default();
        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
        let reply = loop {
            if let Ok(Some(id)) = dec.message::<String>() {
                let mut f = dec.fds.drain(..);
                break match (f.next(), f.next()) {
                    (Some(sock), Some(log)) => {
                        crate::engine::spawn_shim(p, &id, sock, log.into()).map_or_else(|e| Reply::err(&e), |()| Reply::Ok)
                    }
                    _ => Reply::err(&Error::Invalid("missing descriptors".into())),
                };
            }
            if !matches!(dec.fill(c.as_raw_fd()), Ok(true)) {
                break Reply::Retry;
            }
        };
        let _ = send(&c, &reply, &[]);
    }
    Ok(())
}

/// Ask the keeper to start a supervisor (so it lands in the delegated cgroup).
pub fn spawn(run: &Path, id: &str, listener: OwnedFd, log: OwnedFd) -> Result<()> {
    let s = UnixStream::connect(dir(run).join("keeper.sock")).ctx("rootless keeper")?;
    send(&s, &id.to_string(), &[listener.as_raw_fd(), log.as_raw_fd()])?;
    let mut d = Decoder::default();
    loop {
        if let Some(r) = d.message::<Reply>()? {
            return r.into_result().map(|_| ());
        }
        if !d.fill(s.as_raw_fd())? {
            return Err(Error::Other("the rootless keeper closed the connection".into()));
        }
    }
}

/// Bind a host port through the porter.
pub fn bind(run: &Path, addr: SocketAddr, proto: Proto) -> std::io::Result<OwnedFd> {
    let other = |e: Error| std::io::Error::other(e.to_string());
    let s = UnixStream::connect(dir(run).join("porter.sock"))?;
    send(&s, &BindReq { addr, proto }, &[]).map_err(other)?;
    let mut d = Decoder::default();
    loop {
        if let Some(e) = d.message::<i32>().map_err(other)? {
            return match d.fds.pop() {
                Some(fd) if e == 0 => Ok(fd),
                _ => Err(std::io::Error::from_raw_os_error(e)),
            };
        }
        if !d.fill(s.as_raw_fd())? {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// Stop the rootless environment. Containers must be stopped first.
pub fn stop(p: &Paths) -> Result<()> {
    if let Some(pid) = keeper_pid(&dir(&p.run)) {
        nix::sys::signal::kill(Pid::from_raw(pid), nix::sys::signal::SIGTERM)?;
    }
    Ok(())
}
