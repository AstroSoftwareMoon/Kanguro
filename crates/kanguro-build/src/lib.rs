//! Image builder for Dockerfiles and Containerfiles.
//!
//! Stages form a graph and independent ones run at the same time. Each step has
//! a cache key derived from its parent, its text and the content it reads, so
//! only what changed is rebuilt. Build steps run in ordinary Kanguro containers
//! and get the same isolation.

pub mod dockerfile;
pub mod files;

use dockerfile::{Instruction, Vars, expand, pairs, words};
use files::{CopyOpts, Ignore, Item};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{clean_abs, now, random_hex, read_json, remove_tree, resolve_in_root, write_json};
use kanguro_image::registry::Platform;
use kanguro_image::store::LayerRef;
use kanguro_image::{Digest, Error, HealthConfig, History, Image, ImageConfig, NoProgress, Progress, Reference, Result};
use kanguro_runtime::client::AttachReq;
use kanguro_runtime::engine::WaitFor;
use kanguro_runtime::{Container, Engine, HostConfig, MountPoint};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Where build output goes.
pub trait Log: Send + Sync {
    /// Raw text, newline included.
    fn line(&self, text: &str);
    fn progress(&self) -> Arc<dyn Progress> {
        Arc::new(NoProgress)
    }
}
pub struct Silent;
impl Log for Silent {
    fn line(&self, _: &str) {}
}

#[derive(Clone, Default)]
pub struct Options {
    pub context: PathBuf,
    /// Relative to the context, or absolute.
    pub dockerfile: PathBuf,
    /// Dockerfile text given directly (stdin, Compose `dockerfile_inline`).
    pub inline: Option<String>,
    pub tags: Vec<Reference>,
    pub args: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub target: Option<String>,
    pub no_cache: bool,
    pub pull: bool,
    pub network: Option<String>,
    pub extra_hosts: Vec<String>,
    pub platform: Option<Platform>,
    /// id -> content. Only ever mounted, never stored.
    pub secrets: BTreeMap<String, Vec<u8>>,
    /// Extra named contexts (`--build-context name=dir`).
    pub contexts: BTreeMap<String, PathBuf>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Stage {
    index: usize,
    name: String,
    from: Instruction,
    /// Resolved base: another stage or an image reference.
    base: Base,
    platform: Option<Platform>,
    steps: Vec<Instruction>,
}
#[derive(Clone, PartialEq)]
enum Base {
    Stage(usize),
    Image(String),
}

/// Filesystem and configuration after a step.
#[derive(Clone)]
struct Snap {
    layers: Vec<LayerRef>,
    cfg: ImageConfig,
    key: String,
    parent: Option<Digest>,
}

#[derive(Serialize, Deserialize)]
struct Cached {
    /// None: the step changed no files.
    layer: Option<Digest>,
}

fn cache_dir(e: &Engine) -> PathBuf {
    e.paths.root.join("buildcache")
}
pub fn prune_cache(e: &Engine) -> Result<u64> {
    let d = cache_dir(e);
    let n = kanguro_image::fsutil::dir_size(&d);
    remove_tree(&d)?;
    Ok(n + e.store.gc()?.bytes)
}

pub fn build(e: &Engine, mut o: Options, log: Arc<dyn Log>) -> Result<Image> {
    o.context = o.context.canonicalize().map_err(|x| Error::NotFound(format!("build context {}: {x}", o.context.display())))?;
    if o.dockerfile.as_os_str().is_empty() {
        o.dockerfile =
            if !o.context.join("Dockerfile").exists() && o.context.join("Containerfile").exists() { "Containerfile" } else { "Dockerfile" }
                .into();
    }
    let df = o.context.join(&o.dockerfile);
    let text = match &o.inline {
        Some(t) => t.clone(),
        None => fs::read_to_string(&df).map_err(|x| Error::NotFound(format!("failed to read dockerfile: open {}: {x}", df.display())))?,
    };
    let ignore = Ignore::load(&o.context, &df);
    let (stages, globals) = plan(&dockerfile::parse(&text)?, &o)?;
    let target = match &o.target {
        Some(t) => stages
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(t) || s.index.to_string() == *t)
            .ok_or_else(|| Error::Invalid(format!("target stage {t:?} could not be found")))?,
        None => stages.len() - 1,
    };
    // Only what the target needs.
    let mut need = BTreeSet::new();
    let mut todo = vec![target];
    while let Some(i) = todo.pop() {
        if need.insert(i) {
            todo.extend(deps(&stages[i], &stages)?);
        }
    }
    let _guard = e.store.in_use()?;
    let total = need.iter().map(|i| stages[*i].steps.len() + 1).sum::<usize>();
    let b = Builder {
        e,
        o: &o,
        ignore,
        stages: &stages,
        globals,
        log,
        done: Mutex::new(BTreeMap::new()),
        cond: Condvar::new(),
        step: Mutex::new((0, total)),
        multi: need.len() > 1,
    };
    std::thread::scope(|s| {
        for i in &need {
            let b = &b;
            s.spawn(move || {
                let r = b.stage(*i);
                if r.is_err() {
                    b.o.cancel.store(true, Ordering::Release);
                }
                if let Ok(mut d) = b.done.lock() {
                    d.insert(*i, r.map_err(|e| (e.status(), e.to_string())));
                }
                b.cond.notify_all();
            });
        }
    });
    let done = b.done.into_inner().map_err(|_| Error::Other("a build stage crashed".into()))?;
    // Report the root cause, not the stages cancelled because of it.
    if let Some((_, m)) = done.values().filter_map(|r| r.as_ref().err()).min_by_key(|(_, m)| m == "canceled") {
        return Err(Error::Other(m.clone()));
    }
    let snap = done
        .into_iter()
        .find(|(i, _)| *i == target)
        .and_then(|(_, r)| r.ok())
        .ok_or_else(|| Error::Other("target stage missing".into()))?;
    let mut cfg = snap.cfg;
    cfg.config.labels.extend(o.labels.clone());
    cfg.created = Some(now());
    let raw = serde_json::to_vec(&cfg)?;
    let id = e.store.put_blob(&raw)?;
    let img = Image {
        id,
        repo_digests: Default::default(),
        layers: snap.layers,
        manifest: None,
        size: 0,
        parent: snap.parent,
        last_tagged: None,
    };
    let img = e.store.put_image(img, &o.tags)?;
    kanguro_runtime::events::emit(&e.paths, "image", "build", img.id.as_str(), Default::default());
    Ok(img)
}

