//! OCI runtime command line on top of youki's `libcontainer`.
//!
//! `libcontainer` forks, so it must run in a single-threaded process: the
//! supervisor calls `kanguro oci create ...` instead of linking it into its own
//! event loop. The interface is the usual one (`create`, `start`, `state`,
//! `kill`, `delete`, `exec`), so conformance suites can drive it too.

use anyhow::{Context, Result, anyhow, bail};
use libcontainer::container::builder::ContainerBuilder;
use libcontainer::container::{Container, ContainerStatus};
use libcontainer::signal::Signal;
use libcontainer::syscall::syscall::SyscallType;
use libcontainer::workload::default::DefaultExecutor;
use libcontainer::workload::{Executor, ExecutorError, ExecutorValidationError};
use nix::sys::signal::{SigSet, SigmaskHow, kill, sigprocmask};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{ForkResult, Pid, fork};
use oci_spec::runtime::Spec;
use std::path::PathBuf;

/// Annotation that turns on the built-in init process.
pub const INIT: &str = "dev.kanguro.init";

#[derive(Clone)]
struct Exec;
impl Executor for Exec {
    fn exec(&self, spec: &Spec) -> Result<(), ExecutorError> {
        let init = spec.annotations().as_ref().is_some_and(|a| a.get(INIT).is_some_and(|v| v == "true"));
        // Only for the container's first process, never for `exec`.
        if init && nix::unistd::getpid().as_raw() == 1 { run_init(spec) } else { start_program(spec) }
    }
    fn validate(&self, spec: &Spec) -> Result<(), ExecutorValidationError> {
        DefaultExecutor {}.validate(spec)
    }
}

