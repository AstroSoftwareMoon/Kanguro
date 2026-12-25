//! Docker-shaped JSON for `inspect` and container listings.

use crate::types::*;
use crate::{Engine, Result};
use kanguro_net::{Endpoint, Network, PortMapping};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub fn parse_time(s: &str) -> Option<kanguro_image::time::Time> {
    kanguro_image::time::Time::parse(s)
}

/// `3 minutes`, `About an hour`, like the Docker CLI.
pub fn human_duration(secs: i64) -> String {
    let (m, h, d) = (secs / 60, secs / 3600, secs / 86_400);
    match secs {
        s if s < 1 => "Less than a second".into(),
        1 => "1 second".into(),
        s if s < 60 => format!("{s} seconds"),
        _ if m == 1 => "About a minute".into(),
        _ if m < 60 => format!("{m} minutes"),
        _ if h == 1 => "About an hour".into(),
        _ if h < 48 => format!("{h} hours"),
        _ if d < 14 => format!("{d} days"),
        _ if d < 60 => format!("{} weeks", d / 7),
        _ if d < 730 => format!("{} months", d / 30),
        _ => format!("{} years", d / 365),
    }
}
fn ago(t: &str) -> String {
    parse_time(t).map(|t| human_duration(t.seconds_ago())).unwrap_or_else(|| "some time".into())
}

pub fn status_text(s: &State) -> String {
    match s.status {
        Status::Created => "Created".into(),
        Status::Dead => "Dead".into(),
        Status::Restarting => format!("Restarting ({}) {} ago", s.exit_code, ago(&s.finished_at)),
        Status::Exited => format!("Exited ({}) {} ago", s.exit_code, ago(&s.finished_at)),
        Status::Paused => format!("Up {} (Paused)", ago(&s.started_at)),
        Status::Running => {
            let h = match s.health.as_ref().map(|h| h.status.as_str()) {
                Some("starting") => " (health: starting)".into(),
                Some(x) if !x.is_empty() => format!(" ({x})"),
                _ => String::new(),
            };
            format!("Up {}{h}", ago(&s.started_at))
        }
    }
}

/// Published ports in the API's list format. `None` addresses become both the
/// IPv4 and IPv6 wildcard, as Docker reports them.
fn addresses(p: &PortMapping) -> Vec<String> {
    match p.host_ip {
        Some(ip) => vec![ip.to_string()],
        None if kanguro_net::manager::ipv6_available() => vec!["0.0.0.0".into(), "::".into()],
        None => vec!["0.0.0.0".into()],
    }
}
pub fn port_list(c: &Container, s: &State) -> Vec<Value> {
    let mut v: Vec<Value> = Vec::new();
    for p in &s.ports {
        for ip in addresses(p) {
            v.push(json!({"IP": ip, "PrivatePort": p.container_port, "PublicPort": p.host_port, "Type": p.proto.as_str()}));
        }
    }
    if s.status.is_up() {
        for k in c.config.exposed_ports.keys() {
            if let Ok((a, b, pr)) = kanguro_net::model::split_port(k) {
                for n in a..=b {
                    if !s.ports.iter().any(|p| p.container_port == n && p.proto == pr) {
                        v.push(json!({"PrivatePort": n, "Type": pr.as_str()}));
                    }
                }
            }
        }
    }
    v
}
fn port_map(c: &Container, s: &State) -> Value {
    let mut m = Map::new();
    for k in c.config.exposed_ports.keys().chain(c.host_config.port_bindings.keys()) {
        if s.status.is_up() {
            m.insert(k.clone(), Value::Null);
        }
    }
    for p in &s.ports {
        let k = format!("{}/{}", p.container_port, p.proto.as_str());
        let e = m.entry(k).or_insert(Value::Null);
        if e.is_null() {
            *e = json!([]);
        }
        for ip in addresses(p) {
            e.as_array_mut().expect("array").push(json!({"HostIp": ip, "HostPort": p.host_port.to_string()}));
        }
    }
    Value::Object(m)
}

