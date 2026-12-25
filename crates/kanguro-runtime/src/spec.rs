//! Builds the OCI runtime configuration (`config.json`) for a container, with
//! the same defaults as Docker.

use crate::security;
use crate::types::{Container, MountPoint, StrMap};
use crate::users::User;
use crate::{Error, Result, cgroup};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::clean_abs;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

/// `64m`, `1.5g`, `1048576` -> bytes.
pub fn parse_size(s: &str) -> Result<i64> {
    let t = s.trim().to_ascii_lowercase();
    let t2 = t.trim_end_matches("ib").trim_end_matches('b');
    let (n, mul) = match t2.chars().last() {
        Some('k') => (&t2[..t2.len() - 1], 1i64 << 10),
        Some('m') => (&t2[..t2.len() - 1], 1 << 20),
        Some('g') => (&t2[..t2.len() - 1], 1 << 30),
        Some('t') => (&t2[..t2.len() - 1], 1 << 40),
        _ => (t2, 1),
    };
    let bad = || Error::Invalid(format!("invalid size {s:?} (examples: 512m, 2g)"));
    if t2 == "-1" {
        return Ok(-1);
    }
    let v: f64 = n.trim().parse().map_err(|_| bad())?;
    if !(0.0..9e18).contains(&(v * mul as f64)) { Err(bad()) } else { Ok((v * mul as f64) as i64) }
}

/// Go-style duration (`1h30m`, `1.5s`, `500ms`) or plain seconds, in nanoseconds.
pub fn parse_duration(s: &str) -> Result<i64> {
    let bad = || Error::Invalid(format!("invalid duration {s:?} (examples: 30s, 1m30s, 500ms)"));
    let mut rest = s.trim();
    if let Ok(n) = rest.parse::<f64>() {
        return if n >= 0.0 { Ok((n * 1e9) as i64) } else { Err(bad()) };
    }
    let mut total = 0f64;
    while !rest.is_empty() {
        let n = rest.find(|c: char| !c.is_ascii_digit() && c != '.').ok_or_else(bad)?;
        let v: f64 = rest[..n].parse().map_err(|_| bad())?;
        rest = &rest[n..];
        let u = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        total += v * match &rest[..u] {
            "ns" => 1.0,
            "us" | "µs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 6e10,
            "h" => 3.6e12,
            "d" => 8.64e13,
            "w" => 6.048e14,
            _ => return Err(bad()),
        };
        rest = &rest[u..];
    }
    Ok(total as i64)
}

/// Device entry plus its cgroup rule. Directories (`/dev/dri`) are expanded.
pub fn device_nodes(host: &str, cont: &str, perm: &str) -> Result<Vec<(Value, Value)>> {
    let m = fs::metadata(host).map_err(|e| {
        Error::Invalid(format!(
            "error gathering device information while adding custom device {host:?}: {e}. Check that the driver is loaded on the host"
        ))
    })?;
    if m.is_dir() {
        let mut v = Vec::new();
        for e in fs::read_dir(host)?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let t = fs::metadata(e.path())
                .map(|m| m.is_dir() || m.file_type().is_char_device() || m.file_type().is_block_device())
                .unwrap_or(false);
            if t && !e.file_type().is_ok_and(|t| t.is_symlink()) {
                v.extend(device_nodes(&format!("{host}/{n}"), &format!("{cont}/{n}"), perm)?);
            }
        }
        return Ok(v);
    }
    let t = if m.file_type().is_char_device() {
        "c"
    } else if m.file_type().is_block_device() {
        "b"
    } else {
        return Err(Error::Invalid(format!("{host} is not a device node")));
    };
    let (maj, min) = (nix::sys::stat::major(m.rdev()), nix::sys::stat::minor(m.rdev()));
    Ok(vec![(
        json!({"path": cont, "type": t, "major": maj, "minor": min, "fileMode": m.mode() & 0o777, "uid": m.uid(), "gid": m.gid()}),
        json!({"allow": true, "type": t, "major": maj, "minor": min, "access": perm}),
    )])
}

