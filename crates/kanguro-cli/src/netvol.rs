//! Networks, volumes and whole-system commands.

use crate::containers::{each, formatted, parse_filters};
use crate::{open, term, tmpl};
use kanguro_net::{CreateNetwork, Ipam, IpamConfig};
use kanguro_runtime::{EndpointIpam, EndpointSettings, Engine, Error, Result, Status, StrMap, events};
use serde_json::{Value, json};

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// Manage networks
    Network {
        #[command(subcommand)]
        cmd: Net,
    },
    /// Manage volumes
    Volume {
        #[command(subcommand)]
        cmd: Vol,
    },
    /// Manage containers
    Container {
        #[command(subcommand)]
        cmd: Ctr,
    },
    /// Disk usage and cleanup
    System {
        #[command(subcommand)]
        cmd: Sys,
    },
    /// Show information about this installation
    Info {
        #[arg(short, long)]
        format: Option<String>,
    },
    /// Show the version
    Version {
        #[arg(short, long)]
        format: Option<String>,
    },
}
#[derive(clap::Subcommand)]
pub enum Net {
    /// List networks
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
        #[arg(short, long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
    /// Create a network
    Create {
        #[arg(short, long, default_value = "bridge")]
        driver: String,
        #[arg(long)]
        subnet: Vec<String>,
        #[arg(long)]
        gateway: Vec<String>,
        #[arg(long)]
        ip_range: Vec<String>,
        #[arg(long)]
        ipv6: bool,
        /// No access to the outside
        #[arg(long)]
        internal: bool,
        #[arg(long)]
        attachable: bool,
        #[arg(short, long)]
        opt: Vec<String>,
        #[arg(long)]
        label: Vec<String>,
        name: String,
    },
    /// Remove networks
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        networks: Vec<String>,
    },
    /// Show details
    Inspect {
        #[arg(short, long)]
        format: Option<String>,
        #[arg(required = true)]
        networks: Vec<String>,
    },
    /// Connect a container to a network
    Connect {
        #[arg(long)]
        alias: Vec<String>,
        #[arg(long)]
        ip: Option<String>,
        #[arg(long)]
        ip6: Option<String>,
        network: String,
        container: String,
    },
    /// Disconnect a container from a network
    Disconnect {
        #[arg(short, long)]
        force: bool,
        network: String,
        container: String,
    },
    /// Remove unused networks
    Prune {
        #[arg(short, long)]
        force: bool,
    },
}
#[derive(clap::Subcommand)]
pub enum Vol {
    /// List volumes
    #[command(visible_alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
        #[arg(short, long)]
        filter: Vec<String>,
        #[arg(long)]
        format: Option<String>,
    },
    /// Create a volume
    Create {
        #[arg(short, long, default_value = "local")]
        driver: String,
        /// Options such as type=nfs, o=addr=..., device=...
        #[arg(short, long)]
        opt: Vec<String>,
        #[arg(long)]
        label: Vec<String>,
        name: Option<String>,
    },
    /// Remove volumes
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(short, long)]
        force: bool,
        #[arg(required = true)]
        volumes: Vec<String>,
    },
    /// Show details
    Inspect {
        #[arg(short, long)]
        format: Option<String>,
        #[arg(required = true)]
        volumes: Vec<String>,
    },
    /// Remove unused anonymous volumes
    Prune {
        /// Named volumes too
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        force: bool,
    },
}
#[derive(clap::Subcommand)]
pub enum Ctr {
    /// Remove stopped containers
    Prune {
        #[arg(short, long)]
        force: bool,
    },
    #[command(flatten)]
    Other(Box<crate::containers::Cmd>),
}
#[derive(clap::Subcommand)]
pub enum Sys {
    /// Show disk usage
    Df,
    /// Remove unused data. Volumes are kept unless --volumes is given
    Prune {
        #[arg(short, long)]
        all: bool,
        #[arg(long)]
        volumes: bool,
        #[arg(short, long)]
        force: bool,
    },
    /// Show information about this installation
    Info {
        #[arg(short, long)]
        format: Option<String>,
    },
}

fn map(l: &[String]) -> StrMap {
    l.iter().map(|s| s.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((s.clone(), String::new()))).collect()
}
fn show(v: Vec<Value>, format: Option<String>) -> Result<i32> {
    match format {
        Some(f) if f != "json" => formatted(&f, v.into_iter()),
        _ => {
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(0)
        }
    }
}