pub fn endpoint_json(s: &EndpointSettings, n: Option<&Network>, e: Option<&Endpoint>, id: &str) -> Value {
    let v4 = n.and_then(|n| n.v4());
    let v6 = n.and_then(|n| n.v6());
    let on4 = e.and_then(|e| e.ipv4);
    let on6 = e.and_then(|e| e.ipv6);
    let mut names: Vec<String> = e.map(|e| e.aliases.clone()).or(s.aliases.clone()).unwrap_or_default();
    if let Some(e) = e {
        names.insert(0, e.container_name.clone());
    }
    names.push(id[..12.min(id.len())].to_string());
    let mut seen = std::collections::BTreeSet::new();
    names.retain(|n| seen.insert(n.clone()));
    json!({
        "IPAMConfig": s.ipam_config,
        "Links": s.links,
        "Aliases": s.aliases,
        "DriverOpts": s.driver_opts,
        "GwPriority": s.gw_priority,
        "NetworkID": n.map(|n| n.id.clone()).unwrap_or_default(),
        "EndpointID": e.map(|e| e.id.clone()).unwrap_or_default(),
        "MacAddress": e.map(|e| e.mac.clone()).unwrap_or_default(),
        "Gateway": on4.and(v4).map(|v| v.1.to_string()).unwrap_or_default(),
        "IPAddress": on4.map(|i| i.to_string()).unwrap_or_default(),
        "IPPrefixLen": on4.and(v4).map(|v| v.0.prefix).unwrap_or(0),
        "IPv6Gateway": on6.and(v6).map(|v| v.1.to_string()).unwrap_or_default(),
        "GlobalIPv6Address": on6.map(|i| i.to_string()).unwrap_or_default(),
        "GlobalIPv6PrefixLen": on6.and(v6).map(|v| v.0.prefix).unwrap_or(0),
        "DNSNames": n.filter(|n| n.has_dns()).map(|_| names),
    })
}

impl Engine {
    fn networks_json(&self, c: &Container) -> Value {
        let eps = self.endpoints(c);
        let mut m = Map::new();
        for (k, s) in &c.networks {
            let n = self.nets.get(k).ok();
            m.insert(k.clone(), endpoint_json(s, n.as_ref(), eps.get(k), &c.id));
        }
        if matches!(c.net_mode(), "host" | "none") {
            let n = self.nets.get(c.net_mode()).ok();
            m.insert(c.net_mode().into(), endpoint_json(&Default::default(), n.as_ref(), None, &c.id));
        }
        Value::Object(m)
    }

    pub fn state_json(&self, s: &State) -> Value {
        let mut v = json!({
            "Status": s.status,
            "Running": s.status.is_up() || s.status == Status::Restarting,
            "Paused": s.status == Status::Paused,
            "Restarting": s.status == Status::Restarting,
            "OOMKilled": s.oom_killed,
            "Dead": s.status == Status::Dead,
            "Pid": s.pid,
            "ExitCode": s.exit_code,
            "Error": s.error,
            "StartedAt": s.started_at,
            "FinishedAt": s.finished_at,
        });
        if let Some(h) = &s.health {
            v["Health"] = json!(h);
        }
        v
    }

