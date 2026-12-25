//! Windows: a WSL 2 distribution of our own, named `kanguro`.

use crate::{Backend, Status};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DISTRO: &str = "kanguro";
const ROOTFS: &str = "kanguro-wsl-rootfs.tar.gz";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Variables that change how the command behaves and must cross into the machine.
const PASSED: &[&str] = &[
    "KANGURO_LANG",
    "KANGURO_DEFAULT_IP",
    "NO_COLOR",
    "COMPOSE_PROJECT_NAME",
    "COMPOSE_PROFILES",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
];

/// `program` is replaced in tests.
pub struct Wsl {
    pub program: PathBuf,
}
impl Default for Wsl {
    fn default() -> Self {
        Self { program: "wsl.exe".into() }
    }
}

/// `wsl.exe` prints UTF-16LE to pipes unless WSL_UTF8 is honoured (recent versions).
pub fn decode(b: &[u8]) -> String {
    let utf16 = b.len() >= 2 && b.len().is_multiple_of(2) && b.iter().skip(1).step_by(2).filter(|c| **c == 0).count() * 2 > b.len() / 2;
    if !utf16 {
        return String::from_utf8_lossy(b).into_owned();
    }
    let u: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16_lossy(&u).trim_start_matches('\u{feff}').to_string()
}

/// Names from `wsl --list --verbose`, with their state and version. The header is
/// translated by Windows, so columns are read from the right.
pub fn parse_list(s: &str) -> Vec<(String, bool, u8)> {
    let one = |l: &str| {
        let w: Vec<&str> = l.trim().trim_start_matches('*').split_whitespace().collect();
        let [name, .., state, v] = w.as_slice() else { return None };
        // "Running" is not translated in current versions; "Stopped" neither.
        Some((name.to_string(), state.eq_ignore_ascii_case("running"), v.parse().ok()?))
    };
    s.lines().filter_map(one).collect()
}

impl Wsl {
    fn wsl(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.env("WSL_UTF8", "1");
        c
    }
    fn quiet(&self, args: &[&str]) -> Result<String> {
        let o = self.wsl().args(args).stdin(Stdio::null()).output().with_context(|| format!("could not run {}", self.program.display()))?;
        if !o.status.success() {
            let m = [decode(&o.stdout), decode(&o.stderr)].concat();
            bail!("wsl {}: {}", args.join(" "), m.trim());
        }
        Ok(decode(&o.stdout))
    }
    /// The file system of the distribution, installed next to `kanguro.exe`.
    fn rootfs(&self) -> Result<PathBuf> {
        if let Some(p) = std::env::var_os("KANGURO_WSL_ROOTFS") {
            return Ok(p.into());
        }
        let p = std::env::current_exe()?.with_file_name(ROOTFS);
        if !p.exists() {
            bail!(
                "{} is missing. It comes with the Windows installer: install Kanguro again, or download it from the same release and put it there",
                p.display()
            );
        }
        Ok(p)
    }
}

