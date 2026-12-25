//! The `kanguro` command on Windows and macOS.

use crate::{Backend, Status, args};
use anyhow::{Result, bail};
use std::ffi::OsString;

const HELP: &str = "\
kanguro machine <command>: the Linux machine where containers run

  status           Is it installed and running?
  start            Create it if needed and start it
  stop             Stop the containers in order, then the machine
  autostart on|off Start it when you log in, so services come back after a reboot
  remove --yes     Delete it WITH every container, image and volume in it

Every other command is the same as on Linux: kanguro --help
";

fn spanish() -> bool {
    ["KANGURO_LANG", "LC_ALL", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .is_some_and(|v| v.to_lowercase().starts_with("es"))
}
fn say(en: &str, es: &str) {
    eprintln!("{}", if spanish() { es } else { en });
}

/// Entry point. Returns the exit code.
pub fn main() -> i32 {
    let Some(b) = crate::native() else {
        eprintln!("Error: Kanguro does not run on this system. It supports Linux, Windows 10/11 and macOS.");
        return 1;
    };
    match run(b.as_ref(), std::env::args_os().skip(1).collect()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    }
}

fn ensure(b: &dyn Backend) -> Result<()> {
    match b.status()? {
        Status::Running => Ok(()),
        Status::Stopped => b.start(),
        Status::NotInstalled => {
            say(
                "Preparing Kanguro's Linux machine (only the first time)...",
                "Preparando la máquina Linux de Kanguro (solo la primera vez)...",
            );
            b.install()
        }
        Status::Unavailable if cfg!(windows) => {
            bail!("WSL 2 is not installed. Open PowerShell as administrator, run `wsl --install --no-distribution` and restart Windows")
        }
        Status::Unavailable => bail!("Lima is not installed. Install it with `brew install lima`"),
    }
}

/// Commands after which containers may be running.
fn starts(a: &[OsString]) -> bool {
    let first = a.iter().filter_map(|s| s.to_str()).find(|s| !s.starts_with('-'));
    matches!(first, Some("run" | "start" | "restart" | "compose" | "container" | "hop" | "update" | "pouch" | "ui"))
}

pub fn run(b: &dyn Backend, argv: Vec<OsString>) -> Result<i32> {
    let s: Vec<&str> = argv.iter().filter_map(|x| x.to_str()).collect();
    if s.first() == Some(&"machine") {
        return machine(b, &s[1..]);
    }
    if matches!(s.as_slice(), ["--version" | "-V"]) {
        println!("kanguro {} ({})", env!("CARGO_PKG_VERSION"), b.name());
        return Ok(0);
    }
    if matches!(s.first(), Some(&("switch" | "daemon"))) {
        bail!(
            "`kanguro {}` works on Linux servers. On this system Docker Desktop keeps its data in a machine of its own; export it with `docker save` and `docker compose`, and load it here",
            s[0]
        );
    }
    ensure(b)?;
    let cwd = std::env::current_dir()?;
    let a = args::translate(&argv, &|p| b.guest_path(p));
    let st = b.command(&a, &cwd).status()?;
    if starts(&argv) {
        b.keep_alive()?;
    }
    Ok(st.code().unwrap_or(1))
}

fn machine(b: &dyn Backend, a: &[&str]) -> Result<i32> {
    match a {
        ["status"] => {
            let s = b.status()?;
            println!(
                "{}: {}",
                b.name(),
                match s {
                    Status::Unavailable => "not available",
                    Status::NotInstalled => "not installed",
                    Status::Stopped => "stopped",
                    Status::Running => "running",
                }
            );
            return Ok((s != Status::Running) as i32);
        }
        ["start"] => {
            ensure(b)?;
            b.keep_alive()?;
        }
        ["stop"] => b.stop()?,
        ["autostart", "on"] => b.autostart(true)?,
        ["autostart", "off"] => b.autostart(false)?,
        ["remove", "--yes"] => b.remove()?,
        ["remove"] => {
            bail!("this deletes every container, image and volume inside the machine. If you are sure: kanguro machine remove --yes")
        }
        _ => {
            print!("{HELP}");
            return Ok((!matches!(a, [] | ["--help" | "-h" | "help"])) as i32);
        }
    }
    Ok(0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The real client against a fake `wsl.exe` that records how it is called.
    #[test]
    fn whole_flow_with_a_fake_wsl() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("wsl.exe");
        let log = d.path().join("log");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> {0}\ncase \"$1\" in\n --list) [ -e {0}.on ] && printf '  NAME STATE VERSION\\n* kanguro Running 2\\n' || exit 1;;\n --import) touch {0}.on;;\n -d) case \"$*\" in *exit7*) exit 7;; esac;;\nesac\n",
            log.display()
        );
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: this is the only test of this crate that touches the environment.
        unsafe {
            std::env::set_var("LOCALAPPDATA", d.path());
            std::env::set_var("KANGURO_WSL_ROOTFS", "/rootfs.tar.gz");
        }
        let b = crate::wsl::Wsl { program: exe };
        assert_eq!(run(&b, vec!["run".into(), "-v".into(), r"C:\d:/d".into(), "exit7".into()]).unwrap(), 7);
        assert_eq!(run(&b, vec!["ps".into()]).unwrap(), 0);
        assert!(run(&b, vec!["switch".into()]).is_err());
        assert!(run(&b, vec!["machine".into(), "remove".into()]).is_err());
        std::thread::sleep(std::time::Duration::from_millis(300));
        let l = std::fs::read_to_string(&log).unwrap();
        assert_eq!(l.matches("--import kanguro").count(), 1, "{l}");
        assert!(l.contains("--exec /usr/bin/kanguro run -v /mnt/c/d:/d exit7"), "{l}");
        assert_eq!(l.matches("keep-alive").count(), 1, "{l}");
        assert!(!l.contains("--unregister"), "{l}");
    }
}
