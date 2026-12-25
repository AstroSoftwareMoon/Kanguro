//! The supervisor: one small process per running container.
//!
//! It owns everything whose lifetime is the container's: the mounted root
//! filesystem (in a private mount namespace, so nothing is left behind if it is
//! killed), the network attachment, port forwarders, DNS, stdio, logs, health
//! checks and the restart policy. The engine only talks to it over a socket, so
//! the daemon can restart or be upgraded without the container noticing.

use crate::client::{AttachReq, Decoder, ExecReq, Reply, Request};
use crate::engine::Engine;
use crate::types::*;
use crate::{Error, Result, cgroup, logs, oci, spec};
use bytes::Bytes;
use kanguro_image::error::Ctx;
use kanguro_net::{AttachOpts, PortMapping, proxy};
use nix::sys::signal::Signal;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener as StdListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::spawn_local;

const CHUNK: usize = 32 << 10;
/// Chunks queued per attached client (at most 4 MiB).
const CLIENT_QUEUE: usize = 128;

type Slot<T> = RefCell<Option<T>>;

/// Nonblocking descriptor with async read and write.
struct Fd(AsyncFd<OwnedFd>);
impl Fd {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let fl = nix::fcntl::OFlag::from_bits_truncate(nix::fcntl::fcntl(&fd, nix::fcntl::FcntlArg::F_GETFL)?);
        nix::fcntl::fcntl(&fd, nix::fcntl::FcntlArg::F_SETFL(fl | nix::fcntl::OFlag::O_NONBLOCK))?;
        // SAFETY: the descriptor is owned by the `AsyncFd` and never replaced, so
        // it stays registered until it is dropped.
        Ok(Self(unsafe { AsyncFd::register(fd) }.map_err(io::Error::from)?))
    }
    async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut g = self.0.readable().await?;
            match g.try_io(|f| nix::unistd::read(f.get_ref(), buf).map_err(Into::into)) {
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(r) => return r,
                Err(_) => continue,
            }
        }
    }
    async fn write_all(&self, mut b: &[u8]) -> io::Result<()> {
        while !b.is_empty() {
            let mut g = self.0.writable().await?;
            match g.try_io(|f| nix::unistd::write(f.get_ref(), b).map_err(Into::into)) {
                Ok(Ok(n)) => b = &b[n..],
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }
    fn hung_up(&self) -> bool {
        let mut p = [nix::poll::PollFd::new(std::os::fd::AsFd::as_fd(self.0.get_ref()), nix::poll::PollFlags::empty())];
        nix::poll::poll(&mut p, nix::poll::PollTimeout::ZERO).is_ok()
            && p[0].revents().is_some_and(|r| r.intersects(nix::poll::PollFlags::POLLHUP | nix::poll::PollFlags::POLLERR))
    }
}

/// One attached console (API connection or CLI terminal).
struct Client {
    tx: mpsc::Sender<(u8, Bytes)>,
    stdout: bool,
    stderr: bool,
    gone: Cell<bool>,
    /// Resolves when everything queued was delivered or the peer left.
    done: Rc<Notify>,
}

/// Where a container or exec process reads its input from.
#[derive(Clone)]
struct Input(mpsc::Sender<Option<Bytes>>);

struct ExecLive {
    pty: Option<Rc<Fd>>,
}

struct Shim {
    eng: Engine,
    id: String,
    dir: PathBuf,
    st: RefCell<State>,
    clients: RefCell<Vec<Rc<Client>>>,
    input: Slot<Input>,
    pty: Slot<Rc<Fd>>,
    size: Cell<Option<(u16, u16)>>,
    execs: RefCell<HashMap<String, ExecLive>>,
    tracked: RefCell<Vec<i32>>,
    /// Someone asked for Start; the answer goes to these.
    start: Notify,
    start_waiters: RefCell<Vec<oneshot::Sender<Reply>>>,
    /// Explicit stop: do not restart, and wake a pending restart delay.
    stopping: Cell<bool>,
    stop: Notify,
    exited: watch::Sender<Option<i32>>,
    finished: watch::Sender<Option<i32>>,
    conns: Cell<usize>,
    private_ns: bool,
    host_mnt: Option<File>,
    exe: RefCell<PathBuf>,
}

/// Entry point of `kanguro __shim <id>`. Descriptor 0 is the control socket,
/// already listening; stdout and stderr are the supervisor's own log.
pub fn main(id: &str) -> ! {
    // Leave the caller: it reaps the first process and is free.
    // SAFETY: nothing has spawned a thread yet.
    match unsafe { nix::unistd::fork() } {
        Ok(nix::unistd::ForkResult::Parent { .. }) => std::process::exit(0),
        Ok(_) => {}
        Err(e) => {
            eprintln!("fork: {e}");
            std::process::exit(1)
        }
    }
    let _ = nix::unistd::setsid();
    let _ = std::env::set_current_dir("/");
    // SAFETY: integer-only prctl calls on the current process.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1);
        libc::prctl(libc::PR_SET_NAME, c"kanguro-shim".as_ptr());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    // Containers may ask for many files; make room before anything inherits it.
    if let Ok((_, hard)) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE) {
        let want = if nix::unistd::geteuid().is_root() { hard.max(1 << 20) } else { hard };
        let _ = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE, want, want);
    }
    let code = match run(id) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{} supervisor of {id} failed: {e}", kanguro_image::fsutil::now());
            1
        }
    };
    std::process::exit(code)
}

