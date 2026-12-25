//! Command line definition and dispatch.

use crate::{attach, build, compose, containers, doctor, hop, images, netvol, pouch, runargs, scan, switch, term, upgrade, why};
use clap::{CommandFactory, Parser, Subcommand};
use kanguro_runtime::{Engine, Error, Paths, Result};
use std::sync::atomic::Ordering;

#[derive(Parser)]
#[command(
    name = "kanguro",
    version,
    about = "Your apps, in a pouch.",
    disable_help_flag = true,
    disable_help_subcommand = true,
    max_term_width = 100,
    arg_required_else_help = true
)]
struct Cli {
    /// Print machine-readable JSON
    #[arg(long, global = true)]
    json: bool,
    /// Print help
    #[arg(long, global = true, action = clap::ArgAction::HelpShort)]
    help: Option<bool>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Create and run a new container
    Run {
        /// Run in the background and print the container ID
        #[arg(short, long)]
        detach: bool,
        /// Keys that detach the terminal
        #[arg(long)]
        detach_keys: Option<String>,
        /// Forward signals to the process
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        sig_proxy: bool,
        /// Suppress the pull output
        #[arg(short, long)]
        quiet: bool,
        #[command(flatten)]
        args: runargs::RunArgs,
    },
    /// Create a container without starting it
    Create {
        #[command(flatten)]
        args: runargs::RunArgs,
    },
    #[command(flatten)]
    Containers(containers::Cmd),
    #[command(flatten)]
    Images(images::Cmd),
    #[command(flatten)]
    NetVol(netvol::Cmd),
    /// Build an image from a Dockerfile
    Build(build::BuildArgs),
    /// Run projects described in a Compose file
    Compose(compose::ComposeArgs),
    /// Explain in plain words why a container failed and how to fix it
    Why { container: String },
    /// Check this machine: kernel, cgroups, network, permissions
    Doctor,
    /// Show what takes up space in an image and how to shrink it
    Slim { image: String },
    /// Containerize and start the project in a folder
    Hop(hop::HopArgs),
    /// Save or restore a whole project with its data
    Pouch {
        #[command(subcommand)]
        cmd: pouch::Pouch,
    },
    /// Update images and go back if a service stops answering. With limits (--memory, --cpus...), change them like `docker update`
    Update {
        /// Only tell whether there is something new
        #[arg(long)]
        check: bool,
        /// Seconds a service has to answer again
        #[arg(long, default_value_t = 60)]
        patience: u64,
        #[command(flatten)]
        limits: containers::LimitArgs,
        /// Containers or Compose projects (all by default)
        names: Vec<String>,
    },
    /// Manage the build cache
    Builder {
        #[command(subcommand)]
        cmd: build::BuilderCmd,
    },
    /// Terminal dashboard
    Ui,
    /// Move everything from Docker to Kanguro, and back
    Switch(switch::SwitchArgs),
    /// Read-only inventory of this server and what could conflict
    Scan,
    /// Check that Pterodactyl can use Kanguro
    Pterodactyl {
        #[command(subcommand)]
        cmd: scan::Ptero,
    },
    /// Run the service that provides the API and starts containers at boot
    Daemon {
        /// Listen on this Unix socket (repeatable)
        #[arg(long)]
        socket: Vec<std::path::PathBuf>,
        /// Let this group use the API. That is the same as giving it root
        #[arg(long)]
        group: Option<String>,
        /// Do not start containers with a restart policy
        #[arg(long)]
        no_boot: bool,
    },
    /// Generate shell completions
    Completion {
        /// bash, zsh, fish, powershell or elvish
        shell: clap_complete::Shell,
    },
}

pub fn open() -> Result<Engine> {
    Engine::open(Paths::from_env())
}
pub fn block_on<T>(f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?.block_on(f)
}

/// What to try next, for errors where the message alone is not enough.
fn hint(e: &Error) -> Option<String> {
    let m = e.to_string();
    let has = |s: &str| m.contains(s);
    if has("No such image") {
        Some(tr!("Download it with `kanguro pull <image>`."))
    } else if has("No such container") {
        Some(tr!("List them with `kanguro ps -a`."))
    } else if has("port is already allocated") {
        Some(tr!("Stop the program that uses the port or publish on another one, for example `-p 8081:80`."))
    } else if has("executable file not found") {
        Some(tr!("Check the command, or open a shell with `kanguro run -it --entrypoint sh <image>`."))
    } else if has("already in use by container") {
        Some(tr!("Use another --name, or remove the old one with `kanguro rm <name>`."))
    } else if has("overlayfs") || has("cgroup") {
        Some(tr!("Run `kanguro doctor` to check this machine."))
    } else if has("dns error") || has("error sending request") || has("connect") && has("timed out") {
        Some(tr!("Check the internet connection and any proxy settings (HTTPS_PROXY)."))
    } else if matches!(e, Error::Unauthorized(_) | Error::Forbidden(_)) && has("login") {
        Some(tr!("Log in first with `kanguro login`."))
    } else {
        None
    }
}

