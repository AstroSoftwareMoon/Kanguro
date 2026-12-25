//! `kanguro update`: newer images, with a way back.

use crate::{images, open, term};
use kanguro_image::{ContainerConfig, Reference};
use kanguro_migrate::switch::{listening, verify};
use kanguro_runtime::{Container, CreateBody, Engine, Error, NetworkingConfig, Result};
use serde_json::json;

/// What the user chose, without the defaults taken from the old image: the new
/// image brings its own.
fn own_config(c: &Container, old: &ContainerConfig) -> ContainerConfig {
    let mut n = c.config.clone();
    n.env.retain(|e| !old.env.contains(e));
    n.labels.retain(|k, v| old.labels.get(k) != Some(v));
    n.exposed_ports.retain(|k, _| !old.exposed_ports.contains_key(k));
    if n.entrypoint == old.entrypoint {
        n.entrypoint = None;
        if n.cmd == old.cmd {
            n.cmd = None;
        }
    }
    if n.user == old.user {
        n.user.clear();
    }
    if n.working_dir == old.working_dir {
        n.working_dir.clear();
    }
    if n.healthcheck == old.healthcheck {
        n.healthcheck = None;
    }
    if n.stop_signal == old.stop_signal {
        n.stop_signal = None;
    }
    if n.hostname == c.short_id() {
        n.hostname.clear();
    }
    n
}

pub fn run(names: &[String], check: bool, patience: u64) -> Result<i32> {
    let e = open()?;
    let list: Vec<Container> = e
        .containers()?
        .into_iter()
        .filter(|c| {
            names.is_empty()
                || names
                    .iter()
                    .any(|n| *n == c.name || c.id.starts_with(n.as_str()) || c.config.labels.get("com.docker.compose.project") == Some(n))
        })
        .filter(|c| c.config.labels.get("Service").is_none_or(|s| s != "Pterodactyl"))
        .collect();
    if let Some(n) = names.iter().find(|n| {
        !list.iter().any(|c| c.name == **n || c.id.starts_with(n.as_str()) || c.config.labels.get("com.docker.compose.project") == Some(*n))
    }) {
        return Err(Error::NotFound(format!("No such container or project: {n}")));
    }
    let mut seen = std::collections::BTreeMap::new();
    let (mut out, mut code) = (Vec::new(), 0);
    for c in &list {
        let r = match Reference::parse(&c.config.image) {
            Ok(r) if r.digest.is_none() && !c.config.image.starts_with("sha256:") => r,
            _ => {
                out.push(json!({"container": c.name, "result": "pinned"}));
                term::note(tr!("{}: its image is fixed to an exact version, skipped", c.name));
                continue;
            }
        };
        let key = r.to_string();
        if !seen.contains_key(&key) {
            let res = if check {
                crate::block_on(async {
                    let cl = kanguro_image::registry::Client::new(kanguro_image::creds::lookup(&r.registry))?;
                    let d = cl.manifest(&r, &r.target()).await?.2;
                    let have = e.store.resolve(&key)?.repo_digests;
                    Ok(!have.contains(&format!("{}@{d}", r.name())))
                })
            } else {
                images::pull(&e, &c.config.image, None).map(|_| false)
            };
            seen.insert(key.clone(), res.map_err(|x| x.to_string()));
        }
        let newer = match &seen[&key] {
            Ok(n) => *n || e.store.resolve(&key).is_ok_and(|i| Some(&i.id) != c.image_id.as_ref()),
            Err(x) => {
                // Local images are not in any registry: not a failure.
                term::note(format!("{}: {x}", c.name));
                out.push(json!({"container": c.name, "result": "unavailable", "error": x}));
                continue;
            }
        };
        if !newer {
            out.push(json!({"container": c.name, "result": "current"}));
            if !term::json() {
                term::ok(tr!("{} is up to date", c.name));
            }
            continue;
        }
        if check {
            out.push(json!({"container": c.name, "result": "available"}));
            if !term::json() {
                println!("{} {}", term::brand("↑"), tr!("{}: there is a newer {}", c.name, c.config.image));
            }
            continue;
        }
        match replace(&e, c, patience) {
            Ok(()) => {
                out.push(json!({"container": c.name, "result": "updated"}));
                if !term::json() {
                    term::ok(tr!("{} updated", c.name));
                }
            }
            Err(x) => {
                code = 1;
                out.push(json!({"container": c.name, "result": "reverted", "error": x.to_string()}));
                term::warn(tr!("{} did not work with the new image and is back on the previous one: {}", c.name, x));
            }
        }
    }
    if term::json() {
        println!("{}", serde_json::to_string_pretty(&out)?);
    }
    Ok(code)
}

/// Swap a container for one with the new image; undo it if it does not answer.
fn replace(e: &Engine, c: &Container, patience: u64) -> Result<()> {
    let old_cfg = c.image_id.as_ref().and_then(|i| e.store.config(i).ok()).map(|x| x.config).unwrap_or_default();
    let st = e.state(&c.id);
    let running = st.status.is_up();
    let before = if running { listening(st.pid) } else { Default::default() };
    let mut host = c.host_config.clone();
    // Volumes the image created are kept under the same name.
    let have: Vec<String> = host
        .binds
        .iter()
        .flatten()
        .filter_map(|b| kanguro_compose::service::split_volume(b))
        .map(|v| v.1)
        .chain(host.mounts.iter().flatten().map(|m| m.target.clone()))
        .collect();
    for m in c.mounts.iter().filter(|m| m.typ == "volume" && !have.contains(&m.destination)) {
        host.binds.get_or_insert_default().push(format!("{}:{}", m.name, m.destination));
    }
    let mut cfg = own_config(c, &old_cfg);
    cfg.volumes.clear();
    let body = CreateBody {
        config: cfg,
        host_config: host,
        networking_config: NetworkingConfig { endpoints_config: c.networks.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect() },
    };
    let spare = format!("{}_before_update", c.name);
    e.rename(&c.id, &spare)?;
    let mut new = None;
    let r = (|| {
        let id = e.create(Some(&c.name), body)?.id;
        new = Some(id.clone());
        if !running {
            return Ok(());
        }
        match e.stop(&c.id, None, None) {
            Ok(_) | Err(Error::NotModified(_)) => {}
            Err(x) => return Err(x),
        }
        e.start(&id)?;
        verify(e, &id, &c.name, &before, patience)
    })();
    match r {
        // The previous image stays until `kanguro image prune`.
        Ok(()) => e.remove(&c.id, true, false),
        Err(x) => {
            if let Some(n) = new {
                let _ = e.remove(&n, true, false);
            }
            e.rename(&c.id, &c.name)?;
            if running {
                e.start(&c.id)?;
            }
            Err(x)
        }
    }
}