fn default_device_rules() -> Vec<Value> {
    let c = |a: i64, b: Option<i64>| {
        let mut v = json!({"allow": true, "type": "c", "major": a, "access": "rwm"});
        if let Some(b) = b {
            v["minor"] = json!(b);
        }
        v
    };
    vec![
        json!({"allow": false, "access": "rwm"}),
        json!({"allow": true, "type": "c", "access": "m"}),
        json!({"allow": true, "type": "b", "access": "m"}),
        c(1, Some(3)),
        c(1, Some(5)),
        c(1, Some(7)),
        c(1, Some(8)),
        c(1, Some(9)),
        c(5, Some(0)),
        c(5, Some(1)),
        c(5, Some(2)),
        c(136, None),
    ]
}
/// `c 10:200 rwm`
fn parse_rule(r: &str) -> Result<Value> {
    let bad = || Error::Invalid(format!("invalid device cgroup rule {r:?} (example: 'c 188:* rmw')"));
    let w: Vec<&str> = r.split_whitespace().collect();
    let [t, dev, acc] = w[..] else { return Err(bad()) };
    let (a, b) = dev.split_once(':').ok_or_else(bad)?;
    if !matches!(t, "a" | "b" | "c") || !acc.bytes().all(|c| b"rwm".contains(&c)) {
        return Err(bad());
    }
    let mut v = json!({"allow": true, "type": t, "access": acc});
    for (k, n) in [("major", a), ("minor", b)] {
        if n != "*" {
            v[k] = json!(n.parse::<i64>().map_err(|_| bad())?);
        }
    }
    Ok(v)
}

/// Merge tmpfs options over the safe defaults (`exec` cancels `noexec`...).
fn tmpfs_options(user: &[String]) -> Vec<String> {
    let mut o: Vec<String> = ["noexec", "nosuid", "nodev"].iter().map(|s| s.to_string()).collect();
    for u in user.iter().filter(|u| !u.is_empty()) {
        let inverse = match u.as_str() {
            "exec" => "noexec",
            "suid" => "nosuid",
            "dev" => "nodev",
            "rw" => "ro",
            "ro" => "rw",
            _ => "",
        };
        o.retain(|x| x != inverse && x != u);
        o.push(u.clone());
    }
    o
}

pub struct Input<'a> {
    pub c: &'a Container,
    /// Mounted root filesystem.
    pub rootfs: &'a Path,
    /// `containers/<id>`, where hosts, hostname and resolv.conf live.
    pub dir: &'a Path,
    pub netns: Option<PathBuf>,
    pub user: User,
    pub cgroup: String,
    pub apparmor: Option<String>,
    pub rootless: bool,
    /// `/proc/<pid>` of the container whose namespaces are shared.
    pub ipc_of: Option<i32>,
    pub pid_of: Option<i32>,
}

pub fn env(c: &Container, home: &str) -> Vec<String> {
    let mut v =
        vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(), format!("HOSTNAME={}", c.config.hostname)];
    if c.config.tty {
        v.push("TERM=xterm".into());
    }
    v.push(format!("HOME={home}"));
    for e in &c.config.env {
        let k = e.split('=').next().unwrap_or(e);
        v.retain(|x| x.split('=').next() != Some(k));
        if e.contains('=') {
            v.push(e.clone());
        } // `NAME` alone unsets it
    }
    v
}

