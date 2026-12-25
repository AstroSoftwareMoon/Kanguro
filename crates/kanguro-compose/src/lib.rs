//! Compose projects: load, start, stop and inspect. Uses the same labels as
//! Docker Compose, so other tools recognise the projects.

pub mod model;
pub mod service;

pub use model::{LoadOptions, Project, load};

use kanguro_image::fsutil::write_json;
use kanguro_image::{Error, Progress, Reference, Result};
use kanguro_net::{CreateNetwork, Ipam};
use kanguro_runtime::engine::WaitFor;
use kanguro_runtime::*;
use serde_json::{Value, json};
use service::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Progress of an operation on named resources.
pub trait Ui: Send + Sync {
    fn step(&self, what: &str, status: &str);
    fn progress(&self) -> Arc<dyn Progress>;
    fn log(&self) -> Arc<dyn kanguro_build::Log>;
}

#[derive(Clone, Default)]
pub struct UpOptions {
    pub targets: Vec<String>,
    pub build: bool,
    pub no_build: bool,
    pub force_recreate: bool,
    pub no_recreate: bool,
    pub no_deps: bool,
    pub no_start: bool,
    pub remove_orphans: bool,
    pub pull: Option<String>,
    pub scale: BTreeMap<String, usize>,
    pub timeout: Option<i64>,
    /// Wait until every service is running or healthy.
    pub wait: bool,
}

pub struct Compose<'a> {
    pub e: &'a Engine,
    pub p: &'a Project,
    pub ui: Arc<dyn Ui>,
}

fn label<'a>(c: &'a Container, k: &str) -> &'a str {
    c.config.labels.get(k).map_or("", |v| v)
}
pub fn number(c: &Container) -> usize {
    label(c, L_NUMBER).parse().unwrap_or(1)
}

