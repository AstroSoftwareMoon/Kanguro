//! `kanguro`: command line, daemon, supervisor and OCI runtime in one binary.
//!
//! On Linux everything runs natively. On Windows and macOS this binary is a thin
//! client that runs the same commands inside a small Linux machine
//! (`kanguro-platform`).

#[cfg(target_os = "linux")]
#[macro_use]
mod i18n;
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod attach;
#[cfg(target_os = "linux")]
mod build;
#[cfg(target_os = "linux")]
mod compose;
#[cfg(target_os = "linux")]
mod containers;
#[cfg(target_os = "linux")]
mod doctor;
#[cfg(target_os = "linux")]
mod hop;
#[cfg(target_os = "linux")]
mod images;
#[cfg(target_os = "linux")]
mod netvol;
#[cfg(target_os = "linux")]
mod pouch;
#[cfg(target_os = "linux")]
mod runargs;
#[cfg(target_os = "linux")]
mod scan;
#[cfg(target_os = "linux")]
mod switch;
#[cfg(target_os = "linux")]
mod term;
#[cfg(target_os = "linux")]
mod tmpl;
#[cfg(target_os = "linux")]
mod upgrade;
#[cfg(target_os = "linux")]
mod why;

#[cfg(target_os = "linux")]
pub(crate) use app::{block_on, fail, open};

fn main() {
    #[cfg(target_os = "linux")]
    app::main();
    #[cfg(not(target_os = "linux"))]
    std::process::exit(kanguro_platform::client::main());
}
