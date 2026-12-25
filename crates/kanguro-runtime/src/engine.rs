//! The engine: every operation on containers, as a library over shared files.

use crate::client::{AttachReq, Conn, Reply, Request};
use crate::types::*;
use crate::volumes::Volumes;
use crate::{Error, Paths, Result, cgroup, events, logs};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{FileLock, now, random_hex, read_json, remove_tree, write_json};
use kanguro_image::{ContainerConfig, Digest, History, Image, ImageConfig, Reference, Store};
use kanguro_net::{Endpoint, NetManager, PortMapping, Proto};
use nix::sys::signal::Signal;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Engine {
    pub paths: Paths,
    pub store: Store,
    pub nets: NetManager,
    pub volumes: Volumes,
}

/// `SIGTERM`, `term`, `15` -> Signal.
pub fn signal(s: &str) -> Result<Signal> {
    let bad = || Error::Invalid(format!("invalid signal: {s}"));
    if let Ok(n) = s.parse::<i32>() {
        return Signal::try_from(n).map_err(|_| bad());
    }
    let u = s.to_ascii_uppercase();
    let u = if u.starts_with("SIG") { u } else { format!("SIG{u}") };
    u.parse().map_err(|_| bad())
}

/// `starttime` of a process: together with the pid it identifies it uniquely.
pub fn start_time(pid: i32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

fn exe() -> PathBuf {
    std::env::var_os("KANGURO_EXE").map(Into::into).unwrap_or_else(|| "/proc/self/exe".into())
}

pub struct Created {
    pub id: String,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WaitFor {
    NotRunning,
    NextExit,
    Removed,
}

impl Engine {
    pub fn open(paths: Paths) -> Result<Self> {
        paths.create()?;
        let store = Store::open(&paths.root, paths.rootless)?;
        let nets = NetManager::open(&paths.root, &paths.run)?;
        nets.ensure_defaults()?;
        Ok(Self { volumes: Volumes::new(&paths.root), store, nets, paths })
    }

    // --- records ---------------------------------------------------------------
    pub fn lock(&self, id: &str) -> Result<FileLock> {
        FileLock::exclusive(&self.paths.run.join("shims").join(format!("{id}.lock")))
    }
    pub fn container(&self, id: &str) -> Result<Container> {
        read_json(&self.paths.container(id).join("container.json")).map_err(|e| match e {
            Error::NotFound(_) => Error::NotFound(format!("No such container: {id}")),
            e => e,
        })
    }
    pub fn write_container(&self, c: &Container) -> Result<()> {
        write_json(&self.paths.container(&c.id).join("container.json"), c)
    }
    pub fn containers(&self) -> Result<Vec<Container>> {
        let mut v: Vec<Container> = Vec::new();
        for e in fs::read_dir(self.paths.root.join("containers"))?.flatten() {
            match read_json(&e.path().join("container.json")) {
                Ok(c) => v.push(c),
                Err(Error::NotFound(_)) => {}
                Err(e) => tracing::warn!("ignoring damaged container record: {e}"),
            }
        }
        v.sort_by(|a, b| b.created.cmp(&a.created));
        Ok(v)
    }
    /// Find by name, full id or unique id prefix.
    pub fn find(&self, key: &str) -> Result<Container> {
        let missing = || Error::NotFound(format!("No such container: {key}"));
        let k = key.strip_prefix('/').unwrap_or(key);
        if k.is_empty() {
            return Err(missing());
        }
        if k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.container(k);
        }
        let all = self.containers()?;
        if let Some(c) = all.iter().find(|c| c.name == k) {
            return Ok(c.clone());
        }
        let hits: Vec<_> = all.into_iter().filter(|c| c.id.starts_with(k)).collect();
        match hits.len() {
            0 => Err(missing()),
            1 => Ok(hits.into_iter().next().expect("one")),
            _ => Err(Error::Invalid(format!("multiple IDs found with provided prefix: {key}"))),
        }
    }
    pub fn raw_state(&self, id: &str) -> State {
        read_json(&self.paths.container(id).join("state.json")).unwrap_or_default()
    }
    pub fn write_state(&self, id: &str, s: &State) -> Result<()> {
        // No fsync: losing this in a power cut only means "it was not running",
        // which is exactly what a reboot implies.
        let d = self.paths.container(id);
        let tmp = d.join(".state.tmp");
        fs::write(&tmp, serde_json::to_vec(s)?).ctx("saving container state")?;
        fs::rename(tmp, d.join("state.json"))?;
        Ok(())
    }
    /// Current state, corrected if the supervisor is gone (crash or reboot).
    pub fn state(&self, id: &str) -> State {
        let s = self.raw_state(id);
        if (s.status.is_up() || s.status == Status::Restarting) && start_time(s.shim_pid).is_none_or(|t| t != s.shim_start) {
            return self.recover(id).unwrap_or(s);
        }
        s
    }
    /// The supervisor died without cleaning up: do it for it.
    fn recover(&self, id: &str) -> Result<State> {
        let _l = self.lock(id)?;
        let mut s = self.raw_state(id);
        if !(s.status.is_up() || s.status == Status::Restarting) || start_time(s.shim_pid).is_some_and(|t| t == s.shim_start) {
            return Ok(s);
        }
        let c = self.container(id)?;
        let _ = cgroup::destroy(&self.cgroup_of(&c));
        let _ = self.nets.detach_all(id);
        let _ = remove_tree(&self.paths.oci_root().join(id));
        let _ = remove_tree(&self.paths.bundle(id));
        kanguro_net::netns::remove(&self.paths.netns(id));
        let m = self.paths.container(id).join("merged");
        if kanguro_image::overlay::is_mounted(&m) {
            let _ = kanguro_image::overlay::unmount(&m);
        }
        (s.status, s.pid, s.shim_pid, s.exit_code) = (Status::Exited, 0, 0, 255);
        s.finished_at = now();
        s.ports.clear();
        s.error = "the machine or the supervisor stopped unexpectedly".into();
        self.write_state(id, &s)?;
        self.container_event(&c, "die", &[("exitCode", "255".into())]);
        Ok(s)
    }

    pub fn container_event(&self, c: &Container, action: &str, extra: &[(&str, String)]) {
        let mut a = c.config.labels.clone();
        a.insert("image".into(), c.config.image.clone());
        a.insert("name".into(), c.name.clone());
        a.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        events::emit(&self.paths, "container", action, &c.id, a);
    }
    pub fn cgroup_of(&self, c: &Container) -> String {
        cgroup::path_for(&c.id, &c.host_config.resources.cgroup_parent, self.paths.rootless)
    }
    pub fn log_path(&self, c: &Container) -> PathBuf {
        self.paths.container(&c.id).join(format!("{}-json.log", c.id))
    }

    // --- create ------------------------------------------------------------------

    pub fn create(&self, name: Option<&str>, mut body: CreateBody) -> Result<Created> {
        let mut warnings = Vec::new();
        let img_ref = body.config.image.clone();
        if img_ref.is_empty() {
            return Err(Error::Invalid("no image specified".into()));
        }
        let img = self.store.resolve(&img_ref)?;
        let icfg = self.store.config(&img.id)?;
        if !icfg.architecture.is_empty()
            && icfg.architecture != kanguro_image::config::host_arch()
            && !(icfg.architecture == "386" && cfg!(target_arch = "x86_64"))
        {
            warnings.push(format!(
                "The requested image's platform (linux/{}) does not match the detected host platform (linux/{}) and no specific platform was requested",
                icfg.architecture,
                kanguro_image::config::host_arch()
            ));
        }
        let h = &mut body.host_config;
        h.restart_policy.validate()?;
        if h.auto_remove && !h.restart_policy.is_none() {
            return Err(Error::Invalid("can't create 'AutoRemove' container with restart policy".into()));
        }
        if h.log_config.typ.is_empty() {
            h.log_config.typ = "json-file".into();
        }
        logs::supported(&h.log_config)?;
        if h.shm_size == 0 {
            h.shm_size = 64 << 20;
        }
        validate_resources(&h.resources)?;
        // Fail now, not at start, on anything we can already tell is wrong.
        crate::security::parse_opts(h.security_opt.as_deref().unwrap_or_default())?;
        crate::security::capabilities(h.cap_add.as_deref().unwrap_or_default(), h.cap_drop.as_deref().unwrap_or_default(), h.privileged)?;
        match h.runtime.as_str() {
            "" | "runc" | "io.containerd.runc.v2" | "kanguro" | "nvidia" => {}
            r => return Err(Error::Invalid(format!("unknown or invalid runtime name: {r}"))),
        }
        for (mode, what) in [(&h.pid_mode, "PID"), (&h.ipc_mode, "IPC")] {
            let ok = matches!(mode.as_str(), "" | "host")
                || mode.starts_with("container:")
                || (what == "IPC" && matches!(mode.as_str(), "private" | "shareable" | "none"));
            if !ok {
                return Err(Error::Invalid(format!("invalid {what} mode: {mode}")));
            }
        }
        if !matches!(h.userns_mode.as_str(), "" | "host") {
            return Err(Error::Invalid(format!(
                "invalid userns mode {:?}: only \"host\" is supported in server mode; for user namespaces run Kanguro rootless",
                h.userns_mode
            )));
        }

        merge_image_config(&mut body.config, &icfg.config);
        let id = random_hex(32);
        let mode = body.host_config.network_mode.clone();
        let mode = if mode.is_empty() || mode == "default" { "bridge".to_string() } else { mode };
        body.host_config.network_mode = mode.clone();
        if body.config.hostname.is_empty() {
            body.config.hostname = if mode == "host" {
                nix::unistd::gethostname().ok().and_then(|h| h.into_string().ok()).unwrap_or_else(|| "localhost".into())
            } else if let Some(o) = mode.strip_prefix("container:") {
                self.find(o)?.config.hostname
            } else {
                id[..12].into()
            };
        }
        if body.config.entrypoint.as_ref().is_none_or(Vec::is_empty) && body.config.cmd.as_ref().is_none_or(Vec::is_empty) {
            return Err(Error::Invalid("no command specified".into()));
        }

        // Networks: the main one plus any extra endpoints.
        let mut networks: BTreeMap<String, EndpointSettings> = BTreeMap::new();
        if mode.starts_with("container:") {
            if !body.host_config.port_bindings.is_empty() {
                return Err(Error::Invalid("conflicting options: port publishing and the container type network mode".into()));
            }
        } else if mode != "host" && mode != "none" {
            for (n, s) in std::mem::take(&mut body.networking_config.endpoints_config) {
                networks.insert(self.nets.get(&n)?.name, s.unwrap_or_default());
            }
            let main = self.nets.get(&mode)?;
            if !main.is_bridge() {
                return Err(Error::Invalid(format!("network {mode} cannot be used here")));
            }
            networks.entry(main.name.clone()).or_default();
        }
        self.wanted_ports_of(&body.host_config, &body.config)?;

        let name = match name.map(|n| n.trim_start_matches('/')).filter(|n| !n.is_empty()) {
            Some(n) if crate::names::valid(n) => n.to_string(),
            Some(n) => return Err(Error::Invalid(format!("Invalid container name ({n}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"))),
            None => String::new(),
        };
        let image_volumes: Vec<String> = icfg.config.volumes.keys().cloned().collect();
        let resolved = crate::volumes::resolve(&self.volumes, &body, &image_volumes, |k| self.find(k))?;
        for m in
            resolved.mounts.iter().filter(|m| m.source == "/" || m.source.starts_with("/run/kanguro") || m.source == "/var/run/docker.sock")
        {
            if m.source != "/" {
                warnings.push(format!("{} gives this container full control of the machine", m.source));
            }
        }

        let c = Container {
            id: id.clone(),
            name: name.clone(),
            created: now(),
            image_id: Some(img.id.clone()),
            layers: img.layers.iter().map(|l| l.diff_id.clone()).collect(),
            config: body.config,
            host_config: body.host_config,
            networks,
            mounts: resolved.mounts,
            user_stopped: false,
            mount_guard: Default::default(),
        };
        let c = {
            // Names are unique: check and register under one lock.
            let _l = FileLock::exclusive(&self.paths.run.join("names.lock"))?;
            let taken: BTreeMap<String, String> = self.containers()?.into_iter().map(|c| (c.name, c.id)).collect();
            let mut c = c;
            if name.is_empty() {
                c.name = (0..50)
                    .map(|_| crate::names::random())
                    .find(|n| !taken.contains_key(n))
                    .unwrap_or_else(|| format!("container_{}", &id[..8]));
            } else if let Some(o) = taken.get(&name) {
                return Err(Error::Conflict(format!(
                    "Conflict. The container name \"/{name}\" is already in use by container \"{o}\". You have to remove (or rename) that container to be able to reuse that name."
                )));
            }
            fs::create_dir_all(self.paths.container(&id))?;
            self.write_container(&c)?;
            c
        };
        if !resolved.copy_up.is_empty()
            && let Err(e) = self.fill_volumes(&c, &resolved.copy_up)
        {
            let _ = self.remove_files(&c, true);
            return Err(e.ctx("preparing volumes"));
        }
        self.container_event(&c, "create", &[]);
        Ok(Created { id, warnings })
    }

    fn fill_volumes(&self, c: &Container, dests: &[String]) -> Result<()> {
        let empty: Vec<&MountPoint> = c
            .mounts
            .iter()
            .filter(|m| dests.contains(&m.destination) && fs::read_dir(&m.source).is_ok_and(|mut d| d.next().is_none()))
            .collect();
        if empty.is_empty() {
            return Ok(());
        }
        self.with_rootfs(c, |root| {
            for m in empty {
                crate::volumes::populate(root, &m.destination, Path::new(&m.source))?;
            }
            Ok(())
        })
    }

    /// Run `f` on the container's root filesystem, mounting it if it is stopped.
    pub fn with_rootfs<T>(&self, c: &Container, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let st = self.state(&c.id);
        if st.status.is_up() {
            return f(&PathBuf::from(format!("/proc/{}/root", st.pid)));
        }
        let _l = self.lock(&c.id)?;
        let d = self.paths.container(&c.id);
        let m = d.join("merged");
        kanguro_image::overlay::mount_overlay(&self.store, &c.layers, &d.join("upper"), &d.join("work"), &m)?;
        let r = f(&m);
        kanguro_image::overlay::unmount(&m)?;
        r
    }

    fn wanted_ports_of(&self, h: &HostConfig, cfg: &ContainerConfig) -> Result<Vec<PortMapping>> {
        let mut out = Vec::new();
        for (k, binds) in &h.port_bindings {
            let (a, b, proto) = kanguro_net::model::split_port(k)?;
            if a != b {
                return Err(Error::Invalid(format!("invalid container port {k:?}")));
            }
            for pb in binds.iter().flatten() {
                let ip = match pb.host_ip.as_str() {
                    "" => None,
                    s => Some(s.parse::<IpAddr>().map_err(|_| Error::Invalid(format!("invalid host IP address {s:?}")))?),
                };
                let hp = if pb.host_port.is_empty() { "0" } else { &pb.host_port };
                let spec = if hp == "0" { format!("{a}/{}", proto.as_str()) } else { format!("{hp}:{a}/{}", proto.as_str()) };
                out.extend(PortMapping::parse(&spec, ip)?);
            }
        }
        if h.publish_all_ports {
            for k in cfg.exposed_ports.keys() {
                let (a, b, proto) = kanguro_net::model::split_port(k)?;
                for p in a..=b {
                    if !out.iter().any(|m| m.container_port == p && m.proto == proto) {
                        out.push(PortMapping { host_ip: None, host_port: 0, container_port: p, proto });
                    }
                }
            }
        }
        Ok(out)
    }
    pub fn wanted_ports(&self, c: &Container) -> Result<Vec<PortMapping>> {
        self.wanted_ports_of(&c.host_config, &c.config)
    }
    /// How host sockets are opened in this mode.
    pub fn binder(&self) -> Result<Box<kanguro_net::proxy::Binder>> {
        if self.paths.rootless {
            let run = self.paths.run.clone();
            return Ok(Box::new(move |a, p| crate::rootless::bind(&run, a, p)));
        }
        Ok(Box::new(|a, p: Proto| kanguro_net::proxy::bind_socket(a, p)))
    }

    // --- /etc files ---------------------------------------------------------------

    fn host_resolv(&self) -> (Vec<IpAddr>, Vec<String>, Vec<String>) {
        kanguro_net::dns::parse_resolv(&fs::read_to_string("/etc/resolv.conf").unwrap_or_default())
    }
    /// Servers the embedded DNS asks. It runs on the host side, so a loopback
    /// resolver such as systemd-resolved works.
    pub fn upstream_dns(&self, c: &Container) -> Vec<IpAddr> {
        let own: Vec<IpAddr> = c.host_config.dns.iter().filter_map(|d| d.parse().ok()).collect();
        if !own.is_empty() {
            return own;
        }
        if self.paths.rootless {
            return vec![crate::rootless::DNS.into()];
        }
        let v = self.host_resolv().0;
        if v.is_empty() { fallback_dns() } else { v }
    }
    pub fn write_etc(&self, c: &Container, dir: &Path, eps: &[Endpoint], embedded_dns: bool) -> Result<()> {
        let h = &c.host_config;
        let host_net = c.net_mode() == "host";
        let fqdn = if c.config.domainname.is_empty() { String::new() } else { format!("{}.{} ", c.config.hostname, c.config.domainname) };
        let mut hosts = if host_net {
            fs::read_to_string("/etc/hosts").unwrap_or_default()
        } else {
            "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\nfe00::\tip6-localnet\nff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\nff02::2\tip6-allrouters\n".to_string()
        };
        let gateway = eps.iter().find_map(|e| {
            self.nets
                .list()
                .ok()?
                .into_iter()
                .find(|n| self.nets.state(&n.id).endpoints.get(&c.id).is_some_and(|x| x.id == e.id))?
                .v4()
                .map(|v| v.1)
        });
        for e in h.extra_hosts.iter().flatten() {
            let (n, ip) = e.split_once(['=', ':']).ok_or_else(|| Error::Invalid(format!("bad format for add-host: {e:?}")))?;
            let ip = if ip == "host-gateway" {
                gateway.map(|g| g.to_string()).unwrap_or_else(|| "127.0.0.1".into())
            } else {
                ip.trim_matches(['[', ']']).to_string()
            };
            let _ = writeln!(hosts, "{ip}\t{n}");
        }
        for l in h.links.iter().flatten() {
            let (target, alias) = l.split_once(':').unwrap_or((l, l));
            let o = self.find(target)?;
            for n in self.nets.list()? {
                if let Some(ip) = self.nets.state(&n.id).endpoints.get(&o.id).and_then(|e| e.ipv4) {
                    let _ = writeln!(hosts, "{ip}\t{} {} {}", alias.trim_start_matches('/'), o.config.hostname, o.name);
                }
            }
        }
        for e in eps {
            for ip in [e.ipv4.map(IpAddr::from), e.ipv6.map(IpAddr::from)].into_iter().flatten() {
                let _ = writeln!(hosts, "{ip}\t{fqdn}{}", c.config.hostname);
            }
        }
        fs::write(dir.join("hosts"), hosts)?;
        fs::write(dir.join("hostname"), format!("{}\n", c.config.hostname))?;

        let (mut ns, mut search, mut opts) = self.host_resolv();
        if host_net && h.dns.is_empty() && h.dns_search.is_empty() && h.dns_options.is_empty() && !self.paths.rootless {
            fs::write(dir.join("resolv.conf"), fs::read("/etc/resolv.conf").unwrap_or_default())?;
            return Ok(());
        }
        if !h.dns_search.is_empty() {
            search = h.dns_search.iter().filter(|s| *s != ".").cloned().collect();
        }
        if !h.dns_options.is_empty() {
            opts = h.dns_options.clone();
        }
        if embedded_dns {
            ns = vec![kanguro_net::dns::ADDR.into()];
            opts.retain(|o| !o.starts_with("ndots"));
            opts.push(h.dns_options.iter().find(|o| o.starts_with("ndots")).cloned().unwrap_or_else(|| "ndots:0".into()));
        } else if !h.dns.is_empty() {
            ns = h.dns.iter().filter_map(|d| d.parse().ok()).collect();
        } else if self.paths.rootless {
            ns = vec![crate::rootless::DNS.into()];
        } else if !host_net {
            // The host's loopback resolver is not reachable from the container.
            ns.retain(|a| !a.is_loopback());
            if ns.is_empty() {
                let real = fs::read_to_string("/run/systemd/resolve/resolv.conf").unwrap_or_default();
                ns = kanguro_net::dns::parse_resolv(&real).0;
                ns.retain(|a| !a.is_loopback());
            }
            if ns.is_empty() {
                ns = fallback_dns();
            }
        }
        let mut r = String::from("# Generated by Kanguro\n");
        for a in ns {
            let _ = writeln!(r, "nameserver {a}");
        }
        if !search.is_empty() {
            let _ = writeln!(r, "search {}", search.join(" "));
        }
        if !opts.is_empty() {
            let _ = writeln!(r, "options {}", opts.join(" "));
        }
        fs::write(dir.join("resolv.conf"), r)?;
        Ok(())
    }

    // --- supervisor -----------------------------------------------------------------

    /// Connect to the supervisor, starting one if there is none.
    pub fn shim(&self, id: &str) -> Result<Conn> {
        let p = self.paths.shim_socket(id);
        if let Some(c) = Conn::open(&p) {
            return Ok(c);
        }
        let _l = FileLock::exclusive(&self.paths.run.join("shims").join(format!("{id}.spawn")))?;
        if let Some(c) = Conn::open(&p) {
            return Ok(c);
        }
        let d = self.paths.container(id);
        if !d.exists() {
            return Err(Error::NotFound(format!("No such container: {id}")));
        }
        let _ = fs::remove_file(&p);
        let l = UnixListener::bind(&p).ctx("supervisor socket")?;
        let logf = d.join("shim.log");
        if fs::metadata(&logf).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = fs::remove_file(&logf);
        }
        let log = OpenOptions::new().create(true).append(true).open(&logf)?;
        if self.paths.rootless {
            crate::rootless::spawn(&self.paths.run, id, l.into(), log.into())?;
        } else {
            spawn_shim(&self.paths, id, l.into(), log)?;
        }
        Conn::open(&p).ok_or_else(|| Error::Other("the container supervisor did not start; see shim.log in its directory".into()))
    }
    fn live(&self, id: &str) -> Option<Conn> {
        let s = self.state(id);
        if s.status.is_up() || s.status == Status::Restarting { Conn::open(&self.paths.shim_socket(id)) } else { None }
    }
    /// Send a request that only makes sense while the container is up.
    fn tell(&self, c: &Container, r: &Request) -> Result<Reply> {
        let off = || Error::Conflict(format!("container {} is not running", c.id));
        match self.live(&c.id).ok_or_else(off)?.call(r)? {
            Reply::Retry => Err(off()),
            r => Ok(r),
        }
    }

    pub fn start(&self, key: &str) -> Result<()> {
        let mut c = self.find(key)?;
        for _ in 0..500 {
            self.state(&c.id); // settles the aftermath of a crash first
            let r = self.shim(&c.id)?.call(&Request::Start);
            match r {
                Ok(Reply::Retry) => std::thread::sleep(Duration::from_millis(10)),
                Ok(_) => {
                    if c.user_stopped {
                        c = self.container(&c.id)?;
                        c.user_stopped = false;
                        self.write_container(&c)?;
                    }
                    return Ok(());
                }
                Err(e) => {
                    return Err(match e {
                        Error::NotModified(_) => e,
                        e => e.ctx(format!("failed to start container {:?}", c.name)),
                    });
                }
            }
        }
        Err(Error::Other(format!(
            "container {} did not accept the start request; see {}",
            c.name,
            self.paths.container(&c.id).join("shim.log").display()
        )))
    }

    pub fn stop(&self, key: &str, signal: Option<String>, timeout: Option<i64>) -> Result<i32> {
        let mut c = self.find(key)?;
        if !c.user_stopped {
            c.user_stopped = true;
            self.write_container(&c)?;
        }
        let Some(mut s) = self.live(&c.id) else { return Err(Error::NotModified(format!("container {} is already stopped", c.name))) };
        match s.call(&Request::Stop { signal, timeout })? {
            Reply::Exit(n) => Ok(n),
            _ => Ok(self.raw_state(&c.id).exit_code),
        }
    }
    pub fn restart(&self, key: &str, signal: Option<String>, timeout: Option<i64>) -> Result<()> {
        let c = self.find(key)?;
        match self.stop(&c.id, signal, timeout) {
            Ok(_) | Err(Error::NotModified(_)) => {}
            Err(e) => return Err(e),
        }
        self.start(&c.id)?;
        self.container_event(&c, "restart", &[]);
        Ok(())
    }
    pub fn kill(&self, key: &str, sig: &str) -> Result<()> {
        let c = self.find(key)?;
        self.tell(&c, &Request::Kill { signal: sig.into() }).map(|_| ()).map_err(|e| match e {
            Error::Conflict(m) if !m.starts_with("cannot kill") => Error::Conflict(format!("cannot kill container: {key}: {m}")),
            e => e,
        })
    }
    pub fn pause(&self, key: &str, on: bool) -> Result<()> {
        self.tell(&self.find(key)?, &Request::Pause(on)).map(|_| ())
    }
    pub fn resize(&self, key: &str, h: u16, w: u16) -> Result<()> {
        self.tell(&self.find(key)?, &Request::Resize { h, w }).map(|_| ())
    }

    /// Block until the condition holds. Returns the exit code.
    pub fn wait(&self, key: &str, what: WaitFor) -> Result<i32> {
        let c = self.find(key)?;
        self.wait_begin(&c.id, what)?.finish()
    }
    /// Two-step wait: once this returns, an exit cannot be missed.
    pub fn wait_begin(&self, id: &str, what: WaitFor) -> Result<Waiter> {
        let st = self.state(id);
        let up = st.status.is_up() || st.status == Status::Restarting;
        if !up && what == WaitFor::NotRunning {
            return Ok(Waiter { conn: None, code: st.exit_code });
        }
        let conn = self.shim(id)?;
        conn.send(&Request::Wait { removed: what == WaitFor::Removed }, &[])?;
        Ok(Waiter { conn: Some((conn, self.clone(), id.to_string())), code: 0 })
    }

    /// Reserve an attach slot, then hand over the connection with `AttachSlot`.
    pub fn attach_begin(&self, key: &str, r: AttachReq) -> Result<AttachSlot> {
        let c = self.find(key)?;
        for _ in 0..200 {
            let mut conn = self.shim(&c.id)?;
            match conn.call(&Request::Attach(r.clone()))? {
                Reply::Retry => std::thread::sleep(Duration::from_millis(10)),
                _ => return Ok(AttachSlot { conn }),
            }
        }
        Err(Error::Other("could not attach to the container".into()))
    }

    // --- remove ----------------------------------------------------------------------

    pub fn remove(&self, key: &str, force: bool, volumes: bool) -> Result<()> {
        let c = self.find(key)?;
        let st = self.state(&c.id);
        if st.status.is_up() || st.status == Status::Restarting {
            if !force {
                return Err(Error::Conflict(format!(
                    "cannot remove container \"/{}\": container is {}: stop the container before removing or force remove",
                    c.name,
                    st.status.as_str()
                )));
            }
            if let Some(mut s) = self.live(&c.id) {
                let _ = s.call(&Request::Stop { signal: Some("SIGKILL".into()), timeout: Some(20) });
            }
        }
        let _l = self.lock(&c.id)?;
        if !self.paths.container(&c.id).exists() {
            return Ok(()); // --rm got there first
        }
        self.remove_files(&c, volumes)
    }
    pub fn remove_files(&self, c: &Container, volumes: bool) -> Result<()> {
        let d = self.paths.container(&c.id);
        let m = d.join("merged");
        if kanguro_image::overlay::is_mounted(&m) {
            kanguro_image::overlay::unmount(&m)?;
        }
        // Rename first: the container disappears at once even if it is large.
        let trash = self.store.tmp("container");
        let _ = fs::rename(&d, &trash);
        remove_tree(&trash)?;
        remove_tree(&d)?;
        let _ = fs::remove_file(self.paths.shim_socket(&c.id));
        for s in ["lock", "spawn"] {
            let _ = fs::remove_file(self.paths.run.join("shims").join(format!("{}.{s}", c.id)));
        }
        let netns = self.paths.netns(&c.id);
        if netns.exists() && !kanguro_net::netns::is_netns(&netns) {
            let _ = fs::remove_file(&netns);
        }
        if volumes {
            for m in c.mounts.iter().filter(|m| m.typ == "volume") {
                if self.volumes.get(&m.name).is_ok_and(|v| v.is_anonymous()) && self.volume_users(&m.name).is_empty() {
                    let _ = self.volumes.remove(&m.name);
                }
            }
        }
        self.container_event(c, "destroy", &[]);
        Ok(())
    }
    /// Names of the containers that use a volume.
    pub fn volume_users(&self, name: &str) -> Vec<String> {
        self.containers()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.mounts.iter().any(|m| m.typ == "volume" && m.name == name))
            .map(|c| c.name)
            .collect()
    }
    pub fn remove_volume(&self, name: &str, force: bool) -> Result<()> {
        if let Err(e) = self.volumes.get(name) {
            return if force { Ok(()) } else { Err(e) };
        }
        let u = self.volume_users(name);
        if !u.is_empty() {
            return Err(Error::Conflict(format!("remove {name}: volume is in use - [{}]", u.join(", "))));
        }
        self.volumes.remove(name)?;
        events::emit(&self.paths, "volume", "destroy", name, StrMap::new());
        Ok(())
    }
    pub fn image_user(&self, id: &Digest) -> Option<String> {
        self.containers().ok()?.into_iter().find(|c| c.image_id.as_ref() == Some(id)).map(|c| c.short_id().to_string())
    }

    pub fn rename(&self, key: &str, new: &str) -> Result<()> {
        let new = new.trim_start_matches('/');
        if !crate::names::valid(new) {
            return Err(Error::Invalid(format!("Invalid container name ({new}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed")));
        }
        let mut c = self.find(key)?;
        let _l = FileLock::exclusive(&self.paths.run.join("names.lock"))?;
        if let Some(o) = self.containers()?.iter().find(|o| o.name == new) {
            return Err(Error::Conflict(format!("Conflict. The container name \"/{new}\" is already in use by container \"{}\".", o.id)));
        }
        let old = std::mem::replace(&mut c.name, new.into());
        self.write_container(&c)?;
        self.nets.rename_container(&c.id, new)?;
        self.container_event(&c, "rename", &[("oldName", format!("/{old}"))]);
        Ok(())
    }

    /// Change limits and restart policy, live if the container is running.
    pub fn update(&self, key: &str, r: &Resources, policy: Option<RestartPolicy>) -> Result<Vec<String>> {
        let mut c = self.find(key)?;
        let mut merged = c.host_config.resources.clone();
        merge_resources(&mut merged, r);
        validate_resources(&merged)?;
        let mut warnings = Vec::new();
        if let Some(p) = policy.filter(|p| !p.name.is_empty()) {
            p.validate()?;
            if c.host_config.auto_remove && !p.is_none() {
                return Err(Error::Invalid("Restart policy cannot be updated because AutoRemove is enabled for the container".into()));
            }
            c.host_config.restart_policy = p;
        }
        if *r != Resources::default() && self.state(&c.id).status.is_up() {
            let mut live = r.clone();
            if live.memory != 0 && live.memory_swap == 0 {
                live.memory_swap = merged.memory_swap;
            }
            if live.blkio_weight > 0 && !cgroup::io_weight_supported() {
                live.blkio_weight = 0;
                warnings.push("the kernel does not support block I/O weight; BlkioWeight was ignored".into());
            }
            cgroup::update(&self.cgroup_of(&c), &live).ctx(format!("Cannot update container {}", c.id))?;
        }
        c.host_config.resources = merged;
        self.write_container(&c)?;
        self.container_event(&c, "update", &[]);
        Ok(warnings)
    }

    // --- networks of a container --------------------------------------------------------

    pub fn connect_network(&self, net: &str, key: &str, s: EndpointSettings) -> Result<()> {
        let n = self.nets.get(net)?;
        let mut c = self.find(key)?;
        if c.host_config.net_is_shared() {
            return Err(Error::Forbidden(
                "container sharing network namespace with another container or host cannot be connected to any other network".into(),
            ));
        }
        if !n.is_bridge() {
            return Err(Error::Forbidden(format!(
                "container cannot be connected to network {} because it is not a bridge network",
                n.name
            )));
        }
        if c.networks.contains_key(&n.name) {
            return Err(Error::Forbidden(format!("endpoint with name {} already exists in network {}", c.name, n.name)));
        }
        let st = self.state(&c.id);
        if st.status.is_up() {
            let used: BTreeSet<String> = self.endpoints(&c).into_values().map(|e| e.cont_if).collect();
            let ifname = (0..).map(|i| format!("eth{i}")).find(|i| !used.contains(i)).expect("unbounded");
            let ip = s.ipam_config.clone().unwrap_or_default();
            let mut aliases = s.aliases.clone().unwrap_or_default();
            aliases.push(c.config.hostname.clone());
            self.nets.attach(
                &n.id,
                kanguro_net::AttachOpts {
                    container_id: c.id.clone(),
                    container_name: c.name.clone(),
                    netns: self.paths.netns(&c.id),
                    ifname,
                    ipv4: ip.ipv4_address.parse().ok(),
                    ipv6: ip.ipv6_address.parse().ok(),
                    mac: Some(s.mac_address.clone()).filter(|m| !m.is_empty()),
                    aliases,
                    ports: vec![],
                    default_route: used.is_empty(),
                },
            )?;
        }
        c.networks.insert(n.name.clone(), s);
        self.write_container(&c)?;
        if st.status.is_up() {
            let eps: Vec<Endpoint> = self.endpoints(&c).into_values().collect();
            let dns = c.networks.keys().any(|k| self.nets.get(k).is_ok_and(|n| n.has_dns()));
            self.write_etc(&c, &self.paths.container(&c.id), &eps, dns)?;
        }
        events::emit(&self.paths, "network", "connect", &n.id, [("container".into(), c.id), ("name".into(), n.name)].into());
        Ok(())
    }
    pub fn disconnect_network(&self, net: &str, key: &str) -> Result<()> {
        let n = self.nets.get(net)?;
        let mut c = self.find(key)?;
        if c.networks.remove(&n.name).is_none() {
            return Err(Error::Forbidden(format!("container {} is not connected to network {}", c.name, n.name)));
        }
        self.nets.detach(&n.id, &c.id)?;
        self.write_container(&c)?;
        events::emit(&self.paths, "network", "disconnect", &n.id, [("container".into(), c.id), ("name".into(), n.name)].into());
        Ok(())
    }
    /// Live endpoints by network name.
    pub fn endpoints(&self, c: &Container) -> BTreeMap<String, Endpoint> {
        c.networks
            .keys()
            .filter_map(|k| {
                let n = self.nets.get(k).ok()?;
                Some((n.name.clone(), self.nets.state(&n.id).endpoints.remove(&c.id)?))
            })
            .collect()
    }

    // --- images from containers ----------------------------------------------------------

    /// Files changed in the container: `(kind, path)` with 0 modified, 1 added, 2 deleted.
    pub fn changes(&self, key: &str) -> Result<Vec<(u8, String)>> {
        let c = self.find(key)?;
        let up = self.paths.container(&c.id).join("upper");
        let lowers: Vec<PathBuf> = c.layers.iter().map(|l| self.store.layer_diff(l)).collect();
        let mut out = Vec::new();
        fn walk(base: &Path, rel: &Path, lowers: &[PathBuf], out: &mut Vec<(u8, String)>) {
            let mut names: Vec<_> = fs::read_dir(base.join(rel)).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
            names.sort();
            for n in names {
                let r = rel.join(&n);
                let Ok(m) = fs::symlink_metadata(base.join(&r)) else { continue };
                let below = lowers.iter().any(|l| fs::symlink_metadata(l.join(&r)).is_ok());
                let shown = format!("/{}", r.display());
                if kanguro_image::layer::is_whiteout(&m) {
                    out.push((2, shown));
                } else {
                    out.push((if below { 0 } else { 1 }, shown));
                    if m.is_dir() {
                        walk(base, &r, lowers, out);
                    }
                }
            }
        }
        walk(&up, Path::new(""), &lowers, &mut out);
        // Mount points created by the runtime are not the user's changes.
        let made: BTreeSet<String> = c
            .mounts
            .iter()
            .map(|m| m.destination.clone())
            .chain(["/etc/hosts", "/etc/hostname", "/etc/resolv.conf", "/dev", "/proc", "/sys"].map(String::from))
            .collect();
        out.retain(|(k, p)| !(*k == 1 && made.contains(p)));
        Ok(out)
    }

    pub fn commit(
        &self,
        key: &str,
        name: Option<&Reference>,
        author: Option<String>,
        message: Option<String>,
        config: Option<ContainerConfig>,
        pause: bool,
    ) -> Result<Image> {
        let c = self.find(key)?;
        let _g = self.store.in_use()?;
        let base = c.image_id.clone().ok_or_else(|| Error::Other("container has no base image".into()))?;
        let mut cfg: ImageConfig = self.store.config(&base)?;
        let frozen = pause && self.state(&c.id).status == Status::Running && cgroup::freeze(&self.cgroup_of(&c), true).is_ok();
        let up = self.paths.container(&c.id).join("upper");
        fs::create_dir_all(&up)?;
        let r = self.store.commit_layer(&up, false, None);
        if frozen {
            let _ = cgroup::freeze(&self.cgroup_of(&c), false);
        }
        let layer = r?;
        cfg.config = config.unwrap_or_else(|| c.config.clone());
        cfg.config.hostname.clear();
        cfg.config.image.clear();
        cfg.created = Some(now());
        cfg.author = author;
        cfg.rootfs.diff_ids.push(layer.diff_id.clone());
        cfg.history.push(History { created: Some(now()), created_by: Some(c.argv().join(" ")), comment: message, ..Default::default() });
        let id = self.store.put_blob(&serde_json::to_vec(&cfg)?)?;
        let mut layers = self.store.image(&base).map(|i| i.layers).unwrap_or_else(|_| {
            c.layers
                .iter()
                .map(|d| kanguro_image::store::LayerRef { diff_id: d.clone(), blob: None, media_type: String::new(), blob_size: 0 })
                .collect()
        });
        layers.push(kanguro_image::store::LayerRef { diff_id: layer.diff_id, blob: None, media_type: String::new(), blob_size: 0 });
        let img = Image { id, repo_digests: Default::default(), layers, manifest: None, size: 0, parent: Some(base), last_tagged: None };
        let img = self.store.put_image(img, name.map(std::slice::from_ref).unwrap_or_default())?;
        self.container_event(&c, "commit", &[]);
        Ok(img)
    }

    /// Whole filesystem as a tar, without volumes.
    pub fn export(&self, key: &str, out: impl std::io::Write) -> Result<()> {
        let c = self.find(key)?;
        self.with_rootfs(&c, |root| {
            let opts = kanguro_image::layer::TarOpts { overlay: false, mtime: None, one_fs: true };
            kanguro_image::layer::write_tree(&root.join("."), Path::new(""), &opts, out)?;
            Ok(())
        })
    }

    /// Processes, as `ps` shows them.
    pub fn top(&self, key: &str, ps_args: &str) -> Result<(Vec<String>, Vec<Vec<String>>)> {
        let c = self.find(key)?;
        if !self.state(&c.id).status.is_up() {
            return Err(Error::Conflict(format!("container {} is not running", c.id)));
        }
        let pids: BTreeSet<String> = cgroup::pids(&self.cgroup_of(&c)).iter().map(|p| p.to_string()).collect();
        let args: Vec<&str> = if ps_args.is_empty() { vec!["-ef"] } else { ps_args.split_whitespace().collect() };
        let o = Command::new("ps").args(&args).output().ctx("running ps")?;
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        let mut lines = text.lines();
        let titles: Vec<String> = lines.next().unwrap_or("").split_whitespace().map(String::from).collect();
        let col = titles.iter().position(|t| t == "PID").ok_or_else(|| Error::Invalid("couldn't find PID field in ps output".into()))?;
        let n = titles.len();
        let rows = lines
            .map(|l| {
                let mut f: Vec<String> = l.split_whitespace().map(String::from).collect();
                if f.len() > n {
                    let last = f.split_off(n - 1).join(" ");
                    f.push(last);
                }
                f
            })
            .filter(|f| f.get(col).is_some_and(|p| pids.contains(p)))
            .collect();
        Ok((titles, rows))
    }

    /// Start what should be running after a boot. Order: containers other ones
    /// share their network with go first.
    pub fn boot(&self) -> Result<Vec<(String, Result<()>)>> {
        let mut v: Vec<Container> = self
            .containers()?
            .into_iter()
            .filter(|c| {
                let s = self.state(&c.id);
                !s.status.is_up()
                    && s.status != Status::Restarting
                    && match c.host_config.restart_policy.name.as_str() {
                        "always" => s.status != Status::Created || !c.user_stopped,
                        "unless-stopped" => !c.user_stopped,
                        "on-failure" => s.exit_code != 0,
                        _ => false,
                    }
            })
            .collect();
        v.sort_by_key(|c| (c.net_mode().starts_with("container:"), c.created.clone()));
        let mut out = Vec::new();
        for c in v {
            let r = match self.start(&c.id) {
                Err(Error::NotModified(_)) => Ok(()),
                r => r,
            };
            out.push((c.name, r));
        }
        Ok(out)
    }
    /// Orderly stop of everything at shutdown, without marking it as stopped by
    /// the user. All at once: the machine is waiting.
    pub fn shutdown(&self, limit: i64) -> Result<()> {
        let up: Vec<_> = self.containers()?.into_iter().filter(|c| self.raw_state(&c.id).status.is_up()).collect();
        let t: Vec<_> = up
            .into_iter()
            .map(|c| {
                let e = self.clone();
                std::thread::spawn(move || {
                    if let Some(mut s) = e.live(&c.id) {
                        let _ = s.call(&Request::Stop { signal: None, timeout: Some(c.stop_timeout().max(limit)) });
                    }
                })
            })
            .collect();
        for x in t {
            let _ = x.join();
        }
        Ok(())
    }
}

