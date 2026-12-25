//! Running Kanguro on hosts that are not Linux.
//!
//! Containers need a Linux kernel. On Windows and macOS `kanguro` is a thin client:
//! it translates paths in the command line and runs the very same command inside a
//! small Linux machine of its own. What that machine is hides behind [`Backend`]:
//! a WSL 2 distribution on Windows, a Lima virtual machine on macOS.

pub mod args;
pub mod client;
pub mod lima;
pub mod wsl;

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

/// A Linux machine that can run `kanguro`.
pub trait Backend {
    /// Shown to the person: "WSL 2", "Lima".
    fn name(&self) -> &'static str;
    fn status(&self) -> anyhow::Result<Status>;
    /// Create the machine. Never touches other machines or distributions.
    fn install(&self) -> anyhow::Result<()>;
    fn start(&self) -> anyhow::Result<()>;
    fn stop(&self) -> anyhow::Result<()>;
    /// Delete the machine with everything in it.
    fn remove(&self) -> anyhow::Result<()>;
    /// Where a path of the host is seen inside the machine.
    fn guest_path(&self, host: &str) -> Option<String>;
    /// The command that runs `kanguro <args>` inside, attached to this terminal.
    fn command(&self, args: &[OsString], cwd: &Path) -> Command;
    /// Called after commands that may leave containers running.
    fn keep_alive(&self) -> anyhow::Result<()>;
    /// Start the machine when the person logs in, or stop doing it.
    fn autostart(&self, on: bool) -> anyhow::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The virtualization layer itself (WSL, Lima) is missing.
    Unavailable,
    NotInstalled,
    Stopped,
    Running,
}

/// The backend of this host. `None` on Linux, where none is needed.
pub fn native() -> Option<Box<dyn Backend>> {
    if cfg!(windows) {
        Some(Box::new(wsl::Wsl::default()))
    } else if cfg!(target_os = "macos") {
        Some(Box::new(lima::Lima::default()))
    } else {
        None
    }
}
