//! Commands on existing containers.

use crate::{attach, open, term, tmpl};
use kanguro_image::Reference;
use kanguro_runtime::client::ExecReq;
use kanguro_runtime::engine::WaitFor;
use kanguro_runtime::inspect::parse_time;
use kanguro_runtime::logs::ReadOpts;
use kanguro_runtime::spec::parse_size;
use kanguro_runtime::{Container, Engine, Error, Resources, RestartPolicy, Result, State, Status, stats};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// List containers
    #[command(visible_alias = "ls")]
    Ps {
        /// Show stopped containers too
        #[arg(short, long)]
        all: bool,
        /// Only IDs
        #[arg(short, long)]
        quiet: bool,
        /// Filter (name=, status=, label=, ancestor=, network=, volume=, id=, health=)
        #[arg(short, long)]
        filter: Vec<String>,
        /// Go template, 'table ...' or json
        #[arg(long)]
        format: Option<String>,
        /// Do not truncate
        #[arg(long)]
        no_trunc: bool,
        /// Show the N last created
        #[arg(short = 'n', long)]
        last: Option<usize>,
        /// Show the latest created
        #[arg(short, long)]
        latest: bool,
        /// Show sizes
        #[arg(short, long)]
        size: bool,
    },
    /// Start stopped containers
    Start {
        /// Attach to the output
        #[arg(short, long)]
        attach: bool,
        /// Attach the input too
        #[arg(short, long)]
        interactive: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Stop containers
    Stop {
        /// Seconds to wait before killing
        #[arg(short, long, visible_alias = "timeout", allow_hyphen_values = true)]
        time: Option<i64>,
        /// Signal to send
        #[arg(short, long)]
        signal: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Restart containers
    Restart {
        #[arg(short, long, visible_alias = "timeout", allow_hyphen_values = true)]
        time: Option<i64>,
        #[arg(short, long)]
        signal: Option<String>,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Kill containers
    Kill {
        #[arg(short, long, default_value = "SIGKILL")]
        signal: String,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Remove containers
    Rm {
        /// Kill running ones
        #[arg(short, long)]
        force: bool,
        /// Remove their anonymous volumes
        #[arg(short, long)]
        volumes: bool,
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Show the output of a container
    Logs {
        /// Follow new output
        #[arg(short, long)]
        follow: bool,
        /// Lines from the end
        #[arg(short = 'n', long, default_value = "all")]
        tail: String,
        /// Show timestamps
        #[arg(short, long)]
        timestamps: bool,
        /// Since a time (2026-01-02T15:04:05Z) or duration (42m)
        #[arg(long)]
        since: Option<String>,
        /// Until a time or duration
        #[arg(long)]
        until: Option<String>,
        container: String,
    },
    /// Run a command in a running container
    Exec {
        #[arg(short, long)]
        interactive: bool,
        #[arg(short, long)]
        tty: bool,
        #[arg(short, long)]
        detach: bool,
        #[arg(short, long)]
        env: Vec<String>,
        #[arg(long)]
        env_file: Vec<String>,
        #[arg(short, long)]
        user: Option<String>,
        #[arg(short, long)]
        workdir: Option<String>,
        #[arg(long)]
        privileged: bool,
        #[arg(long)]
        detach_keys: Option<String>,
        container: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Attach the terminal to a running container
    Attach {
        #[arg(long)]
        detach_keys: Option<String>,
        #[arg(long)]
        no_stdin: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        sig_proxy: bool,
        container: String,
    },
    /// Show details of containers, images, networks or volumes
    Inspect {
        /// Go template
        #[arg(short, long)]
        format: Option<String>,
        /// container, image, network or volume
        #[arg(long = "type")]
        kind: Option<String>,
        /// Include sizes
        #[arg(short, long)]
        size: bool,
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Live resource usage
    Stats {
        /// Include stopped containers
        #[arg(short, long)]
        all: bool,
        /// Print once and exit
        #[arg(long)]
        no_stream: bool,
        /// Go template
        #[arg(long)]
        format: Option<String>,
        containers: Vec<String>,
    },
    /// Processes of a container
    Top {
        container: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        ps_args: Vec<String>,
    },
    /// Published ports of a container
    Port { container: String, port: Option<String> },
    /// Rename a container
    Rename { container: String, name: String },
    /// Pause processes
    Pause {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Resume paused processes
    Unpause {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Wait for containers to stop and print their exit codes
    Wait {
        #[arg(required = true)]
        containers: Vec<String>,
    },
    /// Copy files between a container and this machine
    Cp {
        /// Keep owner and group
        #[arg(short, long)]
        archive: bool,
        /// container:path, a local path or -
        source: String,
        destination: String,
    },
    /// Files changed in a container
    Diff { container: String },
    /// Create an image from a container
    Commit {
        #[arg(short, long)]
        author: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
        /// Pause while copying
        #[arg(short, long, default_value_t = true, action = clap::ArgAction::Set)]
        pause: bool,
        container: String,
        image: Option<String>,
    },
    /// Export a container's filesystem as a tar
    Export {
        #[arg(short, long)]
        output: Option<String>,
        container: String,
    },
    /// Follow what happens in the engine
    Events {
        #[arg(short, long)]
        filter: Vec<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        format: Option<String>,
    },
}

/// Limits accepted by `kanguro update`, as in `docker update`.
#[derive(clap::Args, Default)]
pub struct LimitArgs {
    /// Memory limit
    #[arg(short, long)]
    pub memory: Option<String>,
    #[arg(long)]
    pub memory_reservation: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub memory_swap: Option<String>,
    /// Number of CPUs
    #[arg(long)]
    pub cpus: Option<f64>,
    #[arg(short, long)]
    pub cpu_shares: Option<i64>,
    #[arg(long)]
    pub cpu_period: Option<i64>,
    #[arg(long, allow_hyphen_values = true)]
    pub cpu_quota: Option<i64>,
    #[arg(long)]
    pub cpuset_cpus: Option<String>,
    #[arg(long)]
    pub cpuset_mems: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub pids_limit: Option<i64>,
    #[arg(long)]
    pub blkio_weight: Option<u16>,
    /// Restart policy
    #[arg(long)]
    pub restart: Option<String>,
}
impl LimitArgs {
    pub fn is_empty(&self) -> bool {
        self.memory.is_none() && self.memory_reservation.is_none() && self.memory_swap.is_none() && self.cpus.is_none() && self.cpu_shares.is_none() && self.cpu_period.is_none() && self.cpu_quota.is_none() && self.cpuset_cpus.is_none() && self.cpuset_mems.is_none() && self.pids_limit.is_none() && self.blkio_weight.is_none() && self.restart.is_none()
    }
    pub fn apply(&self, e: &Engine, names: &[String]) -> Result<i32> {
        let sz = |s: &Option<String>| s.as_deref().map(parse_size).transpose().map(|v| v.unwrap_or(0));
        let r = Resources {
            memory: sz(&self.memory)?,
            memory_reservation: sz(&self.memory_reservation)?,
            memory_swap: sz(&self.memory_swap)?,
            nano_cpus: self.cpus.map(|c| (c * 1e9) as i64).unwrap_or(0),
            cpu_shares: self.cpu_shares.unwrap_or(0),
            cpu_period: self.cpu_period.unwrap_or(0),
            cpu_quota: self.cpu_quota.unwrap_or(0),
            cpuset_cpus: self.cpuset_cpus.clone().unwrap_or_default(),
            cpuset_mems: self.cpuset_mems.clone().unwrap_or_default(),
            pids_limit: self.pids_limit,
            blkio_weight: self.blkio_weight.unwrap_or(0),
            ..Default::default()
        };
        let p = self.restart.as_deref().map(RestartPolicy::parse).transpose()?;
        each(names, |n| {
            e.update(n, &r, p.clone())?.iter().for_each(term::warn);
            println!("{n}");
            Ok(())
        })
    }
}

/// Apply to every name; report each failure and keep going.
pub fn each(names: &[String], mut f: impl FnMut(&str) -> Result<()>) -> Result<i32> {
    let mut code = 0;
    for n in names {
        if let Err(e) = f(n) {
            crate::fail(&e);
            code = 1;
        }
    }
    Ok(code)
}

pub fn matches(e: &Engine, c: &Container, s: &State, filters: &[(String, String)]) -> bool {
    let mut by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (k, v) in filters {
        by.entry(k).or_default().push(v);
    }
    by.iter().all(|(k, vs)| {
        let any = |f: &dyn Fn(&str) -> bool| vs.iter().any(|v| f(v));
        match *k {
            "id" => any(&|v| c.id.starts_with(v)),
            "name" => any(&|v| c.name.contains(v.trim_start_matches(['/', '^']).trim_end_matches('$')) && (!v.starts_with('^') || !v.ends_with('$') || c.name == v.trim_matches(['^', '$', '/']))),
            "status" => any(&|v| s.status.as_str() == v),
            "health" => any(&|v| s.health.as_ref().map_or("none", |h| &h.status) == v),
            "exited" => any(&|v| s.status == Status::Exited && s.exit_code.to_string() == v),
            // Every label must match, unlike the other filters.
            "label" => vs.iter().all(|v| match v.split_once('=') {
                Some((k, x)) => c.config.labels.get(k).is_some_and(|l| l == x),
                None => c.config.labels.contains_key(*v),
            }),
            "ancestor" => any(&|v| c.config.image == v || c.image_id.as_ref().is_some_and(|i| i.hex().starts_with(v.trim_start_matches("sha256:"))) || Reference::parse(v).ok().zip(Reference::parse(&c.config.image).ok()).is_some_and(|(a, b)| a == b)),
            "network" => any(&|v| c.networks.contains_key(v) || c.net_mode() == v || e.nets.get(v).is_ok_and(|n| c.networks.contains_key(&n.name))),
            "volume" => any(&|v| c.mounts.iter().any(|m| m.name == v || m.source == v || m.destination == v)),
            "publish" | "expose" => any(&|v| s.ports.iter().any(|p| p.host_port.to_string() == v.split('/').next().unwrap_or(v) || p.container_port.to_string() == v)),
            "restart" | "is-task" => true,
            _ => true,
        }
    })
}
pub fn parse_filters(l: &[String]) -> Result<Vec<(String, String)>> {
    l.iter().map(|f| f.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).ok_or_else(|| Error::Invalid(format!("invalid filter {f:?}: use name=value")))).collect()
}

fn ports_text(s: &State) -> String {
    let mut v: Vec<String> = s
        .ports
        .iter()
        .map(|p| format!("{}:{}->{}/{}", p.host_ip.map(|i| if i.is_ipv6() { format!("[{i}]") } else { i.to_string() }).unwrap_or_else(|| "0.0.0.0".into()), p.host_port, p.container_port, p.proto.as_str()))
        .collect();
    v.sort();
    v.join(", ")
}
fn state_color(s: &State, text: String) -> String {
    match s.status {
        Status::Running if s.health.as_ref().is_some_and(|h| h.status == "unhealthy") => term::yellow(&text),
        Status::Running => term::green(&text),
        Status::Exited if s.exit_code != 0 => term::red(&text),
        Status::Restarting | Status::Paused => term::yellow(&text),
        _ => term::dim(&text),
    }
}

fn when(s: &Option<String>) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    let Some(s) = s else { return Ok(None) };
    if let Some(t) = parse_time(s) {
        return Ok(Some(t));
    }
    if let Ok(n) = s.parse::<f64>() {
        return Ok(chrono::DateTime::from_timestamp(n as i64, (n.fract() * 1e9) as u32));
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).map(|d| d.and_utc()));
    }
    let ns = crate::runargs::duration(s)?;
    Ok(Some(chrono::Utc::now() - chrono::Duration::nanoseconds(ns)))
}

pub fn run(c: Cmd) -> Result<i32> {
    let e = open()?;
    match c {
        Cmd::Ps { all, quiet, filter, format, no_trunc, last, latest, size } => ps(&e, all || latest || last.is_some(), quiet, &filter, format, no_trunc, if latest { Some(1) } else { last }, size),
        Cmd::Start { attach: a, interactive, containers } => {
            if a || interactive {
                let c = e.find(&containers[0])?;
                return attach::foreground(&e, &c.id, c.config.tty, interactive && c.config.open_stdin, None, true, true, c.host_config.auto_remove);
            }
            each(&containers, |n| {
                match e.start(n) {
                    Err(Error::NotModified(_)) => {}
                    r => r?,
                }
                println!("{n}");
                Ok(())
            })
        }
        Cmd::Stop { time, signal, containers } => {
            // All at once, so ten containers do not take ten timeouts.
            let t: Vec<_> = containers
                .into_iter()
                .map(|n| {
                    let (e, s) = (e.clone(), signal.clone());
                    std::thread::spawn(move || (e.stop(&n, s, time), n))
                })
                .collect();
            let mut code = 0;
            for x in t {
                match x.join().map_err(|_| Error::Other("stop failed".into()))? {
                    (Ok(_) | Err(Error::NotModified(_)), n) => println!("{n}"),
                    (Err(err), _) => {
                        crate::fail(&err);
                        code = 1;
                    }
                }
            }
            Ok(code)
        }
        Cmd::Restart { time, signal, containers } => each(&containers, |n| {
            e.restart(n, signal.clone(), time)?;
            println!("{n}");
            Ok(())
        }),
        Cmd::Kill { signal, containers } => each(&containers, |n| {
            e.kill(n, &signal)?;
            println!("{n}");
            Ok(())
        }),
        Cmd::Rm { force, volumes, containers } => each(&containers, |n| {
            match e.remove(n, force, volumes) {
                Err(Error::NotFound(_)) if force => {}
                r => r?,
            }
            println!("{n}");
            Ok(())
        }),
        Cmd::Logs { follow, tail, timestamps, since, until, container } => {
            let c = e.find(&container)?;
            if c.log_driver() == "none" {
                return Err(Error::Unsupported("configured logging driver does not support reading".into()));
            }
            let tail = if tail == "all" { None } else { Some(tail.parse().map_err(|_| Error::Invalid(format!("invalid --tail {tail:?}")))?) };
            let o = ReadOpts { follow, timestamps, tail, since: when(&since)?, until: when(&until)?, ..Default::default() };
            let (mut so, mut se) = (std::io::stdout().lock(), std::io::stderr());
            kanguro_runtime::logs::read(&e.log_path(&c), &o, || e.state(&c.id).status.is_up() || e.raw_state(&c.id).status == Status::Restarting, |err, b| if err { se.write_all(b) } else { so.write_all(b).and_then(|()| so.flush()) })?;
            Ok(0)
        }
        Cmd::Exec { interactive, tty, detach, env, env_file, user, workdir, privileged, detach_keys, container, command } => {
            let env = crate::runargs::env_list(&env_file, &env)?;
            let r = ExecReq { argv: command, env, user: user.unwrap_or_default(), cwd: workdir.unwrap_or_default(), tty, privileged, stdin: interactive, detach_keys, ..Default::default() };
            attach::exec(&e, &container, r, detach)
        }
        Cmd::Attach { detach_keys, no_stdin, sig_proxy, container } => attach::attach(&e, &container, detach_keys, no_stdin, sig_proxy),
        Cmd::Inspect { format, kind, size, names } => {
            let mut out = Vec::new();
            for n in &names {
                out.push(inspect_any(&e, n, kind.as_deref(), size)?);
            }
            match format.as_deref() {
                None | Some("json") => println!("{}", serde_json::to_string_pretty(&out)?),
                Some(f) => {
                    for v in &out {
                        println!("{}", tmpl::render(f, v).map_err(Error::Invalid)?);
                    }
                }
            }
            Ok(0)
        }
        Cmd::Stats { all, no_stream, format, containers } => stats_cmd(&e, all, no_stream, format, &containers),
        Cmd::Top { container, ps_args } => {
            let (t, rows) = e.top(&container, &ps_args.join(" "))?;
            term::table(&t.iter().map(String::as_str).collect::<Vec<_>>(), &rows);
            Ok(0)
        }
        Cmd::Port { container, port } => {
            let c = e.find(&container)?;
            let want = port.map(|p| if p.contains('/') { p } else { format!("{p}/tcp") });
            let mut n = 0;
            for p in e.state(&c.id).ports {
                let k = format!("{}/{}", p.container_port, p.proto.as_str());
                let host = format!("{}:{}", p.host_ip.map(|i| i.to_string()).unwrap_or_else(|| "0.0.0.0".into()), p.host_port);
                match &want {
                    Some(w) if *w != k => continue,
                    Some(_) => println!("{host}"),
                    None => println!("{k} -> {host}"),
                }
                n += 1;
            }
            match want {
                Some(w) if n == 0 => Err(Error::NotFound(format!("No public port '{w}' published for {container}"))),
                _ => Ok(0),
            }
        }
        Cmd::Rename { container, name } => e.rename(&container, &name).map(|_| 0),
        Cmd::Pause { containers } => each(&containers, |n| {
            e.pause(n, true)?;
            println!("{n}");
            Ok(())
        }),
        Cmd::Unpause { containers } => each(&containers, |n| {
            e.pause(n, false)?;
            println!("{n}");
            Ok(())
        }),
        Cmd::Wait { containers } => each(&containers, |n| {
            println!("{}", e.wait(n, WaitFor::NotRunning)?);
            Ok(())
        }),
        Cmd::Cp { archive, source, destination } => cp(&e, &source, &destination, archive),
        Cmd::Diff { container } => {
            for (k, p) in e.changes(&container)? {
                println!("{} {p}", ["C", "A", "D"][k as usize]);
            }
            Ok(0)
        }
        Cmd::Commit { author, message, pause, container, image } => {
            let r = image.as_deref().map(Reference::parse).transpose()?;
            println!("{}", e.commit(&container, r.as_ref(), author, message, None, pause)?.id);
            Ok(0)
        }
        Cmd::Export { output, container } => {
            match output {
                Some(f) => e.export(&container, std::io::BufWriter::new(std::fs::File::create(f)?))?,
                None if std::io::stdout().is_terminal() => return Err(Error::Invalid("cowardly refusing to save to a terminal. Use the -o flag or redirect".into())),
                None => e.export(&container, std::io::BufWriter::new(std::io::stdout().lock()))?,
            }
            Ok(0)
        }
        Cmd::Events { filter, since, until, format } => events(&e, &filter, when(&since)?, when(&until)?, format),
    }
}

#[allow(clippy::too_many_arguments)]
fn ps(e: &Engine, all: bool, quiet: bool, filter: &[String], format: Option<String>, no_trunc: bool, last: Option<usize>, size: bool) -> Result<i32> {
    let f = parse_filters(filter)?;
    let all = all || f.iter().any(|(k, _)| k == "status" || k == "exited");
    let mut v: Vec<(Container, State)> = e.containers()?.into_iter().map(|c| (e.state(&c.id), c)).map(|(s, c)| (c, s)).filter(|(c, s)| (all || s.status.is_up() || s.status == Status::Restarting) && matches(e, c, s, &f)).collect();
    if let Some(n) = last {
        v.truncate(n);
    }
    if quiet {
        v.iter().for_each(|(c, _)| println!("{}", if no_trunc { &c.id } else { c.short_id() }));
        return Ok(0);
    }
    if term::json() && format.is_none() {
        let l: Vec<Value> = v.iter().map(|(c, s)| e.summary(c, s, size)).collect();
        println!("{}", serde_json::to_string_pretty(&l)?);
        return Ok(0);
    }
    let row = |c: &Container, s: &State| {
        let mut cmd = format!("\"{}\"", c.argv().join(" "));
        if !no_trunc && cmd.chars().count() > 22 {
            cmd = format!("{}…\"", cmd.chars().take(20).collect::<String>());
        }
        json!({
            "ID": if no_trunc { &c.id } else { c.short_id() }, "Names": c.name, "Image": c.config.image, "Command": cmd,
            "CreatedAt": c.created, "RunningFor": format!("{} ago", parse_time(&c.created).map(|t| kanguro_runtime::inspect::human_duration((chrono::Utc::now() - t).num_seconds())).unwrap_or_default()),
            "Status": kanguro_runtime::inspect::status_text(s), "State": s.status, "Ports": ports_text(s),
            "Networks": c.networks.keys().cloned().collect::<Vec<_>>().join(","), "Mounts": c.mounts.iter().map(|m| if m.name.is_empty() { m.source.clone() } else { m.name.clone() }).collect::<Vec<_>>().join(","),
            "Labels": c.config.labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(","), "LocalVolumes": "0",
            "Size": if size { term::size(kanguro_image::fsutil::dir_size(&e.paths.container(&c.id).join("upper"))) } else { "0B".into() },
        })
    };
    if let Some(f) = format {
        return formatted(&f, v.iter().map(|(c, s)| row(c, s)));
    }
    let mut head = vec!["CONTAINER ID", "IMAGE", "COMMAND", "CREATED", "STATUS", "PORTS", "NAMES"];
    if size {
        head.push("SIZE");
    }
    let rows: Vec<Vec<String>> = v
        .iter()
        .map(|(c, s)| {
            let r = row(c, s);
            let g = |k: &str| r[k].as_str().unwrap_or_default().to_string();
            let mut l = vec![g("ID"), g("Image"), g("Command"), g("RunningFor"), state_color(s, g("Status")), g("Ports"), term::bold(&g("Names"))];
            if size {
                l.push(g("Size"));
            }
            l
        })
        .collect();
    term::table(&head, &rows);
    Ok(0)
}

/// `--format`: json, a template or `table <template>`.
pub fn formatted(f: &str, rows: impl Iterator<Item = Value>) -> Result<i32> {
    if f == "json" {
        rows.for_each(|r| println!("{r}"));
        return Ok(0);
    }
    if let Some(t) = f.strip_prefix("table ") {
        let head: Vec<String> = t.split("\\t").map(|c| c.trim().trim_start_matches("{{").trim_end_matches("}}").trim().trim_start_matches('.').to_uppercase()).collect();
        let mut v = Vec::new();
        for r in rows {
            v.push(tmpl::render(t, &r).map_err(Error::Invalid)?.split('\t').map(str::to_string).collect::<Vec<_>>());
        }
        let n = v.iter().map(Vec::len).max().unwrap_or(0).max(head.len());
        let mut head: Vec<&str> = head.iter().map(String::as_str).collect();
        head.resize(n, "");
        v.iter_mut().for_each(|r| r.resize(n, String::new()));
        term::table(&head, &v);
        return Ok(0);
    }
    for r in rows {
        println!("{}", tmpl::render(f, &r).map_err(Error::Invalid)?);
    }
    Ok(0)
}

pub fn inspect_any(e: &Engine, n: &str, kind: Option<&str>, size: bool) -> Result<Value> {
    let tries: &[&str] = match &kind {
        Some(k) => std::slice::from_ref(k),
        None => &["container", "image", "network", "volume"],
    };
    for k in tries {
        let r = match *k {
            "container" => e.inspect(n, size),
            "image" => kanguro_runtime::inspect::image(e, n),
            "network" => e.nets.get(n).map(|x| e.network_json(&x, true)),
            "volume" => e.volumes.get(n).and_then(|v| serde_json::to_value(v).map_err(Into::into)),
            k => return Err(Error::Invalid(format!("{k:?} is not a valid value for --type"))),
        };
        match r {
            Err(Error::NotFound(_)) if kind.is_none() => {}
            r => return r,
        }
    }
    Err(Error::NotFound(format!("No such object: {n}")))
}

fn stats_cmd(e: &Engine, all: bool, once: bool, format: Option<String>, names: &[String]) -> Result<i32> {
    let mut prev: BTreeMap<String, Value> = BTreeMap::new();
    let live = !once && !term::json() && std::io::stdout().is_terminal();
    let mut round = 0;
    loop {
        let list: Vec<Container> = if names.is_empty() { e.containers()? } else { names.iter().map(|n| e.find(n)).collect::<Result<_>>()? };
        let mut out = Vec::new();
        for c in &list {
            let s = e.state(&c.id);
            if !s.status.is_up() {
                if all || !names.is_empty() {
                    out.push((c.clone(), stats::stopped(&c.id, &c.name)));
                }
                continue;
            }
            let v = stats::sample(&c.id, &c.name, &e.cgroup_of(c), s.pid, !c.host_config.net_is_shared(), prev.get(&c.id));
            prev.insert(c.id.clone(), v.clone());
            out.push((c.clone(), v));
        }
        // The first sample has nothing to compare with.
        if round > 0 {
            let rows: Vec<Value> = out
                .iter()
                .map(|(c, v)| {
                    let (cpu, mem, lim) = stats::summary(v);
                    let sum = |k: &str| v["networks"].as_object().into_iter().flatten().map(|(_, n)| n[k].as_u64().unwrap_or(0)).sum::<u64>();
                    let io = |op: &str| v["blkio_stats"]["io_service_bytes_recursive"].as_array().into_iter().flatten().filter(|x| x["op"] == op).map(|x| x["value"].as_u64().unwrap_or(0)).sum::<u64>();
                    json!({"ID": c.short_id(), "Container": c.short_id(), "Name": c.name, "CPUPerc": format!("{cpu:.2}%"), "MemUsage": format!("{} / {}", term::size_bin(mem), term::size_bin(lim)),
                        "MemPerc": format!("{:.2}%", if lim > 0 { mem as f64 / lim as f64 * 100.0 } else { 0.0 }), "NetIO": format!("{} / {}", term::size(sum("rx_bytes")), term::size(sum("tx_bytes"))),
                        "BlockIO": format!("{} / {}", term::size(io("read")), term::size(io("write"))), "PIDs": v["pids_stats"]["current"].as_u64().unwrap_or(0).to_string()})
                })
                .collect();
            if live {
                print!("\x1b[H\x1b[2J");
            }
            if term::json() {
                println!("{}", serde_json::to_string(&rows)?);
            } else if let Some(f) = &format {
                formatted(f, rows.into_iter())?;
            } else {
                let cols = ["ID", "Name", "CPUPerc", "MemUsage", "MemPerc", "NetIO", "BlockIO", "PIDs"];
                term::table(&["CONTAINER ID", "NAME", "CPU %", "MEM USAGE / LIMIT", "MEM %", "NET I/O", "BLOCK I/O", "PIDS"], &rows.iter().map(|r| cols.iter().map(|k| r[*k].as_str().unwrap_or_default().to_string()).collect()).collect::<Vec<_>>());
            }
            if once {
                return Ok(0);
            }
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(if round == 1 { 500 } else { 1000 }));
    }
}

fn split_cp(s: &str) -> Option<(&str, &str)> {
    // `./a:b` and `/a:b` are local paths.
    if s.starts_with(['/', '.']) { None } else { s.split_once(':') }
}
fn cp(e: &Engine, src: &str, dst: &str, archive: bool) -> Result<i32> {
    match (split_cp(src), split_cp(dst)) {
        (Some((c, p)), None) => {
            if dst == "-" {
                e.copy_out(c, p, std::io::BufWriter::new(std::io::stdout().lock()))?;
                return Ok(0);
            }
            let st = e.path_stat(c, p)?;
            let is_dir = st["mode"].as_u64().unwrap_or(0) & (1 << 31) != 0;
            let d = Path::new(dst);
            let into = d.is_dir();
            if dst.ends_with('/') && !into {
                return Err(Error::Invalid(format!("destination directory {dst:?} does not exist")));
            }
            // Unpack next to the destination, then move into place under the new name.
            let parent = if into { d } else { d.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")) };
            let tmp = parent.join(format!(".kanguro-cp-{}", kanguro_image::fsutil::random_hex(4)));
            std::fs::create_dir(&tmp).map_err(|x| Error::Invalid(format!("cannot write to {}: {x}", parent.display())))?;
            let r = (|| -> Result<()> {
                let (rd, wr) = std::io::pipe()?;
                let (e2, c2, p2) = (e.clone(), c.to_string(), p.to_string());
                let t = std::thread::spawn(move || e2.copy_out(&c2, &p2, std::io::BufWriter::new(wr)));
                let o = kanguro_image::layer::ExtractOpts { whiteouts: kanguro_image::layer::Whiteouts::Keep, chown: archive, allow_devices: false, owner: if archive { None } else { Some((nix::unistd::getuid().as_raw(), nix::unistd::getgid().as_raw())) } };
                let x = kanguro_image::layer::extract(rd, &tmp, &o);
                t.join().map_err(|_| Error::Other("copy failed".into()))??;
                x?;
                if p.ends_with("/.") {
                    std::fs::create_dir_all(d)?;
                    for f in std::fs::read_dir(&tmp)?.flatten() {
                        move_over(&f.path(), &d.join(f.file_name()))?;
                    }
                } else {
                    let f = std::fs::read_dir(&tmp)?.flatten().next().ok_or_else(|| Error::Other("nothing was copied".into()))?;
                    move_over(&f.path(), &if into { d.join(f.file_name()) } else { d.to_path_buf() })?;
                }
                Ok(())
            })();
            let _ = std::fs::remove_dir_all(&tmp);
            r?;
            term::ok(tr!("Copied {} to {}", if is_dir { "folder" } else { "file" }, dst));
            Ok(0)
        }
        (None, Some((c, p))) => {
            if src == "-" {
                e.copy_in(c, p, std::io::stdin().lock(), archive)?;
                return Ok(0);
            }
            let s = Path::new(src);
            let base = s.canonicalize().map_err(|x| Error::NotFound(format!("{src}: {x}")))?;
            // Destination: an existing directory receives the source by name;
            // otherwise its parent does, with the new name.
            let (dir, name) = match e.path_stat(c, &format!("{}/.", p.trim_end_matches('/'))) {
                Ok(_) if src.ends_with("/.") => (p.to_string(), std::path::PathBuf::from("")),
                Ok(_) => (p.to_string(), base.file_name().map(Into::into).unwrap_or_default()),
                Err(_) if p.ends_with('/') && !base.is_dir() => return Err(Error::NotFound(format!("destination directory {p} does not exist in the container"))),
                Err(_) => {
                    let q = kanguro_image::fsutil::clean_abs(p);
                    (q.parent().unwrap_or(Path::new("/")).display().to_string(), q.file_name().map(Into::into).unwrap_or_default())
                }
            };
            let (rd, wr) = std::io::pipe()?;
            let t = std::thread::spawn(move || kanguro_runtime::cp::pack_local(&base, &name, std::io::BufWriter::new(wr)));
            let r = e.copy_in(c, &dir, rd, archive);
            t.join().map_err(|_| Error::Other("copy failed".into()))?.or_else(|x| if r.is_err() { Ok(()) } else { Err(x) })?;
            r?;
            term::ok(tr!("Copied {} to {}", src, dst));
            Ok(0)
        }
        (Some(_), Some(_)) => Err(Error::Invalid("copying between containers is not supported".into())),
        (None, None) => Err(Error::Invalid("must specify at least one container source: container:path".into())),
    }
}
/// Replace files, merge directories.
fn move_over(a: &Path, b: &Path) -> Result<()> {
    if a.is_dir() && b.is_dir() {
        for f in std::fs::read_dir(a)?.flatten() {
            move_over(&f.path(), &b.join(f.file_name()))?;
        }
        return Ok(());
    }
    std::fs::rename(a, b).map_err(|e| Error::Other(format!("{}: {e}", b.display())))
}

fn events(e: &Engine, filter: &[String], since: Option<chrono::DateTime<chrono::Utc>>, until: Option<chrono::DateTime<chrono::Utc>>, format: Option<String>) -> Result<i32> {
    let f = parse_filters(filter)?;
    let mut t = kanguro_runtime::events::Tail::new(&e.paths, since.is_some());
    loop {
        for v in t.poll()? {
            let at = v["timeNano"].as_i64().unwrap_or(0);
            if since.is_some_and(|s| at < s.timestamp_nanos_opt().unwrap_or(0)) || !kanguro_runtime::events::matches(&v, &f) {
                continue;
            }
            if until.is_some_and(|u| at > u.timestamp_nanos_opt().unwrap_or(i64::MAX)) {
                return Ok(0);
            }
            match format.as_deref() {
                Some("json") => println!("{v}"),
                Some(f) => println!("{}", tmpl::render(f, &v).map_err(Error::Invalid)?),
                None if term::json() => println!("{v}"),
                None => {
                    let ts = chrono::DateTime::from_timestamp_nanos(at).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                    let a: Vec<String> = v["Actor"]["Attributes"].as_object().into_iter().flatten().filter(|(k, _)| !k.contains('.')).map(|(k, x)| format!("{k}={}", x.as_str().unwrap_or(""))).collect();
                    println!("{} {} {} {} ({})", term::dim(&ts), v["Type"].as_str().unwrap_or(""), term::bold(v["Action"].as_str().unwrap_or("")), &v["Actor"]["ID"].as_str().unwrap_or("").chars().take(12).collect::<String>(), a.join(", "));
                }
            }
        }
        if until.is_some_and(|u| chrono::Utc::now() > u) {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