fn run(id: &str) -> Result<()> {
    // SAFETY: descriptor 0 is the listening socket passed by the engine; it is
    // duplicated away and replaced with /dev/null right after.
    let listener: StdListener = unsafe { OwnedFd::from_raw_fd(libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3)) }.into();
    nix::unistd::dup2_stdin(File::open("/dev/null")?)?;

    let eng = Engine::open(crate::Paths::from_env())?;
    cgroup::escape_service(eng.paths.rootless);
    let c = eng.container(id)?;
    let own_net = !c.host_config.net_is_shared();
    if own_net {
        kanguro_net::netns::create(&eng.paths.netns(id))?;
    }
    // Mounts are private to this process unless a bind asks to propagate them.
    let shared = c.mounts.iter().any(|m| matches!(m.propagation.as_str(), "shared" | "rshared"));
    let host_mnt = File::open("/proc/self/ns/mnt").ok();
    let mut private_ns = false;
    if !shared {
        nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS).ctx("private mount namespace")?;
        nix::mount::mount(None::<&str>, "/", None::<&str>, nix::mount::MsFlags::MS_REC | nix::mount::MsFlags::MS_SLAVE, None::<&str>)
            .ctx("private mount namespace")?;
        private_ns = true;
    }
    let mut st = eng.raw_state(id);
    let me = std::process::id() as i32;
    (st.shim_pid, st.shim_start) = (me, crate::engine::start_time(me).unwrap_or(0));
    let shim = Rc::new(Shim {
        dir: eng.paths.container(id),
        exe: RefCell::new(PathBuf::from("/proc/self/exe")),
        eng,
        id: id.to_string(),
        st: RefCell::new(st),
        clients: Default::default(),
        input: Default::default(),
        pty: Default::default(),
        size: Default::default(),
        execs: Default::default(),
        tracked: Default::default(),
        start: Notify::new(),
        start_waiters: Default::default(),
        stopping: Cell::new(false),
        stop: Notify::new(),
        exited: watch::Sender::new(None),
        finished: watch::Sender::new(None),
        conns: Cell::new(0),
        private_ns,
        host_mnt,
    });
    shim.protect_exe();
    listener.set_nonblocking(true)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .thread_keep_alive(Duration::from_secs(1))
        .build()?;
    tokio::task::LocalSet::new().block_on(&rt, async move {
        let l = tokio::net::UnixListener::from_std(listener)?;
        let s = shim.clone();
        let acceptor = spawn_local(async move {
            loop {
                match l.accept().await {
                    Ok((c, _)) => {
                        s.conns.set(s.conns.get() + 1);
                        let s = s.clone();
                        spawn_local(async move {
                            if let Err(e) = s.clone().serve(c).await {
                                eprintln!("control connection: {e}");
                            }
                            s.conns.set(s.conns.get() - 1);
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        });
        let s = shim.clone();
        spawn_local(async move {
            // A process whose `exec` failed reaches us a moment after the failure does.
            // Everything here runs in one thread, and a process of ours is tracked
            // before anything else can run, so none of them can be taken for a stray.
            let mut child = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok();
            loop {
                let died = async {
                    match &mut child {
                        Some(c) => drop(c.recv().await),
                        None => std::future::pending().await,
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(20), died).await;
                s.reap_strays();
            }
        });
        let code = shim.lifecycle().await;
        // From here on new requests are told to look again.
        acceptor.abort();
        shim.finished.send_replace(Some(code));
        // Let the replies out.
        tokio::time::sleep(Duration::from_millis(5)).await;
        for _ in 0..200 {
            if shim.conns.get() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
}

/// Read one framed message from an async socket.
async fn recv(c: &UnixStream, d: &mut Decoder) -> Result<Option<Request>> {
    loop {
        if let Some(m) = d.message::<Request>()? {
            return Ok(Some(m));
        }
        c.readable().await?;
        match c.try_io(tokio::io::Interest::READABLE, || d.fill(c.as_raw_fd()).map_err(io::Error::from)) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// A client that asked to attach and has not sent its descriptor yet.
type PendingAttach = (Rc<Client>, mpsc::Receiver<(u8, Bytes)>, AttachReq);

impl Shim {
    fn save(&self) {
        if let Err(e) = self.eng.write_state(&self.id, &self.st.borrow()) {
            eprintln!("saving state: {e}");
        }
    }
    fn event(&self, c: &Container, action: &str, extra: &[(&str, String)]) {
        self.eng.container_event(c, action, extra);
    }

    /// Give container setup a read-only view of our own binary, so a hostile
    /// image cannot overwrite the host's copy through `/proc/self/exe`.
    fn protect_exe(&self) {
        use nix::mount::{MsFlags, mount};
        if !self.private_ns {
            return;
        }
        let d = self.eng.paths.run.join("bin");
        let f = d.join("kanguro");
        let ok = fs::create_dir_all(&d).is_ok()
            && (f.exists() || File::create(&f).is_ok())
            && mount(Some("/proc/self/exe"), &f, None::<&str>, MsFlags::MS_BIND, None::<&str>).is_ok()
            && mount(
                None::<&str>,
                &f,
                None::<&str>,
                MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                None::<&str>,
            )
            .is_ok();
        if ok {
            *self.exe.borrow_mut() = f;
        }
    }
    /// Run `f` where the host's mounts are visible (to undo what we did there).
    fn in_host_ns(&self, f: impl FnOnce() + Send + 'static) {
        let ns = self.host_mnt.as_ref().filter(|_| self.private_ns).and_then(|h| h.try_clone().ok());
        let _ = std::thread::spawn(move || {
            if let Some(ns) = ns {
                let _ = nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS);
                if nix::sched::setns(ns, nix::sched::CloneFlags::CLONE_NEWNS).is_err() {
                    return;
                }
            }
            f()
        })
        .join();
    }

    // --- control connections -------------------------------------------------

    async fn serve(self: Rc<Self>, c: UnixStream) -> Result<()> {
        let mut d = Decoder::default();
        // A client that attached without a descriptor yet.
        let mut pending: Option<PendingAttach> = None;
        while let Some(req) = recv(&c, &mut d).await? {
            let reply = match req {
                Request::Ping => Reply::Ok,
                Request::Start => {
                    if self.st.borrow().status.is_up() || self.st.borrow().status == Status::Restarting {
                        Reply::err(&Error::NotModified("container already started".into()))
                    } else if self.finished.borrow().is_some() || self.exited.borrow().is_some() {
                        Reply::Retry
                    } else {
                        let (tx, rx) = oneshot::channel();
                        self.start_waiters.borrow_mut().push(tx);
                        self.start.notify_one();
                        rx.await.unwrap_or(Reply::Retry)
                    }
                }
                Request::Attach(r) => {
                    if r.stream && self.finished.borrow().is_some() {
                        Reply::Retry
                    } else {
                        let fd = d.fds.pop();
                        let (cl, rx) = self.add_client(&r);
                        match fd {
                            Some(fd) => {
                                self.clone().run_client(cl, rx, r, fd);
                            }
                            None => pending = Some((cl, rx, r)),
                        }
                        Reply::Ok
                    }
                }
                Request::AttachFd(left) => match (pending.take(), d.fds.pop()) {
                    (Some((cl, rx, mut r)), Some(fd)) => {
                        r.leftover = left;
                        self.clone().run_client(cl, rx, r, fd);
                        Reply::Ok
                    }
                    _ => Reply::err(&Error::Invalid("no pending attach".into())),
                },
                Request::Exec(e) => match self.clone().exec(e, d.fds.pop()).await {
                    Ok(pid) => Reply::Pid(pid),
                    Err(e) => Reply::err(&e),
                },
                Request::Resize { h, w } => {
                    self.size.set(Some((h, w)));
                    if let Some(p) = &*self.pty.borrow() {
                        resize(p, h, w);
                    }
                    Reply::Ok
                }
                Request::ExecResize { id, h, w } => match self.execs.borrow().get(&id) {
                    Some(e) => {
                        if let Some(p) = &e.pty {
                            resize(p, h, w);
                        }
                        Reply::Ok
                    }
                    None => Reply::err(&Error::NotFound(format!("No such exec instance: {id}"))),
                },
                Request::Kill { signal } => self.kill(&signal).map_or_else(|e| Reply::err(&e), |()| Reply::Ok),
                Request::Pause(on) => self.pause(on).map_or_else(|e| Reply::err(&e), |()| Reply::Ok),
                Request::Stop { signal, timeout } => match self.stop_container(signal, timeout).await {
                    Ok(c) => Reply::Exit(c),
                    Err(e) => Reply::err(&e),
                },
                Request::Wait { removed } => {
                    let mut rx = if removed { self.finished.subscribe() } else { self.exited.subscribe() };
                    let code = tokio::select! {
                        v = rx.wait_for(Option::is_some) => v.ok().and_then(|v| *v).unwrap_or(0),
                        // The caller hung up.
                        _ = async { while !matches!(c.ready(tokio::io::Interest::READABLE).await, Ok(r) if r.is_read_closed()) { tokio::time::sleep(Duration::from_millis(100)).await } } => return Ok(()),
                    };
                    Reply::Exit(code)
                }
            };
            // Replies are tiny; the socket buffer always has room.
            crate::client::send(&c, &reply, &[])?;
        }
        if let Some((cl, ..)) = pending {
            cl.gone.set(true);
        }
        Ok(())
    }

    fn add_client(&self, r: &AttachReq) -> (Rc<Client>, mpsc::Receiver<(u8, Bytes)>) {
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE);
        let c = Rc::new(Client {
            tx,
            stdout: r.stdout && r.stream,
            stderr: r.stderr && r.stream,
            gone: Cell::new(false),
            done: Rc::new(Notify::new()),
        });
        if r.stream {
            self.clients.borrow_mut().push(c.clone());
        }
        (c, rx)
    }

    /// Serve an attached connection until it or the container ends.
    fn run_client(self: Rc<Self>, cl: Rc<Client>, mut rx: mpsc::Receiver<(u8, Bytes)>, r: AttachReq, fd: OwnedFd) {
        let Ok(fd) = Fd::new(fd).map(Rc::new) else {
            cl.gone.set(true);
            cl.done.notify_one();
            return;
        };
        let tty = self.eng.container(&self.id).map(|c| c.config.tty).unwrap_or(false);
        if r.stdin {
            let (s, fd, cl) = (self.clone(), fd.clone(), cl.clone());
            let (keys, left) = (r.detach_keys.clone(), r.leftover.clone());
            spawn_local(async move {
                let get = || s.input.borrow().clone();
                if s.pump_input(&fd, left, tty, keys.as_deref(), get, &cl).await {
                    cl.gone.set(true); // detached by key sequence
                    let _ = nix::sys::socket::shutdown(fd.0.as_raw_fd(), nix::sys::socket::Shutdown::Both);
                }
            });
        }
        let log = self.dir.join(format!("{}-json.log", self.id));
        spawn_local(async move {
            if r.logs {
                let mut out = Vec::new();
                let o = logs::ReadOpts { stdout: r.stdout, stderr: r.stderr, ..Default::default() };
                let _ = logs::read(
                    &log,
                    &o,
                    || false,
                    |e, b| {
                        frame(&mut out, tty, 1 + e as u8, b);
                        Ok(())
                    },
                );
                if fd.write_all(&out).await.is_err() {
                    cl.gone.set(true);
                }
            }
            let mut out = Vec::with_capacity(CHUNK);
            while r.stream && !cl.gone.get() {
                match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                    Ok(Some((k, b))) => {
                        out.clear();
                        frame(&mut out, tty, k, &b);
                        // Join what is already waiting: fewer writes under load.
                        while out.len() < CHUNK * 2
                            && let Ok((k, b)) = rx.try_recv()
                        {
                            if k == 0 {
                                rx.close();
                                break;
                            }
                            frame(&mut out, tty, k, &b);
                        }
                        if k == 0 {
                            break; // end of stream marker
                        }
                        if fd.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) if fd.hung_up() => break,
                    Err(_) => {}
                }
            }
            cl.gone.set(true);
            let _ = nix::sys::socket::shutdown(fd.0.as_raw_fd(), nix::sys::socket::Shutdown::Both);
            cl.done.notify_one();
        });
    }

    /// Copy a client's input to a process. Returns true on the detach keys.
    async fn pump_input(
        &self,
        fd: &Fd,
        left: Vec<u8>,
        tty: bool,
        keys: Option<&str>,
        sink: impl Fn() -> Option<Input>,
        cl: &Client,
    ) -> bool {
        let seq = if tty { detach_sequence(keys) } else { vec![] };
        let mut matched = 0;
        let mut buf = vec![0u8; CHUNK];
        let mut first = Some(left).filter(|l| !l.is_empty());
        loop {
            let data = match first.take() {
                Some(l) => l,
                None => match fd.read(&mut buf).await {
                    Ok(n) if n > 0 => buf[..n].to_vec(),
                    _ => break,
                },
            };
            let mut out = Vec::with_capacity(data.len());
            for b in data {
                if !seq.is_empty() {
                    if b == seq[matched] {
                        matched += 1;
                        if matched == seq.len() {
                            return true;
                        }
                        continue;
                    }
                    if matched > 0 {
                        out.extend_from_slice(&seq[..matched]);
                        matched = 0;
                    }
                }
                out.push(b);
            }
            // Input typed before the process exists waits for it.
            while sink().is_none() && !cl.gone.get() && self.exited.borrow().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let Some(s) = sink() else { break };
            if s.0.send(Some(out.into())).await.is_err() {
                break;
            }
        }
        // End of input closes the process' stdin when it was opened for one use.
        if self.eng.container(&self.id).is_ok_and(|c| c.config.stdin_once)
            && let Some(s) = sink()
        {
            let _ = s.0.send(None).await;
        }
        false
    }

    // --- output ---------------------------------------------------------------

    /// Deliver output to the attached clients. When logging is non-blocking a
    /// slow console loses data instead of stalling the program; otherwise
    /// foreground consoles apply backpressure, like a pipe.
    async fn broadcast(&self, kind: u8, b: &Bytes, nonblocking: bool, patient: bool) {
        self.clients.borrow_mut().retain(|c| !c.gone.get());
        let list: Vec<_> =
            self.clients.borrow().iter().filter(|c| kind == 0 || (kind == 1 && c.stdout) || (kind == 2 && c.stderr)).cloned().collect();
        for c in list {
            match c.tx.try_send((kind, b.clone())) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => c.gone.set(true),
                Err(mpsc::error::TrySendError::Full(_)) if nonblocking && kind != 0 => {}
                Err(mpsc::error::TrySendError::Full(m)) => {
                    let limit = if patient && kind != 0 { Duration::from_secs(86_400 * 365) } else { Duration::from_secs(10) };
                    tokio::select! {
                        r = tokio::time::timeout(limit, c.tx.send(m)) => if !matches!(r, Ok(Ok(()))) { c.gone.set(true) },
                        _ = async { while !c.gone.get() { tokio::time::sleep(Duration::from_millis(200)).await } } => {}
                    }
                }
            }
        }
    }

    // --- lifecycle --------------------------------------------------------------

    fn answer_start(&self, r: Reply) {
        for w in self.start_waiters.borrow_mut().drain(..) {
            let _ = w.send(r.clone());
        }
    }

    /// The whole life of the container. Returns the last exit code.
    async fn lifecycle(self: &Rc<Self>) -> i32 {
        // Attached or waited on, but not started: stay while someone is there.
        let mut idle = 0;
        while tokio::time::timeout(Duration::from_millis(500), self.start.notified()).await.is_err() {
            idle = if self.conns.get() == 0 && self.clients.borrow().iter().all(|c| c.gone.get()) { idle + 1 } else { 0 };
            if idle > 20 || !self.dir.exists() {
                self.drop_netns();
                return 0;
            }
        }
        let c = match self.eng.container(&self.id) {
            Ok(c) => c,
            Err(e) => {
                self.answer_start(Reply::err(&e));
                return 1;
            }
        };
        let mut env = match self.prepare(&c) {
            Ok(e) => e,
            Err(e) => {
                self.fail_start(&c, &e);
                self.cleanup(&c, Environment::default());
                return self.finish(&c, 128, None).await;
            }
        };
        let mut first = true;
        let mut delay = Duration::from_millis(100);
        loop {
            // Re-read: `update` and `rename` may have changed it.
            let c = self.eng.container(&self.id).unwrap_or_else(|_| c.clone());
            let t0 = Instant::now();
            let ran = match self.start_process(&c, &env).await {
                Ok(p) => {
                    self.answer_start(Reply::Ok);
                    Some(self.supervise(&c, p).await)
                }
                Err(e) => {
                    self.fail_start(&c, &e);
                    if first {
                        self.cleanup(&c, env);
                        let code = self.st.borrow().exit_code;
                        return self.finish(&c, code, None).await;
                    }
                    None
                }
            };
            first = false;
            let (code, oom) = ran.unwrap_or((self.st.borrow().exit_code, false));
            let c = self.eng.container(&self.id).unwrap_or(c);
            let n = self.st.borrow().restart_count;
            let again = !self.stopping.get()
                && match c.host_config.restart_policy.name.as_str() {
                    "always" | "unless-stopped" => true,
                    "on-failure" => {
                        code != 0
                            && (c.host_config.restart_policy.maximum_retry_count == 0
                                || (n as i64) < c.host_config.restart_policy.maximum_retry_count)
                    }
                    _ => false,
                };
            if !again {
                self.cleanup(&c, std::mem::take(&mut env));
                return self.finish(&c, code, Some(oom)).await;
            }
            // A container that ran for a while starts over with a short delay.
            delay =
                if t0.elapsed() > Duration::from_secs(10) { Duration::from_millis(100) } else { (delay * 2).min(Duration::from_secs(60)) };
            {
                let mut s = self.st.borrow_mut();
                s.status = Status::Restarting;
                s.pid = 0;
                s.exit_code = code;
                s.oom_killed = oom;
                s.restart_count += 1;
                s.finished_at = kanguro_image::fsutil::now();
            }
            self.save();
            self.event(&c, "die", &[("exitCode", code.to_string())]);
            self.close_clients().await;
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.stop.notified() => {}
            }
            if self.stopping.get() || !self.dir.exists() {
                self.cleanup(&c, std::mem::take(&mut env));
                return self.finish(&c, code, None).await;
            }
        }
    }

    fn fail_start(&self, c: &Container, e: &Error) {
        let msg = e.to_string();
        let code =
            if msg.contains("not found in $PATH") || msg.contains("no such file") || msg.contains("No such file") || msg.contains("ENOENT")
            {
                127
            } else if msg.contains("ermission denied") || msg.contains("EACCES") {
                126
            } else {
                128
            };
        {
            let mut s = self.st.borrow_mut();
            s.error = msg.clone();
            s.exit_code = code;
            s.pid = 0;
        }
        eprintln!("{} cannot start {}: {msg}", kanguro_image::fsutil::now(), c.name);
        self.answer_start(Reply::err(e));
    }

    /// Publish the final state, release waiters and consoles, honour `--rm`.
    async fn finish(&self, c: &Container, code: i32, oom: Option<bool>) -> i32 {
        let started = self.st.borrow().started_at != ZERO_TIME && oom.is_some();
        {
            let mut s = self.st.borrow_mut();
            // A container that never started stays "created", as in Docker.
            s.status =
                if started || s.status == Status::Restarting || s.finished_at != ZERO_TIME { Status::Exited } else { Status::Created };
            s.pid = 0;
            s.exit_code = code;
            s.shim_pid = 0;
            s.ports.clear();
            if let Some(o) = oom {
                s.oom_killed = o;
            }
            if started {
                s.finished_at = kanguro_image::fsutil::now();
            }
        }
        self.save();
        if started {
            if self.st.borrow().oom_killed {
                self.event(c, "oom", &[]);
            }
            self.event(c, "die", &[("exitCode", code.to_string())]);
        }
        self.exited.send_replace(Some(code));
        self.close_clients().await;
        if c.host_config.auto_remove
            && let Err(e) = self.eng.remove_files(c, true)
        {
            eprintln!("removing {}: {e}", c.name);
        }
        code
    }

    async fn close_clients(&self) {
        self.broadcast(0, &Bytes::new(), false, false).await;
        let list = std::mem::take(&mut *self.clients.borrow_mut());
        let all = async {
            for c in &list {
                c.done.notified().await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(10), all).await;
    }

    /// Everything that stays across restarts: filesystem, network, ports, DNS.
    fn prepare(self: &Rc<Self>, c: &Container) -> Result<Environment> {
        let mut e = Environment::default();
        let guard = spec::guard(c)?;
        if guard != c.mount_guard {
            let mut c2 = c.clone();
            c2.mount_guard = guard;
            self.eng.write_container(&c2)?;
        }
        for m in &c.mounts {
            match m.typ.as_str() {
                "bind" if !Path::new(&m.source).exists() => {
                    // `-v /path:...` creates the folder, like Docker.
                    fs::create_dir_all(&m.source).ctx(format!("creating the folder {}", m.source))?;
                }
                "volume" => {
                    if !Path::new(&m.source).exists() {
                        self.eng.volumes.create(&m.name, "", StrMap::new(), StrMap::new())?;
                    }
                    self.eng.volumes.mount_options(&m.name)?;
                }
                _ => {}
            }
        }
        let merged = self.dir.join("merged");
        kanguro_image::overlay::mount_overlay(&self.eng.store, &c.layers, &self.dir.join("upper"), &self.dir.join("work"), &merged)?;
        e.rootfs = merged;
        if let Err(err) = self.connect(c, &mut e) {
            self.cleanup(c, e);
            return Err(err);
        }
        Ok(e)
    }

    fn connect(self: &Rc<Self>, c: &Container, e: &mut Environment) -> Result<()> {
        let mode = c.net_mode().to_string();
        let mut hosts_from = None;
        let mut resolv = None;
        if let Some(other) = mode.strip_prefix("container:") {
            let o = self.eng.find(other)?;
            let st = self.eng.state(&o.id);
            if !st.status.is_up() {
                return Err(Error::Conflict(format!("cannot join network of a non running container: {}. Start {} first", o.id, o.name)));
            }
            e.netns = if o.net_mode() == "host" { None } else { Some(self.eng.paths.netns(&o.id)) };
            hosts_from = Some(self.eng.paths.container(&o.id));
        } else if mode != "host" {
            e.netns = Some(self.eng.paths.netns(&self.id));
        }
        let mut endpoints = Vec::new();
        if !c.host_config.net_is_shared() && mode != "none" {
            let nets = &self.eng.nets;
            let mut names: Vec<(&String, &EndpointSettings)> = c.networks.iter().collect();
            // The network named by --network carries the default route and ports.
            names.sort_by_key(|(n, s)| (-(s.gw_priority), **n != mode, (*n).clone()));
            let binder = self.eng.binder()?;
            for m in self.eng.wanted_ports(c)? {
                let mut m = m;
                if m.host_ip.is_none()
                    && let Ok(n) = nets.get(names.first().map(|x| x.0.as_str()).unwrap_or("bridge"))
                {
                    m.host_ip = n.host_binding();
                }
                let (m, socks) = proxy::bind_mapping(&m, binder.as_ref())?;
                e.ports.push(m);
                e.socks.push(socks);
            }
            for (i, (name, s)) in names.iter().enumerate() {
                let n = nets.get(name)?;
                let ipam = s.ipam_config.clone().unwrap_or_default();
                let ip = |v: &str| {
                    if v.is_empty() {
                        Ok(None)
                    } else {
                        v.parse::<std::net::IpAddr>().map(Some).map_err(|_| Error::Invalid(format!("invalid IP address {v:?}")))
                    }
                };
                let mut aliases = s.aliases.clone().unwrap_or_default();
                aliases.push(c.config.hostname.clone());
                let ep = nets.attach(
                    &n.id,
                    AttachOpts {
                        container_id: self.id.clone(),
                        container_name: c.name.clone(),
                        netns: self.eng.paths.netns(&self.id),
                        ifname: format!("eth{i}"),
                        ipv4: ip(&ipam.ipv4_address)?.and_then(|a| if let std::net::IpAddr::V4(a) = a { Some(a) } else { None }),
                        ipv6: ip(&ipam.ipv6_address)?.and_then(|a| if let std::net::IpAddr::V6(a) = a { Some(a) } else { None }),
                        mac: Some(s.mac_address.clone())
                            .filter(|m| !m.is_empty())
                            .or_else(|| c.config.mac_address.clone().filter(|m| !m.is_empty() && i == 0)),
                        aliases,
                        ports: if i == 0 { e.ports.clone() } else { vec![] },
                        default_route: i == 0,
                    },
                )?;
                if n.has_dns() {
                    resolv = Some(());
                }
                endpoints.push(ep);
            }
            if let Some(ep) = endpoints.first() {
                for (m, socks) in e.ports.iter().zip(e.socks.drain(..)) {
                    let v4 = ep.ipv4.map(std::net::IpAddr::from);
                    let Some(ip) = v4.or(ep.ipv6.map(Into::into)) else { continue };
                    for s in socks {
                        e.tasks.push(tokio::spawn(proxy::serve(s, (ip, m.container_port).into())).abort_handle());
                    }
                }
            }
        }
        // Files the image expects to find.
        if let Some(d) = hosts_from {
            for f in ["hosts", "resolv.conf"] {
                let _ = fs::copy(d.join(f), self.dir.join(f));
            }
            fs::write(self.dir.join("hostname"), format!("{}\n", c.config.hostname))?;
        } else {
            self.eng.write_etc(c, &self.dir, &endpoints, resolv.is_some())?;
        }
        if resolv.is_some() {
            let up = self.eng.upstream_dns(c);
            let dns = Arc::new(kanguro_net::manager::ContainerDns { nets: self.eng.nets.clone(), container_id: self.id.clone() });
            let socks = kanguro_net::dns::listen(&self.eng.paths.netns(&self.id))?;
            e.tasks.push(
                tokio::spawn(async move {
                    if let Err(e) = kanguro_net::dns::serve(socks, dns, up).await {
                        eprintln!("DNS: {e}");
                    }
                })
                .abort_handle(),
            );
        }
        self.st.borrow_mut().ports = e.ports.clone();
        Ok(())
    }

    /// Containers that joined a namespace keep it alive: they lose the
    /// connection (nothing leaks elsewhere) and get it back on the next start.
    fn drop_netns(&self) {
        self.release_netns(&self.id);
    }
    /// Remove the namespace of container `id` unless someone still uses it.
    fn release_netns(&self, id: &str) {
        let ns = self.eng.paths.netns(id);
        let users = self.eng.containers().unwrap_or_default();
        let used = users.iter().filter(|o| o.id != self.id).any(|o| {
            let owner = o.id == id
                || o.net_mode().strip_prefix("container:").is_some_and(|x| x == id || users.iter().any(|f| f.id == id && f.name == x));
            owner && self.eng.raw_state(&o.id).status.is_up()
        });
        if ns.exists() && !used {
            self.in_host_ns(move || kanguro_net::netns::remove(&ns));
        }
    }

    fn cleanup(&self, c: &Container, e: Environment) {
        for t in &e.tasks {
            t.abort();
        }
        drop(e);
        // The kernel takes its time to remove interfaces and cgroups: do both at once.
        let own_net = !c.host_config.net_is_shared();
        let (nets, id) = (self.eng.nets.clone(), self.id.clone());
        let net = own_net.then(|| std::thread::spawn(move || nets.detach_all(&id)));
        let _ = cgroup::destroy(&self.eng.cgroup_of(c));
        let merged = self.dir.join("merged");
        if kanguro_image::overlay::is_mounted(&merged)
            && let Err(e) = kanguro_image::overlay::unmount(&merged)
        {
            eprintln!("{e}");
        }
        if let Some(t) = net {
            if let Ok(Err(e)) = t.join() {
                eprintln!("network cleanup: {e}");
            }
            self.drop_netns();
        } else if let Some(o) = c.net_mode().strip_prefix("container:") {
            // The owner may have gone first and left its namespace to us.
            let id = self.eng.find(o).map(|x| x.id).unwrap_or_else(|_| o.to_string());
            self.release_netns(&id);
        }
        let _ = fs::remove_dir_all(self.eng.paths.oci_root().join(&self.id));
        let _ = fs::remove_dir_all(self.eng.paths.bundle(&self.id));
        let _ = fs::remove_dir_all(self.dir.join("work"));
    }

    /// Run `kanguro oci <verb>`, turning its log file into an error.
    fn oci(&self, args: &[&str], stdio: [Stdio; 3]) -> Result<()> {
        let log = self.eng.paths.bundle(&self.id).join("oci.log");
        let _ = fs::remove_file(&log);
        let [i, o, e] = stdio;
        let st = Command::new(&*self.exe.borrow())
            .arg("oci")
            .arg("--root")
            .arg(self.eng.paths.oci_root())
            .arg("--log")
            .arg(&log)
            .args(args)
            .env_clear()
            .stdin(i)
            .stdout(o)
            .stderr(e)
            .status()
            .ctx("running the OCI runtime")?;
        if st.success() {
            return Ok(());
        }
        let m = fs::read_to_string(&log).unwrap_or_default();
        self.reap_strays();
        Err(Error::Invalid(if m.is_empty() {
            format!("the OCI runtime ended with {st}")
        } else {
            explain_oci(&m, &self.dir.join("merged"))
        }))
    }

    async fn start_process(self: &Rc<Self>, c: &Container, env: &Environment) -> Result<Proc> {
        let bundle = self.eng.paths.bundle(&self.id);
        let _ = fs::remove_dir_all(self.eng.paths.oci_root().join(&self.id));
        fs::create_dir_all(&bundle)?;
        let h = &c.host_config;
        let user = crate::users::resolve(&env.rootfs, &c.config.user, h.group_add.as_deref().unwrap_or_default())?;
        if !c.config.working_dir.is_empty() {
            kanguro_image::fsutil::mkdir_all_in_root(&env.rootfs, Path::new(&c.config.working_dir), 0o755)?;
        }
        let peer = |mode: &str| -> Result<Option<i32>> {
            match mode.strip_prefix("container:") {
                Some(o) => {
                    let o = self.eng.find(o)?;
                    let st = self.eng.state(&o.id);
                    if st.pid == 0 {
                        Err(Error::Conflict(format!("cannot join namespaces of a non running container: {}", o.name)))
                    } else {
                        Ok(Some(st.pid))
                    }
                }
                None => Ok(None),
            }
        };
        let cg = self.eng.cgroup_of(c);
        let _ = cgroup::destroy(&cg);
        let mut warnings = Vec::new();
        let mut spec = spec::build(
            &spec::Input {
                c,
                rootfs: &env.rootfs,
                dir: &self.dir,
                netns: env.netns.clone(),
                user,
                cgroup: cg.clone(),
                apparmor: if self.eng.paths.rootless { None } else { crate::security::ensure_apparmor(&self.eng.paths.run) },
                rootless: self.eng.paths.rootless,
                ipc_of: peer(&h.ipc_mode)?,
                pid_of: peer(&h.pid_mode)?,
            },
            &mut warnings,
        )?;
        for w in warnings {
            eprintln!("warning: {w}");
        }
        if h.init == Some(true) && h.pid_mode.is_empty() {
            spec["annotations"][oci::INIT] = json!("true");
        }
        let device_rules = spec["linux"]["resources"]["devices"].clone();
        if self.eng.paths.rootless && !cgroup::is_v2() || self.eng.paths.rootless && cgroup::delegated().is_none() {
            spec["linux"]["resources"] = json!({}); // no delegated cgroup: limits cannot be set
        }
        fs::write(bundle.join("config.json"), serde_json::to_vec(&spec)?)?;

        let tty = c.config.tty;
        let mut io = self.stdio(tty, c.config.open_stdin, true, &bundle, "console.sock")?;
        let pidf = bundle.join("pid");
        let mut args =
            vec!["create".to_string(), "--bundle".into(), bundle.display().to_string(), "--pid-file".into(), pidf.display().to_string()];
        if tty {
            args.extend(["--console-socket".into(), bundle.join("console.sock").display().to_string()]);
        }
        args.push(self.id.clone());
        self.oci(&args.iter().map(String::as_str).collect::<Vec<_>>(), io.child.take().expect("fresh stdio"))?;
        let pid: i32 = fs::read_to_string(&pidf)?.trim().parse().map_err(|_| Error::Other("the OCI runtime wrote no pid".into()))?;
        self.tracked.borrow_mut().push(pid);
        let guard = pidfd(pid)?;
        let ready = (|| {
            if cgroup::is_v2() && !self.eng.paths.rootless && !h.privileged {
                let rules = device_rules.as_array().cloned().unwrap_or_default();
                crate::devices_bpf::attach(&cgroup::stat_dir(&cg, ""), &rules)?;
            }
            io.accept_pty()?;
            if let (Some(p), Some((h, w))) = (&io.pty, self.size.get().or(console_size(c))) {
                resize(p, h, w);
            }
            let mut oc = libcontainer::container::Container::load(self.eng.paths.oci_root().join(&self.id)).map_err(Error::other)?;
            oc.start().map_err(Error::other)
        })();
        if let Err(e) = ready {
            let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
            let _ = waitpid(Pid::from_raw(pid), None);
            self.tracked.borrow_mut().retain(|p| *p != pid);
            return Err(e);
        }
        *self.input.borrow_mut() = io.input.clone();
        *self.pty.borrow_mut() = io.pty.clone();
        {
            let mut s = self.st.borrow_mut();
            s.status = Status::Running;
            s.pid = pid;
            s.exit_code = 0;
            s.oom_killed = false;
            s.error.clear();
            s.started_at = kanguro_image::fsutil::now();
            s.health = health_config(c).map(|_| Health { status: "starting".into(), ..Default::default() });
        }
        self.save();
        self.event(c, "start", &[]);
        Ok(Proc { pid, guard, io, cg })
    }

    /// Prepare descriptors for a new process: `child` goes to the runtime, the
    /// rest stays here.
    fn stdio(&self, tty: bool, stdin: bool, output: bool, bundle: &Path, sock: &str) -> Result<Io> {
        if tty {
            let p = bundle.join(sock);
            let _ = fs::remove_file(&p);
            // Socket addresses are limited to 107 bytes; going through a
            // directory descriptor makes the length irrelevant.
            let dir = File::open(bundle)?;
            let l = StdListener::bind(format!("/proc/self/fd/{}/{sock}", dir.as_raw_fd())).ctx("console socket")?;
            return Ok(Io {
                child: Some([Stdio::null(), Stdio::null(), Stdio::null()]),
                console: Some(l),
                want_stdin: stdin,
                ..Default::default()
            });
        }
        use nix::fcntl::OFlag;
        let pipe = || nix::unistd::pipe2(OFlag::O_CLOEXEC);
        let mut io = Io::default();
        let i = if stdin {
            let (r, w) = pipe()?;
            io.input = Some(input_task(Rc::new(Fd::new(w)?)));
            // The program may drop privileges and still reopen /dev/stdin.
            let _ = nix::unistd::fchown(&r, Some(nix::unistd::getuid()), None);
            Stdio::from(r)
        } else {
            Stdio::null()
        };
        let (o, e) = if output {
            let ((or, ow), (er, ew)) = (pipe()?, pipe()?);
            for w in [&ow, &ew] {
                // Images that log to /dev/stdout as another user need this.
                let _ = nix::sys::stat::fchmod(w, nix::sys::stat::Mode::from_bits_truncate(0o622));
            }
            io.out = Some(Rc::new(Fd::new(or)?));
            io.err = Some(Rc::new(Fd::new(er)?));
            (Stdio::from(ow), Stdio::from(ew))
        } else {
            (Stdio::null(), Stdio::null())
        };
        io.child = Some([i, o, e]);
        Ok(io)
    }

    /// Watch a running process to its end: output, health, exit status.
    async fn supervise(self: &Rc<Self>, c: &Container, p: Proc) -> (i32, bool) {
        let cfg = &c.host_config.log_config;
        let nonblocking = cfg.config.get("mode").is_some_and(|m| m == "non-blocking");
        let patient = c.config.attach_stdout;
        let (log_tx, log_task) = if c.log_driver() == "none" {
            (None, None)
        } else {
            let (tx, mut rx) = mpsc::channel::<(bool, Bytes)>(256);
            let w = logs::Writer::open(&self.dir.join(format!("{}-json.log", self.id)), cfg);
            let t = tokio::task::spawn_blocking(move || {
                let mut w = match w {
                    Ok(w) => w,
                    Err(e) => return eprintln!("log: {e}"),
                };
                let mut failing = false;
                while let Some((e, b)) = rx.blocking_recv() {
                    match w.push(e, &b) {
                        Ok(()) => failing = false,
                        // A full disk must not stop the container.
                        Err(e) if !failing => {
                            failing = true;
                            eprintln!("log: {e}");
                        }
                        Err(_) => {}
                    }
                }
                let _ = w.flush();
            });
            (Some(tx), Some(t))
        };
        let mut pumps = Vec::new();
        for (kind, src) in [(1u8, p.io.pty.clone().or(p.io.out.clone())), (2, p.io.err.clone())] {
            let Some(src) = src else { continue };
            let (s, tx) = (self.clone(), log_tx.clone());
            pumps.push(spawn_local(async move {
                let mut buf = vec![0u8; CHUNK];
                // EIO is how a terminal says that everyone closed it.
                while let Ok(n) = src.read(&mut buf).await
                    && n > 0
                {
                    let b = Bytes::copy_from_slice(&buf[..n]);
                    if let Some(tx) = &tx {
                        if nonblocking {
                            let _ = tx.try_send((kind == 2, b.clone()));
                        } else {
                            let _ = tx.send((kind == 2, b.clone())).await;
                        }
                    }
                    s.broadcast(kind, &b, nonblocking, patient).await;
                }
            }));
        }
        drop(log_tx);
        let health = health_config(c).map(|h| spawn_local(self.clone().health_loop(c.clone(), h)));
        let code = exit_of(&p.guard, p.pid).await;
        self.tracked.borrow_mut().retain(|x| *x != p.pid);
        if let Some(h) = health {
            h.abort();
        }
        let oom = cgroup::oom_kills(&p.cg) > 0;
        // Anything the first process left behind ends with it.
        let _ = cgroup::destroy(&p.cg);
        *self.input.borrow_mut() = None;
        *self.pty.borrow_mut() = None;
        let drain = async {
            for t in &mut pumps {
                let _ = t.await;
            }
        };
        // Output is normally complete at once; do not wait forever for a pipe
        // kept open by a process outside the container (`--pid host`).
        if tokio::time::timeout(Duration::from_secs(if patient { 3600 } else { 10 }), drain).await.is_err() {
            for t in &pumps {
                t.abort();
            }
        }
        drop(pumps);
        if let Some(t) = log_task {
            let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
        }
        (code, oom)
    }

    fn signal(&self, sig: Signal) -> Result<()> {
        let pid = self.st.borrow().pid;
        if pid <= 0 {
            return Err(Error::Conflict(format!("container {} is not running", self.id)));
        }
        match nix::sys::signal::kill(Pid::from_raw(pid), sig) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn kill(&self, sig: &str) -> Result<()> {
        let sig = crate::engine::signal(sig)?;
        let c = self.eng.container(&self.id)?;
        let is_stop = sig == Signal::SIGKILL || c.config.stop_signal.is_none() || crate::engine::signal(c.stop_signal()).ok() == Some(sig);
        if !self.st.borrow().status.is_up() {
            return Err(Error::Conflict(format!("cannot kill container: {}: container {} is not running", c.name, self.id)));
        }
        if is_stop {
            self.stopping.set(true);
        }
        self.signal(sig)?;
        if sig == Signal::SIGKILL && self.st.borrow().status == Status::Paused {
            let _ = cgroup::freeze(&self.eng.cgroup_of(&c), false);
        }
        self.event(&c, "kill", &[("signal", (sig as i32).to_string())]);
        Ok(())
    }

    fn pause(&self, on: bool) -> Result<()> {
        let c = self.eng.container(&self.id)?;
        let st = self.st.borrow().status;
        match (st, on) {
            (Status::Running, true) | (Status::Paused, false) => {}
            (Status::Paused, true) => return Err(Error::Conflict(format!("container {} is already paused", c.id))),
            _ => return Err(Error::Conflict(format!("container {} is not {}", c.name, if on { "running" } else { "paused" }))),
        }
        cgroup::freeze(&self.eng.cgroup_of(&c), on)?;
        self.st.borrow_mut().status = if on { Status::Paused } else { Status::Running };
        self.save();
        self.event(&c, if on { "pause" } else { "unpause" }, &[]);
        Ok(())
    }

    async fn stop_container(&self, signal: Option<String>, timeout: Option<i64>) -> Result<i32> {
        let c = self.eng.container(&self.id)?;
        self.stopping.set(true);
        self.stop.notify_one();
        let mut rx = self.exited.subscribe();
        let st = self.st.borrow().status;
        if st == Status::Created {
            return Err(Error::NotModified("container is not running".into()));
        }
        if st.is_up() {
            let sig = crate::engine::signal(signal.as_deref().filter(|s| !s.is_empty()).unwrap_or(c.stop_signal()))?;
            self.signal(sig)?;
            self.event(&c, "kill", &[("signal", (sig as i32).to_string())]);
            if st == Status::Paused {
                let _ = cgroup::freeze(&self.eng.cgroup_of(&c), false);
                self.st.borrow_mut().status = Status::Running;
            }
            let t = timeout.unwrap_or(c.stop_timeout());
            let wait = async { rx.wait_for(Option::is_some).await.map(|_| ()) };
            if t >= 0 && tokio::time::timeout(Duration::from_secs(t as u64), wait).await.is_err() {
                self.event(&c, "kill", &[("signal", "9".into())]);
                self.signal(Signal::SIGKILL)?;
            }
        }
        let code = rx.wait_for(Option::is_some).await.ok().and_then(|v| *v).unwrap_or(0);
        self.event(&c, "stop", &[]);
        Ok(code)
    }

    // --- exec --------------------------------------------------------------------

    /// Start an extra process in the container. Its output goes to `fd`.
    async fn exec(self: Rc<Self>, r: ExecReq, fd: Option<OwnedFd>) -> Result<i32> {
        let c = self.eng.container(&self.id)?;
        match self.st.borrow().status {
            Status::Running => {}
            Status::Paused => return Err(Error::Conflict(format!("container {} is paused, unpause the container before exec", c.name))),
            _ => return Err(Error::Conflict(format!("container {} is not running", c.name))),
        }
        let fd = match fd {
            Some(f) => Some(Rc::new(Fd::new(f)?)),
            None => None,
        };
        let started = self.exec_process(&c, &r).await;
        let mut p = match started {
            Ok(p) => p,
            Err(e) => {
                let m = e.to_string();
                let code = if m.contains("ermission denied") { 126 } else { 127 };
                self.eng.exec_finished(&r.id, code);
                if let Some(fd) = &fd {
                    let mut out = Vec::new();
                    frame(&mut out, r.tty, 2, format!("OCI runtime exec failed: {m}\r\n").as_bytes());
                    let _ = fd.write_all(&out).await;
                    let _ = nix::sys::socket::shutdown(fd.0.as_raw_fd(), nix::sys::socket::Shutdown::Both);
                }
                return Err(e);
            }
        };
        let pid = p.pid;
        self.execs.borrow_mut().insert(r.id.clone(), ExecLive { pty: p.io.pty.clone() });
        if let (Some(t), Some((h, w))) = (&p.io.pty, r.size) {
            resize(t, h, w);
        }
        self.eng.exec_started(&r.id, pid);
        self.event(&c, &format!("exec_start: {}", r.argv.join(" ")), &[("execID", r.id.clone())]);
        let s = self.clone();
        spawn_local(async move {
            if let (Some(fd), true) = (&fd, r.stdin) {
                let (s, fd, keys, left, input) = (s.clone(), fd.clone(), r.detach_keys.clone(), r.leftover.clone(), p.io.input.take());
                let tty = r.tty;
                spawn_local(async move {
                    let cl = Client {
                        tx: mpsc::channel(1).0,
                        stdout: false,
                        stderr: false,
                        gone: Cell::new(false),
                        done: Rc::new(Notify::new()),
                    };
                    let sink = input.clone();
                    if s.pump_input(&fd, left, tty, keys.as_deref(), || input.clone(), &cl).await {
                        let _ = nix::sys::socket::shutdown(fd.0.as_raw_fd(), nix::sys::socket::Shutdown::Both);
                    } else if let Some(i) = sink {
                        let _ = i.0.send(None).await;
                    }
                });
            }
            let mut pumps = Vec::new();
            for (kind, src, on) in [(1u8, p.io.pty.clone().or(p.io.out.clone()), r.stdout), (2, p.io.err.clone(), r.stderr)] {
                let Some(src) = src else { continue };
                let (fd, tty) = (fd.clone().filter(|_| on), r.tty);
                pumps.push(spawn_local(async move {
                    let mut buf = vec![0u8; CHUNK];
                    let mut out = Vec::with_capacity(CHUNK + 8);
                    let mut open = true;
                    while let Ok(n) = src.read(&mut buf).await
                        && n > 0
                    {
                        // Keep reading after the client leaves, so the process
                        // does not block on a full pipe.
                        if let Some(fd) = fd.as_ref().filter(|_| open) {
                            out.clear();
                            frame(&mut out, tty, kind, &buf[..n]);
                            open = fd.write_all(&out).await.is_ok();
                        }
                    }
                }));
            }
            let code = exit_of(&p.guard, p.pid).await;
            s.tracked.borrow_mut().retain(|x| *x != p.pid);
            // Output still in the pipe belongs to this process; background
            // children that keep it open do not hold up the answer.
            for t in &mut pumps {
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut *t).await;
            }
            s.eng.exec_finished(&r.id, code);
            s.execs.borrow_mut().remove(&r.id);
            s.event(&c, "exec_die", &[("execID", r.id.clone()), ("exitCode", code.to_string())]);
            if let Some(fd) = fd {
                let _ = nix::sys::socket::shutdown(fd.0.as_raw_fd(), nix::sys::socket::Shutdown::Both);
            }
            // Those that finished above must not be awaited again.
            for t in pumps.into_iter().filter(|t| !t.is_finished()) {
                let _ = t.await;
            }
        });
        Ok(pid)
    }

    async fn exec_process(&self, c: &Container, r: &ExecReq) -> Result<Proc> {
        let bundle = self.eng.paths.bundle(&self.id);
        let mut p: Value = kanguro_image::fsutil::read_json::<Value>(&bundle.join("config.json"))?["process"].clone();
        let init = self.st.borrow().pid;
        if !r.user.is_empty() || !c.config.user.is_empty() {
            let u = crate::users::resolve(
                &PathBuf::from(format!("/proc/{init}/root")),
                if r.user.is_empty() { &c.config.user } else { &r.user },
                c.host_config.group_add.as_deref().unwrap_or_default(),
            )?;
            p["user"] = json!({"uid": u.uid, "gid": u.gid, "additionalGids": u.groups});
            if !r.user.is_empty()
                && let Some(env) = p["env"].as_array_mut()
            {
                env.retain(|e| !e.as_str().is_some_and(|e| e.starts_with("HOME=")));
                env.push(json!(format!("HOME={}", u.home)));
            }
        }
        let h = &c.host_config;
        let caps = crate::security::capabilities(
            h.cap_add.as_deref().unwrap_or_default(),
            h.cap_drop.as_deref().unwrap_or_default(),
            h.privileged || r.privileged,
        )?;
        p["capabilities"] = spec::caps_json(&caps, p["user"]["uid"].as_u64().unwrap_or(0) as u32);
        if r.privileged
            && let Some(o) = p.as_object_mut()
        {
            o.remove("apparmorProfile");
        }
        if let Some(env) = p["env"].as_array_mut() {
            if r.tty && !env.iter().any(|e| e.as_str().is_some_and(|e| e.starts_with("TERM="))) {
                env.push(json!("TERM=xterm"));
            }
            for e in &r.env {
                let k = format!("{}=", e.split('=').next().unwrap_or(e));
                env.retain(|x| !x.as_str().is_some_and(|x| x.starts_with(&k)));
                env.push(json!(e));
            }
        }
        p["args"] = json!(r.argv);
        p["terminal"] = json!(r.tty);
        if !r.cwd.is_empty() {
            p["cwd"] = json!(kanguro_image::fsutil::clean_abs(&r.cwd));
        }
        let tag = &r.id[..16.min(r.id.len())];
        let (pf, pidf, sock) = (bundle.join(format!("x-{tag}.json")), bundle.join(format!("x-{tag}.pid")), format!("x-{tag}.sock"));
        fs::write(&pf, serde_json::to_vec(&p)?)?;
        let mut io = self.stdio(r.tty, r.stdin, true, &bundle, &sock)?;
        let mut args = vec![
            "exec".to_string(),
            "--detach".into(),
            "--process".into(),
            pf.display().to_string(),
            "--pid-file".into(),
            pidf.display().to_string(),
        ];
        if r.tty {
            args.extend(["--console-socket".into(), bundle.join(&sock).display().to_string()]);
        }
        // The command itself travels in the process file: it may hold secrets, and the
        // process list is public.
        args.push(self.id.clone());
        let res = self.oci(&args.iter().map(String::as_str).collect::<Vec<_>>(), io.child.take().expect("fresh stdio"));
        let pid = fs::read_to_string(&pidf).ok().and_then(|s| s.trim().parse::<i32>().ok());
        for f in [&pf, &pidf, &bundle.join(&sock)] {
            let _ = fs::remove_file(f);
        }
        res?;
        let pid = pid.ok_or_else(|| Error::Other("the OCI runtime wrote no pid".into()))?;
        self.tracked.borrow_mut().push(pid);
        io.accept_pty()?;
        Ok(Proc { pid, guard: pidfd(pid)?, io, cg: String::new() })
    }

    // --- health ---------------------------------------------------------------------

    async fn health_loop(self: Rc<Self>, c: Container, h: kanguro_image::HealthConfig) {
        let argv = match h.test.first().map(String::as_str) {
            Some("CMD") => h.test[1..].to_vec(),
            Some("CMD-SHELL") => {
                let mut v = c.config.shell.clone().unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
                v.push(h.test[1..].join(" "));
                v
            }
            _ => return,
        };
        let dur = |v: i64, d: u64| if v > 0 { Duration::from_nanos(v as u64) } else { Duration::from_secs(d) };
        let (every, limit, grace, early) = (dur(h.interval, 30), dur(h.timeout, 30), dur(h.start_period, 0), dur(h.start_interval, 5));
        let retries = if h.retries > 0 { h.retries } else { 3 };
        let t0 = Instant::now();
        loop {
            let starting = self.st.borrow().health.as_ref().is_some_and(|x| x.status == "starting");
            tokio::time::sleep(if starting && t0.elapsed() < grace { early.min(every) } else { every }).await;
            if self.st.borrow().status != Status::Running {
                continue;
            }
            let start = kanguro_image::fsutil::now();
            let (code, output) = self.probe(&c, &argv, limit).await;
            let before;
            let after;
            {
                let mut s = self.st.borrow_mut();
                let Some(hh) = s.health.as_mut() else { return };
                before = hh.status.clone();
                if code == 0 {
                    hh.failing_streak = 0;
                    hh.status = "healthy".into();
                } else if !(before == "starting" && t0.elapsed() < grace) {
                    hh.failing_streak += 1;
                    if hh.failing_streak >= retries {
                        hh.status = "unhealthy".into();
                    }
                }
                hh.log.push(HealthLog { start, end: kanguro_image::fsutil::now(), exit_code: code as i64, output });
                let n = hh.log.len();
                if n > 5 {
                    hh.log.drain(..n - 5);
                }
                after = hh.status.clone();
            }
            self.save();
            if before != after {
                self.event(&c, &format!("health_status: {after}"), &[]);
            }
        }
    }

    async fn probe(&self, c: &Container, argv: &[String], limit: Duration) -> (i32, String) {
        let r = ExecReq { id: kanguro_image::fsutil::random_hex(16), argv: argv.to_vec(), ..Default::default() };
        let p = match self.exec_process(c, &r).await {
            Ok(p) => p,
            Err(e) => return (-1, e.to_string()),
        };
        let out = Rc::new(RefCell::new(Vec::new()));
        let mut pumps = Vec::new();
        for src in [p.io.out.clone(), p.io.err.clone()].into_iter().flatten() {
            let out = out.clone();
            pumps.push(spawn_local(async move {
                let mut b = [0u8; 4096];
                while let Ok(n) = src.read(&mut b).await
                    && n > 0
                {
                    let mut o = out.borrow_mut();
                    let room = 4096usize.saturating_sub(o.len());
                    o.extend_from_slice(&b[..n.min(room)]);
                }
            }));
        }
        let code = match tokio::time::timeout(limit, exit_of(&p.guard, p.pid)).await {
            Ok(c) => c,
            Err(_) => {
                let _ = nix::sys::signal::kill(Pid::from_raw(p.pid), Signal::SIGKILL);
                exit_of(&p.guard, p.pid).await;
                self.tracked.borrow_mut().retain(|x| *x != p.pid);
                return (-1, format!("Health check exceeded timeout ({limit:?})"));
            }
        };
        self.tracked.borrow_mut().retain(|x| *x != p.pid);
        for t in pumps {
            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
        }
        let s = String::from_utf8_lossy(&out.borrow()).into_owned();
        (code, s)
    }

    /// Reap processes that were re-parented to us and nobody waits for.
    fn reap_strays(&self) {
        use nix::sys::wait::{Id, waitid};
        let flags = WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT | WaitPidFlag::WEXITED;
        for _ in 0..1000 {
            match waitid(Id::All, flags) {
                Ok(WaitStatus::Exited(p, _) | WaitStatus::Signaled(p, ..)) if !self.tracked.borrow().contains(&p.as_raw()) => {
                    let _ = waitpid(p, Some(WaitPidFlag::WNOHANG));
                }
                _ => break,
            }
        }
    }
}

use std::sync::Arc;

#[derive(Default)]
struct Environment {
    rootfs: PathBuf,
    netns: Option<PathBuf>,
    ports: Vec<PortMapping>,
    socks: Vec<Vec<proxy::HostSocket>>,
    tasks: Vec<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct Io {
    child: Option<[Stdio; 3]>,
    console: Option<StdListener>,
    want_stdin: bool,
    pty: Option<Rc<Fd>>,
    out: Option<Rc<Fd>>,
    err: Option<Rc<Fd>>,
    input: Option<Input>,
}
impl Io {
    /// Receive the terminal the runtime created (it has already sent it).
    fn accept_pty(&mut self) -> Result<()> {
        use nix::sys::socket::{ControlMessageOwned, MsgFlags, recvmsg};
        let Some(l) = self.console.take() else { return Ok(()) };
        l.set_nonblocking(true)?;
        let (s, _) = l.accept().ctx("the OCI runtime sent no terminal")?;
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut b = [0u8; 4096];
        let mut cm = nix::cmsg_space!([RawFd; 1]);
        let mut iov = [IoSliceMut::new(&mut b)];
        // With a timeout set, the kernel does not resume the call after a signal.
        let m = loop {
            match recvmsg::<()>(s.as_raw_fd(), &mut iov, Some(&mut cm), MsgFlags::MSG_CMSG_CLOEXEC) {
                Err(nix::errno::Errno::EINTR) => {}
                r => break r?,
            }
        };
        for c in m.cmsgs()? {
            if let ControlMessageOwned::ScmRights(v) = c
                && let Some(fd) = v.first()
            {
                // SAFETY: the kernel just installed this descriptor for us.
                let fd = Rc::new(Fd::new(unsafe { OwnedFd::from_raw_fd(*fd) })?);
                if self.want_stdin {
                    self.input = Some(input_task(fd.clone()));
                }
                self.pty = Some(fd);
                return Ok(());
            }
        }
        Err(Error::Other("the OCI runtime sent no terminal".into()))
    }
}

struct Proc {
    pid: i32,
    guard: AsyncFd<OwnedFd>,
    io: Io,
    cg: String,
}

/// Single writer per process: input from several consoles never interleaves in
/// the middle of a write.
fn input_task(fd: Rc<Fd>) -> Input {
    let (tx, mut rx) = mpsc::channel::<Option<Bytes>>(16);
    spawn_local(async move {
        while let Some(Some(b)) = rx.recv().await {
            if fd.write_all(&b).await.is_err() {
                break;
            }
        }
        // Dropping `fd` closes a pipe; a terminal is also held elsewhere.
    });
    Input(tx)
}

fn pidfd(pid: i32) -> Result<AsyncFd<OwnedFd>> {
    // SAFETY: plain syscall with integer arguments; the result is checked.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error()).ctx("pidfd_open");
    }
    // SAFETY: a new descriptor owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    // SAFETY: as in `Fd::new`, the descriptor lives and dies with the `AsyncFd`.
    Ok(unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }.map_err(io::Error::from)?)
}
async fn exit_of(fd: &AsyncFd<OwnedFd>, pid: i32) -> i32 {
    loop {
        if let Ok(mut g) = fd.readable().await {
            match waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(_, c)) => return c,
                Ok(WaitStatus::Signaled(_, s, _)) => return 128 + s as i32,
                Ok(_) => g.clear_ready(),
                Err(_) => return 255,
            }
        }
    }
}

fn resize(pty: &Fd, h: u16, w: u16) {
    let ws = libc::winsize { ws_row: h, ws_col: w, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: valid descriptor and a properly initialised winsize.
    unsafe { libc::ioctl(pty.0.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
}
fn console_size(c: &Container) -> Option<(u16, u16)> {
    let a = c.host_config.extra.get("ConsoleSize")?.as_array()?;
    let (h, w) = (a.first()?.as_u64()? as u16, a.get(1)?.as_u64()? as u16);
    (h > 0 && w > 0).then_some((h, w))
}

/// Docker's stream format: raw with a terminal, 8-byte headers without.
pub fn frame(out: &mut Vec<u8>, tty: bool, kind: u8, b: &[u8]) {
    if !tty {
        out.extend_from_slice(&[kind, 0, 0, 0]);
        out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    }
    out.extend_from_slice(b);
}

/// `ctrl-p,ctrl-q` -> bytes.
fn detach_sequence(s: Option<&str>) -> Vec<u8> {
    let s = s.filter(|s| !s.is_empty()).unwrap_or("ctrl-p,ctrl-q");
    s.split(',')
        .filter_map(|k| match k.strip_prefix("ctrl-") {
            Some(c) => c.bytes().next().map(|b| b.to_ascii_uppercase() & 0x1f),
            None => k.bytes().next(),
        })
        .collect()
}

pub fn health_config(c: &Container) -> Option<kanguro_image::HealthConfig> {
    c.config.healthcheck.clone().filter(|h| h.test.first().is_some_and(|t| t == "CMD" || t == "CMD-SHELL"))
}

/// libcontainer's errors are nested and technical; keep the useful part.
fn explain_oci(m: &str, rootfs: &Path) -> String {
    let m = m.trim();
    if let Some(i) = m.find("executable '") {
        let exe = m[i + 12..].split('\'').next().unwrap_or("");
        let is_file = exe.contains('/') && kanguro_image::fsutil::resolve_in_root(rootfs, Path::new(exe)).is_ok();
        if is_file || m.contains("does not have the correct permission") {
            return format!("exec: \"{exe}\": permission denied: the file is not executable");
        }
        return format!("exec: \"{exe}\": executable file not found in $PATH: the image does not contain that program");
    }
    m.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing_and_keys() {
        let mut v = Vec::new();
        frame(&mut v, false, 2, b"abc");
        assert_eq!(v, [2, 0, 0, 0, 0, 0, 0, 3, b'a', b'b', b'c']);
        assert_eq!(detach_sequence(None), [16, 17]);
        assert_eq!(detach_sequence(Some("ctrl-x,q")), [24, b'q']);
    }
}