pub fn build(i: &Input, warnings: &mut Vec<String>) -> Result<Value> {
    let (c, h) = (i.c, &i.c.host_config);
    let sec = security::parse_opts(h.security_opt.as_deref().unwrap_or_default())?;
    let caps = security::capabilities(h.cap_add.as_deref().unwrap_or_default(), h.cap_drop.as_deref().unwrap_or_default(), h.privileged)?;
    let args = c.argv();
    if args.is_empty() {
        return Err(Error::Invalid("no command specified".into()));
    }
    let m = |dst: &str, typ: &str, src: &str, o: &[&str]| json!({"destination": dst, "type": typ, "source": src, "options": o});
    let bind = |dst: &str, src: &str, o: &[&str]| json!({"destination": dst, "type": "bind", "source": src, "options": o});

    let mut mounts = vec![
        m("/proc", "proc", "proc", &["nosuid", "noexec", "nodev"]),
        m("/dev", "tmpfs", "tmpfs", &["nosuid", "strictatime", "mode=755", "size=65536k"]),
    ];
    mounts.push(m(
        "/dev/pts",
        "devpts",
        "devpts",
        if i.rootless {
            &["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"]
        } else {
            &["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]
        },
    ));
    let sys_ro: &[&str] = if h.privileged { &["nosuid", "noexec", "nodev"] } else { &["nosuid", "noexec", "nodev", "ro"] };
    if i.rootless && i.netns.is_none() {
        mounts.push(bind("/sys", "/sys", &["rbind", "nosuid", "noexec", "nodev", "ro"]));
    } else {
        mounts.push(m("/sys", "sysfs", "sysfs", sys_ro));
    }
    mounts.push(m("/sys/fs/cgroup", "cgroup", "cgroup", sys_ro));
    if h.ipc_mode != "host" {
        mounts.push(m("/dev/mqueue", "mqueue", "mqueue", &["nosuid", "noexec", "nodev"]));
    } else {
        mounts.push(bind("/dev/mqueue", "/dev/mqueue", &["rbind", "nosuid", "noexec", "nodev"]));
    }
    let shm = if h.shm_size > 0 { h.shm_size } else { 64 << 20 };
    let user_covers = |p: &str| {
        c.mounts.iter().any(|m| m.destination == p) || h.tmpfs.as_ref().is_some_and(|t| t.keys().any(|k| clean_abs(k) == Path::new(p)))
    };
    if !user_covers("/dev/shm") {
        mounts.push(match (h.ipc_mode.as_str(), i.ipc_of) {
            ("host", _) => bind("/dev/shm", "/dev/shm", &["rbind"]),
            (_, Some(p)) => bind("/dev/shm", &format!("/proc/{p}/root/dev/shm"), &["bind"]),
            _ => m("/dev/shm", "tmpfs", "shm", &["nosuid", "noexec", "nodev", "mode=1777", &format!("size={shm}")]),
        });
    }

    // User mounts, shallow destinations first so nested ones land on top.
    let mut user: Vec<(String, Value)> = Vec::new();
    let mut root_prop = "";
    for p in &c.mounts {
        user.push((p.destination.clone(), mount_json(p)?));
        root_prop = match p.propagation.as_str() {
            "shared" | "rshared" => "rshared",
            "slave" | "rslave" if root_prop != "rshared" => "rslave",
            _ => root_prop,
        };
    }
    for (d, o) in h.tmpfs.iter().flatten() {
        let o: Vec<String> = tmpfs_options(&o.split(',').map(str::to_string).collect::<Vec<_>>());
        let d = clean_abs(d).display().to_string();
        user.push((d.clone(), json!({"destination": d, "type": "tmpfs", "source": "tmpfs", "options": o})));
    }
    for (f, d) in [("hosts", "/etc/hosts"), ("hostname", "/etc/hostname"), ("resolv.conf", "/etc/resolv.conf")] {
        let src = i.dir.join(f);
        if !user_covers(d) && src.exists() {
            let o: &[&str] = if h.readonly_rootfs { &["rbind", "rprivate", "ro"] } else { &["rbind", "rprivate"] };
            user.push((d.into(), bind(d, &src.display().to_string(), o)));
        }
    }
    user.sort_by_key(|(d, _)| (d.matches('/').count(), d.clone()));
    mounts.extend(user.into_iter().map(|(_, v)| v));

    let mut ns = vec![json!({"type": "mount"})];
    ns.push(match i.pid_of {
        Some(p) => json!({"type": "pid", "path": format!("/proc/{p}/ns/pid")}),
        None => json!({"type": "pid"}),
    });
    if h.pid_mode == "host" {
        ns.pop();
    }
    // Without one, the container uses the host's network.
    if let Some(p) = &i.netns {
        ns.push(json!({"type": "network", "path": p}));
    }
    if h.uts_mode != "host" {
        ns.push(json!({"type": "uts"}));
    }
    match (h.ipc_mode.as_str(), i.ipc_of) {
        ("host", _) => {}
        (_, Some(p)) => ns.push(json!({"type": "ipc", "path": format!("/proc/{p}/ns/ipc")})),
        _ => ns.push(json!({"type": "ipc"})),
    }
    if h.cgroupns_mode != "host" && (cgroup::is_v2() || h.cgroupns_mode == "private") {
        ns.push(json!({"type": "cgroup"}));
    }

    let mut devices: Vec<Value> = Vec::new();
    let mut rules = default_device_rules();
    if h.privileged {
        rules = vec![json!({"allow": true, "access": "rwm"})];
        if !i.rootless {
            for (d, _) in device_nodes("/dev", "/dev", "rwm")? {
                let p = d["path"].as_str().unwrap_or("");
                if !p.starts_with("/dev/pts/")
                    && !p.starts_with("/dev/shm/")
                    && !matches!(
                        p,
                        "/dev/console"
                            | "/dev/ptmx"
                            | "/dev/null"
                            | "/dev/zero"
                            | "/dev/full"
                            | "/dev/random"
                            | "/dev/urandom"
                            | "/dev/tty"
                    )
                {
                    devices.push(d);
                }
            }
        }
    }
    let mut cdi = Vec::new();
    for d in &h.resources.devices {
        if d.path_on_host.contains('=') {
            cdi.push(d.path_on_host.clone());
            continue;
        }
        let cont = if d.path_in_container.is_empty() { &d.path_on_host } else { &d.path_in_container };
        let perm = if d.cgroup_permissions.is_empty() { "rwm" } else { &d.cgroup_permissions };
        for (dev, rule) in device_nodes(&d.path_on_host, cont, perm)? {
            devices.retain(|x| x["path"] != dev["path"]);
            devices.push(dev);
            if !h.privileged {
                rules.push(rule);
            }
        }
    }
    for r in h.resources.device_cgroup_rules.iter().flatten() {
        rules.push(parse_rule(r)?);
    }
    for r in h.resources.device_requests.iter().flatten() {
        cdi.extend(crate::cdi::from_request(r)?);
    }
    if h.runtime == "nvidia" && cdi.is_empty() {
        // Containers migrated from the NVIDIA runtime name the GPUs in a variable.
        let want = c.config.env.iter().find_map(|e| e.strip_prefix("NVIDIA_VISIBLE_DEVICES=")).unwrap_or("all");
        cdi.extend(want.split(',').filter(|g| !matches!(*g, "" | "none" | "void")).map(|g| format!("nvidia.com/gpu={g}")));
    }

    let mut res = cgroup::to_oci(&h.resources, warnings);
    res["devices"] = json!(rules);

    let mut sysctl = StrMap::new();
    if i.netns.is_some() && !h.net_is_shared() && !i.rootless {
        // Like Docker: low ports and ping work without extra capabilities.
        sysctl.insert("net.ipv4.ip_unprivileged_port_start".into(), "0".into());
        sysctl.insert("net.ipv4.ping_group_range".into(), "0 2147483647".into());
    }
    sysctl.extend(h.sysctls.clone().unwrap_or_default());

    let mut rlimits: Vec<Value> = Vec::new();
    for u in h.resources.ulimits.iter().flatten() {
        let n = u.name.trim_start_matches("RLIMIT_").to_ascii_uppercase();
        let lim = |v: i64| if v < 0 { json!(u64::MAX) } else { json!(v) };
        if u.soft > u.hard && u.hard >= 0 {
            return Err(Error::Invalid(format!(
                "ulimit {}: soft limit must be less than or equal to hard limit: {} > {}",
                u.name, u.soft, u.hard
            )));
        }
        rlimits.push(json!({"type": format!("RLIMIT_{n}"), "soft": lim(u.soft), "hard": lim(u.hard)}));
    }
    if !rlimits.iter().any(|r| r["type"] == "RLIMIT_NOFILE") {
        let hard = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE).map(|x| x.1).unwrap_or(1024);
        // The supervisor already raised its own limit as far as it is allowed to.
        let hard = hard.min(1 << 20);
        rlimits.push(json!({"type": "RLIMIT_NOFILE", "soft": hard.min(65_536), "hard": hard}));
    }

    let mut process = json!({
        "terminal": c.config.tty,
        "user": {"uid": i.user.uid, "gid": i.user.gid, "additionalGids": i.user.groups},
        "args": args,
        "env": env(c, &i.user.home),
        "cwd": if c.config.working_dir.is_empty() { "/".into() } else { clean_abs(&c.config.working_dir).display().to_string() },
        "noNewPrivileges": sec.no_new_privs,
        "rlimits": rlimits,
        "capabilities": caps_json(&caps, i.user.uid),
    });
    if h.oom_score_adj != 0 && !(i.rootless && h.oom_score_adj < 0) {
        process["oomScoreAdj"] = json!(h.oom_score_adj);
    }
    match sec.apparmor.as_deref() {
        Some("unconfined") => {}
        Some(p) if !p.is_empty() => process["apparmorProfile"] = json!(p),
        _ if h.privileged => {}
        _ => {
            if let Some(p) = &i.apparmor {
                process["apparmorProfile"] = json!(p);
            }
        }
    }

    let own = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let open_paths = h.privileged || sec.systempaths_unconfined;
    let mut linux = json!({
        "namespaces": ns,
        "cgroupsPath": i.cgroup,
        "resources": res,
        "devices": devices,
        "sysctl": sysctl,
        "maskedPaths": if open_paths { vec![] } else { h.masked_paths.clone().unwrap_or_else(|| own(security::MASKED)) },
        "readonlyPaths": if open_paths { vec![] } else { h.readonly_paths.clone().unwrap_or_else(|| own(security::READONLY)) },
    });
    if !root_prop.is_empty() {
        linux["rootfsPropagation"] = json!(root_prop);
    }
    match &sec.seccomp {
        Some(None) => {}
        None if h.privileged => {}
        p => linux["seccomp"] = security::seccomp(p.as_ref().and_then(Option::as_ref), &caps)?,
    }
    let mut spec = json!({
        "ociVersion": "1.2.0",
        "root": {"path": i.rootfs, "readonly": h.readonly_rootfs},
        "process": process,
        "mounts": mounts,
        "linux": linux,
        "annotations": {"dev.kanguro.container": c.name},
    });
    if h.uts_mode != "host" {
        spec["hostname"] = json!(c.config.hostname);
        if !c.config.domainname.is_empty() {
            spec["domainname"] = json!(c.config.domainname);
        }
    }
    if !cdi.is_empty() {
        crate::cdi::apply(&mut spec, &cdi)?;
    }
    Ok(spec)
}

