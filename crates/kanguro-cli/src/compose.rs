//! `kanguro compose`.

use crate::build::{TermLog, cancel_on_signal};
use crate::{attach, containers, open, term};
use kanguro_compose::service::{L_SERVICE, image_name};
use kanguro_compose::{Compose, LoadOptions, Project, Ui, UpOptions, load, number, projects};
use kanguro_image::Progress;
use kanguro_runtime::client::ExecReq;
use kanguro_runtime::inspect::status_text;
use kanguro_runtime::logs::{ReadOpts, read};
use kanguro_runtime::{Container, Engine, Error, Result, Status};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(clap::Args)]
pub struct ComposeArgs {
    /// Compose file (repeatable; later ones override earlier ones)
    #[arg(short, long)]
    file: Vec<PathBuf>,
    /// Project name
    #[arg(short, long)]
    project_name: Option<String>,
    /// Enable a profile
    #[arg(long)]
    profile: Vec<String>,
    /// Alternative .env file
    #[arg(long)]
    env_file: Vec<PathBuf>,
    /// Base folder of relative paths
    #[arg(long)]
    project_directory: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(clap::Subcommand)]
enum Cmd {
    /// Create and start the project
    Up {
        /// Run in the background
        #[arg(short, long)]
        detach: bool,
        /// Build images first
        #[arg(long)]
        build: bool,
        #[arg(long)]
        no_build: bool,
        /// Recreate even if nothing changed
        #[arg(long)]
        force_recreate: bool,
        /// Keep existing containers even if the file changed
        #[arg(long)]
        no_recreate: bool,
        /// Do not start linked services
        #[arg(long)]
        no_deps: bool,
        /// Create without starting
        #[arg(long)]
        no_start: bool,
        /// Remove containers of services no longer in the file
        #[arg(long)]
        remove_orphans: bool,
        /// always, missing, never
        #[arg(long)]
        pull: Option<String>,
        /// Replicas (service=n)
        #[arg(long)]
        scale: Vec<String>,
        #[arg(short, long)]
        timeout: Option<i64>,
        /// Wait until services are running or healthy
        #[arg(long)]
        wait: bool,
        /// Stop everything when one container stops
        #[arg(long)]
        abort_on_container_exit: bool,
        /// Return the exit code of this service
        #[arg(long)]
        exit_code_from: Option<String>,
        services: Vec<String>,
    },
    /// Stop and remove containers and networks. Volumes are kept
    Down {
        /// Also DELETE the volumes of the project
        #[arg(short, long)]
        volumes: bool,
        /// Remove images: local or all
        #[arg(long)]
        rmi: Option<String>,
        #[arg(long)]
        remove_orphans: bool,
        #[arg(short, long)]
        timeout: Option<i64>,
    },
    /// List containers
    Ps {
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        quiet: bool,
        /// Only service names
        #[arg(long)]
        services: bool,
        #[arg(long)]
        format: Option<String>,
        names: Vec<String>,
    },
    /// Show output
    Logs {
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long, default_value = "all")]
        tail: String,
        #[arg(short, long)]
        timestamps: bool,
        #[arg(long)]
        no_log_prefix: bool,
        services: Vec<String>,
    },
    /// Run a command in a running service
    Exec {
        /// Do not allocate a TTY
        #[arg(short = 'T', long)]
        no_tty: bool,
        #[arg(short, long)]
        detach: bool,
        #[arg(short, long)]
        env: Vec<String>,
        #[arg(short, long)]
        user: Option<String>,
        #[arg(short, long)]
        workdir: Option<String>,
        #[arg(long)]
        privileged: bool,
        /// Replica number
        #[arg(long, default_value_t = 1)]
        index: usize,
        service: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Run a one-off command in a new container of a service
    Run {
        #[arg(long)]
        rm: bool,
        #[arg(short, long)]
        detach: bool,
        #[arg(short = 'T', long)]
        no_tty: bool,
        #[arg(short, long)]
        env: Vec<String>,
        #[arg(short, long)]
        user: Option<String>,
        #[arg(long)]
        entrypoint: Option<String>,
        #[arg(short, long)]
        volume: Vec<String>,
        /// Publish the service's ports too
        #[arg(long)]
        service_ports: bool,
        service: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Build images
    Build {
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        pull: bool,
        #[arg(long)]
        build_arg: Vec<String>,
        services: Vec<String>,
    },
    /// Download images
    Pull {
        #[arg(short, long)]
        quiet: bool,
        #[arg(long)]
        ignore_buildable: bool,
        services: Vec<String>,
    },
    /// Upload built images
    Push { services: Vec<String> },
    /// Restart services
    Restart {
        #[arg(short, long)]
        timeout: Option<i64>,
        services: Vec<String>,
    },
    /// Stop services without removing them
    Stop {
        #[arg(short, long)]
        timeout: Option<i64>,
        services: Vec<String>,
    },
    /// Start stopped services
    Start { services: Vec<String> },
    /// Create containers without starting them
    Create { services: Vec<String> },
    /// Kill services
    Kill {
        #[arg(short, long, default_value = "SIGKILL")]
        signal: String,
        services: Vec<String>,
    },
    /// Remove stopped containers
    Rm {
        #[arg(short, long)]
        force: bool,
        /// Stop them first
        #[arg(short, long)]
        stop: bool,
        #[arg(short, long)]
        volumes: bool,
        services: Vec<String>,
    },
    /// Pause services
    Pause { services: Vec<String> },
    /// Resume services
    Unpause { services: Vec<String> },
    /// Processes of the containers
    Top { services: Vec<String> },
    /// Images used by the project
    Images,
    /// Public port of a service
    Port {
        #[arg(long, default_value = "tcp")]
        protocol: String,
        service: String,
        port: u16,
    },
    /// Check and show the resolved file
    #[command(visible_alias = "convert")]
    Config {
        #[arg(short, long)]
        quiet: bool,
        #[arg(long)]
        services: bool,
        #[arg(long)]
        volumes: bool,
        #[arg(long)]
        images: bool,
        #[arg(long)]
        profiles: bool,
        /// yaml or json
        #[arg(long, default_value = "yaml")]
        format: String,
    },
    /// List projects
    Ls {
        #[arg(short, long)]
        quiet: bool,
    },
    /// Rebuild or sync when files change
    Watch { services: Vec<String> },
    /// Show the version
    Version,
}

struct TermUi(Arc<TermLog>);
impl Ui for TermUi {
    fn step(&self, what: &str, status: &str) {
        if term::quiet() {
            return;
        }
        let mark = match status {
            "Started" | "Running" | "Healthy" | "Created" | "Removed" | "Stopped" | "Built" | "Pulled" | "Restarted" | "Enabled" => {
                term::green("✔")
            }
            "Error" => term::red("✘"),
            _ => term::brand("•"),
        };
        eprintln!(" {mark} {what}  {}", term::dim(&crate::i18n::t(status)));
    }
    fn progress(&self) -> Arc<dyn Progress> {
        kanguro_build::Log::progress(self.0.as_ref())
    }
    fn log(&self) -> Arc<dyn kanguro_build::Log> {
        self.0.clone()
    }
}

/// Follow several containers, each line with its coloured name.
fn follow(e: &Engine, list: &[Container], o: &ReadOpts, prefix: bool, stop: Arc<AtomicBool>) {
    const COLORS: &[&str] = &["36", "33", "32", "35", "34", "96", "93", "92", "95", "94"];
    let w = list.iter().map(|c| c.name.len()).max().unwrap_or(0);
    let out = Arc::new(Mutex::new(()));
    std::thread::scope(|s| {
        for (i, c) in list.iter().enumerate() {
            let (out, stop) = (out.clone(), stop.clone());
            s.spawn(move || {
                let tag = if !prefix {
                    String::new()
                } else if term::colored() {
                    format!("\x1b[{}m{:<w$} |\x1b[0m ", COLORS[i % COLORS.len()], c.name)
                } else {
                    format!("{:<w$} | ", c.name)
                };
                let _ = read(
                    &e.log_path(c),
                    o,
                    || {
                        !stop.load(Ordering::Acquire)
                            && matches!(e.state(&c.id).status, Status::Running | Status::Paused | Status::Restarting)
                    },
                    |_, b| {
                        let _g = out.lock();
                        let mut so = std::io::stdout().lock();
                        so.write_all(tag.as_bytes())?;
                        so.write_all(b)?;
                        if !b.ends_with(b"\n") {
                            so.write_all(b"\n")?;
                        }
                        so.flush()
                    },
                );
            });
        }
    });
}

pub fn run(a: ComposeArgs) -> Result<i32> {
    if let Cmd::Version = a.cmd {
        println!("Kanguro Compose {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let e = open()?;
    if let Cmd::Ls { quiet } = a.cmd {
        let l = projects(&e)?;
        if quiet {
            l.iter().for_each(|p| println!("{}", p.0));
        } else if term::json() {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &l.iter().map(|(n, s, f)| json!({"Name": n, "Status": s, "ConfigFiles": f})).collect::<Vec<_>>()
                )?
            );
        } else {
            term::table(&["NAME", "STATUS", "CONFIG FILES"], &l.into_iter().map(|(n, s, f)| vec![n, s, f]).collect::<Vec<_>>());
        }
        return Ok(0);
    }
    let targets: Vec<String> = match &a.cmd {
        Cmd::Up { services, .. }
        | Cmd::Build { services, .. }
        | Cmd::Pull { services, .. }
        | Cmd::Create { services }
        | Cmd::Watch { services } => services.clone(),
        Cmd::Run { service, .. } => vec![service.clone()],
        // Operate on everything the project has, whatever the profiles.
        Cmd::Down { .. } => vec![],
        _ => vec![],
    };
    let mut warn = Vec::new();
    let mut profiles = a.profile.clone();
    if matches!(a.cmd, Cmd::Ps { .. } | Cmd::Logs { .. } | Cmd::Stop { .. } | Cmd::Exec { .. }) && profiles.is_empty() {
        profiles.push("*".into());
    }
    let p: Project = load(
        &LoadOptions { files: a.file, project_dir: a.project_directory, name: a.project_name, env_files: a.env_file, profiles, targets },
        &mut warn,
    )?;
    if !matches!(a.cmd, Cmd::Config { quiet: true, .. }) {
        warn.iter().for_each(term::warn);
    }
    let ui = Arc::new(TermUi(Arc::new(TermLog::new())));
    let c = Compose { e: &e, p: &p, ui };
    let known = |l: &[String]| {
        l.iter().find(|n| !p.services.contains_key(*n)).map_or(Ok(()), |n| Err(Error::NotFound(format!("no such service: {n}"))))
    };
    let all = |l: &[String]| -> Result<Vec<Container>> {
        Ok(kanguro_compose::containers(&e, &p.name, false)?
            .into_iter()
            .filter(|x| l.is_empty() || l.contains(&x.config.labels[L_SERVICE]))
            .collect())
    };
    match a.cmd {
        Cmd::Up {
            detach,
            build,
            no_build,
            force_recreate,
            no_recreate,
            no_deps,
            no_start,
            remove_orphans,
            pull,
            scale,
            timeout,
            wait,
            abort_on_container_exit,
            exit_code_from,
            services,
        } => {
            let mut sc = BTreeMap::new();
            for s in &scale {
                let (n, k) = s
                    .split_once('=')
                    .and_then(|(a, b)| Some((a.to_string(), b.parse().ok()?)))
                    .ok_or_else(|| Error::Invalid(format!("invalid --scale {s:?}: use service=number")))?;
                known(std::slice::from_ref(&n))?;
                sc.insert(n, k);
            }
            let o = UpOptions {
                targets: services.clone(),
                build,
                no_build,
                force_recreate,
                no_recreate,
                no_deps,
                no_start,
                remove_orphans,
                pull,
                scale: sc,
                timeout,
                wait,
            };
            c.up(&o)?;
            if detach || no_start || wait {
                return Ok(0);
            }
            let stop = Arc::new(AtomicBool::new(false));
            let sig = cancel_on_signal();
            let list = all(&services)?;
            let code = std::thread::scope(|s| -> Result<i32> {
                let (st, e2, l2) = (stop.clone(), &e, &list);
                let show = s.spawn(move || follow(e2, l2, &ReadOpts { follow: true, ..Default::default() }, true, st));
                let mut code = 0;
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    let up: Vec<bool> = list
                        .iter()
                        .map(|c| matches!(e.state(&c.id).status, Status::Running | Status::Paused | Status::Restarting))
                        .collect();
                    let first_down = up.iter().position(|u| !u);
                    if sig.load(Ordering::Acquire)
                        || up.iter().all(|u| !u)
                        || ((abort_on_container_exit || exit_code_from.is_some()) && first_down.is_some())
                    {
                        if let Some(i) = first_down {
                            code = e.state(&list[i].id).exit_code;
                        }
                        break;
                    }
                }
                if sig.load(Ordering::Acquire) {
                    eprintln!("\n{}", tr!("Stopping, press Ctrl-C again to force"));
                }
                c.stop(&services, timeout)?;
                stop.store(true, Ordering::Release);
                let _ = show.join();
                if let Some(x) = &exit_code_from {
                    code = c.wait_any(x)?;
                }
                Ok(if sig.load(Ordering::Acquire) { 130 } else { code })
            })?;
            Ok(if abort_on_container_exit || exit_code_from.is_some() || code == 130 { code } else { 0 })
        }
        Cmd::Down { volumes, rmi, remove_orphans, timeout } => {
            if rmi.as_deref().is_some_and(|r| r != "all" && r != "local") {
                return Err(Error::Invalid("--rmi must be \"local\" or \"all\"".into()));
            }
            c.down(volumes, rmi.as_deref(), remove_orphans, timeout)?;
            Ok(0)
        }
        Cmd::Ps { all: every, quiet, services, format, names } => {
            known(&names)?;
            let l: Vec<_> = all(&names)?
                .into_iter()
                .map(|x| (e.state(&x.id), x))
                .filter(|(s, _)| every || s.status.is_up() || s.status == Status::Restarting)
                .collect();
            if services {
                let mut n: Vec<_> = l.iter().map(|(_, x)| x.config.labels[L_SERVICE].clone()).collect();
                n.dedup();
                n.iter().for_each(|x| println!("{x}"));
                return Ok(0);
            }
            if quiet {
                l.iter().for_each(|(_, x)| println!("{}", x.id));
                return Ok(0);
            }
            let ports = |s: &kanguro_runtime::State| {
                s.ports
                    .iter()
                    .map(|p| {
                        format!(
                            "{}:{}->{}/{}",
                            p.host_ip.map(|i| i.to_string()).unwrap_or_else(|| "0.0.0.0".into()),
                            p.host_port,
                            p.container_port,
                            p.proto.as_str()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let rows = l.iter().map(|(s, x)| json!({"ID": x.short_id(), "Name": x.name, "Service": x.config.labels[L_SERVICE], "Project": p.name, "Image": x.config.image, "Command": x.argv().join(" "), "State": s.status, "Status": status_text(s), "Health": s.health.as_ref().map(|h| h.status.clone()).unwrap_or_default(), "ExitCode": s.exit_code, "Ports": ports(s)}));
            if term::json() || format.is_some() {
                return containers::formatted(format.as_deref().unwrap_or("json"), rows);
            }
            term::table(
                &["NAME", "IMAGE", "SERVICE", "STATUS", "PORTS"],
                &l.iter()
                    .map(|(s, x)| {
                        vec![
                            term::bold(&x.name),
                            x.config.image.clone(),
                            x.config.labels[L_SERVICE].clone(),
                            if s.status.is_up() { term::green(&status_text(s)) } else { term::red(&status_text(s)) },
                            ports(s),
                        ]
                    })
                    .collect::<Vec<_>>(),
            );
            Ok(0)
        }
        Cmd::Logs { follow: f, tail, timestamps, no_log_prefix, services } => {
            known(&services)?;
            let tail =
                if tail == "all" { None } else { Some(tail.parse().map_err(|_| Error::Invalid(format!("invalid --tail {tail:?}")))?) };
            follow(
                &e,
                &all(&services)?,
                &ReadOpts { follow: f, tail, timestamps, ..Default::default() },
                !no_log_prefix,
                Arc::new(AtomicBool::new(false)),
            );
            Ok(0)
        }
        Cmd::Exec { no_tty, detach, env, user, workdir, privileged, index, service, command } => {
            known(std::slice::from_ref(&service))?;
            let x = all(std::slice::from_ref(&service))?
                .into_iter()
                .find(|x| number(x) == index)
                .ok_or_else(|| Error::Conflict(format!("service {service:?} is not running")))?;
            let tty = !no_tty && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let r = ExecReq {
                argv: command,
                env: crate::runargs::env_list(&[], &env)?,
                user: user.unwrap_or_default(),
                cwd: workdir.unwrap_or_default(),
                tty,
                stdin: !detach,
                privileged,
                ..Default::default()
            };
            attach::exec(&e, &x.id, r, detach)
        }
        Cmd::Run { rm, detach, no_tty, env, user, entrypoint, volume, service_ports, service, command } => {
            let tty = !no_tty && !detach && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let ports = kanguro_compose::service::ports(
                p.services.get(&service).ok_or_else(|| Error::NotFound(format!("no such service: {service}")))?,
            )?;
            let id = c.oneoff(&service, |b| {
                b.config.tty = tty;
                b.config.open_stdin = !detach;
                b.config.stdin_once = !detach;
                b.config.attach_stdout = !detach;
                if !command.is_empty() {
                    b.config.cmd = Some(command.clone());
                }
                if let Some(x) = &entrypoint {
                    b.config.entrypoint = Some(vec![x.clone()]);
                }
                if let Some(u) = &user {
                    b.config.user = u.clone();
                }
                for v in crate::runargs::env_list(&[], &env).unwrap_or_default() {
                    let k = format!("{}=", v.split('=').next().unwrap_or(""));
                    b.config.env.retain(|x| !x.starts_with(&k));
                    b.config.env.push(v);
                }
                b.host_config.binds.get_or_insert_default().extend(volume.clone());
                b.host_config.auto_remove = rm;
                if service_ports {
                    for m in &ports {
                        b.host_config
                            .port_bindings
                            .entry(format!("{}/{}", m.container_port, m.proto.as_str()))
                            .or_insert_with(|| Some(vec![]))
                            .get_or_insert_default()
                            .push(kanguro_runtime::PortBinding {
                                host_ip: m.host_ip.map(|i| i.to_string()).unwrap_or_default(),
                                host_port: m.host_port.to_string(),
                            });
                    }
                }
            })?;
            if detach {
                e.start(&id)?;
                println!("{}", e.container(&id)?.name);
                return Ok(0);
            }
            attach::foreground(&e, &id, tty, true, None, true, true, rm)
        }
        Cmd::Build { no_cache, pull, build_arg, services } => {
            known(&services)?;
            let args = crate::build::kv(&build_arg);
            let cancel = cancel_on_signal();
            c.build(&services, |o| {
                o.no_cache |= no_cache;
                o.pull |= pull;
                o.args.extend(args.clone());
                o.cancel = cancel.clone();
            })?;
            Ok(0)
        }
        Cmd::Pull { quiet, ignore_buildable, services } => {
            term::QUIET.store(quiet, Ordering::Relaxed);
            known(&services)?;
            c.pull(&c.targets(&services), false, ignore_buildable)?;
            Ok(0)
        }
        Cmd::Push { services } => {
            known(&services)?;
            for n in c.targets(&services) {
                if !p.services[&n]["build"].is_null() {
                    let r = kanguro_image::Reference::parse(&image_name(&p, &n))?;
                    crate::block_on(kanguro_image::pull::push(&e.store, &r, None, Arc::new(term::TermProgress::new())))?;
                }
            }
            Ok(0)
        }
        Cmd::Restart { timeout, services } => c.restart(&services, timeout).map(|_| 0),
        Cmd::Stop { timeout, services } => c.stop(&services, timeout).map(|_| 0),
        Cmd::Start { services } => c.start(&services).map(|_| 0),
        Cmd::Create { services } => c.up(&UpOptions { targets: services, no_start: true, ..Default::default() }).map(|_| 0),
        Cmd::Kill { signal, services } => {
            known(&services)?;
            for x in all(&services)? {
                if e.state(&x.id).status.is_up() {
                    e.kill(&x.id, &signal)?;
                    c.ui.step(&format!("Container {}", x.name), "Killed");
                }
            }
            Ok(0)
        }
        Cmd::Rm { force, stop, volumes, services } => {
            known(&services)?;
            if stop {
                c.stop(&services, None)?;
            }
            let l: Vec<_> = all(&services)?.into_iter().filter(|x| !e.state(&x.id).status.is_up()).collect();
            if l.is_empty()
                || (!force && !term::confirm(&tr!("Remove {}?", l.iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(", "))))
            {
                return Ok(0);
            }
            for x in l {
                e.remove(&x.id, false, volumes)?;
                c.ui.step(&format!("Container {}", x.name), "Removed");
            }
            Ok(0)
        }
        Cmd::Pause { services } | Cmd::Unpause { services } if known(&services).is_err() => known(&services).map(|_| 0),
        Cmd::Pause { services } => all(&services)?.iter().try_for_each(|x| e.pause(&x.id, true)).map(|_| 0),
        Cmd::Unpause { services } => all(&services)?.iter().try_for_each(|x| e.pause(&x.id, false)).map(|_| 0),
        Cmd::Top { services } => {
            for x in all(&services)? {
                if e.state(&x.id).status.is_up() {
                    println!("{}", term::bold(&x.name));
                    let (t, r) = e.top(&x.id, "")?;
                    term::table(&t.iter().map(String::as_str).collect::<Vec<_>>(), &r);
                    println!();
                }
            }
            Ok(0)
        }
        Cmd::Images => {
            let rows: Vec<Vec<String>> = all(&[])?
                .iter()
                .map(|x| {
                    vec![
                        x.name.clone(),
                        x.config.image.clone(),
                        x.image_id.as_ref().map(|i| i.short().to_string()).unwrap_or_default(),
                        x.image_id.as_ref().and_then(|i| e.store.image(i).ok()).map(|i| term::size(i.size)).unwrap_or_default(),
                    ]
                })
                .collect();
            term::table(&["CONTAINER", "IMAGE", "IMAGE ID", "SIZE"], &rows);
            Ok(0)
        }
        Cmd::Port { protocol, service, port } => {
            for x in all(std::slice::from_ref(&service))? {
                if let Some(m) = e.state(&x.id).ports.iter().find(|m| m.container_port == port && m.proto.as_str() == protocol) {
                    println!("{}:{}", m.host_ip.map(|i| i.to_string()).unwrap_or_else(|| "0.0.0.0".into()), m.host_port);
                    return Ok(0);
                }
            }
            Err(Error::NotFound(format!("no port {port}/{protocol} for service {service}")))
        }
        Cmd::Config { quiet, services, volumes, images, profiles, format } => {
            if services {
                p.services.keys().for_each(|s| println!("{s}"));
            } else if volumes {
                p.volumes.keys().for_each(|s| println!("{s}"));
            } else if images {
                p.services.keys().for_each(|s| println!("{}", image_name(&p, s)));
            } else if profiles {
                p.disabled.iter().for_each(|s| println!("{s}"));
            } else if !quiet {
                let v = p.to_value();
                if format == "json" || term::json() {
                    println!("{}", serde_json::to_string_pretty(&v)?)
                } else {
                    print!("{}", serde_yaml_ng::to_string(&v).map_err(Error::other)?)
                }
            }
            Ok(0)
        }
        Cmd::Watch { services } => {
            c.up(&UpOptions { targets: services.clone(), build: true, ..Default::default() })?;
            let sig = cancel_on_signal();
            c.watch(&services, &sig)?;
            Ok(0)
        }
        Cmd::Ls { .. } | Cmd::Version => Ok(0),
    }
}
