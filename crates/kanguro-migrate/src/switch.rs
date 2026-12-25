//! Carrying out the plan, undoing it, and cleaning up.

use crate::copy::mirror;
use crate::docker::Docker;
use crate::plan::{Group, Item, L_PROJECT, Plan, Vol, Wings};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{FileLock, read_json, write_json};
use kanguro_image::{Error, NoProgress, Reference, Result};
use kanguro_net::{CreateNetwork, Ipam};
use kanguro_runtime::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// A message for people: the English text is the key of its translation.
pub struct Msg {
    pub key: &'static str,
    pub args: Vec<String>,
}
impl std::fmt::Display for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut a = self.args.iter();
        for (n, p) in self.key.split("{}").enumerate() {
            if n > 0 {
                f.write_str(a.next().map(String::as_str).unwrap_or_default())?;
            }
            f.write_str(p)?;
        }
        Ok(())
    }
}
macro_rules! msg {
    ($k:literal $(, $a:expr)* $(,)?) => { $crate::switch::Msg { key: $k, args: vec![$($a.to_string()),*] } };
}
pub(crate) use msg;

pub trait Ui: Send + Sync {
    fn info(&self, m: Msg);
    fn warn(&self, m: Msg);
    fn done(&self, m: Msg);
    /// Bytes copied so far for the current task.
    fn bytes(&self, _task: &str, _done: u64, _total: u64) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Still running in Docker.
    Pending,
    /// Being moved: neither side may be assumed to be right.
    Moving,
    /// Running in Kanguro and verified.
    Done,
    /// Something went wrong and Docker has it again.
    Returned,
    /// Taken back by `rollback`.
    RolledBack,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub group: Group,
    pub phase: Phase,
    pub error: Option<String>,
    /// Docker id -> Kanguro id.
    pub created: BTreeMap<String, String>,
    pub downtime_ms: u64,
    pub finished: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Journal {
    pub started: String,
    pub docker_socket: PathBuf,
    pub entries: Vec<Entry>,
    pub volumes: BTreeMap<String, Vol>,
    /// When each volume was first copied (unix seconds).
    pub copied_at: BTreeMap<String, u64>,
    pub networks: Vec<String>,
    pub wings: Option<WingsEntry>,
    pub notes: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WingsEntry {
    pub wings: Wings,
    pub phase: Phase,
    /// Servers that were running.
    pub running: Vec<String>,
    pub error: Option<String>,
    pub finished: Option<String>,
}

pub fn dir(e: &Engine) -> PathBuf {
    e.paths.root.join("switch")
}
impl Journal {
    pub fn load(e: &Engine) -> Option<Self> {
        read_json(&dir(e).join("journal.json")).ok()
    }
    /// Durable before returning: later steps rely on it after a power cut.
    pub fn save(&self, e: &Engine) -> Result<()> {
        std::fs::create_dir_all(dir(e))?;
        write_json(&dir(e).join("journal.json"), self)?;
        // The rename itself must reach the disk too.
        std::fs::File::open(dir(e))?.sync_all().ctx("saving the switch journal")
    }
    pub fn docker(&self) -> Docker {
        Docker { socket: self.docker_socket.clone() }
    }
    fn entry(&mut self, name: &str) -> &mut Entry {
        self.entries.iter_mut().rev().find(|e| e.group.name == name).expect("entry was added before use")
    }
}

#[derive(Clone, Default)]
pub struct Options {
    /// Full hash comparison of every volume after the final copy.
    pub verify: bool,
    /// Seconds to wait for a service to answer.
    pub patience: u64,
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub moved: Vec<(String, u64)>,
    pub failed: Vec<(String, String)>,
}

fn now() -> String {
    kanguro_image::fsutil::now()
}
fn lock(e: &Engine) -> Result<FileLock> {
    std::fs::create_dir_all(dir(e))?;
    FileLock::try_exclusive(&dir(e).join("lock"))?.ok_or_else(|| Error::Conflict("another `kanguro switch` is running".into()))
}

// ---------------------------------------------------------------------------
// Forward
// ---------------------------------------------------------------------------

pub fn run(e: &Engine, d: &Docker, plan: &Plan, o: &Options, ui: &dyn Ui) -> Result<Outcome> {
    let _l = lock(e)?;
    let mut j = Journal::load(e).unwrap_or_default();
    if j.started.is_empty() {
        j.started = now();
    }
    j.docker_socket = d.socket.clone();
    settle(e, d, &mut j, ui)?;
    let mut out = Outcome::default();
    if plan.needed() + (512 << 20) > plan.free_bytes {
        return Err(Error::Other(format!(
            "not enough space: about {} MB are needed in {} and {} MB are free. Free some space, or move fewer services with --only",
            plan.needed() >> 20,
            e.paths.root.display(),
            plan.free_bytes >> 20
        )));
    }
    for g in &plan.groups {
        j.entries.retain(|x| x.group.name != g.name);
        j.entries.push(Entry {
            group: g.clone(),
            phase: Phase::Pending,
            error: None,
            created: BTreeMap::new(),
            downtime_ms: 0,
            finished: None,
        });
    }
    j.volumes.extend(plan.volumes.clone());
    for (p, f) in &plan.missing_compose {
        j.notes
            .push(format!("the Compose files of {p} were not found ({})", if f.is_empty() { "not recorded".into() } else { f.join(", ") }));
    }
    j.save(e)?;

    // Everything that can be done while Docker keeps serving.
    let mut ready = Vec::new();
    for g in &plan.groups {
        match prepare(e, d, plan, &mut j, g, ui) {
            Ok(()) => ready.push(g),
            Err(x) => {
                ui.warn(msg!("{}: {}. It stays in Docker, untouched", g.name, x));
                let en = j.entry(&g.name);
                (en.phase, en.error) = (Phase::Returned, Some(x.to_string()));
                j.save(e)?;
                out.failed.push((g.name.clone(), x.to_string()));
            }
        }
    }
    for g in ready {
        match move_group(e, d, plan, &mut j, g, o, ui) {
            Ok(ms) => {
                ui.done(msg!("{} moved ({} s without service)", g.name, format!("{}.{}", ms / 1000, ms % 1000 / 100)));
                out.moved.push((g.name.clone(), ms));
            }
            Err(x) => {
                ui.warn(msg!("{}: {}. Returning it to Docker", g.name, x));
                give_back(e, d, &mut j, &g.name, Phase::Returned, Some(x.to_string()), ui)?;
                out.failed.push((g.name.clone(), x.to_string()));
            }
        }
    }
    if let Some(w) = &plan.wings {
        match crate::wings::to_kanguro(e, d, plan, &mut j, w, o.patience, ui) {
            Ok(ms) => out.moved.push(("pterodactyl".into(), ms)),
            Err(x) => {
                ui.warn(msg!("Pterodactyl: {}. Wings goes back to Docker", x));
                crate::wings::to_docker(e, &mut j, Phase::Returned, ui)?;
                if let Some(w) = &mut j.wings {
                    w.error = Some(x.to_string());
                }
                j.save(e)?;
                out.failed.push(("pterodactyl".into(), x.to_string()));
            }
        }
    }
    report(e, &j, plan)?;
    Ok(out)
}

/// Images, networks and a first copy of the volumes.
/// Anonymous volumes have names of 64 characters.
fn short_volume(n: &str) -> String {
    if n.len() == 64 && n.bytes().all(|b| b.is_ascii_hexdigit()) { n[..12].into() } else { n.into() }
}

fn prepare(e: &Engine, d: &Docker, plan: &Plan, j: &mut Journal, g: &Group, ui: &dyn Ui) -> Result<()> {
    for i in &g.items {
        image(e, d, i, ui)?;
    }
    let vols: BTreeSet<&String> = g.items.iter().flat_map(|i| &i.volumes).collect();
    for v in vols {
        let v = &plan.volumes[v];
        define_volume(e, v)?;
        if v.options.contains_key("device") || v.bytes == 0 || plan.reflinks {
            continue; // cloning is instantaneous: one consistent pass is enough
        }
        let t0 = SystemTime::now();
        let shown = short_volume(&v.name);
        ui.info(msg!("Copying volume {} while Docker keeps running", shown));
        let done = std::sync::atomic::AtomicU64::new(0);
        mirror(Path::new(&v.path), &e.volumes.data(&v.name), None, &|n| {
            let x = done.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
            ui.bytes(&shown, x, v.bytes);
        })
        .map_err(|x| x.ctx(format!("volume {}", v.name)))?;
        j.copied_at.insert(v.name.clone(), t0.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        j.save(e)?;
    }
    Ok(())
}

fn define_volume(e: &Engine, v: &Vol) -> Result<()> {
    if e.volumes.get(&v.name).is_err() {
        e.volumes.create(&v.name, "", v.options.clone(), v.labels.clone())?;
    }
    Ok(())
}

/// Bring the exact image over without downloading it again.
pub(crate) fn image(e: &Engine, d: &Docker, i: &Item, ui: &dyn Ui) -> Result<String> {
    let map = dir(e).join("images.json");
    let mut known: BTreeMap<String, String> = read_json(&map).unwrap_or_default();
    if let Some(id) = known.get(&i.image_id)
        && e.store.resolve(id).is_ok()
    {
        return Ok(id.clone());
    }
    ui.info(msg!("Taking image {} from Docker", i.image));
    let meta = d.get(&format!("/images/{}/json", kanguro_image::registry::urlenc(&i.image_id)))?;
    let imgs =
        kanguro_image::archive::load(&e.store, d.save_image(&i.image_id)?, &NoProgress).map_err(|x| x.ctx(format!("image {}", i.image)))?;
    let (img, _) = imgs.into_iter().next().ok_or_else(|| Error::Other(format!("Docker returned no image for {}", i.image)))?;
    let mut img = e.store.image(&img.id)?;
    img.repo_digests.extend(
        meta["RepoDigests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str())
            .filter_map(|x| Reference::parse(x).ok())
            .map(|r| format!("{}@{}", r.name(), r.digest.map(|d| d.to_string()).unwrap_or_default())),
    );
    let tags: Vec<Reference> =
        meta["RepoTags"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter_map(|x| Reference::parse(x).ok()).collect();
    let id = e.store.put_image(img, &tags)?.id.to_string();
    known.insert(i.image_id.clone(), id.clone());
    write_json(&map, &known)?;
    Ok(id)
}

/// Same definition; adopts Docker's bridge interface so addresses, routes and
/// other software that refers to it keep working.
pub(crate) fn network(e: &Engine, v: &Value, taken: &BTreeMap<String, String>) -> Result<()> {
    let name = v["Name"].as_str().unwrap_or("");
    if e.nets.get(name).is_ok_and(|n| n.name == name) {
        return Ok(());
    }
    if v["Driver"] != "bridge" {
        return Err(Error::Unsupported(format!("network {name} uses the driver {}, which Kanguro does not have", v["Driver"])));
    }
    let map = |k: &str| {
        v[k].as_object().into_iter().flatten().map(|(a, b)| (a.clone(), b.as_str().unwrap_or("").to_string())).collect::<StrMap>()
    };
    let mut options = map("Options");
    options
        .entry("com.docker.network.bridge.name".into())
        .or_insert_with(|| format!("br-{}", &v["Id"].as_str().unwrap_or("")[..12.min(v["Id"].as_str().unwrap_or("").len())]));
    let mut ipam: Ipam = serde_json::from_value(v["IPAM"].clone()).unwrap_or_default();
    // Addresses of containers that stay in Docker are off limits.
    if let Some(c) = ipam.config.iter_mut().find(|c| !c.subnet.contains(':'))
        && !taken.is_empty()
    {
        c.auxiliary_addresses.get_or_insert_default().extend(taken.clone());
    }
    e.nets
        .create(CreateNetwork {
            name: name.into(),
            driver: "bridge".into(),
            enable_ipv6: v["EnableIPv6"] == true,
            internal: v["Internal"] == true,
            attachable: v["Attachable"] == true,
            ipam,
            options,
            labels: map("Labels"),
        })
        .map(|_| ())
        .map_err(|x| x.ctx(format!("network {name}")))
}

/// Ports with a listener inside a container, from its network namespace.
pub fn listening(pid: i32) -> BTreeSet<(String, u16)> {
    let mut out = BTreeSet::new();
    for (f, p) in [("tcp", "tcp"), ("tcp6", "tcp"), ("udp", "udp"), ("udp6", "udp")] {
        for l in std::fs::read_to_string(format!("/proc/{pid}/net/{f}")).unwrap_or_default().lines().skip(1) {
            let w: Vec<&str> = l.split_whitespace().collect();
            let (Some(a), Some(st)) = (w.get(1), w.get(3)) else { continue };
            let wanted = if p == "tcp" { *st == "0A" } else { *st == "07" };
            let Some((ip, port)) = a.rsplit_once(':') else { continue };
            // Loopback listeners include the engine's own DNS helper.
            let loopback = ip == "0100007F" || ip.ends_with("0100007F") || ip == "0B00007F" || ip == "00000000000000000000000001000000";
            if let Ok(n) = u16::from_str_radix(port, 16)
                && wanted
                && !loopback
            {
                out.insert((p.to_string(), n));
            }
        }
    }
    out
}

/// Turn Docker's description into a creation request.
pub fn convert(v: &Value, image: &str, image_entrypoint: bool, ids: &BTreeMap<String, String>) -> Result<(String, CreateBody)> {
    let mut c: kanguro_image::ContainerConfig = serde_json::from_value(v["Config"].clone()).ctx("container configuration")?;
    let mut h: HostConfig = serde_json::from_value(v["HostConfig"].clone()).ctx("container host configuration")?;
    let s = |x: &Value| x.as_str().unwrap_or("").to_string();
    let name = s(&v["Name"]).trim_start_matches('/').to_string();
    c.image = image.into();
    // The merged result is what counts; do not let the image fill it in again.
    if c.entrypoint.as_ref().is_none_or(Vec::is_empty) && image_entrypoint {
        c.entrypoint = Some(vec![String::new()]);
    }
    c.cmd.get_or_insert_default();
    let map_ns = |m: &str| -> Result<String> {
        match m.strip_prefix("container:") {
            Some(x) => ids
                .get(x)
                .map(|k| format!("container:{k}"))
                .ok_or_else(|| Error::NotFound(format!("{name} shares a namespace with a container that is not being moved"))),
            None => Ok(m.to_string()),
        }
    };
    h.network_mode = map_ns(&h.network_mode)?;
    h.ipc_mode = map_ns(&h.ipc_mode)?;
    h.pid_mode = map_ns(&h.pid_mode)?;
    if matches!(h.runtime.as_str(), "runc" | "io.containerd.runc.v2") {
        h.runtime.clear();
    }
    if !matches!(h.log_config.typ.as_str(), "" | "json-file" | "local" | "none") {
        h.log_config = LogConfig { typ: "json-file".into(), ..Default::default() };
    }
    h.resources.cgroup_parent.clear();
    // Every mount becomes explicit, anonymous volumes included.
    let mut binds: Vec<String> = Vec::new();
    let mut mounts = h.mounts.take().unwrap_or_default();
    mounts.retain(|m| m.typ == "tmpfs");
    for m in v["Mounts"].as_array().into_iter().flatten() {
        let (dst, rw) = (s(&m["Destination"]), m["RW"] != false);
        let mut o: Vec<String> = Vec::new();
        if !rw {
            o.push("ro".into());
        }
        let src = match m["Type"].as_str() {
            Some("bind") => {
                let p = s(&m["Propagation"]);
                if !matches!(p.as_str(), "" | "rprivate") {
                    o.push(p);
                }
                s(&m["Source"])
            }
            Some("volume") => {
                // Already filled: never copy the image's files over the data.
                o.push("nocopy".into());
                s(&m["Name"])
            }
            _ => continue,
        };
        binds.push(if o.is_empty() { format!("{src}:{dst}") } else { format!("{src}:{dst}:{}", o.join(",")) });
    }
    h.binds = Some(binds).filter(|b| !b.is_empty());
    h.mounts = Some(mounts).filter(|m| !m.is_empty());
    h.volumes_from = None;
    // Docker shows links as /target:/container/alias.
    h.links = h
        .links
        .map(|l| {
            l.iter()
                .filter_map(|x| x.split_once(':'))
                .map(|(a, b)| format!("{}:{}", a.trim_start_matches('/'), b.rsplit('/').next().unwrap_or(b)))
                .collect::<Vec<_>>()
        })
        .filter(|l| !l.is_empty());
    let mut nets = BTreeMap::new();
    if !h.net_is_shared() && h.network_mode != "none" {
        let short = s(&v["Id"]).chars().take(12).collect::<String>();
        for (n, x) in v["NetworkSettings"]["Networks"].as_object().into_iter().flatten() {
            let mut e: EndpointSettings = serde_json::from_value(x.clone()).unwrap_or_default();
            e.aliases = e.aliases.map(|a| a.into_iter().filter(|a| *a != short).collect::<Vec<_>>()).filter(|a| !a.is_empty());
            // The address in use is only kept if it was asked for.
            e.mac_address = c.mac_address.clone().unwrap_or_default();
            e.ipam_config = e.ipam_config.filter(|i| *i != EndpointIpam::default());
            nets.insert(n.clone(), Some(e));
        }
    }
    Ok((name, CreateBody { config: c, host_config: h, networking_config: NetworkingConfig { endpoints_config: nets } }))
}

/// Dependencies first: databases, then containers whose namespaces are shared,
/// then the rest in creation order.
fn start_order(raw: &BTreeMap<String, Value>, items: &[Item]) -> Vec<Item> {
    let mut v: Vec<Item> = items.to_vec();
    let project_order = |i: &Item| -> Vec<String> {
        raw[&i.id]["Config"]["Labels"]["com.docker.compose.depends_on"]
            .as_str()
            .unwrap_or("")
            .split(',')
            .filter_map(|d| d.split(':').next())
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .collect()
    };
    let service = |i: &Item| raw[&i.id]["Config"]["Labels"]["com.docker.compose.service"].as_str().unwrap_or("").to_string();
    v.sort_by_key(|i| (!i.database, raw[&i.id]["Created"].as_str().unwrap_or("").to_string()));
    let mut out: Vec<Item> = Vec::new();
    while !v.is_empty() {
        let pos = v
            .iter()
            .position(|i| {
                let h = &raw[&i.id]["HostConfig"];
                let ns = ["NetworkMode", "IpcMode", "PidMode"]
                    .iter()
                    .filter_map(|k| h[*k].as_str()?.strip_prefix("container:"))
                    .any(|c| v.iter().any(|x| x.id == c || x.name == c));
                let deps = project_order(i);
                !ns && !v.iter().any(|x| x.id != i.id && x.project == i.project && deps.contains(&service(x)))
            })
            .unwrap_or(0); // a cycle: any order will do
        out.push(v.remove(pos));
    }
    out
}

fn move_group(e: &Engine, d: &Docker, plan: &Plan, j: &mut Journal, g: &Group, o: &Options, ui: &dyn Ui) -> Result<u64> {
    let mut raw = BTreeMap::new();
    let mut before = BTreeMap::new();
    for i in &g.items {
        let v = d.inspect(&i.id)?;
        if i.running {
            before.insert(i.id.clone(), listening(v["State"]["Pid"].as_i64().unwrap_or(0) as i32));
        }
        raw.insert(i.id.clone(), v);
    }
    let order = start_order(&raw, &g.items);
    j.entry(&g.name).phase = Phase::Moving;
    j.save(e)?;
    ui.info(msg!("Moving {}", g.name));

    // 1. Docker will not start them again, whatever happens from here on.
    for i in &order {
        d.set_restart(&i.id, &json!({"Name": "no"}))?;
    }
    // 2. Orderly stop: dependents first, databases last and with time to flush.
    let t0 = Instant::now();
    for i in order.iter().rev().filter(|i| i.running) {
        let own = raw[&i.id]["Config"]["StopTimeout"].as_i64().unwrap_or(10);
        d.stop(&i.id, if i.database { own.max(120) } else { own })?;
        let s = d.inspect(&i.id)?;
        if s["State"]["Running"] == true {
            return Err(Error::Other(format!("{} did not stop in Docker", i.name)));
        }
        if i.database && s["State"]["ExitCode"] == 137 {
            return Err(Error::Other(format!(
                "{} is a database and had to be killed: its files may not be consistent. Stop it by hand and try again",
                i.name
            )));
        }
    }
    // 3. Final copy, with nobody writing.
    let vols: BTreeSet<&String> = g.items.iter().flat_map(|i| &i.volumes).collect();
    for n in vols {
        let v = &plan.volumes[n];
        if v.options.contains_key("device") {
            continue;
        }
        let earlier = j.copied_at.get(n).map(|t| SystemTime::UNIX_EPOCH + Duration::from_secs(*t));
        let dst = e.volumes.data(n);
        mirror(Path::new(&v.path), &dst, earlier, &|_| {}).map_err(|x| x.ctx(format!("volume {n}")))?;
        if o.verify {
            let (a, b) = (crate::copy::tree_hash(Path::new(&v.path))?, crate::copy::tree_hash(&dst)?);
            if a != b {
                return Err(Error::Other(format!("volume {n} does not match its original after copying")));
            }
        }
        // Make sure it is on disk before anything depends on it.
        if let Ok(f) = std::fs::File::open(&dst) {
            // SAFETY: syncfs on a valid descriptor.
            unsafe { libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&f)) };
        }
    }
    // 4. Networks, then the same containers in Kanguro.
    let mut nets: BTreeSet<String> = g.items.iter().flat_map(|i| i.networks.clone()).collect();
    nets.retain(|n| !matches!(n.as_str(), "bridge" | "host" | "none"));
    for n in &nets {
        let mine: Vec<&str> = g.items.iter().map(|i| i.id.as_str()).collect();
        let v = &plan.networks[n];
        let taken: BTreeMap<String, String> = v["Containers"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(id, _)| !mine.contains(&id.as_str()))
            .filter_map(|(_, c)| Some((c["Name"].as_str()?.to_string(), c["IPv4Address"].as_str()?.split('/').next()?.to_string())))
            .collect();
        network(e, v, &taken)?;
        if !j.networks.contains(n) {
            j.networks.push(n.clone());
        }
    }
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    for i in &order {
        let img = image(e, d, i, ui)?;
        // Keep the name people know if it still means the same image.
        let name = if e.store.resolve(&i.image).is_ok_and(|x| x.id.to_string() == img) { i.image.clone() } else { img.clone() };
        let has_ep = e.store.config(&e.store.resolve(&img)?.id)?.config.entrypoint.is_some_and(|x| !x.is_empty());
        let (cname, body) = convert(&raw[&i.id], &name, has_ep, &ids)?;
        let k = e.create(Some(&cname), body)?.id;
        j.entry(&g.name).created.insert(i.id.clone(), k.clone());
        j.save(e)?;
        ids.insert(i.id.clone(), k.clone());
        ids.insert(i.name.clone(), k.clone());
        writable_layer(e, d, &raw[&i.id], &k, &i.name, ui).map_err(|x| x.ctx(format!("files changed inside {}", i.name)))?;
        if !i.running {
            // It was stopped: it stays stopped, also after a reboot.
            let mut c = e.container(&k)?;
            c.user_stopped = true;
            e.write_container(&c)?;
        }
    }
    // 5. Start and check.
    for i in order.iter().filter(|i| i.running) {
        e.start(&ids[&i.id])?;
    }
    let ms = t0.elapsed().as_millis() as u64;
    for i in order.iter().filter(|i| i.running) {
        verify(e, &ids[&i.id], &i.name, &before[&i.id], o.patience.max(60))?;
    }
    compose_files(e, g, &raw, &ids, j, ui);
    let en = j.entry(&g.name);
    (en.phase, en.downtime_ms, en.finished) = (Phase::Done, ms, Some(now()));
    j.save(e)?;
    Ok(ms)
}

/// Is it up, stable, healthy and listening where it used to?
pub fn verify(e: &Engine, id: &str, name: &str, before: &BTreeSet<(String, u16)>, patience: u64) -> Result<()> {
    let t0 = Instant::now();
    let c = e.container(id)?;
    let has_health = shim::health_config(&c).is_some();
    // Random high ports change on every start; fixed ones must come back.
    let published: Vec<(String, u16)> = e.wanted_ports(&c)?.iter().map(|p| (p.proto.as_str().to_string(), p.container_port)).collect();
    let need: BTreeSet<&(String, u16)> = before.iter().filter(|p| p.1 < 32_768 || published.contains(p)).collect();
    loop {
        let s = e.state(id);
        if !s.status.is_up() || s.restart_count > 0 {
            let log = tail(e, &c);
            return Err(Error::Other(format!(
                "{} stopped right after starting (exit code {}){}",
                name,
                s.exit_code,
                if log.is_empty() { String::new() } else { format!(": {log}") }
            )));
        }
        let h = s.health.as_ref().map(|h| h.status.as_str());
        if h == Some("unhealthy") {
            return Err(Error::Other(format!("{} is unhealthy in Kanguro", name)));
        }
        let have = listening(s.pid);
        let missing: Vec<&&(String, u16)> = need.iter().filter(|p| !have.contains(**p)).collect();
        let healthy = !has_health || h == Some("healthy");
        if missing.is_empty() && healthy && t0.elapsed() > Duration::from_millis(1500) {
            return Ok(());
        }
        if t0.elapsed() > Duration::from_secs(patience) {
            return Err(Error::Other(if missing.is_empty() {
                format!("{} did not become healthy in {patience} s", name)
            } else {
                format!(
                    "{} does not answer on {} after {patience} s",
                    name,
                    missing.iter().map(|p| format!("{}/{}", p.1, p.0)).collect::<Vec<_>>().join(", ")
                )
            }));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
/// Last log line, for error messages. Values that look secret are cut.
fn tail(e: &Engine, c: &Container) -> String {
    let mut last = String::new();
    let o = logs::ReadOpts { tail: Some(1), ..Default::default() };
    let _ = logs::read(
        &e.log_path(c),
        &o,
        || false,
        |_, b| {
            last = String::from_utf8_lossy(b).trim().chars().take(200).collect();
            Ok(())
        },
    );
    let l = last.to_lowercase();
    if ["password", "secret", "token", "passwd", "api_key", "apikey"].iter().any(|k| l.contains(k)) {
        "(see its logs)".into()
    } else {
        last
    }
}

/// Files written inside the container, outside any volume.
fn writable_layer(e: &Engine, d: &Docker, v: &Value, id: &str, name: &str, ui: &dyn Ui) -> Result<()> {
    let did = v["Id"].as_str().unwrap_or("");
    let mounts: Vec<&str> = v["Mounts"].as_array().into_iter().flatten().filter_map(|m| m["Destination"].as_str()).collect();
    let noise = |p: &str| {
        mounts.iter().any(|m| p == *m || p.starts_with(&format!("{m}/")))
            || ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf", "/etc/mtab", "/.dockerenv"].contains(&p)
            || ["/proc", "/sys", "/dev"].iter().any(|m| p == *m || p.starts_with(&format!("{m}/")))
    };
    let ch: Vec<(u64, String)> = d.changes(did)?.into_iter().filter(|(_, p)| !noise(p)).collect();
    // A modified folder only says that something inside changed.
    let parents: BTreeSet<String> = ch.iter().filter_map(|(_, p)| p.rsplit_once('/').map(|x| x.0.to_string())).collect();
    let real: Vec<&(u64, String)> = ch.iter().filter(|(k, p)| !(*k == 0 && parents.contains(p))).collect();
    if real.is_empty() {
        return Ok(());
    }
    // Copied too, but nobody misses them.
    let passing = |p: &str| ["/run/", "/tmp/", "/var/run/", "/var/tmp/", "/var/lock/", "/var/cache/"].iter().any(|d| p.starts_with(d));
    let worth: Vec<_> = real.iter().filter(|x| !passing(&x.1)).collect();
    let shown: Vec<&str> = worth.iter().take(3).map(|x| x.1.as_str()).collect();
    if !worth.is_empty() {
        ui.warn(msg!(
            "{}: {} files changed inside the container ({}). They are kept, but a recreated container would lose them: use a volume",
            name,
            worth.len(),
            format!("{}{}", shown.join(", "), if worth.len() > 3 { "..." } else { "" })
        ));
    }
    // Same on-disk format when Docker uses overlay2 directly.
    if let Some(up) = v["GraphDriver"]["Data"]["UpperDir"].as_str().filter(|u| Path::new(u).is_dir()) {
        let dst = e.paths.container(id).join("upper");
        let _ = std::fs::remove_dir_all(&dst);
        return kanguro_image::layer::copy_tree(Path::new(up), &dst);
    }
    // Any other storage: through the API, copying whole new folders at once.
    let mut covered: Vec<String> = Vec::new();
    for (k, p) in real {
        if covered.iter().any(|c| p.starts_with(&format!("{c}/"))) {
            continue;
        }
        if *k == 2 {
            e.with_rootfs(&e.container(id)?, |root| {
                if let Ok(x) = kanguro_image::fsutil::resolve_in_root(root, Path::new(p).parent().unwrap_or(Path::new("/"))) {
                    let f = x.join(Path::new(p).file_name().unwrap_or_default());
                    let _ = if f.is_dir() && !f.is_symlink() { std::fs::remove_dir_all(&f) } else { std::fs::remove_file(&f) };
                }
                Ok(())
            })?;
            continue;
        }
        let parent = Path::new(p).parent().unwrap_or(Path::new("/")).display().to_string();
        match d.archive(did, p) {
            Ok(r) => e.copy_in(id, &parent, r, true)?,
            Err(Error::NotFound(_)) => continue, // sockets and the like
            Err(x) => return Err(x),
        }
        if *k == 1 {
            covered.push(p.clone());
        }
    }
    Ok(())
}

/// Let `kanguro compose` recognise the project, or write an equivalent file.
fn compose_files(e: &Engine, g: &Group, raw: &BTreeMap<String, Value>, ids: &BTreeMap<String, String>, j: &mut Journal, ui: &dyn Ui) {
    let projects: BTreeSet<&String> = g.items.iter().filter_map(|i| i.project.as_ref()).collect();
    for p in projects {
        let items: Vec<&Item> = g.items.iter().filter(|i| i.project.as_ref() == Some(p)).collect();
        let l = &raw[&items[0].id]["Config"]["Labels"];
        let files: Vec<PathBuf> = l["com.docker.compose.project.config_files"]
            .as_str()
            .unwrap_or("")
            .split(',')
            .filter(|f| !f.is_empty())
            .map(PathBuf::from)
            .collect();
        let work = l["com.docker.compose.project.working_dir"].as_str().map(PathBuf::from);
        if !files.is_empty() && files.iter().all(|f| f.exists()) {
            let o = kanguro_compose::LoadOptions {
                files,
                project_dir: work,
                name: Some(p.clone()),
                env_files: vec![],
                profiles: vec!["*".into()],
                targets: vec![],
            };
            let r = kanguro_compose::load(&o, &mut vec![]).and_then(|pr| {
                for i in &items {
                    let lab = &raw[&i.id]["Config"]["Labels"];
                    let svc = lab["com.docker.compose.service"].as_str().unwrap_or("");
                    if !pr.services.contains_key(svc) {
                        continue;
                    }
                    let num = lab["com.docker.compose.container-number"].as_str().and_then(|n| n.parse().ok()).unwrap_or(1);
                    let find = |s: &str| {
                        items
                            .iter()
                            .find(|x| raw[&x.id]["Config"]["Labels"]["com.docker.compose.service"] == s)
                            .and_then(|x| ids.get(&x.id).cloned())
                            .ok_or_else(|| Error::NotFound(s.into()))
                    };
                    let (_, b) = kanguro_compose::service::body(e, &pr, svc, num, &find)?;
                    let mut c = e.container(&ids[&i.id])?;
                    let img = e.store.resolve(&kanguro_compose::service::image_name(&pr, svc))?;
                    c.config.labels.insert(kanguro_compose::service::L_HASH.into(), kanguro_compose::service::hash(&b, img.id.as_str())?);
                    e.write_container(&c)?;
                }
                Ok(())
            });
            if let Err(x) = r {
                ui.warn(msg!(
                    "project {}: its Compose file could not be read ({}). The containers work; the next `compose up` may recreate them",
                    p,
                    x
                ));
            }
            continue;
        }
        match write_compose(e, p, &items, raw) {
            Ok(f) => {
                let m = msg!(
                    "the Compose files of {} no longer exist: an equivalent one was written to {}. Variables are inside it, so it is only readable by root",
                    p,
                    f.display()
                );
                j.notes.push(m.to_string());
                ui.warn(m);
            }
            Err(x) => ui.warn(msg!("project {}: could not write an equivalent Compose file: {}", p, x)),
        }
    }
}

fn write_compose(e: &Engine, p: &str, items: &[&Item], raw: &BTreeMap<String, Value>) -> Result<PathBuf> {
    let mut services = serde_json::Map::new();
    let (mut vols, mut nets) = (serde_json::Map::new(), serde_json::Map::new());
    for i in items {
        let v = &raw[&i.id];
        let (c, h) = (&v["Config"], &v["HostConfig"]);
        let mut s = json!({"image": i.image, "container_name": i.name});
        let mut put = |k: &str, x: Value| {
            let empty = x.is_null() || x == "" || x == json!([]) || x == json!({}) || x == false || x == 0;
            if !empty {
                s[k] = x;
            }
        };
        put("command", c["Cmd"].clone());
        put("entrypoint", c["Entrypoint"].clone());
        put("environment", c["Env"].clone());
        put("user", c["User"].clone());
        put("working_dir", c["WorkingDir"].clone());
        put("tty", c["Tty"].clone());
        put("stdin_open", c["OpenStdin"].clone());
        put("privileged", h["Privileged"].clone());
        put("read_only", h["ReadonlyRootfs"].clone());
        put("cap_add", h["CapAdd"].clone());
        put("cap_drop", h["CapDrop"].clone());
        put("security_opt", h["SecurityOpt"].clone());
        put("mem_limit", h["Memory"].clone());
        put("extra_hosts", h["ExtraHosts"].clone());
        put("group_add", h["GroupAdd"].clone());
        put(
            "devices",
            h["Devices"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| {
                    json!(format!(
                        "{}:{}:{}",
                        d["PathOnHost"].as_str().unwrap_or(""),
                        d["PathInContainer"].as_str().unwrap_or(""),
                        d["CgroupPermissions"].as_str().unwrap_or("rwm")
                    ))
                })
                .collect(),
        );
        if let Some(r) = h["RestartPolicy"]["Name"].as_str().filter(|r| !r.is_empty() && *r != "no") {
            put("restart", json!(r));
        }
        put(
            "volumes",
            v["Mounts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["Type"] != "tmpfs")
                .map(|m| {
                    let src = if m["Type"] == "volume" { m["Name"].as_str() } else { m["Source"].as_str() }.unwrap_or("");
                    json!(format!("{src}:{}{}", m["Destination"].as_str().unwrap_or(""), if m["RW"] == false { ":ro" } else { "" }))
                })
                .collect(),
        );
        for n in &i.volumes {
            vols.insert(n.clone(), json!({"external": true}));
        }
        let mut ports = Vec::new();
        for (k, b) in h["PortBindings"].as_object().into_iter().flatten() {
            for b in b.as_array().into_iter().flatten() {
                let ip = b["HostIp"].as_str().filter(|i| !i.is_empty()).map(|i| format!("{i}:")).unwrap_or_default();
                ports.push(json!(format!("{ip}{}:{k}", b["HostPort"].as_str().unwrap_or(""))));
            }
        }
        put("ports", json!(ports));
        let mode = h["NetworkMode"].as_str().unwrap_or("");
        if matches!(mode, "host" | "none") || mode.starts_with("container:") {
            put("network_mode", json!(mode));
        } else {
            let svc = c["Labels"]["com.docker.compose.service"].as_str().unwrap_or(&i.name);
            put("networks", json!(i.networks.iter().map(|n| (n.clone(), json!({"aliases": [svc]}))).collect::<BTreeMap<_, _>>()));
            for n in &i.networks {
                nets.insert(n.clone(), json!({"external": true}));
            }
        }
        services.insert(c["Labels"]["com.docker.compose.service"].as_str().unwrap_or(&i.name).to_string(), s);
    }
    let d = dir(e).join("compose").join(p);
    std::fs::create_dir_all(&d)?;
    let f = d.join("compose.yaml");
    let mut doc = json!({"name": p, "services": services});
    if !vols.is_empty() {
        doc["volumes"] = json!(vols);
    }
    if !nets.is_empty() {
        doc["networks"] = json!(nets);
    }
    let y = serde_yaml_ng::to_string(&doc).map_err(Error::other)?;
    kanguro_image::fsutil::write_atomic_mode(
        &f,
        format!("# Generated by `kanguro switch` from the running containers of {p}\n{y}").as_bytes(),
        0o600,
    )?;
    Ok(f)
}

// ---------------------------------------------------------------------------
// Backward
// ---------------------------------------------------------------------------

/// Remove a group from Kanguro and start it in Docker again.
fn give_back(e: &Engine, d: &Docker, j: &mut Journal, name: &str, phase: Phase, why: Option<String>, ui: &dyn Ui) -> Result<()> {
    let en = j.entry(name).clone();
    // First make sure nothing of it runs here, also after a reboot.
    for k in en.created.values() {
        match e.remove(k, true, false) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(x) => return Err(x.ctx("stopping it in Kanguro")),
        }
    }
    // Containers created a moment before the journal entry was written.
    for i in &en.group.items {
        if let Ok(c) = e.find(&i.name)
            && en.phase == Phase::Moving
            && !en.created.contains_key(&i.id)
            && c.created > j.started
        {
            e.remove(&c.id, true, false)?;
        }
    }
    let mut raw = BTreeMap::new();
    for i in &en.group.items {
        raw.insert(i.id.clone(), d.inspect(&i.id)?);
    }
    let order = start_order(&raw, &en.group.items);
    let mut first = None;
    for i in &order {
        if i.running
            && let Err(x) = d.start(&i.id)
        {
            ui.warn(msg!("Docker could not start {}: {}", i.name, x));
            first.get_or_insert(x);
        }
        d.set_restart(&i.id, &i.restart)?;
    }
    let x = j.entry(name);
    (x.phase, x.error, x.finished) = (phase, why, Some(now()));
    x.created.clear();
    j.save(e)?;
    match first {
        None => {
            ui.done(msg!("{} is running in Docker again", name));
            Ok(())
        }
        Some(x) => Err(x.ctx(format!("{name} was returned to Docker, but not everything started"))),
    }
}

/// Finish what an interruption left half done: such groups go back to Docker.
fn settle(e: &Engine, d: &Docker, j: &mut Journal, ui: &dyn Ui) -> Result<()> {
    let half: Vec<String> = j.entries.iter().filter(|x| x.phase == Phase::Moving).map(|x| x.group.name.clone()).collect();
    for n in half {
        ui.warn(msg!("the previous switch was interrupted while moving {}: returning it to Docker first", n));
        give_back(e, d, j, &n, Phase::Returned, Some("interrupted".into()), ui)?;
    }
    if j.wings.as_ref().is_some_and(|w| w.phase == Phase::Moving) {
        ui.warn(msg!("the previous switch was interrupted while moving {}: returning it to Docker first", "Pterodactyl"));
        crate::wings::to_docker(e, j, Phase::Returned, ui)?;
    }
    Ok(())
}

struct LogUi;
impl Ui for LogUi {
    fn info(&self, m: Msg) {
        tracing::info!("{m}");
    }
    fn warn(&self, m: Msg) {
        tracing::warn!("{m}");
    }
    fn done(&self, m: Msg) {
        tracing::info!("{m}");
    }
}
/// Called by the daemon before it starts containers. After a power cut in the
/// middle of a move, the half-moved service goes back to Docker.
pub fn recover_at_boot(e: &Engine) -> Result<()> {
    let Some(mut j) = Journal::load(e) else { return Ok(()) };
    let half = j.entries.iter().any(|x| x.phase == Phase::Moving) || j.wings.as_ref().is_some_and(|w| w.phase == Phase::Moving);
    // Held by a `switch` that is still running: nothing to repair.
    let Ok(_l) = lock(e) else { return Ok(()) };
    if !half {
        return Ok(());
    }
    // Before anything else: our copies must not start.
    for x in j.entries.iter().filter(|x| x.phase == Phase::Moving) {
        for k in x.created.values() {
            let _ = e.remove(k, true, false);
        }
    }
    let d = j.docker();
    for _ in 0..60 {
        if d.get("/version").is_ok() {
            return settle(e, &d, &mut j, &LogUi);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(Error::Other("a switch was interrupted and Docker is not running, so its services could not be returned. Start Docker and run `kanguro switch rollback`".into()))
}

/// Volumes with changes made after the switch: `(volume, files)`.
pub fn rollback_check(e: &Engine, only: &[String]) -> Result<Vec<(String, u64)>> {
    let j = Journal::load(e).ok_or_else(|| Error::NotFound("nothing was switched from Docker on this machine".into()))?;
    let mut out = Vec::new();
    for x in j.entries.iter().filter(|x| x.phase == Phase::Done && wanted(x, only)) {
        let vols: BTreeSet<&String> = x.group.items.iter().flat_map(|i| &i.volumes).collect();
        for v in vols {
            if let Some(o) = j.volumes.get(v).filter(|o| !o.options.contains_key("device")) {
                let n = differences(Path::new(&o.path), &e.volumes.data(v));
                if n > 0 {
                    out.push((v.clone(), n));
                }
            }
        }
    }
    Ok(out)
}
fn wanted(x: &Entry, only: &[String]) -> bool {
    only.is_empty() || only.iter().any(|o| *o == x.group.name || x.group.items.iter().any(|i| i.name == *o))
}
/// Files that are new, gone or different, by size and date.
fn differences(a: &Path, b: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let list = |d: &Path| -> BTreeMap<std::ffi::OsString, std::fs::Metadata> {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.file_name(), std::fs::symlink_metadata(e.path()).ok()?)))
            .collect()
    };
    let (x, y) = (list(a), list(b));
    let mut n = 0;
    for (k, m) in &x {
        match y.get(k) {
            None => n += !std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()) as u64,
            Some(o) if m.is_dir() && o.is_dir() => n += differences(&a.join(k), &b.join(k)),
            Some(o) => n += (m.len() != o.len() || m.mtime() != o.mtime() || m.mtime_nsec() != o.mtime_nsec()) as u64,
        }
    }
    n + y.iter().filter(|(k, m)| !x.contains_key(*k) && !std::os::unix::fs::FileTypeExt::is_socket(&m.file_type())).count() as u64
}

/// Return everything, or some services, to Docker. With `data`, what changed in
/// Kanguro's volumes goes back too, after saving Docker's version.
pub fn rollback(e: &Engine, only: &[String], data: bool, ui: &dyn Ui) -> Result<Outcome> {
    let _l = lock(e)?;
    let mut j = Journal::load(e).ok_or_else(|| Error::NotFound("nothing was switched from Docker on this machine".into()))?;
    let d = j.docker();
    d.get("/version")?;
    settle(e, &d, &mut j, ui)?;
    let mut out = Outcome::default();
    if j.wings.as_ref().is_some_and(|w| w.phase == Phase::Done)
        && (only.is_empty() || only.iter().any(|o| o == "pterodactyl" || o == "wings"))
    {
        match crate::wings::to_docker(e, &mut j, Phase::RolledBack, ui) {
            Ok(()) => out.moved.push(("pterodactyl".into(), 0)),
            Err(x) => out.failed.push(("pterodactyl".into(), x.to_string())),
        }
    }
    let list: Vec<Entry> = j.entries.iter().rev().filter(|x| x.phase == Phase::Done && wanted(x, only)).cloned().collect();
    if list.is_empty() && out.moved.is_empty() && out.failed.is_empty() {
        return Err(Error::NotFound(if only.is_empty() {
            "nothing to roll back: everything is already in Docker".into()
        } else {
            format!("no moved service matches {}", only.join(", "))
        }));
    }
    for x in list {
        let n = x.group.name.clone();
        ui.info(msg!("Returning {} to Docker", n));
        let t0 = Instant::now();
        let r = (|| {
            // Stop here in reverse order; databases get time to flush.
            for i in x.group.items.iter().rev() {
                if let Some(k) = x.created.get(&i.id) {
                    match e.stop(k, None, Some(if i.database { 120 } else { 30 })) {
                        Ok(_) | Err(Error::NotModified(_) | Error::NotFound(_)) => {}
                        Err(y) => return Err(y),
                    }
                }
            }
            if data {
                let vols: BTreeSet<&String> = x.group.items.iter().flat_map(|i| &i.volumes).collect();
                for v in vols {
                    let Some(o) = j.volumes.get(v).filter(|o| !o.options.contains_key("device")) else { continue };
                    let (theirs, ours) = (Path::new(&o.path), e.volumes.data(v));
                    if differences(theirs, &ours) == 0 {
                        continue;
                    }
                    let keep = dir(e).join("docker-volumes-before-rollback").join(v);
                    ui.info(msg!("Saving Docker's version of volume {} in {}", short_volume(v), keep.display()));
                    mirror(theirs, &keep, None, &|_| {})?;
                    mirror(&ours, theirs, None, &|_| {})?;
                }
            }
            give_back(e, &d, &mut j, &n, Phase::RolledBack, None, ui)
        })();
        match r {
            Ok(()) => out.moved.push((n, t0.elapsed().as_millis() as u64)),
            Err(y) => {
                ui.warn(msg!("{}: {}", n, y));
                out.failed.push((n, y.to_string()));
            }
        }
    }
    Ok(out)
}

/// What `cleanup` would delete from Docker, or why it must wait.
pub fn cleanup_check(e: &Engine) -> Result<Vec<(String, String, String)>> {
    let j = Journal::load(e).ok_or_else(|| Error::NotFound("nothing was switched from Docker on this machine".into()))?;
    let done: Vec<&Entry> = j.entries.iter().filter(|x| x.phase == Phase::Done).collect();
    if done.is_empty() {
        return Err(Error::Conflict("there is nothing to clean: no service is running in Kanguro after a switch".into()));
    }
    for x in &done {
        let days = x.finished.as_deref().and_then(inspect::parse_time).map(|t| t.seconds_ago() / 86_400).unwrap_or(0);
        if days < 7 {
            return Err(Error::Conflict(format!(
                "{} moved {days} days ago. Cleanup waits for 7 days without failures, so you can still go back",
                x.group.name
            )));
        }
        for i in x.group.items.iter().filter(|i| i.running) {
            let s = x.created.get(&i.id).map(|k| e.state(k)).unwrap_or_default();
            let unhealthy = s.health.as_ref().is_some_and(|h| h.status == "unhealthy");
            if !s.status.is_up() || unhealthy {
                return Err(Error::Conflict(format!(
                    "{} is not running well in Kanguro ({}). Fix it before deleting the original",
                    i.name,
                    inspect::status_text(&s)
                )));
            }
        }
    }
    let mut out: Vec<(String, String, String)> = Vec::new();
    for x in &done {
        out.extend(x.group.items.iter().map(|i| ("containers".into(), i.id.clone(), i.name.clone())));
    }
    let vols: BTreeSet<&String> = done.iter().flat_map(|x| &x.group.items).flat_map(|i| &i.volumes).collect();
    out.extend(vols.into_iter().map(|v| ("volumes".into(), v.clone(), v.clone())));
    let nets: BTreeSet<&String> = done
        .iter()
        .flat_map(|x| &x.group.items)
        .flat_map(|i| &i.networks)
        .filter(|n| !matches!(n.as_str(), "bridge" | "host" | "none"))
        .collect();
    out.extend(nets.into_iter().map(|v| ("networks".into(), v.clone(), v.clone())));
    Ok(out)
}
/// Delete the originals listed by [`cleanup_check`]. Asks nothing: the caller has.
pub fn cleanup(e: &Engine, list: &[(String, String, String)], ui: &dyn Ui) -> Result<()> {
    let _l = lock(e)?;
    let d = Journal::load(e).ok_or_else(|| Error::NotFound("no journal".into()))?.docker();
    for (what, id, name) in list {
        match d.delete(what, id) {
            Ok(()) => ui.done(msg!("Deleted from Docker: {}", name)),
            Err(Error::NotFound(_)) => {}
            Err(x) => ui.warn(msg!("{}: {}", name, x)),
        }
    }
    let mut j = Journal::load(e).ok_or_else(|| Error::NotFound("no journal".into()))?;
    j.entries.retain(|x| x.phase != Phase::Done);
    j.save(e)
}

fn report(e: &Engine, j: &Journal, plan: &Plan) -> Result<()> {
    let v = json!({
        "started": j.started, "finished": now(), "docker": plan.docker_version,
        "services": j.entries.iter().map(|x| json!({"name": x.group.name, "containers": x.group.items.iter().map(|i| i.name.clone()).collect::<Vec<_>>(), "result": x.phase, "error": x.error, "seconds_without_service": x.downtime_ms as f64 / 1000.0})).collect::<Vec<_>>(),
        "not_moved": plan.skipped.iter().map(|i| json!({"name": i.name, "reason": i.blocked})).collect::<Vec<_>>(),
        "pterodactyl": j.wings.as_ref().map(|w| json!({"result": w.phase, "error": w.error})),
        "notes": j.notes,
    });
    write_json(&dir(e).join("report.json"), &v)
}

/// Compose project label, for callers that only have an item.
pub fn project_label() -> &'static str {
    L_PROJECT
}

#[cfg(test)]
mod tests {
    use super::*;
    fn docker_json() -> Value {
        json!({"Id": "abcdefabcdef0123", "Name": "/web", "Created": "1",
            "Config": {"Hostname": "abcdefabcdef", "Image": "nginx:1", "Env": ["A=1"], "Cmd": ["run"], "Entrypoint": null, "Labels": {"l": "1"}, "Volumes": {"/anon": {}}, "User": "33"},
            "HostConfig": {"NetworkMode": "app_default", "RestartPolicy": {"Name": "always", "MaximumRetryCount": 0}, "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}]}, "Binds": ["data:/d"], "Runtime": "runc", "LogConfig": {"Type": "journald", "Config": {}}, "Links": ["/db:/web/dbalias"], "Memory": 1000000000, "CapAdd": ["NET_ADMIN"], "Mounts": [{"Type": "tmpfs", "Target": "/t"}]},
            "Mounts": [{"Type": "volume", "Name": "data", "Destination": "/d", "RW": true}, {"Type": "volume", "Name": "f00", "Destination": "/anon", "RW": true}, {"Type": "bind", "Source": "/srv", "Destination": "/s", "RW": false, "Propagation": "rslave"}],
            "NetworkSettings": {"Networks": {"app_default": {"Aliases": ["web", "abcdefabcdef"], "IPAMConfig": {"IPv4Address": "172.20.0.9"}, "MacAddress": "02:42:00:00:00:01"}}}})
    }
    #[test]
    fn keeps_everything_that_matters() {
        let (n, b) = convert(&docker_json(), "nginx:1", true, &BTreeMap::new()).unwrap();
        assert_eq!(n, "web");
        assert_eq!(b.config.entrypoint, Some(vec![String::new()]), "the image's entrypoint must not come back");
        assert_eq!((b.config.hostname.as_str(), b.config.user.as_str()), ("abcdefabcdef", "33"));
        assert_eq!(b.host_config.binds.unwrap(), ["data:/d:nocopy", "f00:/anon:nocopy", "/srv:/s:ro,rslave"]);
        assert_eq!(b.host_config.mounts.unwrap().len(), 1);
        assert_eq!(b.host_config.links.unwrap(), ["db:dbalias"]);
        assert_eq!((b.host_config.log_config.typ.as_str(), b.host_config.runtime.as_str()), ("json-file", ""));
        assert_eq!(b.host_config.restart_policy.name, "always");
        assert_eq!(b.host_config.resources.memory, 1_000_000_000);
        let ep = b.networking_config.endpoints_config["app_default"].clone().unwrap();
        assert_eq!(
            (ep.aliases.unwrap(), ep.ipam_config.unwrap().ipv4_address, ep.mac_address),
            (vec!["web".to_string()], "172.20.0.9".to_string(), String::new())
        );
    }
    #[test]
    fn namespaces_need_their_owner() {
        let mut v = docker_json();
        v["HostConfig"]["NetworkMode"] = json!("container:vpnid");
        assert!(convert(&v, "x", false, &BTreeMap::new()).is_err());
        let (_, b) = convert(&v, "x", false, &[("vpnid".to_string(), "k1".to_string())].into()).unwrap();
        assert_eq!(b.host_config.network_mode, "container:k1");
        assert!(b.networking_config.endpoints_config.is_empty());
    }
    #[test]
    fn order_respects_depends_on() {
        let mk = |id: &str, svc: &str, dep: &str, db: bool| {
            let v = json!({"Id": id, "Name": format!("/{svc}"), "Created": id, "Config": {"Image": if db { "mariadb" } else { "x" }, "Labels": {"com.docker.compose.project": "p", "com.docker.compose.service": svc, "com.docker.compose.depends_on": dep}}, "HostConfig": {}, "State": {}});
            (
                v.clone(),
                Item {
                    id: id.into(),
                    name: svc.into(),
                    image: "x".into(),
                    image_id: String::new(),
                    running: true,
                    project: Some("p".into()),
                    volumes: vec![],
                    networks: vec![],
                    database: db,
                    blocked: None,
                    notes: vec![],
                    restart: json!({}),
                },
            )
        };
        let l =
            [mk("1", "web", "api:service_started:false", false), mk("2", "api", "db:service_healthy:true", false), mk("3", "db", "", true)];
        let raw = l.iter().map(|x| (x.1.id.clone(), x.0.clone())).collect();
        let o: Vec<String> = start_order(&raw, &l.iter().map(|x| x.1.clone()).collect::<Vec<_>>()).into_iter().map(|i| i.name).collect();
        assert_eq!(o, ["db", "api", "web"]);
    }
}
