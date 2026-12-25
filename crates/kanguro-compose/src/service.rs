//! From a Compose service to container settings.

use crate::model::{Project, scalar, strings};
use kanguro_image::{ContainerConfig, Error, HealthConfig, Result};
use kanguro_net::PortMapping;
use kanguro_runtime::spec::{parse_duration, parse_size};
use kanguro_runtime::*;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const L_PROJECT: &str = "com.docker.compose.project";
pub const L_SERVICE: &str = "com.docker.compose.service";
pub const L_HASH: &str = "com.docker.compose.config-hash";
pub const L_NUMBER: &str = "com.docker.compose.container-number";
pub const L_ONEOFF: &str = "com.docker.compose.oneoff";
pub const L_DIR: &str = "com.docker.compose.project.working_dir";
pub const L_FILES: &str = "com.docker.compose.project.config_files";

const KEYS: &[&str] = &[
    "annotations",
    "attach",
    "blkio_config",
    "build",
    "cap_add",
    "cap_drop",
    "cgroup",
    "cgroup_parent",
    "command",
    "configs",
    "container_name",
    "cpu_count",
    "cpu_percent",
    "cpu_period",
    "cpu_quota",
    "cpu_shares",
    "cpus",
    "cpuset",
    "depends_on",
    "deploy",
    "develop",
    "device_cgroup_rules",
    "devices",
    "dns",
    "dns_opt",
    "dns_search",
    "domainname",
    "entrypoint",
    "env_file",
    "environment",
    "expose",
    "extends",
    "external_links",
    "extra_hosts",
    "gpus",
    "group_add",
    "healthcheck",
    "hostname",
    "image",
    "init",
    "ipc",
    "isolation",
    "labels",
    "label_file",
    "links",
    "logging",
    "mac_address",
    "mem_limit",
    "mem_reservation",
    "mem_swappiness",
    "memswap_limit",
    "network_mode",
    "networks",
    "oom_kill_disable",
    "oom_score_adj",
    "pid",
    "pids_limit",
    "platform",
    "ports",
    "post_start",
    "pre_stop",
    "privileged",
    "profiles",
    "pull_policy",
    "read_only",
    "restart",
    "runtime",
    "scale",
    "secrets",
    "security_opt",
    "shm_size",
    "stdin_open",
    "stop_grace_period",
    "stop_signal",
    "storage_opt",
    "sysctls",
    "tmpfs",
    "tty",
    "ulimits",
    "user",
    "userns_mode",
    "uts",
    "volumes",
    "volumes_from",
    "working_dir",
];
/// Accepted but without effect here; the user is told.
const IGNORED: &[&str] = &["isolation", "storage_opt", "cpu_count", "cpu_percent", "label_file"];

pub fn validate(n: &str, s: &Value, warn: &mut Vec<String>) -> Result<()> {
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(Error::Invalid(format!("invalid service name {n:?}: use letters, digits, '.', '_' and '-'")));
    }
    for k in s.as_object().into_iter().flatten().map(|x| x.0) {
        if !KEYS.contains(&k.as_str()) && !k.starts_with("x-") {
            return Err(Error::Invalid(format!("services.{n} additional properties {k:?} not allowed")));
        }
        if IGNORED.contains(&k.as_str()) {
            warn.push(format!("service {n}: {k} has no effect in Kanguro"));
        }
    }
    if s["image"].is_null() && s["build"].is_null() {
        return Err(Error::Invalid(format!("service {n:?} has neither an image nor a build context specified: invalid compose project")));
    }
    Ok(())
}

/// `src:dst[:opts]` or `dst`.
pub fn split_volume(s: &str) -> Option<(String, String, String)> {
    let p: Vec<&str> = s.split(':').collect();
    match p[..] {
        [d] => Some((String::new(), d.into(), String::new())),
        [a, b] if b.starts_with('/') => Some((a.into(), b.into(), String::new())),
        [d, o] if d.starts_with('/') => Some((String::new(), d.into(), o.into())),
        [a, b, o] => Some((a.into(), b.into(), o.into())),
        _ => None,
    }
}