pub fn prune_containers(e: &Engine) -> Result<(Vec<String>, u64)> {
    let (mut v, mut n) = (Vec::new(), 0);
    for c in e.containers()? {
        if matches!(e.state(&c.id).status, Status::Exited | Status::Created | Status::Dead) {
            n += kanguro_image::fsutil::dir_size(&e.paths.container(&c.id));
            e.remove(&c.id, false, false)?;
            v.push(c.id);
        }
    }
    Ok((v, n))
}
pub fn prune_networks(e: &Engine) -> Result<Vec<String>> {
    let used: Vec<String> = e.containers()?.into_iter().flat_map(|c| c.networks.into_keys()).collect();
    let mut v = Vec::new();
    for n in e.nets.list()? {
        if n.is_bridge() && n.name != "bridge" && !used.contains(&n.name) && e.nets.state(&n.id).endpoints.is_empty() {
            e.nets.remove(&n.id)?;
            v.push(n.name);
        }
    }
    Ok(v)
}
pub fn prune_volumes(e: &Engine, all: bool) -> Result<(Vec<String>, u64)> {
    let (mut v, mut n) = (Vec::new(), 0);
    for x in e.volumes.list()? {
        if (all || x.is_anonymous()) && e.volume_users(&x.name).is_empty() {
            n += kanguro_image::fsutil::dir_size(&e.volumes.data(&x.name));
            e.remove_volume(&x.name, false)?;
            v.push(x.name);
        }
    }
    Ok((v, n))
}