/// Become the program. If that fails, say why where the person will look: in the
/// output of the container, with the words Docker uses.
fn start_program(spec: &Spec) -> Result<(), ExecutorError> {
    use std::ffi::CString;
    let p = spec.process().as_ref().ok_or(ExecutorError::InvalidArg)?;
    let args = p.args().as_ref().filter(|a| !a.is_empty()).ok_or(ExecutorError::InvalidArg)?;
    let c = |s: &str| CString::new(s).map_err(|_| ExecutorError::InvalidArg);
    let name = &args[0];
    let path = p
        .env()
        .iter()
        .flatten()
        .find_map(|e| e.strip_prefix("PATH="))
        .unwrap_or("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    let runs = |f: &String| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(f).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    // Not execvp: it hands files it does not understand to a shell, which hides
    // that a program is for another processor.
    let file = match name.contains('/') {
        true => name.clone(),
        false => {
            path.split(':').map(|d| format!("{}/{name}", if d.is_empty() { "." } else { d })).find(runs).unwrap_or_else(|| name.clone())
        }
    };
    let argv = args.iter().map(|a| c(a)).collect::<Result<Vec<_>, _>>()?;
    let Err(e) = nix::unistd::execv(&c(&file)?, &argv);
    let why = format!("exec {file}: {}", e.desc().to_lowercase());
    eprintln!("{why}");
    Err(ExecutorError::Other(why))
}

/// Replace our own command line, which would show host paths inside the
/// container, with a plain name.
fn hide_command_line() {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<usize> = stat.rsplit(')').next().unwrap_or("").split_whitespace().skip(1).map(|x| x.parse().unwrap_or(0)).collect();
    // Fields 48 and 49 (arg_start, arg_end), counted after "pid (comm) state".
    if let (Some(&a), Some(&b)) = (f.get(44), f.get(45))
        && b > a
        && b - a < 1 << 20
    {
        let name = b"kanguro-init";
        // SAFETY: the kernel reports the exact bounds of our writable argv area;
        // nothing reads the original arguments after this point.
        let args = unsafe { std::slice::from_raw_parts_mut(a as *mut u8, b - a) };
        args.fill(0);
        let n = name.len().min(args.len());
        args[..n].copy_from_slice(&name[..n]);
    }
    // SAFETY: prctl copies at most 16 bytes from a static string.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"kanguro-init".as_ptr()) };
}

/// PID 1: starts the real command, reaps zombies and forwards signals. Living in
/// this process means no helper binary has to be mounted into the container.
fn run_init(spec: &Spec) -> Result<(), ExecutorError> {
    let err = |e: nix::errno::Errno| ExecutorError::Other(e.to_string());
    let all = SigSet::all();
    let mut old = SigSet::empty();
    sigprocmask(SigmaskHow::SIG_BLOCK, Some(&all), Some(&mut old)).map_err(err)?;
    // SAFETY: this process is single-threaded; the child only execs.
    match unsafe { fork() }.map_err(err)? {
        ForkResult::Child => {
            let me = nix::unistd::getpid();
            let _ = nix::unistd::setpgid(me, me);
            // Own the terminal, so Ctrl-C reaches the program and not the init.
            let _ = nix::unistd::tcsetpgrp(std::io::stdin(), me);
            sigprocmask(SigmaskHow::SIG_SETMASK, Some(&old), None).map_err(err)?;
            start_program(spec)
        }
        ForkResult::Parent { child } => {
            // Not dumpable: the container cannot reach the host binary through
            // /proc/1/exe (see CVE-2019-5736).
            // SAFETY: plain prctl with integer arguments.
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
            hide_command_line();
            for fd in 0..3 {
                // SAFETY: descriptors 0-2 belong to the child from now on.
                unsafe { libc::close(fd) };
            }
            loop {
                match all.wait().map_err(err)? {
                    nix::sys::signal::SIGCHLD => loop {
                        match waitpid(None::<Pid>, Some(WaitPidFlag::WNOHANG)) {
                            Ok(WaitStatus::Exited(p, c)) if p == child => std::process::exit(c),
                            Ok(WaitStatus::Signaled(p, s, _)) if p == child => std::process::exit(128 + s as i32),
                            Ok(WaitStatus::StillAlive) | Err(_) => break,
                            Ok(_) => {}
                        }
                    },
                    s => drop(kill(child, s)),
                }
            }
        }
    }
}

struct Args {
    root: PathBuf,
    log: Option<PathBuf>,
    bundle: PathBuf,
    pid_file: Option<PathBuf>,
    console: Option<PathBuf>,
    process: Option<PathBuf>,
    force: bool,
    detach: bool,
    rest: Vec<String>,
}

fn parse(argv: Vec<String>) -> Result<(String, Args)> {
    let mut a = Args {
        root: "/run/kanguro/oci".into(),
        log: None,
        bundle: ".".into(),
        pid_file: None,
        console: None,
        process: None,
        force: false,
        detach: false,
        rest: vec![],
    };
    let mut cmd = None;
    let mut it = argv.into_iter();
    while let Some(x) = it.next() {
        let (k, inline) = match x.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (x.clone(), None),
        };
        let mut val = || inline.clone().or_else(|| it.next()).ok_or_else(|| anyhow!("{k} needs a value"));
        match k.as_str() {
            "--root" => a.root = val()?.into(),
            "--log" => a.log = Some(val()?.into()),
            "--log-format" => drop(val()?),
            "--systemd-cgroup" | "--debug" => {}
            "--bundle" | "-b" => a.bundle = val()?.into(),
            "--pid-file" => a.pid_file = Some(val()?.into()),
            "--console-socket" => a.console = Some(val()?.into()),
            "--process" | "-p" => a.process = Some(val()?.into()),
            "--force" | "-f" => a.force = true,
            "--detach" | "-d" => a.detach = true,
            "--version" | "-v" => cmd = Some("--version".into()),
            _ if cmd.is_none() => cmd = Some(x),
            _ => a.rest.push(x),
        }
        // What follows the container is the command to run, options and all.
        if cmd.as_deref() == Some("exec") && a.rest.len() == 1 {
            a.rest.extend(it);
            break;
        }
    }
    Ok((cmd.ok_or_else(|| anyhow!("usage: kanguro oci <create|start|state|kill|delete|exec> ..."))?, a))
}

