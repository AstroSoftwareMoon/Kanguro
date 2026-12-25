//! Foreground containers: `run`, `attach`, `start -a` and `exec`.

use crate::runargs::RunArgs;
use crate::{images, term};
use kanguro_runtime::client::{AttachReq, ExecReq};
use kanguro_runtime::engine::WaitFor;
use kanguro_runtime::{Engine, Error, Result};
use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use std::io::{IsTerminal, Read, Write, stdin, stdout};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Raw terminal, restored on drop.
pub struct Raw(Option<Termios>);
impl Raw {
    pub fn enter() -> Self {
        let Ok(old) = tcgetattr(stdin()) else { return Self(None) };
        let mut t = old.clone();
        cfmakeraw(&mut t);
        let _ = tcsetattr(stdin(), SetArg::TCSANOW, &t);
        Self(Some(old))
    }
}
impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            let _ = tcsetattr(stdin(), SetArg::TCSADRAIN, t);
        }
    }
}

fn term_size() -> Option<(u16, u16)> {
    crossterm::terminal::size().ok().map(|(w, h)| (h, w)).filter(|(h, w)| *h > 0 && *w > 0)
}

fn signals() -> SigSet {
    let mut s = SigSet::empty();
    for x in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT, Signal::SIGUSR1, Signal::SIGUSR2, Signal::SIGWINCH] {
        s.add(x);
    }
    s
}

/// Copy between our terminal and `sock` until the other side closes.
fn pump(sock: UnixStream, tty: bool, input: bool) -> Result<()> {
    if input {
        let mut w = sock.try_clone()?;
        thread::spawn(move || {
            let mut b = [0u8; 16 << 10];
            let mut i = stdin();
            while let Ok(n) = i.read(&mut b)
                && n > 0
                && w.write_all(&b[..n]).is_ok()
            {}
            let _ = w.shutdown(std::net::Shutdown::Write);
        });
    }
    let mut r = sock;
    let mut o = stdout();
    if tty {
        let mut b = [0u8; 32 << 10];
        while let Ok(n) = r.read(&mut b)
            && n > 0
        {
            o.write_all(&b[..n])?;
            o.flush()?;
        }
        return Ok(());
    }
    demux(&mut r, &mut o, &mut std::io::stderr())
}

/// Split Docker's multiplexed stream.
pub fn demux(r: &mut impl Read, out: &mut impl Write, err: &mut impl Write) -> Result<()> {
    let mut h = [0u8; 8];
    let mut b = Vec::new();
    while r.read_exact(&mut h).is_ok() {
        b.resize(u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize, 0);
        if r.read_exact(&mut b).is_err() {
            break;
        }
        if h[0] == 2 {
            err.write_all(&b)?;
        } else {
            out.write_all(&b)?;
            out.flush()?;
        }
    }
    Ok(())
}

pub fn run(e: &Engine, a: RunArgs, detach: bool, keys: Option<String>, sig_proxy: bool) -> Result<i32> {
    if a.tty && a.interactive && !detach && !stdin().is_terminal() {
        return Err(Error::Invalid("the input device is not a TTY; drop -t when piping data".into()));
    }
    let mut body = a.to_body(!detach)?;
    if a.tty
        && let Some((h, w)) = term_size()
    {
        body.host_config.extra.insert("ConsoleSize".into(), serde_json::json!([h, w]));
    }
    images::ensure(e, &a.image, &a.pull, a.platform.as_deref())?;
    let c = e.create(a.name.as_deref(), body)?;
    c.warnings.iter().for_each(term::warn);
    if let Some(f) = &a.cidfile {
        std::fs::write(f, &c.id)?;
    }
    if detach {
        if let Err(err) = e.start(&c.id) {
            if a.rm {
                let _ = e.remove(&c.id, true, true);
            }
            return Err(err);
        }
        println!("{}", c.id);
        if !a.publish.is_empty() && std::io::stderr().is_terminal() {
            for p in e.state(&c.id).ports {
                let ip = p.host_ip.map(|i| i.to_string()).unwrap_or_else(|| "0.0.0.0".into());
                term::note(format!("{ip}:{} → {}/{}", p.host_port, p.container_port, p.proto.as_str()));
            }
            if a.publish.iter().any(|p| p.matches(':').count() < 2) && crate::runargs::default_ip().is_some() {
                term::note(tr!(
                    "Only this machine can reach the published ports. To open them to the network use -p 0.0.0.0:<port>:<port>."
                ));
            }
        }
        return Ok(0);
    }
    let r = foreground(e, &c.id, a.tty, a.interactive, keys, sig_proxy, true, a.rm);
    if r.is_err() && a.rm {
        let _ = e.remove(&c.id, true, true);
    }
    r
}