/// Capability sets for a process: a non-root user only keeps the bounding set,
/// as with Docker.
pub fn caps_json(caps: &[String], uid: u32) -> Value {
    if uid == 0 {
        json!({"bounding": caps, "effective": caps, "permitted": caps, "inheritable": [], "ambient": []})
    } else {
        json!({"bounding": caps, "effective": [], "permitted": [], "inheritable": [], "ambient": []})
    }
}

fn mount_json(p: &MountPoint) -> Result<Value> {
    if p.typ == "tmpfs" {
        let mut o = tmpfs_options(&p.kanguro_options);
        if !p.rw {
            o.push("ro".into());
        }
        return Ok(json!({"destination": p.destination, "type": "tmpfs", "source": "tmpfs", "options": o}));
    }
    let mut src = PathBuf::from(&p.source);
    let mut o = vec!["rbind".to_string()];
    for k in &p.kanguro_options {
        if k == "bind" {
            o[0] = "bind".into();
        }
        if let Some(s) = k.strip_prefix("subpath=") {
            src = kanguro_image::fsutil::resolve_in_root(&src, Path::new(s)).ctx(format!("volume subpath {s:?}"))?;
        }
    }
    o.push(if p.propagation.is_empty() { "rprivate".into() } else { p.propagation.clone() });
    if !p.rw {
        o.push("ro".into());
        o.push("rro".into());
    }
    Ok(json!({"destination": p.destination, "type": "bind", "source": src, "options": o}))
}