impl Backend for Wsl {
    fn name(&self) -> &'static str {
        "WSL 2"
    }
    fn status(&self) -> Result<Status> {
        let o = match self.wsl().args(["--list", "--verbose"]).stdin(Stdio::null()).output() {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Status::Unavailable),
            Err(e) => return Err(e.into()),
        };
        // With no distribution at all it exits with an error; `--status` tells both cases apart.
        if !o.status.success() {
            return Ok(if self.quiet(&["--status"]).is_ok() { Status::NotInstalled } else { Status::Unavailable });
        }
        Ok(match parse_list(&decode(&o.stdout)).into_iter().find(|d| d.0 == DISTRO) {
            None => Status::NotInstalled,
            Some((_, _, 1)) => {
                bail!("the {DISTRO} distribution uses WSL 1, which has no containers. Convert it: wsl --set-version {DISTRO} 2")
            }
            Some((_, true, _)) => Status::Running,
            Some(_) => Status::Stopped,
        })
    }
    fn install(&self) -> Result<()> {
        let rootfs = self.rootfs()?;
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).context("LOCALAPPDATA is not set")?;
        let dir = base.join("Kanguro").join("machine");
        std::fs::create_dir_all(&dir)?;
        let (d, r) = (dir.to_string_lossy(), rootfs.to_string_lossy());
        self.quiet(&["--import", DISTRO, &d, &r, "--version", "2"])
            .context("could not create the machine. If virtualization is off, enable it in the BIOS and run `wsl --install --no-distribution` as administrator")?;
        self.start()
    }
    fn start(&self) -> Result<()> {
        // The distribution starts the daemon by itself (see packaging/wsl/wsl.conf);
        // `info` waits until it answers.
        self.quiet(&["-d", DISTRO, "--exec", "/usr/bin/kanguro-machine", "ready"]).map(drop)
    }
    fn stop(&self) -> Result<()> {
        let _ = self.quiet(&["-d", DISTRO, "--exec", "/usr/bin/kanguro", "__shutdown"]);
        self.quiet(&["--terminate", DISTRO]).map(drop)
    }
    fn remove(&self) -> Result<()> {
        self.autostart(false)?;
        self.quiet(&["--unregister", DISTRO]).map(drop)
    }
    fn guest_path(&self, host: &str) -> Option<String> {
        crate::args::windows_to_wsl(host)
    }
    fn command(&self, args: &[OsString], cwd: &Path) -> Command {
        let mut c = self.wsl();
        c.args(["-d", DISTRO, "--cd"]).arg(cwd).args(["--exec", "/usr/bin/kanguro"]).args(args);
        let mut pass: Vec<String> = PASSED.iter().filter(|k| std::env::var_os(k).is_some()).map(|k| format!("{k}/u")).collect();
        // `-e NAME` takes the value from this side.
        for w in args.windows(2) {
            if let (Some("-e" | "--env"), Some(v)) = (w[0].to_str(), w[1].to_str())
                && !v.contains('=')
                && std::env::var_os(v).is_some()
            {
                pass.push(format!("{v}/u"));
            }
        }
        if let Ok(old) = std::env::var("WSLENV") {
            pass.push(old);
        }
        c.env("WSLENV", pass.join(":"));
        c
    }
    /// WSL stops a distribution with no Windows process attached to it. A hidden one
    /// stays for as long as there are containers running.
    fn keep_alive(&self) -> Result<()> {
        let mut c = self.wsl();
        c.args(["-d", DISTRO, "--exec", "/usr/bin/kanguro-machine", "keep-alive"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            c.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }
        c.spawn().map(drop).context("could not keep the machine running")
    }
    fn autostart(&self, on: bool) -> Result<()> {
        let mut c = Command::new("reg.exe");
        if on {
            let exe = std::env::current_exe()?;
            c.args(["add", RUN_KEY, "/v", "Kanguro", "/t", "REG_SZ", "/f", "/d"]).arg(format!("\"{}\" machine start", exe.display()));
        } else {
            c.args(["delete", RUN_KEY, "/v", "Kanguro", "/f"]);
        }
        let ok = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()?.success();
        if on && !ok {
            bail!("could not write the startup entry in the registry");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wsl_output() {
        let s =
            "  NAME            STATE           VERSION\r\n* Ubuntu          Running         2\r\n  kanguro         Stopped         2\r\n";
        let utf16: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode(&utf16), s);
        assert_eq!(decode(s.as_bytes()), s);
        assert_eq!(parse_list(s), [("Ubuntu".into(), true, 2), ("kanguro".into(), false, 2)]);
        assert!(parse_list("  NOMBRE   ESTADO   VERSIÓN\n").is_empty());
    }
    #[test]
    fn command_line() {
        let c = Wsl::default().command(&["ps".into(), "-a".into()], Path::new(r"C:\x"));
        let a: Vec<_> = c.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(a, ["-d", "kanguro", "--cd", r"C:\x", "--exec", "/usr/bin/kanguro", "ps", "-a"]);
    }
}