/// Attach to a container, starting it if asked, and return its exit code.
#[allow(clippy::too_many_arguments)]
pub fn foreground(
    e: &Engine,
    id: &str,
    tty: bool,
    input: bool,
    keys: Option<String>,
    sig_proxy: bool,
    start: bool,
    rm: bool,
) -> Result<i32> {
    let (mine, theirs) = UnixStream::pair()?;
    let req = AttachReq { stdin: input, stdout: true, stderr: true, stream: true, logs: false, detach_keys: keys, leftover: vec![] };
    e.attach_begin(id, req)?.hand_over(theirs.into(), vec![])?;
    let waiter = e.wait_begin(id, if rm { WaitFor::Removed } else { WaitFor::NextExit })?;
    let raw = (tty && input && stdin().is_terminal()).then(Raw::enter);
    let set = signals();
    sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
    let (e2, id2) = (e.clone(), id.to_string());
    thread::spawn(move || {
        while let Ok(s) = set.wait() {
            if s == Signal::SIGWINCH {
                if tty && let Some((h, w)) = term_size() {
                    let _ = e2.resize(&id2, h, w);
                }
            } else if sig_proxy {
                let _ = e2.kill(&id2, s.as_str());
            } else {
                std::process::exit(128 + s as i32);
            }
        }
    });
    if start {
        e.start(id)?;
    }
    if tty && let Some((h, w)) = term_size() {
        let _ = e.resize(id, h, w);
    }
    let out = pump(mine, tty, input);
    // The stream is over: either the process ended or we detached.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(waiter.finish());
    });
    let mut code = None;
    for _ in 0..50 {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => {
                code = Some(r?);
                break;
            }
            Err(_) if e.raw_state(id).status.is_up() => {
                drop(raw);
                eprintln!("\r");
                return Ok(0); // detached
            }
            Err(_) => {}
        }
    }
    drop(raw);
    out?;
    Ok(code.unwrap_or_else(|| e.raw_state(id).exit_code))
}

pub fn attach(e: &Engine, key: &str, keys: Option<String>, no_stdin: bool, sig_proxy: bool) -> Result<i32> {
    let c = e.find(key)?;
    let s = e.state(&c.id);
    if !s.status.is_up() {
        return Err(Error::Conflict(format!(
            "cannot attach to {}: it is not running. Start it with `kanguro start -ai {}`",
            c.name, c.name
        )));
    }
    foreground(e, &c.id, c.config.tty, c.config.open_stdin && !no_stdin, keys, sig_proxy, false, false)
}

pub fn exec(e: &Engine, key: &str, mut req: ExecReq, detach: bool) -> Result<i32> {
    if req.tty && !detach && req.stdin && !stdin().is_terminal() {
        return Err(Error::Invalid("the input device is not a TTY; drop -t when piping data".into()));
    }
    (req.stdout, req.stderr) = (!detach, !detach);
    req.size = term_size().filter(|_| req.tty);
    let (tty, input) = (req.tty, req.stdin);
    let id = e.exec_create(key, req)?;
    if detach {
        e.exec_start(&id, None, |_| {})?;
        return Ok(0);
    }
    let (mine, theirs) = UnixStream::pair()?;
    let raw = (tty && input && stdin().is_terminal()).then(Raw::enter);
    e.exec_start(&id, Some(theirs.into()), |_| {})?;
    if tty {
        let mut set = SigSet::empty();
        set.add(Signal::SIGWINCH);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
        let (e2, id2) = (e.clone(), id.clone());
        thread::spawn(move || {
            while set.wait().is_ok() {
                if let Some((h, w)) = term_size() {
                    let _ = e2.exec_resize(&id2, h, w);
                }
            }
        });
    }
    let r = pump(mine, tty, input);
    let code = e.exec_wait(&id)?;
    drop(raw);
    r?;
    Ok(code)
}