/// A command as a list; strings are split like a shell would.
fn command(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Null => None,
        Value::Array(a) => Some(a.iter().map(scalar).collect()),
        v => Some(kanguro_build::dockerfile::words(&scalar(v))),
    }
}
fn bytes(v: &Value, what: &str) -> Result<i64> {
    match v {
        Value::Null => Ok(0),
        v => parse_size(&scalar(v)).map_err(|e| e.ctx(what)),
    }
}
fn nanos(v: &Value) -> Result<i64> {
    if v.is_null() { Ok(0) } else { parse_duration(&scalar(v)) }
}
fn int(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
}
fn flag(v: &Value) -> bool {
    v == true || v == "true"
}
fn map(v: &Value) -> StrMap {
    v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), scalar(v))).collect()
}
fn some(v: Vec<String>) -> Option<Vec<String>> {
    Some(v).filter(|v| !v.is_empty())
}

pub fn ports(s: &Value) -> Result<Vec<PortMapping>> {
    let mut out = Vec::new();
    for p in s["ports"].as_array().into_iter().flatten() {
        if p.is_object() {
            let host = scalar(&p["published"]);
            let ip = p["host_ip"]
                .as_str()
                .filter(|i| !i.is_empty())
                .map(|i| i.parse().map_err(|_| Error::Invalid(format!("invalid host_ip {i:?}"))))
                .transpose()?;
            let proto = p["protocol"].as_str().unwrap_or("tcp");
            let t = scalar(&p["target"]);
            out.extend(PortMapping::parse(&if host.is_empty() { format!("{t}/{proto}") } else { format!("{host}:{t}/{proto}") }, ip)?);
        } else {
            // Compose publishes on every address, as in Docker.
            out.extend(PortMapping::parse(&scalar(p), None)?);
        }
    }
    Ok(out)
}

pub fn replicas(s: &Value) -> usize {
    let d = &s["deploy"]["replicas"];
    (if !d.is_null() {
        int(d)
    } else if !s["scale"].is_null() {
        int(&s["scale"])
    } else {
        1
    })
    .max(0) as usize
}