    pub fn inspect(&self, key: &str, size: bool) -> Result<Value> {
        let c = self.find(key)?;
        let s = self.state(&c.id);
        let d = self.paths.container(&c.id);
        let argv = c.argv();
        let nets = self.networks_json(&c);
        let ports = port_map(&c, &s);
        let mut settings = json!({
            "Bridge": "", "SandboxID": if s.status.is_up() { c.id.as_str() } else { "" },
            "SandboxKey": if s.status.is_up() && !c.host_config.net_is_shared() { self.paths.netns(&c.id).display().to_string() } else { String::new() },
            "Ports": ports, "Networks": nets,
        });
        // The default network is also described at the top level for old clients.
        let main = &settings["Networks"]["bridge"].clone();
        for k in
            ["EndpointID", "Gateway", "GlobalIPv6Address", "GlobalIPv6PrefixLen", "IPAddress", "IPPrefixLen", "IPv6Gateway", "MacAddress"]
        {
            settings[k] = if main.is_object() {
                main[k].clone()
            } else if k.ends_with("Len") {
                json!(0)
            } else {
                json!("")
            };
        }
        let mut cfg = serde_json::to_value(&c.config)?;
        cfg["Volumes"] = if c.config.volumes.is_empty() { Value::Null } else { json!(c.config.volumes) };
        let log = if c.log_driver() == "none" { String::new() } else { self.log_path(&c).display().to_string() };
        if !log.is_empty() && !std::path::Path::new(&log).exists() {
            // Wings stats and truncates this path before the first start.
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(&log);
        }
        let mut v = json!({
            "Id": c.id,
            "Created": c.created,
            "Path": argv.first().cloned().unwrap_or_default(),
            "Args": argv.get(1..).unwrap_or_default(),
            "State": self.state_json(&s),
            "Image": c.image_id,
            "ResolvConfPath": d.join("resolv.conf"),
            "HostnamePath": d.join("hostname"),
            "HostsPath": d.join("hosts"),
            "LogPath": log,
            "Name": format!("/{}", c.name),
            "RestartCount": s.restart_count,
            "Driver": "overlay2",
            "Platform": "linux",
            "MountLabel": "", "ProcessLabel": "",
            "AppArmorProfile": if crate::security::apparmor_enabled() && !c.host_config.privileged { crate::security::APPARMOR_PROFILE } else { "" },
            "ExecIDs": null,
            "HostConfig": host_config(&c),
            "GraphDriver": {"Name": "overlay2", "Data": {"UpperDir": d.join("upper"), "MergedDir": d.join("merged"), "WorkDir": d.join("work"),
                "LowerDir": c.layers.iter().rev().map(|l| self.store.layer_diff(l).display().to_string()).collect::<Vec<_>>().join(":")}},
            "Mounts": public_mounts(&c),
            "Config": cfg,
            "NetworkSettings": settings,
        });
        if size {
            let rw = kanguro_image::fsutil::dir_size(&d.join("upper"));
            v["SizeRw"] = json!(rw);
            v["SizeRootFs"] = json!(rw + c.layers.iter().filter_map(|l| self.store.layer_meta(l).ok()).map(|m| m.size).sum::<u64>());
        }
        Ok(v)
    }

    /// Entry of `GET /containers/json`.
    pub fn summary(&self, c: &Container, s: &State, size: bool) -> Value {
        let mut v = json!({
            "Id": c.id,
            "Names": [format!("/{}", c.name)],
            "Image": c.config.image,
            "ImageID": c.image_id,
            "Command": c.argv().iter().map(|a| if a.contains(' ') { format!("'{a}'") } else { a.clone() }).collect::<Vec<_>>().join(" "),
            "Created": parse_time(&c.created).map(|t| t.unix()).unwrap_or(0),
            "Ports": port_list(c, s),
            "Labels": c.config.labels,
            "State": s.status,
            "Status": status_text(s),
            "HostConfig": {"NetworkMode": c.host_config.network_mode},
            "NetworkSettings": {"Networks": self.networks_json(c)},
            "Mounts": public_mounts(c),
        });
        if size {
            v["SizeRw"] = json!(kanguro_image::fsutil::dir_size(&self.paths.container(&c.id).join("upper")));
            v["SizeRootFs"] = json!(c.layers.iter().filter_map(|l| self.store.layer_meta(l).ok()).map(|m| m.size).sum::<u64>());
        }
        v
    }

    pub fn network_json(&self, n: &Network, containers: bool) -> Value {
        let mut m: BTreeMap<String, Value> = BTreeMap::new();
        if containers {
            let (v4, v6) = (n.v4(), n.v6());
            for (id, e) in self.nets.state(&n.id).endpoints {
                m.insert(
                    id,
                    json!({"Name": e.container_name, "EndpointID": e.id, "MacAddress": e.mac,
                        "IPv4Address": e.ipv4.zip(v4).map(|(a, (c, _))| format!("{a}/{}", c.prefix)).unwrap_or_default(),
                        "IPv6Address": e.ipv6.zip(v6).map(|(a, (c, _))| format!("{a}/{}", c.prefix)).unwrap_or_default()}),
                );
            }
        }
        let mut v = json!({
            "Name": n.name, "Id": n.id, "Created": n.created, "Scope": "local", "Driver": n.driver, "EnableIPv4": true, "EnableIPv6": n.enable_ipv6,
            "IPAM": n.ipam, "Internal": n.internal, "Attachable": n.attachable, "Ingress": false, "ConfigFrom": {"Network": ""}, "ConfigOnly": false,
            "Options": n.options, "Labels": n.labels,
        });
        if containers {
            v["Containers"] = json!(m);
        }
        v
    }
}

fn public_mounts(c: &Container) -> Vec<Value> {
    c.mounts
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(MountPoint { kanguro_options: vec![], ..m.clone() }).unwrap_or_default();
            if m.typ == "tmpfs" {
                v["Source"] = json!("");
            }
            v
        })
        .collect()
}

