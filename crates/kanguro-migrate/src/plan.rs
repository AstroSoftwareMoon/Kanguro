//! Look at Docker and decide what moves, what does not and in which groups.

use crate::docker::Docker;
use kanguro_image::Result;
use kanguro_runtime::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const L_PROJECT: &str = "com.docker.compose.project";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub running: bool,
    /// Compose project, if any.
    pub project: Option<String>,
    pub volumes: Vec<String>,
    pub networks: Vec<String>,
    pub database: bool,
    /// Why it cannot move.
    pub blocked: Option<String>,
    pub notes: Vec<String>,
    /// Original restart policy.
    pub restart: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Vol {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    /// NFS and friends: defined again, not copied.
    pub options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
}
/// Containers that need each other and therefore move together.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    pub items: Vec<Item>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub docker_version: String,
    pub docker_root: String,
    pub storage: String,
    pub groups: Vec<Group>,
    pub skipped: Vec<Item>,
    /// Moved by an earlier switch.
    #[serde(default)]
    pub already: Vec<String>,
    pub volumes: BTreeMap<String, Vol>,
    /// Docker network definitions by name.
    pub networks: BTreeMap<String, Value>,
    pub image_bytes: u64,
    pub volume_bytes: u64,
    pub free_bytes: u64,
    pub reflinks: bool,
    /// Compose project -> files that no longer exist.
    pub missing_compose: BTreeMap<String, Vec<String>>,
    pub unused_images: usize,
    pub wings: Option<Wings>,
}
impl Plan {
    pub fn needed(&self) -> u64 {
        self.image_bytes + if self.reflinks { 0 } else { self.volume_bytes }
    }
    /// Rough seconds without service for a group.
    pub fn downtime(&self, g: &Group) -> u64 {
        // Stopping and starting, plus the second pass over the volumes, which is
        // mostly a directory scan.
        let vols: BTreeSet<&String> = g.items.iter().flat_map(|i| &i.volumes).collect();
        let bytes: u64 = vols.iter().filter_map(|v| self.volumes.get(*v)).map(|v| v.bytes).sum();
        let copy = if self.reflinks { 0 } else { bytes / 10 / (150 << 20) };
        3 + g.items.iter().filter(|i| i.running).count() as u64 * 2 + g.items.iter().any(|i| i.database) as u64 * 5 + copy
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Wings {
    pub unit: String,
    pub active: bool,
    pub config: PathBuf,
    /// Server containers found in Docker.
    pub servers: Vec<Item>,
    pub network: String,
}

const DATABASES: &[&str] = &[
    "mariadb",
    "mysql",
    "postgres",
    "mongo",
    "redis",
    "valkey",
    "influxdb",
    "elasticsearch",
    "opensearch",
    "couchdb",
    "clickhouse",
    "timescale",
    "percona",
    "cassandra",
    "etcd",
    "rabbitmq",
    "nats",
    "questdb",
    "neo4j",
];

pub fn is_database(image: &str) -> bool {
    let n = image.split(['@', ':']).next().unwrap_or(image).to_lowercase();
    DATABASES.iter().any(|d| n.rsplit('/').next().is_some_and(|x| x.contains(d)))
}

/// systemd unit of Wings, whatever its name.
fn find_wings() -> Option<(String, bool)> {
    let show = |u: &str, p: &str| {
        std::process::Command::new("systemctl")
            .args(["show", u, "-p", p, "--value"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    ["wings.service", "pterodactyl-wings.service", "pteroq-wings.service"]
        .iter()
        .find(|u| show(u, "LoadState").as_deref() == Some("loaded"))
        .map(|u| (u.to_string(), show(u, "ActiveState").as_deref() == Some("active")))
}

pub fn examine(d: &Docker, e: &Engine, only: &[String], exclude: &[String]) -> Result<Plan> {
    let ver = d.get("/version")?;
    let info = d.get("/info")?;
    let mut items = Vec::new();
    let mut raw: BTreeMap<String, Value> = BTreeMap::new();
    let mut servers = Vec::new();
    for c in d.get("/containers/json?all=1")?.as_array().into_iter().flatten() {
        let v = d.inspect(c["Id"].as_str().unwrap_or(""))?;
        let i = item(&v);
        if v["Config"]["Labels"]["Service"] == "Pterodactyl" {
            servers.push(i);
            continue;
        }
        raw.insert(i.id.clone(), v);
        items.push(i);
    }
    let selected = |i: &Item| {
        let hit = |l: &[String]| l.iter().any(|x| *x == i.name || i.project.as_deref() == Some(x) || i.id.starts_with(x.as_str()));
        (only.is_empty() || hit(only)) && !hit(exclude)
    };
    let done: BTreeSet<String> = crate::switch::Journal::load(e)
        .into_iter()
        .flat_map(|j| j.entries)
        .filter(|x| x.phase == crate::switch::Phase::Done)
        .flat_map(|x| x.group.items.into_iter().map(|i| i.id))
        .collect();
    let mut already = Vec::new();
    let mut skipped = Vec::new();
    let mut chosen = Vec::new();
    for mut i in items.clone() {
        if i.blocked.is_none() && !selected(&i) {
            i.blocked = Some("not selected".into());
        }
        // Moved before: nothing to do, and nothing to explain.
        if done.contains(&i.id) && e.find(&i.name).is_ok() {
            already.push(i);
            continue;
        }
        if i.blocked.is_none() && e.find(&i.name).is_ok() {
            i.blocked = Some("Kanguro already has a container with this name".into());
        }
        if i.blocked.is_some() { skipped.push(i) } else { chosen.push(i) }
    }
    // What a chosen container needs from one that stays behind.
    let staying: Vec<Item> = skipped.clone();
    let already: Vec<String> = already.into_iter().map(|i| i.name).collect();
    for c in &mut chosen {
        for s in &staying {
            for n in c.networks.iter().filter(|n| s.networks.contains(n) && *n != "bridge") {
                c.notes.push(format!("shares network {n} with {}, which stays in Docker: they will not reach each other by name", s.name));
            }
            if let Some(v) = c.volumes.iter().find(|v| s.volumes.contains(v)) {
                c.blocked = Some(format!("shares volume {v} with {}, which stays in Docker", s.name));
            }
        }
    }
    let (bad, chosen): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|c| c.blocked.is_some());
    skipped.extend(bad);

    let groups = group(chosen, &raw);
    let used_vols: BTreeSet<String> = groups.iter().flat_map(|g| &g.items).flat_map(|i| i.volumes.clone()).collect();
    let mut volumes = BTreeMap::new();
    for n in used_vols {
        let v = d.get(&format!("/volumes/{n}"))?;
        let map = |k: &str| {
            v[k].as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        let path = v["Mountpoint"].as_str().unwrap_or("").to_string();
        let options = map("Options");
        volumes.insert(
            n.clone(),
            Vol {
                bytes: if options.contains_key("device") { 0 } else { kanguro_image::fsutil::dir_size(Path::new(&path)) },
                name: n,
                path,
                options,
                labels: map("Labels"),
            },
        );
    }
    let net_names: BTreeSet<String> = groups.iter().flat_map(|g| &g.items).flat_map(|i| i.networks.clone()).collect();
    let mut networks = BTreeMap::new();
    for n in net_names.iter().filter(|n| !matches!(n.as_str(), "bridge" | "host" | "none")) {
        networks.insert(n.clone(), d.get(&format!("/networks/{n}"))?);
    }
    let used_images: BTreeSet<String> = groups.iter().flat_map(|g| &g.items).chain(&servers).map(|i| i.image_id.clone()).collect();
    let (mut image_bytes, mut unused) = (0, 0);
    for i in d.get("/images/json")?.as_array().into_iter().flatten() {
        let id = i["Id"].as_str().unwrap_or("");
        let have = i["RepoTags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).any(|t| e.store.resolve(t).is_ok())
            || e.store.resolve(id).is_ok();
        if !used_images.contains(id) {
            unused += 1;
        } else if !have {
            // The extracted layers plus our compressed copy.
            image_bytes += i["Size"].as_u64().unwrap_or(0) * 14 / 10;
        }
    }
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for i in groups.iter().flat_map(|g| &g.items) {
        if let Some(p) = &i.project {
            let l = &raw[&i.id]["Config"]["Labels"];
            let files: Vec<String> = l["com.docker.compose.project.config_files"]
                .as_str()
                .unwrap_or("")
                .split(',')
                .filter(|f| !f.is_empty())
                .map(str::to_string)
                .collect();
            let gone: Vec<String> = files.iter().filter(|f| !Path::new(f).exists()).cloned().collect();
            if files.is_empty() || !gone.is_empty() {
                missing.insert(p.clone(), gone);
            }
        }
    }
    let docker_root = info["DockerRootDir"].as_str().unwrap_or("/var/lib/docker").to_string();
    let wings = find_wings()
        .filter(|_| only.is_empty() || only.iter().any(|o| o == "pterodactyl" || o == "wings"))
        .filter(|_| !exclude.iter().any(|o| o == "pterodactyl" || o == "wings"))
        .map(|(unit, active)| Wings {
            unit,
            active,
            config: "/etc/pterodactyl/config.yml".into(),
            network: servers.iter().flat_map(|s| s.networks.first().cloned()).next().unwrap_or_else(|| "pterodactyl_nw".into()),
            servers: servers.clone(),
        });
    if wings.is_none() {
        skipped.extend(servers.into_iter().map(|mut s| {
            s.blocked = Some("a Pterodactyl server: Wings manages it and no active Wings service was found or selected".into());
            s
        }));
    }
    let vroot = e.paths.root.join("volumes");
    Ok(Plan {
        docker_version: ver["Version"].as_str().unwrap_or("?").into(),
        storage: info["Driver"].as_str().unwrap_or("?").into(),
        reflinks: crate::copy::reflinks(&Path::new(&docker_root).join("volumes"), &vroot),
        docker_root,
        groups,
        skipped,
        already,
        volume_bytes: volumes.values().map(|v: &Vol| v.bytes).sum(),
        volumes,
        networks,
        image_bytes,
        free_bytes: kanguro_image::fsutil::free_space(&e.paths.root),
        missing_compose: missing,
        unused_images: unused,
        wings,
    })
}

fn item(v: &Value) -> Item {
    let s = |x: &Value| x.as_str().unwrap_or("").to_string();
    let h = &v["HostConfig"];
    let labels = &v["Config"]["Labels"];
    let mut notes = Vec::new();
    let mut blocked = None;
    if h["AutoRemove"] == true {
        blocked = Some("it was started with --rm: Docker would delete it when it stops, and there would be no way back".into());
    }
    if labels["com.docker.swarm.service.name"].is_string() {
        blocked = Some("it belongs to a Swarm service; Kanguro has no Swarm".into());
    }
    let rt = s(&h["Runtime"]);
    if !matches!(rt.as_str(), "" | "runc" | "io.containerd.runc.v2" | "nvidia") {
        blocked = Some(format!("it uses the runtime {rt:?}, which Kanguro does not support"));
    }
    if !matches!(h["UsernsMode"].as_str().unwrap_or(""), "" | "host") {
        blocked = Some("it uses a custom user namespace mode".into());
    }
    let mut volumes = Vec::new();
    for m in v["Mounts"].as_array().into_iter().flatten() {
        if m["Type"] == "volume" {
            if !matches!(m["Driver"].as_str(), Some("local") | None) {
                blocked = Some(format!("volume {} uses the driver {}, which Kanguro does not have", s(&m["Name"]), s(&m["Driver"])));
            }
            volumes.push(s(&m["Name"]));
        }
        if s(&m["Source"]).ends_with("docker.sock") {
            notes.push(
                "it controls Docker through its socket; after the switch it will still see Docker's containers, not Kanguro's".into(),
            );
        }
    }
    if h["Privileged"] == true {
        notes.push("runs privileged: it has full control of the machine (kept as it was)".into());
    }
    let ld = s(&h["LogConfig"]["Type"]);
    if !matches!(ld.as_str(), "" | "json-file" | "local" | "none") {
        notes.push(format!("log driver {ld} is not available: logs will be kept in local files"));
    }
    let running = v["State"]["Running"] == true;
    let mut networks: Vec<String> = v["NetworkSettings"]["Networks"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect();
    networks.sort();
    let image = s(&v["Config"]["Image"]);
    Item {
        id: s(&v["Id"]),
        name: s(&v["Name"]).trim_start_matches('/').into(),
        database: is_database(&image),
        image,
        image_id: s(&v["Image"]),
        running,
        project: labels[L_PROJECT].as_str().map(str::to_string),
        volumes,
        networks,
        blocked,
        notes,
        restart: if h["RestartPolicy"].is_object() { h["RestartPolicy"].clone() } else { json!({"Name": "no", "MaximumRetryCount": 0}) },
    }
}

/// Connected components over shared volumes, networks, namespaces and projects.
fn group(items: Vec<Item>, raw: &BTreeMap<String, Value>) -> Vec<Group> {
    let n = items.len();
    let mut root: Vec<usize> = (0..n).collect();
    fn find(r: &mut Vec<usize>, i: usize) -> usize {
        if r[i] != i {
            let x = find(r, r[i]);
            r[i] = x;
        }
        r[i]
    }
    let mut keys: BTreeMap<String, usize> = BTreeMap::new();
    for (i, it) in items.iter().enumerate() {
        let mut k: Vec<String> = it.volumes.iter().map(|v| format!("v:{v}")).collect();
        k.extend(it.networks.iter().filter(|n| !matches!(n.as_str(), "bridge" | "host" | "none")).map(|n| format!("n:{n}")));
        k.extend(it.project.iter().map(|p| format!("p:{p}")));
        k.push(format!("c:{}", it.id));
        k.push(format!("c:{}", it.name));
        let h = &raw[&it.id]["HostConfig"];
        for m in ["NetworkMode", "IpcMode", "PidMode"] {
            k.extend(h[m].as_str().and_then(|m| m.strip_prefix("container:")).map(|c| format!("c:{c}")));
        }
        for l in h["Links"].as_array().into_iter().flatten().chain(h["VolumesFrom"].as_array().into_iter().flatten()) {
            k.push(format!("c:{}", l.as_str().unwrap_or("").trim_start_matches('/').split(':').next().unwrap_or("")));
        }
        for x in k {
            let j = *keys.entry(x).or_insert(i);
            let (a, b) = (find(&mut root, i), find(&mut root, j));
            root[a] = b;
        }
    }
    let mut out: BTreeMap<usize, Vec<Item>> = BTreeMap::new();
    for (i, it) in items.into_iter().enumerate() {
        let r = find(&mut root, i);
        out.entry(r).or_default().push(it);
    }
    let mut v: Vec<Group> = out
        .into_values()
        .map(|items| {
            let p: BTreeSet<&String> = items.iter().filter_map(|i| i.project.as_ref()).collect();
            let name = match p.len() {
                1 => p.iter().next().map(|s| s.to_string()).unwrap_or_default(),
                _ if items.len() == 1 => items[0].name.clone(),
                _ => items.iter().map(|i| i.name.clone()).collect::<Vec<_>>().join("+"),
            };
            Group { name, items }
        })
        .collect();
    // Small ones first: a problem shows up before the big ones are touched.
    v.sort_by_key(|g| (g.items.len(), g.name.clone()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    fn it(id: &str, vols: &[&str], nets: &[&str], project: Option<&str>) -> Item {
        Item {
            id: id.into(),
            name: format!("n{id}"),
            image: "x".into(),
            image_id: String::new(),
            running: true,
            project: project.map(Into::into),
            volumes: vols.iter().map(|s| s.to_string()).collect(),
            networks: nets.iter().map(|s| s.to_string()).collect(),
            database: false,
            blocked: None,
            notes: vec![],
            restart: json!({}),
        }
    }
    #[test]
    fn groups_follow_dependencies() {
        let items = vec![
            it("1", &["a"], &["bridge"], None),
            it("2", &["a"], &["bridge"], None),
            it("3", &[], &["bridge"], None),
            it("4", &[], &["net"], Some("p")),
            it("5", &[], &["net"], None),
            it("6", &[], &[], None),
        ];
        let raw = items
            .iter()
            .map(|i| (i.id.clone(), if i.id == "6" { json!({"HostConfig": {"NetworkMode": "container:4"}}) } else { json!({}) }))
            .collect();
        let g = group(items, &raw);
        let names: Vec<Vec<&str>> = g.iter().map(|g| g.items.iter().map(|i| i.id.as_str()).collect()).collect();
        assert_eq!(names, [vec!["3"], vec!["1", "2"], vec!["4", "5", "6"]]);
        assert_eq!(g[2].name, "p");
    }
    #[test]
    fn databases() {
        assert!(
            is_database("mariadb:11")
                && is_database("ghcr.io/x/postgres-ha@sha256:0")
                && is_database("bitnami/mongodb")
                && !is_database("jellyfin/jellyfin")
        );
    }
    #[test]
    fn blocks_what_cannot_come_back() {
        let v = json!({"Id": "a", "Name": "/x", "Config": {"Image": "i", "Labels": {}}, "HostConfig": {"AutoRemove": true, "Privileged": true, "LogConfig": {"Type": "journald"}}, "State": {"Running": true}, "Mounts": [{"Type": "volume", "Name": "v", "Driver": "local"}]});
        let i = item(&v);
        assert!(i.blocked.unwrap().contains("--rm"));
        assert_eq!((i.volumes.len(), i.notes.len()), (1, 2));
    }
}