/// Group instructions into stages and collect the global `ARG`s.
fn plan(ins: &[Instruction], o: &Options) -> Result<(Vec<Stage>, Vars)> {
    let mut globals = Vars::new();
    let host = Platform::host();
    let plat = o.platform.clone().unwrap_or_else(Platform::host);
    let mut auto = Vars::new();
    for (p, x) in [("BUILD", &host), ("TARGET", &plat)] {
        auto.insert(format!("{p}PLATFORM"), x.to_string());
        auto.insert(format!("{p}OS"), x.os.clone());
        auto.insert(format!("{p}ARCH"), x.architecture.clone());
        auto.insert(format!("{p}VARIANT"), x.variant.clone().unwrap_or_default());
    }
    let mut stages: Vec<Stage> = Vec::new();
    for i in ins {
        if i.name == "FROM" {
            i.allow_flags(&["platform"])?;
            let mut vars = auto.clone();
            vars.extend(globals.clone());
            let rest = expand(&i.rest, &vars).map_err(|e| i.err(e))?;
            let w: Vec<&str> = rest.split_whitespace().collect();
            let (img, name) = match w[..] {
                [a] => (a, ""),
                [a, x, n] if x.eq_ignore_ascii_case("as") => (a, n),
                _ => return Err(i.err("expected: FROM <image> [AS <name>]. If the image comes from an ARG, check that it has a value")),
            };
            let base = match stages.iter().rposition(|s| !s.name.is_empty() && s.name.eq_ignore_ascii_case(img)) {
                Some(n) => Base::Stage(n),
                None => Base::Image(img.to_string()),
            };
            let platform = i
                .flag("platform")
                .map(|p| expand(p, &vars).and_then(|p| Platform::parse(&p)))
                .transpose()
                .map_err(|e| i.err(e))?
                .or_else(|| o.platform.clone());
            stages.push(Stage { index: stages.len(), name: name.to_lowercase(), from: i.clone(), base, platform, steps: vec![] });
        } else if let Some(s) = stages.last_mut() {
            s.steps.push(i.clone());
        } else if i.name == "ARG" {
            for w in words(&i.rest) {
                let (k, d) = w.split_once('=').map_or((w.as_str(), None), |(a, b)| (a, Some(b)));
                if let Some(v) = o.args.get(k).cloned().or(d.map(|d| expand(d, &globals)).transpose()?) {
                    globals.insert(k.into(), v);
                }
            }
        } else {
            return Err(i.err("no build stage in current context: the file must start with FROM (or ARG)"));
        }
    }
    if stages.is_empty() {
        return Err(Error::Invalid("the Dockerfile has no FROM instruction".into()));
    }
    for (k, v) in auto {
        globals.entry(k).or_insert(v);
    }
    Ok((stages, globals))
}

fn stage_ref(name: &str, before: usize, stages: &[Stage]) -> Option<usize> {
    stages[..before]
        .iter()
        .rposition(|s| !s.name.is_empty() && s.name.eq_ignore_ascii_case(name))
        .or_else(|| name.parse::<usize>().ok().filter(|n| *n < before))
}
fn deps(s: &Stage, all: &[Stage]) -> Result<Vec<usize>> {
    let mut v = Vec::new();
    if let Base::Stage(i) = s.base {
        v.push(i);
    }
    for i in &s.steps {
        if let Some(f) = i.flag("from") {
            v.extend(stage_ref(f, s.index, all));
        }
        for (_, m) in i.flags.iter().filter(|f| f.0 == "mount") {
            v.extend(m.split(',').find_map(|x| x.strip_prefix("from=")).and_then(|f| stage_ref(f, s.index, all)));
        }
    }
    Ok(v)
}

type StageResult = std::result::Result<Snap, (u16, String)>;

struct Builder<'a> {
    e: &'a Engine,
    o: &'a Options,
    ignore: Ignore,
    stages: &'a [Stage],
    globals: Vars,
    log: Arc<dyn Log>,
    done: Mutex<BTreeMap<usize, StageResult>>,
    cond: Condvar,
    step: Mutex<(usize, usize)>,
    multi: bool,
}

/// Per-stage state that is not part of the image.
struct Ctx1 {
    args: Vars,
    shell: Vec<String>,
}