/// `docker image inspect`.
pub fn image(e: &Engine, name: &str) -> Result<Value> {
    let i = e.store.resolve(name)?;
    let c = e.store.config(&i.id)?;
    let digests: Vec<String> =
        i.repo_digests.iter().map(|d| kanguro_image::Reference::parse(d).map(|r| r.familiar()).unwrap_or_else(|_| d.clone())).collect();
    let mut cfg = serde_json::to_value(&c.config)?;
    if c.config.volumes.is_empty() {
        cfg["Volumes"] = Value::Null;
    }
    let mut v = json!({
        "Id": i.id,
        "RepoTags": e.store.tags_of(&i.id),
        "RepoDigests": digests,
        "Parent": i.parent.map(|p| p.to_string()).unwrap_or_default(),
        "Comment": c.history.last().and_then(|h| h.comment.clone()).unwrap_or_default(),
        "Created": c.created,
        "DockerVersion": "",
        "Author": c.author.unwrap_or_default(),
        "Config": cfg,
        "Architecture": c.architecture,
        "Os": if c.os.is_empty() { "linux".into() } else { c.os },
        "Size": i.size,
        "GraphDriver": {"Name": "overlay2", "Data": {}},
        "RootFS": {"Type": "layers", "Layers": c.rootfs.diff_ids},
        "Metadata": {"LastTagTime": i.last_tagged.unwrap_or_else(|| ZERO_TIME.into())},
    });
    if let Some(x) = c.variant {
        v["Variant"] = json!(x);
    }
    Ok(v)
}

/// Highest Docker API version we answer to, and the lowest.
pub const API_VERSION: &str = "1.51";
pub const MIN_API_VERSION: &str = "1.24";

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim().to_string()
}

/// `GET /version`.
pub fn version() -> Value {
    let v = env!("CARGO_PKG_VERSION");
    json!({
        "Platform": {"Name": "Kanguro"},
        "Components": [{"Name": "Engine", "Version": v, "Details": {"ApiVersion": API_VERSION, "MinAPIVersion": MIN_API_VERSION, "Os": "linux", "Arch": kanguro_image::config::host_arch(), "KernelVersion": kernel(), "Experimental": "false"}}],
        "Version": v,
        "ApiVersion": API_VERSION,
        "MinAPIVersion": MIN_API_VERSION,
        "GitCommit": option_env!("KANGURO_COMMIT").unwrap_or(""),
        "GoVersion": "",
        "Os": "linux",
        "Arch": kanguro_image::config::host_arch(),
        "KernelVersion": kernel(),
        "BuildTime": "",
    })
}