pub fn fail(e: &Error) {
    if term::json() {
        eprintln!("{}", serde_json::json!({"error": e.to_string(), "status": e.status()}));
        return;
    }
    eprintln!("{} {e}", term::red(&tr!("Error:")));
    if let Some(h) = hint(e) {
        eprintln!("  {} {h}", term::brand("→"));
    }
}

pub fn main() {
    let argv: Vec<String> = std::env::args().collect();
    // Internal entry points: they fork, so they run before anything else.
    match argv.get(1).map(String::as_str) {
        Some("oci") => std::process::exit(kanguro_runtime::oci::main(argv[2..].to_vec())),
        Some("__shim") => match argv.get(2) {
            Some(id) => kanguro_runtime::shim::main(id),
            None => std::process::exit(2),
        },
        Some(v @ ("__shutdown" | "__teardown")) => {
            let r = open().and_then(|e| if v == "__shutdown" { e.shutdown(10) } else { e.nets.teardown() });
            if let Err(e) = &r {
                eprintln!("{e}");
            }
            std::process::exit(r.is_err() as i32)
        }
        Some("__rootless") => std::process::exit(kanguro_runtime::rootless::main()),
        _ => {}
    }
    // Commands end quietly in `kanguro ps | head`. The daemon must not: a client
    // that hangs up would kill it.
    let on_pipe = if argv.get(1).is_some_and(|a| a == "daemon") { libc::SIG_IGN } else { libc::SIG_DFL };
    // SAFETY: changes one signal disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, on_pipe) };
    let cli = Cli::parse();
    term::JSON.store(cli.json, Ordering::Relaxed);
    let filter = std::env::var("KANGURO_LOG").unwrap_or_else(|_| {
        if matches!(cli.cmd, Cmd::Daemon { .. }) {
            "info,libcontainer=off,libcgroups=off".into()
        } else {
            "warn,libcontainer=off,libcgroups=off".into()
        }
    });
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).without_time().with_target(false).try_init();
    let needs_engine = !matches!(cli.cmd, Cmd::Completion { .. });
    if needs_engine && let Err(e) = kanguro_runtime::rootless::enter() {
        fail(&e);
        std::process::exit(125);
    }
    match dispatch(cli.cmd) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            fail(&e);
            // Docker's convention: 125 for the engine, 126/127 for the command.
            let m = e.to_string();
            std::process::exit(if m.contains("executable file not found") {
                127
            } else if m.contains("permission denied: the file") {
                126
            } else if argv.get(1).is_some_and(|a| a == "run") {
                125
            } else {
                1
            });
        }
    }
}

fn dispatch(c: Cmd) -> Result<i32> {
    match c {
        Cmd::Run { detach, detach_keys, sig_proxy, quiet, args } => {
            term::QUIET.store(quiet, Ordering::Relaxed);
            attach::run(&open()?, args, detach, detach_keys, sig_proxy)
        }
        Cmd::Create { args } => {
            let e = open()?;
            images::ensure(&e, &args.image, &args.pull, args.platform.as_deref())?;
            let c = e.create(args.name.as_deref(), args.to_body(false)?)?;
            c.warnings.iter().for_each(term::warn);
            println!("{}", c.id);
            Ok(0)
        }
        Cmd::Containers(c) => containers::run(c),
        Cmd::Images(c) => images::run(c),
        Cmd::NetVol(c) => netvol::run(c),
        Cmd::Why { container } => why::run(&container),
        Cmd::Doctor => doctor::run(),
        Cmd::Slim { image } => doctor::slim(&image),
        Cmd::Hop(a) => hop::run(a),
        Cmd::Pouch { cmd } => pouch::run(cmd),
        Cmd::Update { check, patience, limits, names } => {
            if limits.is_empty() {
                return upgrade::run(&names, check, patience);
            }
            if names.is_empty() {
                return Err(Error::Invalid("name the containers whose limits should change".into()));
            }
            limits.apply(&open()?, &names)
        }
        Cmd::Ui => kanguro_tui::run(&open()?).map(|()| 0),
        Cmd::Switch(a) => switch::run(a),
        Cmd::Builder { cmd } => build::builder(cmd),
        Cmd::Scan => scan::run(),
        Cmd::Pterodactyl { cmd } => scan::ptero(cmd),
        Cmd::Build(a) => build::run(a),
        Cmd::Compose(a) => compose::run(a),
        Cmd::Daemon { socket, group, no_boot } => {
            kanguro_daemon::run(kanguro_daemon::Options { sockets: socket, group, no_boot }).map(|()| 0)
        }
        Cmd::Completion { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "kanguro", &mut std::io::stdout());
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }
}