pub fn run(c: Cmd) -> Result<i32> {
    match c {
        Cmd::Version { format } => {
            let v = kanguro_runtime::inspect::version();
            match format {
                Some(f) if f != "json" => println!("{}", tmpl::render(&f, &json!({"Client": v, "Server": v})).map_err(Error::Invalid)?),
                None if !term::json() => println!(
                    "{} {}\n {} {} · API {} · {}/{} · kernel {}",
                    term::brand("Kanguro"),
                    env!("CARGO_PKG_VERSION"),
                    tr!("Your apps, in a pouch."),
                    v["GitCommit"].as_str().unwrap_or(""),
                    v["ApiVersion"].as_str().unwrap_or(""),
                    v["Os"].as_str().unwrap_or(""),
                    v["Arch"].as_str().unwrap_or(""),
                    v["KernelVersion"].as_str().unwrap_or("")
                ),
                _ => println!("{}", serde_json::to_string_pretty(&v)?),
            }
            Ok(0)
        }
        Cmd::Info { format } | Cmd::System { cmd: Sys::Info { format } } => {
            let v = kanguro_runtime::inspect::info(&open()?)?;
            match format {
                Some(f) if f != "json" => println!("{}", tmpl::render(&f, &v).map_err(Error::Invalid)?),
                None if !term::json() => {
                    println!("{} {}", term::brand("Kanguro"), env!("CARGO_PKG_VERSION"));
                    for (t, k) in [
                        ("Containers", "Containers"),
                        ("  running", "ContainersRunning"),
                        ("  paused", "ContainersPaused"),
                        ("  stopped", "ContainersStopped"),
                        ("Images", "Images"),
                        ("Storage", "Driver"),
                        ("Data folder", "DockerRootDir"),
                        ("Cgroups", "CgroupVersion"),
                        ("Kernel", "KernelVersion"),
                        ("System", "OperatingSystem"),
                        ("Architecture", "Architecture"),
                        ("CPUs", "NCPU"),
                    ] {
                        println!("{:<14} {}", crate::i18n::t(t), tmpl::show(&v[k]));
                    }
                    println!("{:<14} {}", tr!("Memory"), term::size_bin(v["MemTotal"].as_u64().unwrap_or(0)));
                    println!(
                        "{:<14} {}",
                        tr!("Security"),
                        v["SecurityOptions"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")
                    );
                    v["Warnings"].as_array().into_iter().flatten().filter_map(|w| w.as_str()).for_each(term::warn);
                }
                _ => println!("{}", serde_json::to_string_pretty(&v)?),
            }
            Ok(0)
        }
        Cmd::Network { cmd } => network(cmd),
        Cmd::Volume { cmd } => volume(cmd),
        Cmd::Container { cmd: Ctr::Other(c) } => crate::containers::run(*c),
        Cmd::Container { cmd: Ctr::Prune { force } } => {
            if !force && !term::confirm(&tr!("Remove all stopped containers?")) {
                return Ok(1);
            }
            let (v, n) = prune_containers(&open()?)?;
            v.iter().for_each(|x| println!("{x}"));
            println!("Total reclaimed space: {}", term::size(n));
            Ok(0)
        }
        Cmd::System { cmd: Sys::Df } => {
            let v = kanguro_runtime::inspect::disk_usage(&open()?)?;
            if term::json() {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(0);
            }
            let sum = |k: &str, f: &str| v[k].as_array().into_iter().flatten().map(|x| x[f].as_u64().unwrap_or(0)).sum::<u64>();
            let n = |k: &str| v[k].as_array().map_or(0, Vec::len).to_string();
            let vols: u64 = v["Volumes"].as_array().into_iter().flatten().map(|x| x["UsageData"]["Size"].as_u64().unwrap_or(0)).sum();
            term::table(
                &["TYPE", "TOTAL", "SIZE"],
                &[
                    vec![tr!("Images"), n("Images"), term::size(v["LayersSize"].as_u64().unwrap_or(0))],
                    vec![tr!("Containers"), n("Containers"), term::size(sum("Containers", "SizeRw"))],
                    vec![tr!("Volumes"), n("Volumes"), term::size(vols)],
                ],
            );
            Ok(0)
        }
        Cmd::System { cmd: Sys::Prune { all, volumes, force } } => {
            let q = if volumes {
                tr!("Remove stopped containers, unused networks and images, and unused ANONYMOUS VOLUMES?")
            } else {
                tr!("Remove stopped containers, unused networks and unused images? Volumes are kept.")
            };
            if !force && !term::confirm(&q) {
                return Ok(1);
            }
            let e = open()?;
            let (c, mut n) = prune_containers(&e)?;
            let nets = prune_networks(&e)?;
            if volumes {
                n += prune_volumes(&e, false)?.1;
            }
            let (i, m) = crate::images::prune(&e, all)?;
            if all {
                n += kanguro_build::prune_cache(&e)?;
            }
            term::ok(tr!("Removed {} containers, {} networks and {} image items", c.len(), nets.len(), i.len()));
            println!("Total reclaimed space: {}", term::size(n + m));
            Ok(0)
        }
    }
}

fn network(c: Net) -> Result<i32> {
    let e = open()?;
    match c {
        Net::Ls { quiet, filter, format } => {
            let f = parse_filters(&filter)?;
            let l: Vec<_> = e
                .nets
                .list()?
                .into_iter()
                .filter(|n| {
                    f.iter().all(|(k, v)| match k.as_str() {
                        "name" => n.name.contains(v),
                        "id" => n.id.starts_with(v),
                        "driver" => n.driver == *v,
                        "label" => v.split_once('=').map_or(n.labels.contains_key(v), |(a, b)| n.labels.get(a).is_some_and(|x| x == b)),
                        _ => true,
                    })
                })
                .collect();
            if quiet {
                l.iter().for_each(|n| println!("{}", &n.id[..12]));
                return Ok(0);
            }
            if term::json() && format.is_none() {
                return show(l.iter().map(|n| e.network_json(n, false)).collect(), None);
            }
            let row = |n: &kanguro_net::Network| json!({"ID": &n.id[..12], "Name": n.name, "Driver": n.driver, "Scope": "local", "IPv6": n.enable_ipv6, "Internal": n.internal, "Subnet": n.v4().map(|v| v.0.to_string()).unwrap_or_default()});
            if let Some(f) = format {
                return formatted(&f, l.iter().map(row));
            }
            term::table(
                &["NETWORK ID", "NAME", "DRIVER", "SCOPE", "SUBNET"],
                &l.iter()
                    .map(row)
                    .map(|r| ["ID", "Name", "Driver", "Scope", "Subnet"].iter().map(|k| r[*k].as_str().unwrap_or("").to_string()).collect())
                    .collect::<Vec<_>>(),
            );
            Ok(0)
        }
        Net::Create { driver, subnet, gateway, ip_range, ipv6, internal, attachable, opt, label, name } => {
            let fam = |s: &str| s.contains(':');
            let config = subnet
                .iter()
                .map(|s| IpamConfig {
                    subnet: s.clone(),
                    gateway: gateway.iter().find(|g| fam(g) == fam(s)).cloned().unwrap_or_default(),
                    ip_range: ip_range.iter().find(|g| fam(g) == fam(s)).cloned().unwrap_or_default(),
                    ..Default::default()
                })
                .collect();
            let n = e.nets.create(CreateNetwork {
                name,
                driver,
                enable_ipv6: ipv6,
                internal,
                attachable,
                ipam: Ipam { config, ..Default::default() },
                options: map(&opt),
                labels: map(&label),
            })?;
            events::emit(&e.paths, "network", "create", &n.id, [("name".to_string(), n.name)].into());
            println!("{}", n.id);
            Ok(0)
        }
        Net::Rm { force, networks } => each(&networks, |n| {
            match e.nets.remove(n) {
                Err(Error::NotFound(_)) if force => {}
                r => events::emit(&e.paths, "network", "destroy", &r?.id, [("name".to_string(), n.to_string())].into()),
            }
            println!("{n}");
            Ok(())
        }),
        Net::Inspect { format, networks } => {
            show(networks.iter().map(|n| Ok(e.network_json(&e.nets.get(n)?, true))).collect::<Result<_>>()?, format)
        }
        Net::Connect { alias, ip, ip6, network, container } => {
            let i = EndpointIpam { ipv4_address: ip.unwrap_or_default(), ipv6_address: ip6.unwrap_or_default(), ..Default::default() };
            e.connect_network(
                &network,
                &container,
                EndpointSettings {
                    aliases: Some(alias).filter(|a| !a.is_empty()),
                    ipam_config: Some(i).filter(|i| *i != EndpointIpam::default()),
                    ..Default::default()
                },
            )?;
            Ok(0)
        }
        Net::Disconnect { force, network, container } => match e.disconnect_network(&network, &container) {
            Err(_) if force => Ok(0),
            r => r.map(|_| 0),
        },
        Net::Prune { force } => {
            if !force && !term::confirm(&tr!("Remove all networks no container uses?")) {
                return Ok(1);
            }
            prune_networks(&e)?.iter().for_each(|n| println!("{n}"));
            Ok(0)
        }
    }
}

fn volume(c: Vol) -> Result<i32> {
    let e = open()?;
    match c {
        Vol::Ls { quiet, filter, format } => {
            let f = parse_filters(&filter)?;
            let l: Vec<_> = e
                .volumes
                .list()?
                .into_iter()
                .filter(|v| {
                    f.iter().all(|(k, x)| match k.as_str() {
                        "name" => v.name.contains(x),
                        "driver" => v.driver == *x,
                        "dangling" => e.volume_users(&v.name).is_empty() == (x == "true"),
                        "label" => v
                            .labels
                            .as_ref()
                            .is_some_and(|l| x.split_once('=').map_or(l.contains_key(x), |(a, b)| l.get(a).is_some_and(|y| y == b))),
                        _ => true,
                    })
                })
                .collect();
            if quiet {
                l.iter().for_each(|v| println!("{}", v.name));
                return Ok(0);
            }
            if term::json() && format.is_none() {
                return show(l.iter().map(|v| json!(v)).collect(), None);
            }
            if let Some(f) = format {
                return formatted(&f, l.iter().map(|v| json!(v)));
            }
            term::table(
                &["DRIVER", "VOLUME NAME", "USED BY"],
                &l.iter().map(|v| vec![v.driver.clone(), v.name.clone(), e.volume_users(&v.name).join(", ")]).collect::<Vec<_>>(),
            );
            Ok(0)
        }
        Vol::Create { driver, opt, label, name } => {
            let v = e.volumes.create(name.as_deref().unwrap_or(""), &driver, map(&opt), map(&label))?;
            events::emit(&e.paths, "volume", "create", &v.name, StrMap::new());
            println!("{}", v.name);
            Ok(0)
        }
        Vol::Rm { force, volumes } => each(&volumes, |v| {
            e.remove_volume(v, force)?;
            println!("{v}");
            Ok(())
        }),
        Vol::Inspect { format, volumes } => show(volumes.iter().map(|v| Ok(json!(e.volumes.get(v)?))).collect::<Result<_>>()?, format),
        Vol::Prune { all, force } => {
            let q = if all {
                tr!("Delete EVERY volume no container uses, with its data?")
            } else {
                tr!("Delete anonymous volumes no container uses, with their data?")
            };
            if !force && !term::confirm(&q) {
                return Ok(1);
            }
            let (v, n) = prune_volumes(&e, all)?;
            v.iter().for_each(|x| println!("{x}"));
            println!("Total reclaimed space: {}", term::size(n));
            Ok(0)
        }
    }
}