/// `GET /info`.
pub fn info(e: &Engine) -> Result<Value> {
    let st: Vec<Status> = e.containers()?.iter().map(|c| e.state(&c.id).status).collect();
    let n = |f: &dyn Fn(Status) -> bool| st.iter().filter(|s| f(**s)).count();
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let osv = |k: &str| os.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim_matches('"').to_string()).unwrap_or_default();
    let mem = std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse::<u64>().ok())
        .unwrap_or(0)
        * 1024;
    let v2 = crate::cgroup::is_v2();
    let mut sec = vec!["name=seccomp,profile=builtin".to_string()];
    if crate::security::apparmor_enabled() {
        sec.insert(0, "name=apparmor".into());
    }
    if v2 {
        sec.push("name=cgroupns".into());
    }
    if e.paths.rootless {
        sec.push("name=rootless".into());
    }
    let mut warnings: Vec<String> = Vec::new();
    if !v2 {
        warnings.push("WARNING: this machine does not use cgroup v2: resource limits may not work".into());
    } else if !crate::cgroup::swap_supported() {
        warnings.push("WARNING: No swap limit support".into());
    }
    let arch = std::env::consts::ARCH;
    Ok(json!({
        "ID": e.nets.get("bridge").map(|n| n.id).unwrap_or_default(),
        "Containers": st.len(),
        "ContainersRunning": n(&|s| s == Status::Running || s == Status::Restarting),
        "ContainersPaused": n(&|s| s == Status::Paused),
        "ContainersStopped": n(&|s| matches!(s, Status::Exited | Status::Created | Status::Dead)),
        "Images": e.store.images()?.len(),
        "Driver": "overlay2",
        "DriverStatus": [["Backing Filesystem", "extfs"], ["Supports d_type", "true"], ["Using metacopy", "false"], ["Native Overlay Diff", "true"], ["userxattr", e.paths.rootless.to_string()]],
        "Plugins": {"Volume": ["local"], "Network": ["bridge", "host", "null"], "Authorization": null, "Log": ["json-file", "local", "none"]},
        "MemoryLimit": true, "SwapLimit": crate::cgroup::swap_supported(), "CpuCfsPeriod": true, "CpuCfsQuota": true, "CPUShares": true, "CPUSet": true, "PidsLimit": true,
        "IPv4Forwarding": true, "OomKillDisable": !v2, "Debug": false, "NFd": 0, "NGoroutines": 0, "NEventsListener": 0,
        "SystemTime": kanguro_image::fsutil::now(),
        "LoggingDriver": "json-file",
        "CgroupDriver": "cgroupfs",
        "BridgeNfIptables": sysctl("net/bridge/bridge-nf-call-iptables"), "BridgeNfIp6tables": sysctl("net/bridge/bridge-nf-call-ip6tables"),
        "CgroupVersion": if v2 { "2" } else { "1" },
        "KernelVersion": kernel(),
        "OperatingSystem": osv("PRETTY_NAME="),
        "OSVersion": osv("VERSION_ID="),
        "OSType": "linux",
        "Architecture": arch,
        "NCPU": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "MemTotal": mem,
        "IndexServerAddress": "https://index.docker.io/v1/",
        "RegistryConfig": {"IndexConfigs": {"docker.io": {"Name": "docker.io", "Mirrors": [], "Secure": true, "Official": true}}, "InsecureRegistryCIDRs": ["::1/128", "127.0.0.0/8"], "Mirrors": null},
        "GenericResources": null,
        "DockerRootDir": e.paths.root,
        "HttpProxy": "", "HttpsProxy": "", "NoProxy": "",
        "Name": nix::unistd::gethostname().ok().and_then(|h| h.into_string().ok()).unwrap_or_default(),
        "Labels": [],
        "ExperimentalBuild": false,
        "ServerVersion": env!("CARGO_PKG_VERSION"),
        "Runtimes": {"runc": {"path": "kanguro oci"}},
        "DefaultRuntime": "runc",
        "Swarm": {"NodeID": "", "NodeAddr": "", "LocalNodeState": "inactive", "ControlAvailable": false, "Error": "", "RemoteManagers": null},
        "LiveRestoreEnabled": true,
        "Isolation": "", "InitBinary": "kanguro",
        "ContainerdCommit": {"ID": ""}, "RuncCommit": {"ID": ""}, "InitCommit": {"ID": ""},
        "SecurityOptions": sec,
        "CDISpecDirs": crate::cdi::DIRS,
        "Warnings": warnings,
    }))
}

/// Entry of `GET /images/json`.
pub fn image_summary(e: &Engine, i: &kanguro_image::Image, containers: &[Container]) -> Value {
    let c = e.store.config(&i.id).unwrap_or_default();
    let dg: Vec<String> = i.repo_digests.iter().filter_map(|d| kanguro_image::Reference::parse(d).ok()).map(|r| r.familiar()).collect();
    json!({
        "Id": i.id, "ParentId": i.parent.as_ref().map(|p| p.to_string()).unwrap_or_default(), "RepoTags": e.store.tags_of(&i.id), "RepoDigests": dg,
        "Created": c.created.as_deref().and_then(parse_time).map(|t| t.unix()).unwrap_or(0), "Size": i.size, "SharedSize": -1,
        "Labels": c.config.labels, "Containers": containers.iter().filter(|c| c.image_id.as_ref() == Some(&i.id)).count(),
    })
}

/// `GET /system/df`.
pub fn disk_usage(e: &Engine) -> Result<Value> {
    let cs = e.containers()?;
    let layers: u64 = std::fs::read_dir(e.paths.root.join("layers"))?
        .flatten()
        .filter_map(|d| kanguro_image::Digest::from_hex(&d.file_name().to_string_lossy()).ok())
        .filter_map(|d| e.store.layer_meta(&d).ok())
        .map(|m| m.size)
        .sum();
    let blobs: u64 =
        std::fs::read_dir(e.paths.root.join("blobs/sha256"))?.flatten().filter_map(|b| b.metadata().ok()).map(|m| m.len()).sum();
    let mut vols = Vec::new();
    for v in e.volumes.list()? {
        let mut j = serde_json::to_value(&v)?;
        j["UsageData"] =
            json!({"Size": kanguro_image::fsutil::dir_size(&e.volumes.data(&v.name)), "RefCount": e.volume_users(&v.name).len()});
        vols.push(j);
    }
    Ok(json!({
        "LayersSize": layers + blobs,
        "Images": e.store.images()?.iter().map(|i| image_summary(e, i, &cs)).collect::<Vec<_>>(),
        "Containers": cs.iter().map(|c| e.summary(c, &e.state(&c.id), true)).collect::<Vec<_>>(),
        "Volumes": vols,
        "BuildCache": [],
    }))
}