pub fn volume_name(p: &Project, k: &str) -> String {
    let v = &p.volumes.get(k).cloned().unwrap_or_default();
    v["name"]
        .as_str()
        .or(v["external"]["name"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| if is_external(v) { k.to_string() } else { format!("{}_{k}", p.name) })
}
pub fn network_name(p: &Project, k: &str) -> String {
    let v = &p.networks.get(k).cloned().unwrap_or_default();
    v["name"]
        .as_str()
        .or(v["external"]["name"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| if is_external(v) { k.to_string() } else { format!("{}_{k}", p.name) })
}
pub fn is_external(v: &Value) -> bool {
    flag(&v["external"]) || v["external"].is_object()
}

pub fn image_name(p: &Project, n: &str) -> String {
    p.services[n]["image"].as_str().map(str::to_string).unwrap_or_else(|| format!("{}-{n}", p.name))
}

/// Where configs and secrets given inline are written, readable only by root.
pub fn files_dir(e: &Engine, p: &Project) -> PathBuf {
    e.paths.root.join("compose").join(&p.name)
}

fn file_mount(e: &Engine, p: &Project, kind: &str, r: &Value) -> Result<Mount> {
    let (src, long) = if r.is_object() { (scalar(&r["source"]), r.clone()) } else { (scalar(r), json!({})) };
    let def = if kind == "secrets" { &p.secrets[&src] } else { &p.configs[&src] };
    let target = match long["target"].as_str() {
        Some(t) if t.starts_with('/') => t.to_string(),
        Some(t) if kind == "secrets" => format!("/run/secrets/{t}"),
        Some(t) => format!("/{t}"),
        None if kind == "secrets" => format!("/run/secrets/{src}"),
        None => format!("/{src}"),
    };
    let body = def["content"].as_str().map(str::to_string).or_else(|| def["environment"].as_str().and_then(|v| p.env.get(v).cloned()));
    let file = match (def["file"].as_str(), body) {
        (Some(f), _) => {
            if !Path::new(f).exists() {
                return Err(Error::NotFound(format!("{} {src}: file {f} does not exist", kind.trim_end_matches('s'))));
            }
            PathBuf::from(f)
        }
        (_, Some(b)) => {
            let d = files_dir(e, p).join(kind);
            std::fs::create_dir_all(&d)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(files_dir(e, p), std::fs::Permissions::from_mode(0o700))?;
            let f = d.join(kanguro_image::Digest::of(format!("{src}\0{b}").as_bytes()).short());
            kanguro_image::fsutil::write_atomic_mode(&f, b.as_bytes(), 0o444)?;
            let mode =
                long["mode"].as_u64().map(|m| m as u32).or_else(|| long["mode"].as_str().and_then(|m| u32::from_str_radix(m, 8).ok()));
            if let Some(m) = mode {
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(m))?;
            }
            f
        }
        _ if is_external(def) => {
            return Err(Error::Unsupported(format!(
                "external {kind} need Swarm, which Kanguro does not have: use file: or environment: for {src}"
            )));
        }
        _ => {
            return Err(Error::Invalid(format!(
                "{} {src} has no file, environment or content (or its variable is not set)",
                kind.trim_end_matches('s')
            )));
        }
    };
    Ok(Mount { typ: "bind".into(), source: file.display().to_string(), target, read_only: true, ..Default::default() })
}

/// Build the creation request of replica `num`. References to other services
/// (`network_mode: service:x`...) are resolved with `id_of`.
pub fn body(e: &Engine, p: &Project, n: &str, num: usize, id_of: &dyn Fn(&str) -> Result<String>) -> Result<(String, CreateBody)> {
    let s = &p.services[n];
    let g = |k: &str| s[k].as_str().unwrap_or("").to_string();
    let ports = ports(s)?;
    let mut bindings = PortMap::new();
    let mut exposed: BTreeMap<String, Value> = BTreeMap::new();
    for m in &ports {
        let k = format!("{}/{}", m.container_port, m.proto.as_str());
        exposed.insert(k.clone(), json!({}));
        bindings.entry(k).or_insert_with(|| Some(vec![])).get_or_insert_default().push(PortBinding {
            host_ip: m.host_ip.map(|i| i.to_string()).unwrap_or_default(),
            host_port: if m.host_port == 0 { String::new() } else { m.host_port.to_string() },
        });
    }
    for x in strings(&s["expose"]) {
        let (a, b, pr) = kanguro_net::model::split_port(&x)?;
        exposed.extend((a..=b).map(|q| (format!("{q}/{}", pr.as_str()), json!({}))));
    }

    let h = &s["healthcheck"];
    let healthcheck = if h.is_null() {
        None
    } else if flag(&h["disable"]) {
        Some(HealthConfig { test: vec!["NONE".into()], ..Default::default() })
    } else {
        Some(HealthConfig {
            test: match &h["test"] {
                Value::Null => vec![],
                Value::Array(_) => strings(&h["test"]),
                t => vec!["CMD-SHELL".into(), scalar(t)],
            },
            interval: nanos(&h["interval"])?,
            timeout: nanos(&h["timeout"])?,
            start_period: nanos(&h["start_period"])?,
            start_interval: nanos(&h["start_interval"])?,
            retries: int(&h["retries"]),
        })
    };
    let mut labels = map(&s["labels"]);
    labels.extend([
        (L_PROJECT.to_string(), p.name.clone()),
        (L_SERVICE.into(), n.into()),
        (L_NUMBER.into(), num.to_string()),
        (L_ONEOFF.into(), "False".into()),
        (L_DIR.into(), p.dir.display().to_string()),
        (L_FILES.into(), p.files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(",")),
        ("com.docker.compose.version".into(), concat!("kanguro-", env!("CARGO_PKG_VERSION")).into()),
    ]);

    let mut binds = Vec::new();
    let mut mounts = Vec::new();
    let mut anon = BTreeMap::new();
    for v in s["volumes"].as_array().into_iter().flatten() {
        if let Value::String(x) = v {
            let (src, dst, opt) = split_volume(x).ok_or_else(|| Error::Invalid(format!("service {n}: invalid volume {x:?}")))?;
            if src.is_empty() {
                anon.insert(dst, json!({}));
                continue;
            }
            let src = if src.starts_with('/') { src } else { volume_name(p, &src) };
            binds.push(if opt.is_empty() { format!("{src}:{dst}") } else { format!("{src}:{dst}:{opt}") });
            continue;
        }
        let t = v["type"].as_str().unwrap_or("volume");
        let mut m = Mount {
            typ: t.into(),
            source: v["source"].as_str().unwrap_or("").into(),
            target: v["target"].as_str().unwrap_or("").into(),
            read_only: flag(&v["read_only"]),
            ..Default::default()
        };
        match t {
            "volume" => {
                if !m.source.is_empty() {
                    m.source = volume_name(p, &m.source);
                }
                m.volume_options = Some(json!({"NoCopy": v["volume"]["nocopy"] == true, "Subpath": v["volume"]["subpath"]}));
            }
            "bind" => {
                m.bind_options =
                    Some(json!({"Propagation": v["bind"]["propagation"], "CreateMountpoint": v["bind"]["create_host_path"] != false}))
            }
            "tmpfs" => m.tmpfs_options = Some(json!({"SizeBytes": bytes(&v["tmpfs"]["size"], "tmpfs size")?, "Mode": v["tmpfs"]["mode"]})),
            _ => {}
        }
        mounts.push(m);
    }
    for k in ["configs", "secrets"] {
        for r in s[k].as_array().into_iter().flatten() {
            mounts.push(file_mount(e, p, k, r)?);
        }
    }

    let d = &s["deploy"]["resources"];
    let pick = |a: &Value, b: &Value| if a.is_null() { b.clone() } else { a.clone() };
    let cpus = scalar(&pick(&s["cpus"], &d["limits"]["cpus"]));
    let mut requests: Vec<DeviceRequest> = Vec::new();
    for r in d["reservations"]["devices"].as_array().into_iter().flatten() {
        requests.push(DeviceRequest {
            driver: r["driver"].as_str().unwrap_or("").into(),
            count: if r["count"] == "all" || (r["count"].is_null() && r["device_ids"].is_null()) { -1 } else { int(&r["count"]) },
            device_ids: strings(&r["device_ids"]),
            capabilities: vec![strings(&r["capabilities"])],
            ..Default::default()
        });
    }
    match &s["gpus"] {
        Value::Null => {}
        Value::Array(a) => requests.extend(a.iter().map(|r| DeviceRequest {
            count: if r["count"].is_null() || r["count"] == "all" { -1 } else { int(&r["count"]) },
            device_ids: strings(&r["device_ids"]),
            capabilities: vec![vec!["gpu".into()]],
            ..Default::default()
        })),
        g => requests.push(DeviceRequest {
            count: if g == "all" { -1 } else { int(g) },
            capabilities: vec![vec!["gpu".into()]],
            ..Default::default()
        }),
    }
    let mut ulimits = Vec::new();
    for (k, v) in s["ulimits"].as_object().into_iter().flatten() {
        let (soft, hard) = if v.is_object() { (int(&v["soft"]), int(&v["hard"])) } else { (int(v), int(v)) };
        ulimits.push(Ulimit { name: k.clone(), soft, hard });
    }
    let resources = Resources {
        memory: bytes(&pick(&s["mem_limit"], &d["limits"]["memory"]), "memory limit")?,
        memory_reservation: bytes(&pick(&s["mem_reservation"], &d["reservations"]["memory"]), "memory reservation")?,
        memory_swap: bytes(&s["memswap_limit"], "memswap_limit")?,
        memory_swappiness: s["mem_swappiness"].as_i64(),
        nano_cpus: if cpus.is_empty() {
            0
        } else {
            (cpus.parse::<f64>().map_err(|_| Error::Invalid(format!("service {n}: invalid cpus {cpus:?}")))? * 1e9) as i64
        },
        cpu_shares: int(&s["cpu_shares"]),
        cpu_period: nanos(&s["cpu_period"]).map(|_| int(&s["cpu_period"]))?,
        cpu_quota: int(&s["cpu_quota"]),
        cpuset_cpus: scalar(&s["cpuset"]),
        pids_limit: Some(int(&pick(&s["pids_limit"], &d["limits"]["pids"]))).filter(|p| *p != 0),
        blkio_weight: int(&s["blkio_config"]["weight"]) as u16,
        cgroup_parent: g("cgroup_parent"),
        devices: s["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| match v {
                Value::Object(_) => Ok(DeviceMapping {
                    path_on_host: scalar(&v["source"]),
                    path_in_container: scalar(&v["target"]),
                    cgroup_permissions: v["permissions"].as_str().unwrap_or("rwm").into(),
                }),
                v if scalar(v).contains('=') => Ok(DeviceMapping { path_on_host: scalar(v), ..Default::default() }),
                v => DeviceMapping::parse(&scalar(v)),
            })
            .collect::<Result<_>>()?,
        device_cgroup_rules: some(strings(&s["device_cgroup_rules"])),
        device_requests: Some(requests).filter(|r| !r.is_empty()),
        oom_kill_disable: s["oom_kill_disable"].as_bool(),
        ulimits: Some(ulimits).filter(|u| !u.is_empty()),
        ..Default::default()
    };

    // `service:x` becomes the container of that service.
    let refer = |k: &str| -> Result<String> {
        let m = g(k);
        match m.strip_prefix("service:") {
            Some(o) => Ok(format!("container:{}", id_of(o)?)),
            None => Ok(m),
        }
    };
    let mut endpoints: BTreeMap<String, Option<EndpointSettings>> = BTreeMap::new();
    let mut mode = refer("network_mode")?;
    if mode.is_empty() {
        let nets = s["networks"].as_object().cloned().unwrap_or_else(|| Map::from_iter([("default".to_string(), Value::Null)]));
        let mut main: Option<(i64, String)> = None;
        for (k, v) in &nets {
            let name = network_name(p, k);
            let mut aliases = strings(&v["aliases"]);
            aliases.push(n.to_string());
            let ip = EndpointIpam {
                ipv4_address: v["ipv4_address"].as_str().unwrap_or("").into(),
                ipv6_address: v["ipv6_address"].as_str().unwrap_or("").into(),
                ..Default::default()
            };
            let prio = int(&v["gw_priority"]).max(int(&v["priority"]));
            if main.as_ref().is_none_or(|(m, _)| prio > *m) {
                main = Some((prio, name.clone()));
            }
            endpoints.insert(
                name,
                Some(EndpointSettings {
                    aliases: Some(aliases),
                    ipam_config: Some(ip).filter(|i| *i != EndpointIpam::default()),
                    mac_address: v["mac_address"].as_str().unwrap_or("").into(),
                    driver_opts: Some(map(&v["driver_opts"])).filter(|o| !o.is_empty()),
                    gw_priority: int(&v["gw_priority"]),
                    ..Default::default()
                }),
            );
        }
        mode = main.map(|m| m.1).unwrap_or_else(|| "none".into());
    }
    let restart = match s["restart"].as_str() {
        Some(r) => RestartPolicy::parse(r)?,
        None => {
            let r = &s["deploy"]["restart_policy"];
            match r["condition"].as_str() {
                Some("any") => RestartPolicy { name: "always".into(), maximum_retry_count: 0 },
                Some("on-failure") => RestartPolicy { name: "on-failure".into(), maximum_retry_count: int(&r["max_attempts"]) },
                _ => RestartPolicy::default(),
            }
        }
    };
    let container_of = |l: String| -> Result<String> {
        if let Some(c) = l.strip_prefix("container:") {
            return Ok(c.to_string());
        }
        let (a, m) = l.split_once(':').unwrap_or((&l, ""));
        Ok(if m.is_empty() { id_of(a)? } else { format!("{}:{m}", id_of(a)?) })
    };
    let host_config = HostConfig {
        binds: some(binds),
        mounts: Some(mounts).filter(|m| !m.is_empty()),
        log_config: LogConfig { typ: s["logging"]["driver"].as_str().unwrap_or("").into(), config: map(&s["logging"]["options"]) },
        network_mode: mode,
        port_bindings: bindings,
        restart_policy: restart,
        volumes_from: some(strings(&s["volumes_from"]).into_iter().map(container_of).collect::<Result<_>>()?),
        cap_add: some(strings(&s["cap_add"])),
        cap_drop: some(strings(&s["cap_drop"])),
        cgroupns_mode: g("cgroup"),
        dns: strings(&s["dns"]),
        dns_options: strings(&s["dns_opt"]),
        dns_search: strings(&s["dns_search"]),
        extra_hosts: some(
            s["extra_hosts"]
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(k, v)| strings(v).into_iter().map(move |ip| format!("{k}:{ip}")))
                .collect(),
        ),
        group_add: some(strings(&s["group_add"])),
        ipc_mode: refer("ipc")?,
        pid_mode: refer("pid")?,
        oom_score_adj: int(&s["oom_score_adj"]),
        privileged: flag(&s["privileged"]),
        readonly_rootfs: flag(&s["read_only"]),
        security_opt: some(strings(&s["security_opt"]).into_iter().map(|o| load_seccomp(o, &p.dir)).collect::<Result<_>>()?),
        tmpfs: Some(
            strings(&s["tmpfs"])
                .into_iter()
                .map(|t| t.split_once(':').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((t.clone(), String::new())))
                .collect::<StrMap>(),
        )
        .filter(|t| !t.is_empty()),
        uts_mode: g("uts"),
        userns_mode: g("userns_mode"),
        shm_size: bytes(&s["shm_size"], "shm_size")?,
        sysctls: Some(map(&s["sysctls"])).filter(|m| !m.is_empty()),
        runtime: g("runtime"),
        init: s["init"].as_bool(),
        resources,
        ..Default::default()
    };
    let config = ContainerConfig {
        hostname: g("hostname"),
        domainname: g("domainname"),
        user: scalar(&s["user"]),
        exposed_ports: exposed,
        tty: flag(&s["tty"]),
        open_stdin: flag(&s["stdin_open"]),
        env: s["environment"].as_object().into_iter().flatten().map(|(k, v)| format!("{k}={}", scalar(v))).collect(),
        cmd: command(&s["command"]),
        entrypoint: command(&s["entrypoint"]).map(|v| if v.is_empty() { vec![String::new()] } else { v }),
        healthcheck,
        image: image_name(p, n),
        volumes: anon,
        working_dir: g("working_dir"),
        mac_address: s["mac_address"].as_str().map(str::to_string),
        labels,
        stop_signal: s["stop_signal"].as_str().map(str::to_string),
        stop_timeout: if s["stop_grace_period"].is_null() {
            None
        } else {
            Some((nanos(&s["stop_grace_period"])? + 999_999_999) / 1_000_000_000)
        },
        ..Default::default()
    };
    let name = s["container_name"].as_str().map(str::to_string).unwrap_or_else(|| format!("{}-{n}-{num}", p.name));
    Ok((name, CreateBody { config, host_config, networking_config: NetworkingConfig { endpoints_config: endpoints } }))
}
fn load_seccomp(o: String, dir: &Path) -> Result<String> {
    match o.strip_prefix("seccomp:").or(o.strip_prefix("seccomp=")) {
        Some(f) if f != "unconfined" && f != "builtin" => {
            let p = dir.join(f);
            Ok(format!(
                "seccomp={}",
                std::fs::read_to_string(&p).map_err(|e| Error::NotFound(format!("seccomp profile {}: {e}", p.display())))?
            ))
        }
        _ => Ok(o),
    }
}

/// Changes when anything that affects the container changes.
pub fn hash(b: &CreateBody, image_id: &str) -> Result<String> {
    let mut b = b.clone();
    b.config.labels.retain(|k, _| !k.starts_with("com.docker.compose."));
    Ok(kanguro_image::Digest::of(format!("{}{image_id}", serde_json::to_string(&b)?).as_bytes()).hex().to_string())
}