impl crate::types::HostConfig {
    pub fn net_is_shared(&self) -> bool {
        self.network_mode == "host" || self.network_mode.starts_with("container:")
    }
}

/// Mount point that holds `path`, from this process' mount table.
fn mount_of(path: &Path, table: &[(PathBuf, String)]) -> (PathBuf, String) {
    table
        .iter()
        .filter(|(m, _)| path.starts_with(m))
        .max_by_key(|(m, _)| m.as_os_str().len())
        .cloned()
        .unwrap_or_else(|| ("/".into(), String::new()))
}
fn unescape(s: &str) -> String {
    s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\")
}
fn mount_table() -> Vec<(PathBuf, String)> {
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(" - ")?;
            Some((PathBuf::from(unescape(a.split(' ').nth(4)?)), b.split(' ').next()?.to_string()))
        })
        .collect()
}

/// Refuse to start on an unmounted external disk: otherwise the service would
/// fill an empty folder of the system disk and look like it lost its data.
/// Returns the mount points to remember for next time.
pub fn guard(c: &Container) -> Result<StrMap> {
    if c.config.labels.get("dev.kanguro.mount-guard").is_some_and(|v| v == "off") {
        return Ok(StrMap::new());
    }
    let table = mount_table();
    let fstab: Vec<PathBuf> = fs::read_to_string("/etc/fstab")
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(1).map(|m| PathBuf::from(unescape(m))))
        .filter(|m| m.is_absolute() && m != Path::new("/"))
        .collect();
    let mut seen = StrMap::new();
    for m in c.mounts.iter().filter(|m| m.typ == "bind") {
        let real = fs::canonicalize(&m.source).unwrap_or_else(|_| PathBuf::from(&m.source));
        let hint = "Mount it and start the container again. To skip this check, set the label dev.kanguro.mount-guard=off";
        if let Some(miss) =
            fstab.iter().find(|f| (real.starts_with(f) || Path::new(&m.source).starts_with(f)) && !table.iter().any(|(t, _)| t == *f))
        {
            return Err(Error::Other(format!(
                "the disk for {} is not mounted: {} is listed in /etc/fstab but nothing is mounted there. {hint}",
                m.source,
                miss.display()
            )));
        }
        let now = mount_of(&real, &table).0;
        if let Some(before) = c.mount_guard.get(&m.source).map(PathBuf::from)
            && before != now
            && before.starts_with(&now)
        {
            return Err(Error::Other(format!(
                "the disk for {} is not mounted: last time it was on {}. {hint}",
                m.source,
                before.display()
            )));
        }
        seen.insert(m.source.clone(), now.display().to_string());
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;
    fn cont() -> Container {
        Container {
            id: "c".repeat(64),
            name: "t".into(),
            created: String::new(),
            image_id: None,
            layers: vec![],
            config: kanguro_image::ContainerConfig {
                cmd: Some(vec!["sh".into()]),
                hostname: "h".into(),
                env: vec!["PATH=/x".into(), "A=1".into(), "HOME".into()],
                ..Default::default()
            },
            host_config: HostConfig::default(),
            networks: Default::default(),
            mounts: vec![],
            user_stopped: false,
            mount_guard: Default::default(),
        }
    }
    fn mk(c: &Container) -> Value {
        let i = Input {
            c,
            rootfs: Path::new("/r"),
            dir: Path::new("/nonexistent"),
            netns: Some("/n".into()),
            user: User::default(),
            cgroup: "/k/x".into(),
            apparmor: None,
            rootless: false,
            ipc_of: None,
            pid_of: None,
        };
        build(&i, &mut vec![]).unwrap()
    }
    #[test]
    fn sizes() {
        assert_eq!(parse_size("512m").unwrap(), 512 << 20);
        assert_eq!(parse_size("1.5g").unwrap(), 3 << 29);
        assert_eq!(parse_size("100MB").unwrap(), 100 << 20);
        assert_eq!(parse_size("-1").unwrap(), -1);
        assert_eq!(parse_duration("1m30s").unwrap(), 90_000_000_000);
        assert_eq!(parse_duration("500ms").unwrap(), 500_000_000);
        assert_eq!(parse_duration("10").unwrap(), 10_000_000_000);
        assert!(parse_duration("5 parsecs").is_err() && parse_duration("s").is_err());
        assert!(parse_size("x").is_err() && parse_size("-5m").is_err() && parse_size("").is_err());
    }
    #[test]
    fn hardened_by_default() {
        let s = mk(&cont());
        assert!(s["linux"]["seccomp"]["syscalls"].as_array().unwrap().len() > 5);
        assert!(s["linux"]["maskedPaths"].as_array().unwrap().contains(&json!("/proc/kcore")));
        assert_eq!(s["linux"]["resources"]["devices"][0]["allow"], false);
        let env = s["process"]["env"].as_array().unwrap();
        assert!(env.contains(&json!("PATH=/x")) && !env.iter().any(|e| e.as_str().unwrap().starts_with("HOME")));
        let ns: Vec<_> = s["linux"]["namespaces"].as_array().unwrap().iter().map(|n| n["type"].as_str().unwrap().to_string()).collect();
        for n in ["pid", "mount", "network", "uts", "ipc"] {
            assert!(ns.contains(&n.to_string()), "{n}");
        }
    }
    #[test]
    fn wings_shape() {
        let mut c = cont();
        c.host_config.readonly_rootfs = true;
        c.host_config.security_opt = Some(vec!["no-new-privileges".into()]);
        c.host_config.tmpfs = Some([("/tmp".to_string(), "rw,exec,nosuid,size=100M".to_string())].into());
        c.mounts = vec![MountPoint {
            typ: "bind".into(),
            source: "/srv/a".into(),
            destination: "/home/container".into(),
            rw: true,
            propagation: "rprivate".into(),
            ..Default::default()
        }];
        let s = mk(&c);
        assert_eq!((&s["root"]["readonly"], &s["process"]["noNewPrivileges"]), (&json!(true), &json!(true)));
        let t = s["mounts"].as_array().unwrap().iter().find(|m| m["destination"] == "/tmp").unwrap();
        assert_eq!(t["options"], json!(["nodev", "rw", "exec", "nosuid", "size=100M"]));
    }
    #[test]
    fn mount_guard_detects_missing_disk() {
        let mut c = cont();
        c.mounts = vec![MountPoint { typ: "bind".into(), source: "/usr/share".into(), destination: "/m".into(), ..Default::default() }];
        assert_eq!(guard(&c).unwrap()["/usr/share"], "/");
        c.mount_guard = [("/usr/share".to_string(), "/usr".to_string())].into();
        assert!(guard(&c).unwrap_err().to_string().contains("not mounted"));
        c.config.labels.insert("dev.kanguro.mount-guard".into(), "off".into());
        assert!(guard(&c).is_ok());
    }
}