/// Does a container match Docker's list filters?
/// The settings, plus the fields Docker always sends: what applies by default and what
/// only exists on Windows. Typed clients expect them.
fn host_config(c: &Container) -> Value {
    let mut v = json!(c.host_config);
    let open = c.host_config.privileged || c.host_config.security_opt.iter().flatten().any(|o| o == "systempaths=unconfined");
    let own = |l: &[&str]| if open { json!(null) } else { json!(l) };
    for (k, x) in [
        ("MaskedPaths", own(crate::security::MASKED)),
        ("ReadonlyPaths", own(crate::security::READONLY)),
        ("Cgroup", json!("")),
        ("ConsoleSize", json!([0, 0])),
        ("CpuCount", json!(0)),
        ("CpuPercent", json!(0)),
        ("IOMaximumBandwidth", json!(0)),
        ("IOMaximumIOps", json!(0)),
        ("Isolation", json!("")),
    ] {
        if v[k].is_null() {
            v[k] = x;
        }
    }
    v
}
fn sysctl(k: &str) -> bool {
    std::fs::read_to_string(format!("/proc/sys/{k}")).is_ok_and(|s| s.trim() == "1")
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
            // `^/name$` is how clients ask for an exact match.
            "name" => any(&|v| {
                let n = v.trim_start_matches('^').trim_start_matches('/').trim_end_matches('$');
                match (v.starts_with('^') || v.starts_with('/'), v.ends_with('$')) {
                    (true, true) => c.name == n,
                    (true, false) => c.name.starts_with(n),
                    (false, true) => c.name.ends_with(n),
                    _ => c.name.contains(n),
                }
            }),
            "status" => any(&|v| s.status.as_str() == v),
            "health" => any(&|v| s.health.as_ref().map_or("none", |h| &h.status) == v),
            "exited" => any(&|v| s.status == Status::Exited && s.exit_code.to_string() == v),
            // Every label must match, unlike the other filters.
            "label" => vs.iter().all(|v| match v.split_once('=') {
                Some((k, x)) => c.config.labels.get(k).is_some_and(|l| l == x),
                None => c.config.labels.contains_key(*v),
            }),
            "ancestor" => {
                let own = kanguro_image::Reference::parse(&c.config.image).ok();
                any(&|v| {
                    c.config.image == v
                        || c.image_id.as_ref().is_some_and(|i| v.len() >= 6 && i.hex().starts_with(v.trim_start_matches("sha256:")))
                        || (own.is_some() && kanguro_image::Reference::parse(v).ok() == own)
                })
            }
            "network" => {
                any(&|v| c.networks.contains_key(v) || c.net_mode() == v || e.nets.get(v).is_ok_and(|n| c.networks.contains_key(&n.name)))
            }
            "volume" => any(&|v| c.mounts.iter().any(|m| m.name == v || m.source == v || m.destination == v)),
            "publish" | "expose" => any(&|v| {
                let p = v.split('/').next().unwrap_or(v);
                s.ports.iter().any(|x| x.host_port.to_string() == p)
                    || c.config.exposed_ports.keys().any(|k| k.split('/').next() == Some(p))
            }),
            "before" => any(&|v| e.find(v).is_ok_and(|o| c.created < o.created)),
            "since" => any(&|v| e.find(v).is_ok_and(|o| c.created > o.created)),
            _ => true,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durations_read_like_docker() {
        for (s, t) in [
            (0, "Less than a second"),
            (45, "45 seconds"),
            (60, "About a minute"),
            (3600, "About an hour"),
            (7200, "2 hours"),
            (86_400 * 3, "3 days"),
            (86_400 * 20, "2 weeks"),
        ] {
            assert_eq!(human_duration(s), t);
        }
    }
}