fn load(a: &Args) -> Result<Container> {
    let id = a.rest.first().ok_or_else(|| anyhow!("container id required"))?;
    libcontainer::container::builder::ContainerBuilder::new(id.clone(), SyscallType::default()).validate_id()?;
    let d = a.root.join(id);
    if !d.exists() {
        bail!("container {id} does not exist");
    }
    Ok(Container::load(d)?)
}

fn chain(e: &anyhow::Error) -> String {
    // libcontainer nests errors that repeat each other; keep distinct messages.
    let mut out: Vec<String> = Vec::new();
    for c in e.chain() {
        let s = c.to_string();
        if !out.iter().any(|o| o.contains(&s)) {
            out.push(s);
        }
    }
    out.join(": ")
}

/// Entry point of `kanguro oci`. Must be called before any thread exists.
pub fn main(argv: Vec<String>) -> i32 {
    let (cmd, a) = match parse(argv) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match run(&cmd, &a) {
        Ok(()) => 0,
        Err(e) => {
            let m = chain(&e);
            match &a.log {
                Some(l) => drop(std::fs::write(l, &m)),
                None => eprintln!("{m}"),
            }
            1
        }
    }
}

fn run(cmd: &str, a: &Args) -> Result<()> {
    let id = || a.rest.first().cloned().ok_or_else(|| anyhow!("container id required"));
    match cmd {
        "--version" => {
            println!("kanguro oci {}\nspec: 1.2.0", env!("CARGO_PKG_VERSION"));
        }
        "create" => {
            std::fs::create_dir_all(&a.root)?;
            let bundle = a.bundle.canonicalize().context("bundle")?;
            ContainerBuilder::new(id()?, SyscallType::default())
                .with_executor(Exec)
                .with_pid_file(a.pid_file.clone())?
                .with_console_socket(a.console.clone())
                .with_root_path(a.root.clone())?
                .validate_id()?
                .as_init(bundle)
                .with_systemd(false)
                .with_detach(true)
                .build()?;
        }
        "start" => load(a)?.start()?,
        "state" => {
            let mut c = load(a)?;
            c.refresh_status()?;
            println!("{}", serde_json::to_string_pretty(&c.state)?);
        }
        "kill" => {
            let s = a.rest.get(1).map(String::as_str).unwrap_or("SIGTERM");
            let s = crate::engine::signal(s)?;
            let mut c = load(a)?;
            c.refresh_status()?;
            if c.status() == ContainerStatus::Stopped {
                bail!("cannot kill a stopped container");
            }
            c.kill(Signal::from(s), false)?;
        }
        "delete" => match load(a) {
            Ok(mut c) => c.delete(a.force)?,
            Err(_) if a.force => {}
            Err(e) => return Err(e),
        },
        "exec" => {
            let b = ContainerBuilder::new(id()?, SyscallType::default())
                .with_executor(Exec)
                .with_root_path(a.root.clone())?
                .with_console_socket(a.console.clone())
                .with_pid_file(a.pid_file.clone())?
                .validate_id()?
                .as_tenant()
                .with_detach(true)
                .with_process(a.process.clone())
                .with_container_args(a.rest[1..].to_vec());
            let (pid, _) = b.build()?;
            if !a.detach {
                match waitpid(pid, None)? {
                    WaitStatus::Exited(_, c) => std::process::exit(c),
                    WaitStatus::Signaled(_, s, _) => std::process::exit(128 + s as i32),
                    _ => {}
                }
            }
        }
        c => bail!("unknown command {c:?}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse;
    #[test]
    fn exec_keeps_the_command_as_written() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let (c, a) = parse(v("--root /r exec --process /p.json id1 amulecmd -p 4712 --root x -d")).unwrap();
        assert_eq!((c.as_str(), a.rest, a.detach), ("exec", v("id1 amulecmd -p 4712 --root x -d"), false));
        assert_eq!((a.process, a.root), (Some("/p.json".into()), "/r".into()));
        let (c, a) = parse(v("delete id1 --force")).unwrap();
        assert_eq!((c.as_str(), a.rest, a.force), ("delete", v("id1"), true));
    }
}