impl Builder<'_> {
    fn check_cancel(&self) -> Result<()> {
        if self.o.cancel.load(Ordering::Acquire) { Err(Error::Other("canceled".into())) } else { Ok(()) }
    }
    fn wait_for(&self, i: usize) -> Result<Snap> {
        let mut d = self.done.lock().map_err(|_| Error::Other("canceled".into()))?;
        loop {
            match d.get(&i) {
                Some(Ok(s)) => return Ok(s.clone()),
                Some(Err(_)) => return Err(Error::Other("canceled".into())),
                None => d = self.cond.wait(d).map_err(|_| Error::Other("canceled".into()))?,
            }
        }
    }
    fn announce(&self, s: &Stage, text: &str) {
        let (n, t) = {
            let mut x = self.step.lock().unwrap_or_else(|e| e.into_inner());
            x.0 += 1;
            *x
        };
        let tag = if self.multi && !s.name.is_empty() { format!(" [{}]", s.name) } else { String::new() };
        self.log.line(&format!("Step {n}/{t}{tag} : {text}\n"));
    }

    /// Image as a snapshot, pulling it if needed.
    fn image(&self, name: &str, platform: Option<Platform>) -> Result<Snap> {
        let r = Reference::parse(name)?;
        let local = self
            .e
            .store
            .resolve(name)
            .ok()
            .filter(|i| platform.as_ref().is_none_or(|p| self.e.store.config(&i.id).is_ok_and(|c| c.architecture == p.architecture)));
        let img = match local {
            Some(i) if !self.o.pull => i,
            local => {
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
                match rt.block_on(kanguro_image::pull::pull(&self.e.store, &r, platform, None, self.log.progress())) {
                    Ok(p) => p.image,
                    // Offline, but we have a copy: use it, saying so.
                    Err(x) if local.is_some() => {
                        self.log.line(&format!("warning: cannot check for a newer {name}: {x}\n"));
                        local.expect("checked")
                    }
                    Err(x) => return Err(x),
                }
            }
        };
        let cfg = self.e.store.config(&img.id)?;
        Ok(Snap { key: img.id.to_string(), parent: Some(img.id.clone()), layers: img.layers, cfg })
    }

    fn stage(&self, idx: usize) -> Result<Snap> {
        let s = &self.stages[idx];
        let mut snap = match &s.base {
            Base::Stage(i) => self.wait_for(*i)?,
            Base::Image(n) if n == "scratch" => {
                let p = s.platform.clone().unwrap_or_else(Platform::host);
                let mut cfg = ImageConfig { architecture: p.architecture, os: p.os, variant: p.variant, ..Default::default() };
                cfg.rootfs.typ = "layers".into();
                cfg.config.env = vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()];
                Snap { layers: vec![], cfg, key: "scratch".into(), parent: None }
            }
            Base::Image(n) => self.image(n, s.platform.clone()).map_err(|e| e.ctx(format!("Dockerfile line {}: FROM {n}", s.from.line)))?,
        };
        self.check_cancel()?;
        self.announce(s, &s.from.text());
        self.log.line(&format!(" ---> {}\n", &snap.key.trim_start_matches("sha256:").chars().take(12).collect::<String>()));
        let mut c = Ctx1 { args: Vars::new(), shell: snap.cfg.config.shell.clone().unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]) };
        // Triggers left by the base image run first.
        let mut steps = Vec::new();
        for t in snap.cfg.config.on_build.take().into_iter().flatten() {
            steps.extend(dockerfile::parse(&t)?);
        }
        steps.extend(s.steps.iter().cloned());
        for i in &steps {
            self.check_cancel()?;
            self.announce(s, &i.text());
            snap = self
                .exec(s, i, snap, &mut c)
                .map_err(|e| if e.to_string() == "canceled" || e.to_string().starts_with("Dockerfile line") { e } else { i.err(e) })?;
        }
        Ok(snap)
    }

    fn vars(&self, snap: &Snap, c: &Ctx1) -> Vars {
        let mut v = c.args.clone();
        v.extend(snap.cfg.config.env.iter().filter_map(|e| e.split_once('=')).map(|(a, b)| (a.to_string(), b.to_string())));
        v
    }

    fn exec(&self, s: &Stage, i: &Instruction, mut n: Snap, c: &mut Ctx1) -> Result<Snap> {
        let vars = self.vars(&n, c);
        let x = |t: &str| expand(t, &vars);
        let cfg = &mut n.cfg.config;
        let mut note = i.text();
        match i.name.as_str() {
            "RUN" => return self.run(s, i, n, c, &vars),
            "COPY" | "ADD" => return self.copy(s, i, n, &vars),
            "WORKDIR" => {
                let d = words(&x(&i.rest)?).join(" ");
                let d = clean_abs(if d.starts_with('/') { PathBuf::from(d) } else { Path::new("/").join(&cfg.working_dir).join(d) })
                    .display()
                    .to_string();
                cfg.working_dir = d.clone();
                note = format!("WORKDIR {d}");
                // Missing folders are created, which makes a layer.
                return self.layer_step(n, &format!("WORKDIR {d}"), note, false, |root, _| {
                    if resolve_in_root(root, Path::new(&d)).is_err() {
                        files::mkdir_owned(root, Path::new(&d), &CopyOpts { owner: None, keep_owner: false, chmod: None, unpack: false })?;
                    }
                    Ok(())
                });
            }
            "ENV" => {
                for (k, v) in pairs(i, &vars)? {
                    cfg.env.retain(|e| e.split('=').next() != Some(&k));
                    cfg.env.push(format!("{k}={v}"));
                }
            }
            "ARG" => {
                for w in words(&i.rest) {
                    let (k, d) = w.split_once('=').map_or((w.as_str(), None), |(a, b)| (a, Some(b)));
                    let v = self.o.args.get(k).cloned().or(d.map(&x).transpose()?).or_else(|| self.globals.get(k).cloned());
                    if let Some(v) = v {
                        c.args.insert(k.into(), v);
                    }
                }
                // Values may be private: only the name goes to the history.
                note = format!(
                    "ARG {}",
                    words(&i.rest).iter().map(|w| w.split('=').next().unwrap_or("").to_string()).collect::<Vec<_>>().join(" ")
                );
            }
            "LABEL" => cfg.labels.extend(pairs(i, &vars)?),
            "MAINTAINER" => n.cfg.author = Some(i.rest.clone()),
            "EXPOSE" => {
                for w in words(&x(&i.rest)?) {
                    let (a, b, p) = kanguro_net::model::split_port(&w)?;
                    cfg.exposed_ports.extend((a..=b).map(|q| (format!("{q}/{}", p.as_str()), json!({}))));
                }
            }
            "VOLUME" => {
                let l = i.json().map_or_else(|| x(&i.rest).map(|r| words(&r)), Ok)?;
                cfg.volumes.extend(l.into_iter().map(|v| (v, json!({}))));
            }
            "USER" => cfg.user = words(&x(&i.rest)?).join(" "),
            "STOPSIGNAL" => {
                let v = x(&i.rest)?;
                kanguro_runtime::engine::signal(&v)?;
                cfg.stop_signal = Some(v);
            }
            "SHELL" => {
                c.shell = i.json().filter(|v| !v.is_empty()).ok_or_else(|| i.err("must be in JSON form: SHELL [\"/bin/bash\", \"-c\"]"))?;
                cfg.shell = Some(c.shell.clone());
            }
            "CMD" | "ENTRYPOINT" => {
                let v = i.json().unwrap_or_else(|| c.shell.iter().cloned().chain([i.rest.clone()]).collect());
                if i.name == "CMD" {
                    cfg.cmd = Some(v);
                } else {
                    cfg.entrypoint = Some(v);
                    // A new entrypoint invalidates the inherited command.
                    if !s.steps.iter().take_while(|p| p.line < i.line).any(|p| p.name == "CMD") {
                        cfg.cmd = None;
                    }
                }
            }
            "ONBUILD" => {
                let t = dockerfile::parse(&i.rest)?;
                if matches!(t[0].name.as_str(), "ONBUILD" | "FROM" | "MAINTAINER") {
                    return Err(i.err(format!("{} isn't allowed as an ONBUILD trigger", t[0].name)));
                }
                cfg.on_build.get_or_insert_default().push(i.rest.clone());
            }
            "HEALTHCHECK" => {
                i.allow_flags(&["interval", "timeout", "start-period", "start-interval", "retries"])?;
                let (kind, rest) = i.rest.split_once(char::is_whitespace).unwrap_or((&i.rest, ""));
                let d = |k: &str| i.flag(k).map(kanguro_runtime::spec::parse_duration).transpose().map(|v| v.unwrap_or(0));
                let test = match kind.to_ascii_uppercase().as_str() {
                    "NONE" => vec!["NONE".into()],
                    "CMD" => match serde_json::from_str::<Vec<String>>(rest.trim()) {
                        Ok(v) => std::iter::once("CMD".to_string()).chain(v).collect(),
                        Err(_) => vec!["CMD-SHELL".into(), rest.trim().into()],
                    },
                    k => return Err(i.err(format!("unknown type {k:?}: use CMD or NONE"))),
                };
                cfg.healthcheck = Some(HealthConfig {
                    test,
                    interval: d("interval")?,
                    timeout: d("timeout")?,
                    start_period: d("start-period")?,
                    start_interval: d("start-interval")?,
                    retries: i.flag("retries").map(|r| r.parse().map_err(|_| i.err("retries must be a number"))).transpose()?.unwrap_or(0),
                });
            }
            k => return Err(i.err(format!("{k} is not supported"))),
        }
        n.key = digest(&[&n.key, &i.name, &serde_json::to_string(&n.cfg.config)?, &serde_json::to_string(&c.args)?]);
        n.cfg.history.push(History { created: Some(now()), created_by: Some(note), empty_layer: true, ..Default::default() });
        Ok(n)
    }

    /// Run `work` on a writable copy of the snapshot and keep the difference as
    /// a layer. `work` gets the mounted root and the raw upper directory.
    fn layer_step(
        &self,
        mut n: Snap,
        key: &str,
        note: String,
        always: bool,
        work: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<Snap> {
        let key = digest(&[&n.key, key]);
        let file = cache_dir(self.e).join("steps").join(&key);
        let store = &self.e.store;
        let hit = if self.o.no_cache {
            None
        } else {
            read_json::<Cached>(&file).ok().filter(|c| c.layer.as_ref().is_none_or(|l| store.has_layer(l)))
        };
        let layer = match hit {
            Some(c) => {
                self.log.line(" ---> Using cache\n");
                c.layer
            }
            None => {
                let dir = store.tmp("build");
                let (up, wk, root) = (dir.join("upper"), dir.join("work"), dir.join("root"));
                let ids: Vec<Digest> = n.layers.iter().map(|l| l.diff_id.clone()).collect();
                let r = (|| -> Result<Option<Digest>> {
                    kanguro_image::overlay::mount_overlay(store, &ids, &up, &wk, &root)?;
                    let r = work(&root, &up);
                    let u = kanguro_image::overlay::unmount(&root);
                    r?;
                    u?;
                    let empty = fs::read_dir(&up)?.next().is_none();
                    if empty && !always { Ok(None) } else { Ok(Some(store.commit_layer(&up, true, None)?.diff_id)) }
                })();
                let _ = remove_tree(&dir);
                let layer = r?;
                fs::create_dir_all(cache_dir(self.e).join("steps"))?;
                write_json(&file, &Cached { layer: layer.clone() })?;
                layer
            }
        };
        n.key = key;
        let empty = layer.is_none();
        if let Some(d) = layer {
            self.log.line(&format!(" ---> {}\n", d.short()));
            n.cfg.rootfs.diff_ids.push(d.clone());
            n.layers.push(LayerRef { diff_id: d, blob: None, media_type: String::new(), blob_size: 0 });
        }
        n.cfg.history.push(History {
            created: Some(now()),
            created_by: Some(note),
            comment: Some("kanguro".into()),
            empty_layer: empty,
            ..Default::default()
        });
        Ok(n)
    }

    /// Root directory for `--from`: a stage, an image or a named context.
    fn source(&self, s: &Stage, from: &str) -> Result<Source> {
        if let Some(i) = stage_ref(from, s.index, self.stages) {
            let snap = self.wait_for(i)?;
            return Source::mount(self.e, &snap);
        }
        if let Some(d) = self.o.contexts.get(from) {
            let d = d.canonicalize().ctx(d.display())?;
            return Ok(Source { key: String::new(), root: d.clone(), mounted: None, ignore: Ignore::load(&d, &d.join("Dockerfile")) });
        }
        Source::mount(self.e, &self.image(from, s.platform.clone())?)
    }

    fn owner(&self, root: &Path, spec: Option<&str>) -> Result<Option<(u32, u32)>> {
        let Some(o) = spec.filter(|o| !o.is_empty()) else { return Ok(None) };
        let u = kanguro_runtime::users::resolve(root, o, &[])?;
        // `--chown=5` means 5:5, unlike `USER 5`.
        let gid = if o.contains(':') || o.parse::<u32>().is_err() { u.gid } else { u.uid };
        Ok(Some((u.uid, gid)))
    }

    fn copy(&self, s: &Stage, i: &Instruction, n: Snap, vars: &Vars) -> Result<Snap> {
        let add = i.name == "ADD";
        i.allow_flags(if add {
            &["chown", "chmod", "link", "checksum", "exclude"]
        } else {
            &["from", "chown", "chmod", "link", "exclude"]
        })?;
        let mut w = match i.json() {
            Some(v) => v.iter().map(|x| expand(x, vars)).collect::<Result<Vec<_>>>()?,
            None => words(&expand(&i.rest, vars)?),
        };
        let mut dest = w
            .pop()
            .filter(|_| !w.is_empty())
            .ok_or_else(|| i.err("requires at least two arguments, but only one was provided. Destination could not be determined"))?;
        if !dest.starts_with('/') {
            let base = if n.cfg.config.working_dir.is_empty() { "/" } else { &n.cfg.config.working_dir };
            dest = format!("{}/{}", base.trim_end_matches('/'), if dest == "." { "" } else { &dest });
        }
        let chown = i.flag("chown").map(|c| expand(c, vars)).transpose()?;
        let chmod = i
            .flag("chmod")
            .map(|m| {
                expand(m, vars).and_then(|m| {
                    u32::from_str_radix(&m, 8).map_err(|_| i.err(format!("invalid chmod {m:?}: use an octal mode such as 755")))
                })
            })
            .transpose()?;
        let src = match i.flag("from") {
            Some(f) => self.source(s, &expand(f, vars)?)?,
            None => Source { key: String::new(), root: self.o.context.clone(), mounted: None, ignore: self.ignore.clone() },
        };
        let mut ignore = src.ignore.clone();
        ignore.extend(i.flags.iter().filter(|f| f.0 == "exclude").map(|f| f.1.clone()));

        // Files that only exist for this step: heredocs and downloads.
        let tmp = self.e.store.tmp("inline");
        let _clean = Cleanup(tmp.clone());
        let mut items: Vec<Item> = Vec::new();
        let mut h = Sha256::new();
        for a in &w {
            if let Some(tag) = a.strip_prefix("<<") {
                let tag = tag.trim_start_matches('-').trim_matches(['"', '\'']);
                let d = i.heredocs.iter().find(|x| x.name == tag).ok_or_else(|| i.err(format!("heredoc {tag} not found")))?;
                fs::create_dir_all(&tmp)?;
                let p = tmp.join(tag);
                fs::write(&p, if d.literal { d.body.clone() } else { expand(&d.body, vars)? })?;
                items.push(Item { path: p, rel: String::new(), is_dir: false });
            } else if a.starts_with("http://") || a.starts_with("https://") {
                if !add {
                    return Err(i.err("COPY does not download files; use ADD"));
                }
                items.push(self.download(a, &tmp, i.flag("checksum"))?);
            } else if add && (a.starts_with("git@") || a.ends_with(".git")) {
                return Err(i.err("adding git repositories is not supported; clone it in a RUN step or before the build"));
            } else {
                items.extend(files::select(&src.root, a, &ignore)?);
            }
        }
        // Files of an immutable stage or image are identified by its key.
        if src.key.is_empty() || !tmp.as_os_str().is_empty() && tmp.exists() {
            files::hash(&items, &ignore, &mut h)?;
        } else {
            h.update(&src.key);
        }
        let key = format!(
            "{} {:?} {dest} {:?} {chmod:?} {:?} {}",
            i.name,
            w,
            chown,
            i.flags.iter().filter(|f| f.0 == "exclude").collect::<Vec<_>>(),
            hex::encode(h.finalize())
        );
        let from_stage = i.flag("from").is_some();
        let local_archives = add;
        self.layer_step(n, &key, i.text(), true, |root, _| {
            let o = CopyOpts { owner: self.owner(root, chown.as_deref())?, keep_owner: from_stage, chmod, unpack: false };
            let (dl, local): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|x| x.path.starts_with(&tmp));
            // Downloads are never unpacked; local archives are, by ADD.
            if !local.is_empty() {
                files::copy(&local, &ignore, root, &dest, &CopyOpts { unpack: local_archives, ..o })?;
            }
            if !dl.is_empty() {
                files::copy(
                    &dl,
                    &Ignore::default(),
                    root,
                    &dest,
                    &CopyOpts {
                        owner: self.owner(root, chown.as_deref())?,
                        keep_owner: false,
                        chmod: chmod.or(if add { Some(0o600) } else { Some(0o644) }),
                        unpack: false,
                    },
                )?;
            }
            Ok(())
        })
    }

    fn download(&self, url: &str, dir: &Path, checksum: Option<&str>) -> Result<Item> {
        fs::create_dir_all(dir)?;
        let name = url.split(['?', '#']).next().and_then(|u| u.rsplit('/').next()).filter(|n| !n.is_empty()).unwrap_or("index.html");
        let p = dir.join(name);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        rt.block_on(async {
            let mut r = reqwest::Client::builder().user_agent("kanguro").build()?.get(url).send().await?;
            if !r.status().is_success() {
                return Err(Error::Other(format!("{url}: {}", r.status())));
            }
            let mut f = fs::File::create(&p)?;
            while let Some(c) = r.chunk().await? {
                std::io::Write::write_all(&mut f, &c)?;
            }
            Ok(())
        })?;
        if let Some(want) = checksum {
            let mut h = Sha256::new();
            std::io::copy(&mut fs::File::open(&p)?, &mut h)?;
            let got = format!("sha256:{}", hex::encode(h.finalize()));
            if got != want {
                return Err(Error::Invalid(format!("checksum mismatch for {url}: expected {want}, got {got}")));
            }
        }
        Ok(Item { path: p, rel: String::new(), is_dir: false })
    }

    fn run(&self, s: &Stage, i: &Instruction, n: Snap, c: &Ctx1, vars: &Vars) -> Result<Snap> {
        i.allow_flags(&["mount", "network", "security"])?;
        if i.flag("security").is_some_and(|x| x != "sandbox") {
            return Err(i.err("only --security=sandbox is supported"));
        }
        let mut argv = match i.json() {
            Some(v) => v,
            None => c.shell.iter().cloned().chain([i.rest.clone()]).collect(),
        };
        // `RUN <<EOF` alone runs the heredoc as a script.
        let mut script = None;
        if let Some(h) = i.heredocs.first().filter(|_| i.rest.split_whitespace().count() == 1) {
            if h.body.starts_with("#!") {
                script = Some(h.body.clone());
                argv = vec!["/run/kanguro-script".into()];
            } else {
                *argv.last_mut().expect("shell form") = h.body.clone();
            }
        } else if !i.heredocs.is_empty() {
            let mut t = i.rest.clone();
            for h in &i.heredocs {
                t.push_str(&format!("\n{}{}", h.body, h.name));
            }
            *argv.last_mut().expect("shell form") = t;
        }
        let mut mounts = Vec::new();
        let mut held = Vec::new();
        let secret_dir = self.e.paths.run.join(format!("build-{}", random_hex(6)));
        let _clean = Cleanup(secret_dir.clone());
        let mut tmpfs = BTreeMap::new();
        if let Some(t) = &script {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir_all(&secret_dir)?;
            let p = secret_dir.join("script");
            fs::write(&p, t)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
            mounts.push(MountPoint {
                typ: "bind".into(),
                source: p.display().to_string(),
                destination: "/run/kanguro-script".into(),
                ..Default::default()
            });
        }
        let mut mount_key = String::new();
        for (_, m) in i.flags.iter().filter(|f| f.0 == "mount") {
            let m = expand(m, vars)?;
            let kv: BTreeMap<&str, &str> = m.split(',').map(|x| x.split_once('=').unwrap_or((x, "true"))).collect();
            let g = |ks: &[&str]| ks.iter().find_map(|k| kv.get(k).copied());
            let wd = if n.cfg.config.working_dir.is_empty() { "/" } else { &n.cfg.config.working_dir };
            let target = g(&["target", "dst", "destination"]).map(|t| clean_abs(Path::new(wd).join(t)).display().to_string());
            let need = || target.clone().ok_or_else(|| i.err("--mount needs a target"));
            let ro = g(&["ro", "readonly"]).is_some_and(|v| v != "false");
            let rw = g(&["rw", "readwrite"]).is_some_and(|v| v != "false");
            match g(&["type"]).unwrap_or("bind") {
                "cache" => {
                    let t = need()?;
                    let id = g(&["id"]).unwrap_or(&t);
                    let d = cache_dir(self.e).join("mounts").join(digest(&[id]));
                    if !d.exists() {
                        fs::create_dir_all(&d)?;
                        use std::os::unix::fs::PermissionsExt;
                        let mode = g(&["mode"]).and_then(|m| u32::from_str_radix(m, 8).ok()).unwrap_or(0o755);
                        fs::set_permissions(&d, fs::Permissions::from_mode(mode))?;
                        let id = |k: &str| g(&[k]).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
                        std::os::unix::fs::chown(&d, Some(id("uid")), Some(id("gid")))?;
                    }
                    if g(&["sharing"]) == Some("locked") {
                        held.push(Held::Lock(kanguro_image::fsutil::FileLock::exclusive(&d.with_extension("lock"))?));
                    }
                    mounts.push(MountPoint {
                        typ: "bind".into(),
                        source: d.display().to_string(),
                        destination: t,
                        rw: !ro,
                        ..Default::default()
                    });
                }
                "tmpfs" => {
                    tmpfs.insert(need()?, g(&["size"]).map(|s| format!("exec,size={s}")).unwrap_or_else(|| "exec".into()));
                }
                "secret" => {
                    let id = &*g(&["id"])
                        .or(target.as_deref().and_then(|t| t.rsplit('/').next()))
                        .ok_or_else(|| i.err("secret mount needs an id"))?
                        .to_string();
                    let Some(v) = self.o.secrets.get(id) else {
                        if g(&["required"]).is_some_and(|r| r != "false") {
                            return Err(i.err(format!("secret {id} was not given; pass it with --secret id={id},src=<file>")));
                        }
                        continue;
                    };
                    use std::os::unix::fs::PermissionsExt;
                    fs::create_dir_all(&secret_dir)?;
                    fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o700))?;
                    let p = secret_dir.join(digest(&[id]));
                    fs::write(&p, v)?;
                    let mode = g(&["mode"]).and_then(|m| u32::from_str_radix(m, 8).ok()).unwrap_or(0o400);
                    fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
                    let own = |k: &str| g(&[k]).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
                    std::os::unix::fs::chown(&p, Some(own("uid")), Some(own("gid")))?;
                    // The value never reaches the cache key, the history or the log.
                    mount_key.push_str(&format!("secret:{id};"));
                    mounts.push(MountPoint {
                        typ: "bind".into(),
                        source: p.display().to_string(),
                        destination: target.unwrap_or_else(|| format!("/run/secrets/{id}")),
                        ..Default::default()
                    });
                }
                "bind" => {
                    let t = need()?;
                    let src = match g(&["from"]) {
                        Some(f) => self.source(s, f)?,
                        None => Source { key: String::new(), root: self.o.context.clone(), mounted: None, ignore: self.ignore.clone() },
                    };
                    let p = resolve_in_root(&src.root, Path::new(g(&["source", "src"]).unwrap_or("/")))?;
                    if src.key.is_empty() {
                        let mut h = Sha256::new();
                        files::hash(
                            &[Item {
                                is_dir: p.is_dir(),
                                rel: p.strip_prefix(&src.root).unwrap_or(Path::new("")).display().to_string(),
                                path: p.clone(),
                            }],
                            &src.ignore,
                            &mut h,
                        )?;
                        mount_key.push_str(&hex::encode(h.finalize()));
                    } else {
                        mount_key.push_str(&src.key);
                    }
                    if rw {
                        return Err(i.err("writable bind mounts are not supported; copy the files instead"));
                    }
                    mounts.push(MountPoint { typ: "bind".into(), source: p.display().to_string(), destination: t, ..Default::default() });
                    held.push(Held::Src(src));
                }
                t => return Err(i.err(format!("mount type {t:?} is not supported (available: bind, cache, secret, tmpfs)"))),
            }
        }
        let net = match i.flag("network").or(self.o.network.as_deref()) {
            None | Some("default") => "bridge".to_string(),
            Some(x) => x.to_string(),
        };
        let mut env = n.cfg.config.env.clone();
        let have: BTreeSet<String> = env.iter().filter_map(|e| e.split('=').next()).map(String::from).collect();
        env.extend(c.args.iter().filter(|(k, _)| !have.contains(*k)).map(|(k, v)| format!("{k}={v}")));
        // Proxy settings are passed through, as Docker does with build args.
        for k in ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy"] {
            if let Some(v) = self.o.args.get(k) {
                env.push(format!("{k}={v}"));
            }
        }
        let key = format!(
            "RUN {argv:?} {:?} {mount_key} {} {} {net}",
            c.args,
            n.cfg.config.user,
            i.flags.iter().map(|f| f.1.clone()).collect::<Vec<_>>().join(";")
        );
        let note = format!("RUN {}", if i.json().is_some() { i.rest.clone() } else { argv.join(" ") });
        let (layers, user, wd) =
            (n.layers.iter().map(|l| l.diff_id.clone()).collect::<Vec<_>>(), n.cfg.config.user.clone(), n.cfg.config.working_dir.clone());
        self.layer_step(n, &key, note, false, |root, up| {
            // Remember which mount points do not exist yet, to remove them later.
            let mut made = Vec::new();
            for d in mounts.iter().map(|m| m.destination.clone()).chain(tmpfs.keys().cloned()).chain(
                ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf", "/dev", "/proc", "/sys", "/dev/pts", "/dev/shm", "/dev/mqueue"]
                    .map(String::from),
            ) {
                let mut p = PathBuf::from(d);
                while p.parent().is_some() && resolve_in_root(root, &p).is_err() {
                    made.push(p.clone());
                    p.pop();
                }
            }
            kanguro_image::overlay::unmount(root)?;
            let r = self.container(&layers, &argv, env, user, wd, mounts, tmpfs, &net, up);
            made.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
            made.dedup();
            for p in made {
                let f = up.join(p.strip_prefix("/").unwrap_or(&p));
                match fs::symlink_metadata(&f) {
                    Ok(m) if m.is_dir() => drop(fs::remove_dir(&f)), // only if empty
                    Ok(m) if m.is_file() && m.len() == 0 => drop(fs::remove_file(&f)),
                    _ => {}
                }
            }
            drop(held);
            r
        })
    }

    /// Run one command in a container whose changes land in `up`.
    #[allow(clippy::too_many_arguments)]
    fn container(
        &self,
        layers: &[Digest],
        argv: &[String],
        env: Vec<String>,
        user: String,
        wd: String,
        mounts: Vec<MountPoint>,
        tmpfs: BTreeMap<String, String>,
        net: &str,
        up: &Path,
    ) -> Result<()> {
        let id = random_hex(32);
        let mut cfg = kanguro_image::ContainerConfig {
            hostname: "buildkitsandbox".into(),
            user,
            env,
            working_dir: wd,
            entrypoint: Some(argv.to_vec()),
            attach_stdout: true,
            ..Default::default()
        };
        cfg.labels.insert("dev.kanguro.build".into(), "1".into());
        let host = HostConfig {
            network_mode: net.into(),
            tmpfs: Some(tmpfs),
            extra_hosts: Some(self.o.extra_hosts.clone()).filter(|h| !h.is_empty()),
            log_config: kanguro_runtime::LogConfig { typ: "none".into(), ..Default::default() },
            ..Default::default()
        };
        let shared = host.net_is_shared() || net == "none";
        let c = Container {
            id: id.clone(),
            name: format!("build_{}", &id[..10]),
            created: now(),
            image_id: None,
            layers: layers.to_vec(),
            config: cfg,
            host_config: host,
            networks: if shared { Default::default() } else { [(net.to_string(), Default::default())].into() },
            mounts,
            user_stopped: false,
            mount_guard: Default::default(),
        };
        let dir = self.e.paths.container(&id);
        fs::create_dir_all(&dir)?;
        // Write straight into the layer under construction.
        let r = (|| {
            fs::rename(up, dir.join("upper"))?;
            self.e.write_container(&c)?;
            let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
            self.e
                .attach_begin(&id, AttachReq { stdout: true, stderr: true, stream: true, ..Default::default() })?
                .hand_over(theirs.into(), vec![])?;
            let w = self.e.wait_begin(&id, WaitFor::NextExit)?;
            self.e.start(&id)?;
            let (log, cancel, e, id2) = (self.log.clone(), self.o.cancel.clone(), self.e.clone(), id.clone());
            let watch = std::thread::spawn(move || {
                while e.raw_state(&id2).status.is_up() {
                    if cancel.load(Ordering::Acquire) {
                        let _ = e.kill(&id2, "SIGKILL");
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
            let mut m = mine;
            let mut h = [0u8; 8];
            let mut last = String::new();
            while m.read_exact(&mut h).is_ok() {
                let mut b = vec![0; u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize];
                if m.read_exact(&mut b).is_err() {
                    break;
                }
                let t = String::from_utf8_lossy(&b).into_owned();
                log.line(&t);
                last.push_str(&t);
                if last.len() > 4096 {
                    let cut = (last.len() - 2048..).find(|i| last.is_char_boundary(*i)).unwrap_or(0);
                    last.drain(..cut);
                }
            }
            let code = w.finish()?;
            let _ = watch.join();
            self.check_cancel()?;
            if code != 0 {
                let tail = last.trim().lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n    ");
                return Err(Error::Other(format!(
                    "The command '{}' returned a non-zero code: {code}{}",
                    argv.join(" "),
                    if tail.is_empty() { String::new() } else { format!("\n    {tail}") }
                )));
            }
            Ok(())
        })();
        let back = fs::rename(dir.join("upper"), up);
        let _ = self.e.remove(&id, true, true);
        r?;
        back.ctx("collecting build results")
    }
}

impl Ignore {
    fn extend(&mut self, more: impl Iterator<Item = String>) {
        let t: Vec<String> = more.collect();
        if !t.is_empty() {
            self.append(Ignore::parse(&t.join("\n")));
        }
    }
}

/// Resources that must outlive a step.
#[allow(dead_code)]
enum Held {
    Lock(kanguro_image::fsutil::FileLock),
    Src(Source),
}
struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// A readable root filesystem for `--from`.
struct Source {
    /// Identity when the content cannot change; empty for folders.
    key: String,
    root: PathBuf,
    mounted: Option<PathBuf>,
    ignore: Ignore,
}
impl Source {
    fn mount(e: &Engine, s: &Snap) -> Result<Self> {
        let d = e.store.tmp("from");
        let root = d.join("root");
        let ids: Vec<Digest> = s.layers.iter().map(|l| l.diff_id.clone()).collect();
        kanguro_image::overlay::mount_overlay(&e.store, &ids, &d.join("upper"), &d.join("work"), &root)?;
        Ok(Self { key: s.key.clone(), root, mounted: Some(d), ignore: Ignore::default() })
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        if let Some(d) = &self.mounted {
            let _ = kanguro_image::overlay::unmount(&self.root);
            let _ = remove_tree(d);
        }
    }
}

fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())
}