pub struct Waiter {
    conn: Option<(Conn, Engine, String)>,
    code: i32,
}
impl Waiter {
    pub fn finish(self) -> Result<i32> {
        match self.conn {
            None => Ok(self.code),
            Some((mut c, eng, id)) => match c.recv()? {
                Reply::Exit(n) => Ok(n),
                _ => Ok(eng.state(&id).exit_code),
            },
        }
    }
    /// Descriptor to watch, for callers that need to cancel.
    pub fn fd(&self) -> Option<i32> {
        self.conn.as_ref().map(|c| c.0.sock.as_raw_fd())
    }
}

pub struct AttachSlot {
    conn: Conn,
}
impl AttachSlot {
    /// Give the client's connection to the supervisor. `leftover` is input that
    /// was already read from it.
    pub fn hand_over(mut self, fd: OwnedFd, leftover: Vec<u8>) -> Result<()> {
        self.conn.send(&Request::AttachFd(leftover), &[fd.as_raw_fd()])?;
        self.conn.recv().map(|_| ())
    }
}

fn fallback_dns() -> Vec<IpAddr> {
    vec![Ipv4Addr::new(8, 8, 8, 8).into(), Ipv4Addr::new(8, 8, 4, 4).into()]
}

/// Launch a supervisor with a clean environment. It detaches by itself.
pub fn spawn_shim(paths: &Paths, id: &str, listener: OwnedFd, log: File) -> Result<()> {
    let mut c = Command::new(exe());
    c.args(["__shim", id]).env_clear().stdin(Stdio::from(listener)).stdout(log.try_clone()?).stderr(log);
    for k in ["PATH", "HOME", "XDG_RUNTIME_DIR", "XDG_DATA_HOME", "KANGURO_ROOTLESS_UID", "KANGURO_CGROUP", "KANGURO_EXE"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    if std::env::var_os("PATH").is_none() {
        c.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    }
    for (k, v) in paths.as_env() {
        c.env(k, v);
    }
    let st = c.status().ctx("starting the container supervisor")?;
    if st.success() { Ok(()) } else { Err(Error::Other(format!("the container supervisor failed to start ({st})"))) }
}

fn merge_image_config(c: &mut ContainerConfig, i: &ContainerConfig) {
    if c.entrypoint.is_none() {
        if c.cmd.as_ref().is_none_or(Vec::is_empty) {
            c.cmd = i.cmd.clone();
        }
        c.entrypoint = i.entrypoint.clone();
    }
    if c.user.is_empty() {
        c.user = i.user.clone();
    }
    if c.working_dir.is_empty() {
        c.working_dir = i.working_dir.clone();
    }
    let have: BTreeSet<String> = c.env.iter().map(|e| e.split('=').next().unwrap_or(e).to_string()).collect();
    let mut env: Vec<String> = i.env.iter().filter(|e| !have.contains(e.split('=').next().unwrap_or(e))).cloned().collect();
    env.append(&mut c.env);
    c.env = env;
    for (k, v) in &i.labels {
        c.labels.entry(k.clone()).or_insert_with(|| v.clone());
    }
    for (k, v) in &i.exposed_ports {
        c.exposed_ports.entry(k.clone()).or_insert_with(|| v.clone());
    }
    c.stop_signal = c.stop_signal.take().filter(|s| !s.is_empty()).or_else(|| i.stop_signal.clone());
    c.stop_timeout = c.stop_timeout.or(i.stop_timeout);
    c.shell = c.shell.take().or_else(|| i.shell.clone());
    match (&mut c.healthcheck, &i.healthcheck) {
        (None, h) => c.healthcheck = h.clone(),
        // Only the timings were given: inherit the test.
        (Some(h), Some(b)) => {
            if h.test.is_empty() {
                h.test = b.test.clone();
            }
            for (a, b) in [
                (&mut h.interval, b.interval),
                (&mut h.timeout, b.timeout),
                (&mut h.start_period, b.start_period),
                (&mut h.start_interval, b.start_interval),
                (&mut h.retries, b.retries),
            ] {
                if *a == 0 {
                    *a = b;
                }
            }
        }
        _ => {}
    }
}

fn validate_resources(r: &Resources) -> Result<()> {
    let bad = |m: String| Err(Error::Invalid(m));
    if r.memory != 0 && r.memory > 0 && r.memory < 6 << 20 {
        return bad("Minimum memory limit allowed is 6MB".into());
    }
    if r.memory > 0 && r.memory_swap > 0 && r.memory_swap < r.memory {
        return bad("Minimum memoryswap limit should be larger than memory limit, see usage".into());
    }
    if r.memory == 0 && r.memory_swap > 0 {
        return bad("You should always set the Memory limit when using Memoryswap limit, see usage".into());
    }
    if r.memory > 0 && r.memory_reservation > r.memory {
        return bad("Minimum memory limit can not be less than memory reservation limit, see usage".into());
    }
    if r.nano_cpus < 0 || (r.nano_cpus > 0 && (r.cpu_period > 0 || r.cpu_quota > 0)) {
        return bad("Conflicting options: Nano CPUs and CPU Period/Quota cannot both be set".into());
    }
    if r.cpu_period != 0 && !(1000..=1_000_000).contains(&r.cpu_period) {
        return bad("CPU cfs period can not be less than 1ms (i.e. 1000) or larger than 1s (i.e. 1000000)".into());
    }
    if r.cpu_quota > 0 && r.cpu_quota < 1000 {
        return bad("CPU cfs quota can not be less than 1ms (i.e. 1000)".into());
    }
    if r.blkio_weight > 0 && !(10..=1000).contains(&r.blkio_weight) {
        return bad("Range of blkio weight is from 10 to 1000".into());
    }
    if !r.cpuset_cpus.is_empty() && !r.cpuset_cpus.bytes().all(|b| b.is_ascii_digit() || b == b',' || b == b'-') {
        return bad(format!("Invalid value {} for cpuset cpus", r.cpuset_cpus));
    }
    Ok(())
}
fn merge_resources(d: &mut Resources, s: &Resources) {
    macro_rules! num { ($($f:ident),*) => { $(if s.$f != 0 { d.$f = s.$f; })* } }
    num!(cpu_shares, memory, blkio_weight, cpu_period, cpu_quota, memory_reservation, memory_swap);
    if s.nano_cpus != 0 {
        (d.nano_cpus, d.cpu_quota, d.cpu_period) = (s.nano_cpus, 0, 0);
    } else if s.cpu_quota != 0 || s.cpu_period != 0 {
        d.nano_cpus = 0;
    }
    if !s.cpuset_cpus.is_empty() {
        d.cpuset_cpus = s.cpuset_cpus.clone();
    }
    if !s.cpuset_mems.is_empty() {
        d.cpuset_mems = s.cpuset_mems.clone();
    }
    d.pids_limit = s.pids_limit.filter(|p| *p != 0).or(d.pids_limit);
    d.oom_kill_disable = s.oom_kill_disable.or(d.oom_kill_disable);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signals() {
        assert_eq!(signal("SIGTERM").unwrap(), Signal::SIGTERM);
        assert_eq!(signal("int").unwrap(), Signal::SIGINT);
        assert_eq!(signal("9").unwrap(), Signal::SIGKILL);
        assert!(signal("SIGFLY").is_err());
    }
    #[test]
    fn image_defaults() {
        let i = ContainerConfig {
            cmd: Some(vec!["nginx".into()]),
            entrypoint: Some(vec!["/e".into()]),
            env: vec!["A=1".into(), "B=1".into()],
            ..Default::default()
        };
        let mut c = ContainerConfig { env: vec!["A=2".into()], ..Default::default() };
        merge_image_config(&mut c, &i);
        assert_eq!((c.env, c.cmd), (vec!["B=1".to_string(), "A=2".into()], Some(vec!["nginx".into()])));
        // A new entrypoint drops the image's command.
        let mut c = ContainerConfig { entrypoint: Some(vec!["sh".into()]), ..Default::default() };
        merge_image_config(&mut c, &i);
        assert_eq!(c.cmd, None);
    }
    #[test]
    fn resource_rules() {
        let r = |m, s| validate_resources(&Resources { memory: m, memory_swap: s, ..Default::default() });
        assert!(r(1024, 0).is_err() && r(64 << 20, 32 << 20).is_err() && r(64 << 20, -1).is_ok() && r(0, 5).is_err());
        let mut d = Resources { nano_cpus: 5, memory: 1, ..Default::default() };
        merge_resources(&mut d, &Resources { cpu_quota: 50_000, ..Default::default() });
        assert_eq!((d.nano_cpus, d.cpu_quota, d.memory), (0, 50_000, 1));
    }
}
