//! macOS: a Lima virtual machine named `kanguro`. EXPERIMENTAL: written against
//! Lima's documentation and not tested on a Mac.

use crate::{Backend, Status};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NAME: &str = "kanguro";
const TEMPLATE: &str = include_str!("../assets/lima.yaml");

pub struct Lima {
    pub program: PathBuf,
}
impl Default for Lima {
    fn default() -> Self {
        Self { program: "limactl".into() }
    }
}

impl Lima {
    fn quiet(&self, args: &[&str]) -> Result<String> {
        let o = Command::new(&self.program).args(args).stdin(Stdio::null()).output()?;
        if !o.status.success() {
            bail!("limactl {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    }
}

impl Backend for Lima {
    fn name(&self) -> &'static str {
        "Lima (experimental)"
    }
    fn status(&self) -> Result<Status> {
        let s = match self.quiet(&["list", "--format", "{{.Name}} {{.Status}}"]) {
            Ok(s) => s,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {
                return Ok(Status::Unavailable);
            }
            Err(e) => return Err(e),
        };
        Ok(match s.lines().find_map(|l| l.strip_prefix(NAME)?.strip_prefix(' ')) {
            None => Status::NotInstalled,
            Some("Running") => Status::Running,
            Some(_) => Status::Stopped,
        })
    }
    fn install(&self) -> Result<()> {
        // The Linux binary for this processor travels with the macOS package.
        let bin = std::env::current_exe()?.with_file_name("kanguro-linux");
        if !bin.exists() {
            bail!("{} is missing. Install the complete macOS package again", bin.display());
        }
        let t = std::env::temp_dir().join(format!("kanguro-lima-{}.yaml", std::process::id()));
        std::fs::write(&t, TEMPLATE)?;
        let r = self.quiet(&["create", "--tty=false", "--name", NAME, &t.to_string_lossy()]);
        let _ = std::fs::remove_file(&t);
        r?;
        self.quiet(&["start", "--tty=false", NAME])?;
        self.quiet(&["copy", &bin.to_string_lossy(), &format!("{NAME}:/tmp/kanguro")])?;
        self.quiet(&[
            "shell",
            NAME,
            "sudo",
            "sh",
            "-c",
            "install -m 755 /tmp/kanguro /usr/bin/kanguro && systemctl enable --now kanguro.service",
        ])
        .context("could not install Kanguro in the machine")
        .map(drop)
    }
    fn start(&self) -> Result<()> {
        self.quiet(&["start", "--tty=false", NAME]).map(drop)
    }
    fn stop(&self) -> Result<()> {
        self.quiet(&["stop", NAME]).map(drop)
    }
    fn remove(&self) -> Result<()> {
        self.quiet(&["delete", "--force", NAME]).map(drop)
    }
    /// The home folder is mounted at the same path.
    fn guest_path(&self, _: &str) -> Option<String> {
        None
    }
    fn command(&self, args: &[OsString], cwd: &Path) -> Command {
        let mut c = Command::new(&self.program);
        c.args(["shell", "--workdir"]).arg(cwd).args([NAME, "sudo", "--preserve-env=KANGURO_LANG,NO_COLOR", "kanguro"]).args(args);
        c
    }
    fn keep_alive(&self) -> Result<()> {
        Ok(())
    }
    fn autostart(&self, on: bool) -> Result<()> {
        self.quiet(&["start-at-login", &format!("--enabled={on}"), NAME]).map(drop)
    }
}