/// Every container of a project, services in order.
pub fn containers(e: &Engine, project: &str, oneoff: bool) -> Result<Vec<Container>> {
    let mut v: Vec<Container> = e
        .containers()?
        .into_iter()
        .filter(|c| label(c, L_PROJECT) == project && (oneoff || !label(c, L_ONEOFF).eq_ignore_ascii_case("true")))
        .collect();
    v.sort_by(|a, b| (label(a, L_SERVICE), number(a)).cmp(&(label(b, L_SERVICE), number(b))));
    Ok(v)
}
/// `(name, status summary, config files)` of every project on the machine.
pub fn projects(e: &Engine) -> Result<Vec<(String, String, String)>> {
    let mut m: BTreeMap<String, (BTreeMap<&'static str, usize>, String)> = BTreeMap::new();
    for c in e.containers()? {
        let p = label(&c, L_PROJECT);
        if !p.is_empty() {
            let x = m.entry(p.to_string()).or_default();
            *x.0.entry(e.state(&c.id).status.as_str()).or_default() += 1;
            x.1 = label(&c, L_FILES).to_string();
        }
    }
    Ok(m.into_iter().map(|(n, (s, f))| (n, s.iter().map(|(k, v)| format!("{k}({v})")).collect::<Vec<_>>().join(", "), f)).collect())
}

impl Compose<'_> {
    fn of(&self, svc: &str) -> Result<Vec<Container>> {
        Ok(containers(self.e, &self.p.name, false)?.into_iter().filter(|c| label(c, L_SERVICE) == svc).collect())
    }
    pub fn targets(&self, t: &[String]) -> Vec<String> {
        if t.is_empty() { self.p.services.keys().cloned().collect() } else { t.to_vec() }
    }

    // --- resources ------------------------------------------------------------

    fn ensure_networks(&self, services: &[String]) -> Result<()> {
        let mut used: Vec<String> = Vec::new();
        for s in services {
            let s = &self.p.services[s];
            if s["network_mode"].is_null() {
                match s["networks"].as_object() {
                    Some(m) => used.extend(m.keys().cloned()),
                    None => used.push("default".into()),
                }
            }
        }
        used.sort();
        used.dedup();
        for k in used {
            let v = self.p.networks.get(&k).cloned().unwrap_or_default();
            let name = network_name(self.p, &k);
            if self.e.nets.get(&name).is_ok_and(|n| n.name == name) {
                continue;
            }
            if is_external(&v) {
                return Err(Error::NotFound(format!(
                    "network {name} declared as external, but could not be found. Create it with `kanguro network create {name}`"
                )));
            }
            self.ui.step(&format!("Network {name}"), "Creating");
            let mut labels: StrMap =
                [(L_PROJECT.to_string(), self.p.name.clone()), ("com.docker.compose.network".into(), k.clone())].into();
            labels.extend(v["labels"].as_object().into_iter().flatten().map(|(a, b)| (a.clone(), model::scalar(b))));
            let mut ipam = Ipam::default();
            for c in v["ipam"]["config"].as_array().into_iter().flatten() {
                ipam.config.push(kanguro_net::IpamConfig {
                    subnet: model::scalar(&c["subnet"]),
                    gateway: model::scalar(&c["gateway"]),
                    ip_range: model::scalar(&c["ip_range"]),
                    auxiliary_addresses: None,
                });
            }
            let n = self.e.nets.create(CreateNetwork {
                name: name.clone(),
                driver: v["driver"].as_str().unwrap_or("bridge").into(),
                enable_ipv6: v["enable_ipv6"] == true,
                internal: v["internal"] == true,
                attachable: v["attachable"] == true,
                ipam,
                options: v["driver_opts"].as_object().into_iter().flatten().map(|(a, b)| (a.clone(), model::scalar(b))).collect(),
                labels,
            })?;
            events::emit(&self.e.paths, "network", "create", &n.id, [("name".to_string(), name.clone())].into());
            self.ui.step(&format!("Network {name}"), "Created");
        }
        Ok(())
    }

    fn ensure_volumes(&self) -> Result<()> {
        for (k, v) in &self.p.volumes {
            let name = volume_name(self.p, k);
            if self.e.volumes.get(&name).is_ok() {
                continue;
            }
            if is_external(v) {
                return Err(Error::NotFound(format!("external volume {name:?} not found. Create it with `kanguro volume create {name}`")));
            }
            let mut labels: StrMap = [(L_PROJECT.to_string(), self.p.name.clone()), ("com.docker.compose.volume".into(), k.clone())].into();
            labels.extend(v["labels"].as_object().into_iter().flatten().map(|(a, b)| (a.clone(), model::scalar(b))));
            self.e.volumes.create(
                &name,
                v["driver"].as_str().unwrap_or(""),
                v["driver_opts"].as_object().into_iter().flatten().map(|(a, b)| (a.clone(), model::scalar(b))).collect(),
                labels,
            )?;
            self.ui.step(&format!("Volume {name}"), "Created");
        }
        Ok(())
    }

    pub fn build_options(&self, n: &str) -> Result<Option<kanguro_build::Options>> {
        let b = &self.p.services[n]["build"];
        if b.is_null() {
            return Ok(None);
        }
        let map = |k: &str| -> BTreeMap<String, String> {
            b[k].as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| {
                    if v.is_null() { self.p.env.get(k).map(|v| (k.clone(), v.clone())) } else { Some((k.clone(), model::scalar(v))) }
                })
                .collect()
        };
        let ctx = model::scalar(&b["context"]);
        if ctx.contains("://") {
            return Err(Error::Unsupported(format!("service {n}: remote build contexts are not supported")));
        }
        let mut secrets = BTreeMap::new();
        for s in b["secrets"].as_array().into_iter().flatten() {
            let id = if s.is_object() { model::scalar(&s["source"]) } else { model::scalar(s) };
            let d = self.p.secrets.get(&id).ok_or_else(|| Error::Invalid(format!("service {n}: undefined build secret {id}")))?;
            let v = match (d["file"].as_str(), d["environment"].as_str()) {
                (Some(f), _) => std::fs::read(f).map_err(|x| Error::NotFound(format!("secret {id}: {f}: {x}")))?,
                (_, Some(v)) => self.p.env.get(v).cloned().unwrap_or_default().into_bytes(),
                _ => continue,
            };
            secrets.insert(s["target"].as_str().map(str::to_string).unwrap_or(id), v);
        }
        let mut tags = vec![Reference::parse(&image_name(self.p, n))?];
        for t in model::strings(&b["tags"]) {
            tags.push(Reference::parse(&t)?);
        }
        Ok(Some(kanguro_build::Options {
            context: ctx.into(),
            dockerfile: b["dockerfile"].as_str().unwrap_or("").into(),
            inline: b["dockerfile_inline"].as_str().map(str::to_string),
            tags,
            args: map("args"),
            labels: map("labels"),
            target: b["target"].as_str().map(str::to_string),
            no_cache: b["no_cache"] == true,
            pull: b["pull"] == true,
            network: b["network"].as_str().map(str::to_string),
            extra_hosts: b["extra_hosts"].as_object().into_iter().flatten().map(|(k, v)| format!("{k}:{}", model::scalar(v))).collect(),
            platform: self.p.services[n]["platform"].as_str().map(kanguro_image::registry::Platform::parse).transpose()?,
            secrets,
            contexts: map("additional_contexts").into_iter().map(|(k, v)| (k, self.p.dir.join(v))).collect(),
            ..Default::default()
        }))
    }

    pub fn build(&self, targets: &[String], tweak: impl Fn(&mut kanguro_build::Options)) -> Result<()> {
        for n in self.targets(targets) {
            if let Some(mut o) = self.build_options(&n)? {
                tweak(&mut o);
                self.ui.step(&format!("Image {}", image_name(self.p, &n)), "Building");
                kanguro_build::build(self.e, o, self.ui.log()).map_err(|e| e.ctx(format!("building {n}")))?;
                self.ui.step(&format!("Image {}", image_name(self.p, &n)), "Built");
            }
        }
        Ok(())
    }

    /// Pull images; with `missing`, only the ones not here yet.
    pub fn pull(&self, targets: &[String], missing: bool, ignore_buildable: bool) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
        for n in targets {
            let s = &self.p.services[n];
            let img = image_name(self.p, n);
            if (s["image"].is_null() || (ignore_buildable && !s["build"].is_null()))
                || !seen.insert(img.clone())
                || (missing && self.e.store.resolve(&img).is_ok())
            {
                continue;
            }
            self.ui.step(&format!("Image {img}"), "Pulling");
            let plat = s["platform"].as_str().map(kanguro_image::registry::Platform::parse).transpose()?;
            rt.block_on(kanguro_image::pull::pull(&self.e.store, &Reference::parse(&img)?, plat, None, self.ui.progress()))
                .map_err(|e| e.ctx(format!("service {n}")))?;
            self.ui.step(&format!("Image {img}"), "Pulled");
        }
        Ok(())
    }

    fn images(&self, services: &[String], o: &UpOptions) -> Result<()> {
        let mut build = Vec::new();
        for n in services {
            let s = &self.p.services[n];
            let img = image_name(self.p, n);
            let have = self.e.store.resolve(&img).is_ok();
            let policy = o.pull.clone().or_else(|| s["pull_policy"].as_str().map(str::to_string)).unwrap_or_else(|| "missing".into());
            let buildable = !s["build"].is_null();
            if buildable && !o.no_build && (o.build || !have || policy == "build") {
                build.push(n.clone());
                continue;
            }
            match policy.as_str() {
                "always" if !buildable => self.pull(std::slice::from_ref(n), false, true)?,
                "never" if !have => return Err(Error::NotFound(format!("service {n}: image {img} is not here and pull_policy is never"))),
                _ if !have && !s["image"].is_null() => self.pull(std::slice::from_ref(n), true, false)?,
                _ if !have => return Err(Error::NotFound(format!("service {n}: image {img} has to be built, and --no-build was given"))),
                _ => {}
            }
        }
        if !build.is_empty() {
            self.build(&build, |_| {})?;
        }
        Ok(())
    }

    // --- up -----------------------------------------------------------------------

    pub fn up(&self, o: &UpOptions) -> Result<()> {
        let order = self.p.order(&self.targets(&o.targets), !o.no_deps)?;
        self.images(&order, o)?;
        self.ensure_networks(&order)?;
        self.ensure_volumes()?;
        let orphans: Vec<Container> = containers(self.e, &self.p.name, false)?
            .into_iter()
            .filter(|c| !self.p.services.contains_key(label(c, L_SERVICE)) && !self.p.disabled.contains(label(c, L_SERVICE)))
            .collect();
        if !orphans.is_empty() {
            if o.remove_orphans {
                for c in &orphans {
                    self.e.remove(&c.id, true, false)?;
                    self.ui.step(&format!("Container {}", c.name), "Removed");
                }
            } else {
                self.ui.step(
                    &format!("Found orphan containers ({})", orphans.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ")),
                    "Use --remove-orphans to clean them up",
                );
            }
        }
        // Services start as soon as what they depend on is ready.
        let done: Mutex<BTreeMap<String, bool>> = Mutex::new(BTreeMap::new());
        let cond = Condvar::new();
        let error: Mutex<Option<Error>> = Mutex::new(None);
        std::thread::scope(|sc| {
            for n in &order {
                let (done, cond, error, order) = (&done, &cond, &error, &order);
                sc.spawn(move || {
                    let r = (|| {
                        for (d, c) in self.p.deps(n) {
                            if !order.contains(&d) {
                                continue;
                            }
                            let mut g = done.lock().map_err(|_| Error::Other("canceled".into()))?;
                            while !g.contains_key(&d) {
                                g = cond.wait(g).map_err(|_| Error::Other("canceled".into()))?;
                            }
                            if !g[&d] {
                                return Err(Error::Other("canceled".into()));
                            }
                            drop(g);
                            if !o.no_start {
                                let required = self.p.services[n]["depends_on"][&d]["required"] != false;
                                match self.wait_dep(n, &d, &c) {
                                    Err(e) if !required => {
                                        self.ui.step(&format!("Service {d}"), &format!("optional dependency of {n} not ready: {e}"))
                                    }
                                    r => r?,
                                }
                            }
                        }
                        self.converge(n, o)
                    })();
                    let good = r.is_ok();
                    if let Err(e) = r
                        && e.to_string() != "canceled"
                        && let Ok(mut x) = error.lock()
                    {
                        x.get_or_insert(e);
                    }
                    if let Ok(mut g) = done.lock() {
                        g.insert(n.clone(), good);
                    }
                    cond.notify_all();
                });
            }
        });
        if let Some(e) = error.into_inner().ok().flatten() {
            return Err(e);
        }
        if o.wait {
            for n in &order {
                let c = if self.of(n)?.first().is_some_and(|c| shim::health_config(c).is_some()) {
                    "service_healthy"
                } else {
                    "service_started"
                };
                self.wait_dep("up", n, c)?;
            }
        }
        Ok(())
    }

    fn wait_dep(&self, who: &str, dep: &str, cond: &str) -> Result<()> {
        if cond == "service_started" {
            return Ok(());
        }
        let t0 = Instant::now();
        let mut told = false;
        for c in self.of(dep)? {
            loop {
                let s = self.e.state(&c.id);
                match cond {
                    "service_completed_successfully" => match s.status {
                        Status::Exited if s.exit_code == 0 => break,
                        Status::Exited => {
                            return Err(Error::Other(format!(
                                "service {dep:?} didn't complete successfully: exit {}. See `kanguro compose logs {dep}`",
                                s.exit_code
                            )));
                        }
                        _ => {}
                    },
                    "service_healthy" => {
                        let h = s.health.as_ref().map(|h| h.status.as_str());
                        if h == Some("healthy") {
                            break;
                        }
                        if h == Some("unhealthy") {
                            let last =
                                s.health.as_ref().and_then(|h| h.log.last()).map(|l| l.output.trim().to_string()).unwrap_or_default();
                            return Err(Error::Other(format!(
                                "dependency failed to start: container {} is unhealthy: {last}. See `kanguro compose logs {dep}`",
                                c.name
                            )));
                        }
                        if !s.status.is_up() && s.status != Status::Restarting {
                            return Err(Error::Other(format!("dependency failed to start: container {} exited ({})", c.name, s.exit_code)));
                        }
                        if h.is_none() {
                            return Err(Error::Invalid(format!(
                                "service {who} waits for {dep} to be healthy, but {dep} has no healthcheck"
                            )));
                        }
                    }
                    x => return Err(Error::Invalid(format!("unknown depends_on condition {x:?}"))),
                }
                if !told && t0.elapsed() > Duration::from_millis(500) {
                    told = true;
                    self.ui.step(&format!("Container {}", c.name), "Waiting");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Ok(())
    }

    fn id_of(&self, svc: &str) -> Result<String> {
        self.of(svc)?.first().map(|c| c.id.clone()).ok_or_else(|| Error::NotFound(format!("service {svc} has no container yet")))
    }

    /// Make the running containers of a service match the file.
    fn converge(&self, n: &str, o: &UpOptions) -> Result<()> {
        let want = o.scale.get(n).copied().unwrap_or_else(|| replicas(&self.p.services[n]));
        if want > 1 && !self.p.services[n]["container_name"].is_null() {
            return Err(Error::Invalid(format!("service {n} has container_name and cannot have {want} replicas: remove container_name")));
        }
        let mut have = self.of(n)?;
        // Extra replicas go away, highest number first.
        while have.len() > want {
            if let Some(c) = have.pop() {
                self.e.remove(&c.id, true, true)?;
                self.ui.step(&format!("Container {}", c.name), "Removed");
            }
        }
        let image = self.e.store.resolve(&image_name(self.p, n))?;
        let used: Vec<usize> = have.iter().map(number).collect();
        let mut nums: Vec<usize> = used.clone();
        nums.extend((1..).filter(|i| !used.contains(i)).take(want - have.len()));
        for num in nums {
            let (name, mut b) = body(self.e, self.p, n, num, &|s| self.id_of(s))?;
            let h = hash(&b, image.id.as_str())?;
            b.config.labels.insert(L_HASH.into(), h.clone());
            let shown = format!("Container {name}");
            let id = match have.iter().find(|c| number(c) == num) {
                Some(c) if o.no_recreate || (label(c, L_HASH) == h && !o.force_recreate) => {
                    if self.e.state(&c.id).status.is_up() {
                        self.ui.step(&shown, "Running");
                        continue;
                    }
                    c.id.clone()
                }
                Some(old) => {
                    self.ui.step(&shown, "Recreate");
                    self.recreate(old, &name, b, o)?
                }
                None => {
                    let id = self.e.create(Some(&name), b)?.id;
                    self.ui.step(&shown, "Created");
                    id
                }
            };
            if !o.no_start {
                match self.e.start(&id) {
                    Ok(()) | Err(Error::NotModified(_)) => self.ui.step(&shown, "Started"),
                    Err(e) => {
                        self.ui.step(&shown, "Error");
                        return Err(e);
                    }
                }
                self.hooks(&id, &self.p.services[n]["post_start"])?;
            }
        }
        Ok(())
    }

    /// Replace a container keeping its anonymous volumes. The old one is only
    /// deleted once the new one exists.
    fn recreate(&self, old: &Container, name: &str, mut b: CreateBody, o: &UpOptions) -> Result<String> {
        for m in old.mounts.iter().filter(|m| m.typ == "volume" && self.e.volumes.get(&m.name).is_ok_and(|v| v.is_anonymous())) {
            let taken = b.host_config.binds.iter().flatten().any(|x| split_volume(x).is_some_and(|v| v.1 == m.destination))
                || b.host_config.mounts.iter().flatten().any(|x| x.target == m.destination);
            if !taken {
                b.config.volumes.remove(&m.destination);
                b.host_config.binds.get_or_insert_default().push(format!("{}:{}", m.name, m.destination));
            }
        }
        let tmp = format!("{}_{name}", old.short_id());
        self.e.rename(&old.id, &tmp)?;
        let new = match self.e.create(Some(name), b) {
            Ok(c) => c.id,
            Err(e) => {
                let _ = self.e.rename(&old.id, name);
                return Err(e);
            }
        };
        match self.e.stop(&old.id, None, o.timeout) {
            Ok(_) | Err(Error::NotModified(_)) => {}
            Err(e) => return Err(e),
        }
        self.e.remove(&old.id, true, false)?;
        Ok(new)
    }

    fn hooks(&self, id: &str, h: &Value) -> Result<()> {
        for x in h.as_array().into_iter().flatten() {
            let r = client::ExecReq {
                argv: if x["command"].is_array() {
                    model::strings(&x["command"])
                } else {
                    kanguro_build::dockerfile::words(&model::scalar(&x["command"]))
                },
                user: model::scalar(&x["user"]),
                cwd: model::scalar(&x["working_dir"]),
                privileged: x["privileged"] == true,
                env: x["environment"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| format!("{k}={}", model::scalar(v)))
                    .chain(x["environment"].as_array().into_iter().flatten().map(model::scalar))
                    .collect(),
                ..Default::default()
            };
            let what = r.argv.join(" ");
            let xid = self.e.exec_create(id, r)?;
            self.e.exec_start(&xid, None, |_| {})?;
            let code = self.e.exec_wait(&xid)?;
            if code != 0 {
                return Err(Error::Other(format!("hook {what:?} exited with status {code}")));
            }
        }
        Ok(())
    }

    // --- everything else --------------------------------------------------------------

    /// Services in stop order (dependents first), then containers.
    fn reverse(&self, targets: &[String]) -> Result<Vec<Container>> {
        let mut order = self.p.order(&self.targets(targets), false)?;
        order.reverse();
        let all = containers(self.e, &self.p.name, false)?;
        Ok(order.iter().flat_map(|n| all.iter().filter(move |c| label(c, L_SERVICE) == n).cloned()).collect())
    }

    pub fn stop(&self, targets: &[String], timeout: Option<i64>) -> Result<()> {
        // Services that do not depend on each other could stop together, but a
        // database must outlive its clients: go one service at a time.
        let list = self.reverse(targets)?;
        let mut i = 0;
        while i < list.len() {
            let svc = label(&list[i], L_SERVICE).to_string();
            let group: Vec<&Container> = list[i..].iter().take_while(|c| label(c, L_SERVICE) == svc).collect();
            i += group.len();
            std::thread::scope(|s| {
                let t: Vec<_> = group
                    .into_iter()
                    .map(|c| {
                        s.spawn(move || {
                            if self.e.state(&c.id).status.is_up()
                                && let Some(h) = self.p.services.get(label(c, L_SERVICE)).map(|s| s["pre_stop"].clone())
                            {
                                let _ = self.hooks(&c.id, &h);
                            }
                            let r = match self.e.stop(&c.id, None, timeout) {
                                Err(Error::NotModified(_)) => return Ok(()),
                                r => r,
                            };
                            self.ui.step(&format!("Container {}", c.name), if r.is_ok() { "Stopped" } else { "Error" });
                            r.map(|_| ())
                        })
                    })
                    .collect();
                t.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(Error::Other("stop failed".into())))).collect::<Result<Vec<()>>>()
            })?;
        }
        Ok(())
    }

    pub fn start(&self, targets: &[String]) -> Result<()> {
        for n in self.p.order(&self.targets(targets), false)? {
            for (d, c) in self.p.deps(&n) {
                self.wait_dep(&n, &d, &c)?;
            }
            for c in self.of(&n)? {
                match self.e.start(&c.id) {
                    Ok(()) => self.ui.step(&format!("Container {}", c.name), "Started"),
                    Err(Error::NotModified(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
    pub fn restart(&self, targets: &[String], timeout: Option<i64>) -> Result<()> {
        for n in self.p.order(&self.targets(targets), false)? {
            for c in self.of(&n)? {
                self.e.restart(&c.id, None, timeout)?;
                self.ui.step(&format!("Container {}", c.name), "Restarted");
            }
        }
        Ok(())
    }

    /// Stop and remove containers and networks. Volumes only when asked.
    pub fn down(&self, volumes: bool, rmi: Option<&str>, orphans: bool, timeout: Option<i64>) -> Result<()> {
        self.stop(&[], timeout)?;
        for c in containers(self.e, &self.p.name, true)? {
            let known = self.p.services.contains_key(label(&c, L_SERVICE)) || label(&c, L_ONEOFF).eq_ignore_ascii_case("true");
            // Services hidden by a profile are part of the project as well.
            if known || orphans || self.p.disabled.contains(label(&c, L_SERVICE)) {
                self.e.remove(&c.id, true, volumes)?;
                self.ui.step(&format!("Container {}", c.name), "Removed");
            }
        }
        for n in self.e.nets.list()? {
            if n.labels.get(L_PROJECT) == Some(&self.p.name) {
                match self.e.nets.remove(&n.id) {
                    Ok(_) => self.ui.step(&format!("Network {}", n.name), "Removed"),
                    Err(Error::Forbidden(_)) => self.ui.step(&format!("Network {}", n.name), "Resource is still in use"),
                    Err(e) => return Err(e),
                }
            }
        }
        if volumes {
            for (k, v) in &self.p.volumes {
                let name = volume_name(self.p, k);
                if !is_external(v) && self.e.volumes.get(&name).is_ok() {
                    self.e.remove_volume(&name, false)?;
                    self.ui.step(&format!("Volume {name}"), "Removed");
                }
            }
        }
        if let Some(kind) = rmi {
            for (n, s) in &self.p.services {
                let img = image_name(self.p, n);
                if (kind == "all" || s["image"].is_null()) && self.e.store.resolve(&img).is_ok() {
                    match self.e.store.remove(&img, false, |id| self.e.image_user(id)) {
                        Ok(_) => self.ui.step(&format!("Image {img}"), "Removed"),
                        Err(e) => self.ui.step(&format!("Image {img}"), &e.to_string()),
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(files_dir(self.e, self.p));
        Ok(())
    }

    /// `run`: a one-off container of a service. Returns the id, not started.
    pub fn oneoff(&self, n: &str, tweak: impl FnOnce(&mut CreateBody)) -> Result<String> {
        if !self.p.services.contains_key(n) {
            return Err(Error::NotFound(format!("no such service: {n}")));
        }
        let deps: Vec<String> = self.p.order(&[n.to_string()], true)?.into_iter().filter(|d| d != n).collect();
        if !deps.is_empty() {
            self.up(&UpOptions { targets: deps, no_recreate: true, ..Default::default() })?;
        }
        self.images(&[n.to_string()], &UpOptions::default())?;
        self.ensure_networks(&[n.to_string()])?;
        self.ensure_volumes()?;
        for (d, c) in self.p.deps(n) {
            self.wait_dep(n, &d, &c)?;
        }
        let (_, mut b) = body(self.e, self.p, n, 1, &|s| self.id_of(s))?;
        b.config.labels.insert(L_ONEOFF.into(), "True".into());
        b.host_config.port_bindings.clear();
        b.host_config.restart_policy = RestartPolicy::default();
        for s in b.networking_config.endpoints_config.values_mut().flatten() {
            // Does not take part in the service's name resolution.
            s.aliases = None;
            s.ipam_config = None;
        }
        tweak(&mut b);
        let name = format!("{}-{n}-run-{}", self.p.name, kanguro_image::fsutil::random_hex(6));
        Ok(self.e.create(Some(&name), b)?.id)
    }

    /// Watch files and act on changes until `stop` is set.
    pub fn watch(&self, targets: &[String], stop: &AtomicBool) -> Result<()> {
        struct Rule {
            svc: String,
            action: String,
            path: std::path::PathBuf,
            target: String,
            ignore: kanguro_build::files::Ignore,
            seen: BTreeMap<String, (std::time::SystemTime, u64)>,
        }
        fn scan(r: &Rule) -> BTreeMap<String, (std::time::SystemTime, u64)> {
            fn go(
                root: &std::path::Path,
                rel: &str,
                ig: &kanguro_build::files::Ignore,
                out: &mut BTreeMap<String, (std::time::SystemTime, u64)>,
            ) {
                let p = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
                let Ok(m) = std::fs::metadata(&p) else { return };
                if !rel.is_empty() && (ig.hides(rel) || rel == ".git") {
                    return;
                }
                if m.is_dir() {
                    for e in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        go(root, &if rel.is_empty() { n } else { format!("{rel}/{n}") }, ig, out);
                    }
                } else {
                    out.insert(rel.into(), (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len()));
                }
            }
            let mut o = BTreeMap::new();
            go(&r.path, "", &r.ignore, &mut o);
            o
        }
        let mut rules = Vec::new();
        for n in self.targets(targets) {
            for w in self.p.services[&n]["develop"]["watch"].as_array().into_iter().flatten() {
                let mut r = Rule {
                    svc: n.clone(),
                    action: model::scalar(&w["action"]),
                    path: model::scalar(&w["path"]).into(),
                    target: model::scalar(&w["target"]),
                    ignore: kanguro_build::files::Ignore::parse(&model::strings(&w["ignore"]).join("\n")),
                    seen: BTreeMap::new(),
                };
                if !matches!(r.action.as_str(), "sync" | "rebuild" | "restart" | "sync+restart") {
                    return Err(Error::Invalid(format!("service {n}: unknown watch action {:?}", r.action)));
                }
                r.seen = scan(&r);
                rules.push(r);
            }
        }
        if rules.is_empty() {
            return Err(Error::Invalid("none of the selected services is configured for watch: add a develop.watch section".into()));
        }
        self.ui.step("Watch", "Enabled");
        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(400));
            for r in &mut rules {
                let now = scan(r);
                if now == r.seen {
                    continue;
                }
                let changed: Vec<String> = now.iter().filter(|(k, v)| r.seen.get(*k) != Some(v)).map(|x| x.0.clone()).collect();
                let gone: Vec<String> = r.seen.keys().filter(|k| !now.contains_key(*k)).cloned().collect();
                r.seen = now;
                self.ui.step(&format!("Service {}", r.svc), &format!("{} ({} changed, {} removed)", r.action, changed.len(), gone.len()));
                let res = (|| -> Result<()> {
                    if r.action == "rebuild" {
                        self.build(std::slice::from_ref(&r.svc), |_| {})?;
                        return self.up(&UpOptions { targets: vec![r.svc.clone()], no_deps: true, ..Default::default() });
                    }
                    for c in self.of(&r.svc)? {
                        if r.action.starts_with("sync") {
                            for f in &changed {
                                let dst = if f.is_empty() {
                                    std::path::PathBuf::from(&r.target)
                                } else {
                                    std::path::Path::new(&r.target).join(f)
                                };
                                let src = if f.is_empty() { r.path.clone() } else { r.path.join(f) };
                                let parent = dst.parent().unwrap_or(std::path::Path::new("/")).display().to_string();
                                let mut tar = Vec::new();
                                cp::pack_local(&src, std::path::Path::new(dst.file_name().unwrap_or_default()), &mut tar)?;
                                if let Err(Error::NotFound(_)) = self.e.copy_in(&c.id, &parent, &tar[..], false) {
                                    let x = self.e.exec_create(
                                        &c.id,
                                        client::ExecReq {
                                            argv: vec!["mkdir".into(), "-p".into(), parent.clone()],
                                            user: "0".into(),
                                            ..Default::default()
                                        },
                                    )?;
                                    self.e.exec_start(&x, None, |_| {})?;
                                    self.e.exec_wait(&x)?;
                                    self.e.copy_in(&c.id, &parent, &tar[..], false)?;
                                }
                            }
                            for f in &gone {
                                let p = std::path::Path::new(&r.target).join(f).display().to_string();
                                let x = self.e.exec_create(
                                    &c.id,
                                    client::ExecReq { argv: vec!["rm".into(), "-rf".into(), p], user: "0".into(), ..Default::default() },
                                )?;
                                self.e.exec_start(&x, None, |_| {})?;
                            }
                        }
                        if r.action.ends_with("restart") {
                            self.e.restart(&c.id, None, None)?;
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = res {
                    self.ui.step(&format!("Service {}", r.svc), &format!("error: {e}"));
                }
            }
        }
        Ok(())
    }

    /// Wait for the first container to stop (`--exit-code-from`).
    pub fn wait_any(&self, svc: &str) -> Result<i32> {
        let c = self.of(svc)?.into_iter().next().ok_or_else(|| Error::NotFound(format!("no container for service {svc}")))?;
        self.e.wait(&c.id, WaitFor::NotRunning)
    }

    /// Remember the resolved project, so it can be reproduced later.
    pub fn snapshot(&self, to: &std::path::Path) -> Result<()> {
        write_json(to, &json!({"project": self.p.to_value(), "dir": self.p.dir, "files": self.p.files}))
    }
}
