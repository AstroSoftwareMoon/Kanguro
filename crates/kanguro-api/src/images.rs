//! `/images`, `/distribution` and `/build`.

use crate::containers::tar_stream;
use crate::http::{Prune, Req, Resp, Tx, blocking, json, resp, stream_with};
use kanguro_image::creds::Credentials;
use kanguro_image::registry::{Client, Platform};
use kanguro_image::{Progress, Reference};
use kanguro_runtime::inspect::{image, image_summary, parse_time};
use kanguro_runtime::{Engine, Error, Result, events};
use serde_json::{Value, json as j};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Docker's JSON progress lines.
struct JsonProgress {
    tx: Tx,
    started: Arc<AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}
impl JsonProgress {
    fn send(&self, v: Value) {
        self.started.store(true, Ordering::Release);
        self.wake.notify_one();
        // Progress is advisory: drop it rather than slow the transfer down.
        let _ = self.tx.try_send(Ok(format!("{v}\r\n").into()));
    }
}
fn bar(cur: u64, total: u64) -> String {
    let n = (cur * 50 / total.max(1)).min(50) as usize;
    let h = |b: u64| if b >= 1_000_000 { format!("{:.3}MB", b as f64 / 1e6) } else { format!("{:.2}kB", b as f64 / 1e3) };
    format!("[{}{}{}] {:>8}/{}", "=".repeat(n), if n < 50 { ">" } else { "" }, " ".repeat(49usize.saturating_sub(n)), h(cur), h(total))
}
impl Progress for JsonProgress {
    fn update(&self, id: &str, status: &str, cur: u64, total: u64) {
        let mut v = j!({"status": status});
        if !id.is_empty() {
            v["id"] = j!(id);
            v["progressDetail"] = j!({});
        }
        if total > 0 {
            v["progressDetail"] = j!({"current": cur, "total": total});
            v["progress"] = j!(bar(cur, total));
        }
        self.send(v);
    }
}

/// Run a transfer. Errors before any progress become an HTTP status; later ones
/// are reported in the stream, as Docker does. A client that hangs up cancels.
async fn transfer<F>(run: impl FnOnce(Arc<dyn Progress>) -> F) -> Result<Resp>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let started = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let abort: Arc<std::sync::Mutex<Option<tokio::task::AbortHandle>>> = Default::default();
    let a2 = abort.clone();
    let (tx, body) = stream_with(move || {
        if let Some(h) = a2.lock().ok().and_then(|mut h| h.take()) {
            h.abort();
        }
    });
    let p = Arc::new(JsonProgress { tx: tx.clone(), started: started.clone(), wake: wake.clone() });
    let fut = run(p);
    let (etx, erx) = tokio::sync::oneshot::channel();
    let st = started.clone();
    let t = tokio::spawn(async move {
        if let Err(e) = fut.await {
            if st.load(Ordering::Acquire) {
                let _ =
                    tx.send(Ok(format!("{}\r\n", j!({"errorDetail": {"message": e.to_string()}, "error": e.to_string()})).into())).await;
            } else {
                let _ = etx.send(e);
            }
        }
    });
    if let Ok(mut a) = abort.lock() {
        *a = Some(t.abort_handle());
    }
    tokio::select! {
        _ = wake.notified() => {}
        r = erx => if let Ok(e) = r { return Err(e) },
    }
    Ok(resp(200, "application/json", body))
}

pub async fn list(e: Engine, r: Req) -> Result<Resp> {
    let mut f = r.filters(&["before", "dangling", "label", "reference", "since", "until"])?;
    f.extend(r.q("filter").map(|x| ("reference".to_string(), x.to_string())));
    let all = r.flag("all");
    let v = blocking(move || {
        let cs = e.containers()?;
        let mut v: Vec<Value> = e
            .store
            .images()?
            .iter()
            .map(|i| image_summary(&e, i, &cs))
            .filter(|i| {
                let tags: Vec<&str> = i["RepoTags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).collect();
                let vals = |k: &str| f.iter().filter(|x| x.0 == k).map(|x| x.1.clone()).collect::<Vec<_>>();
                let refs = vals("reference");
                (all || !tags.is_empty() || i["ParentId"] == "" || vals("dangling").iter().any(|d| d != "false"))
                    && (refs.is_empty()
                        || refs.iter().any(|p| tags.iter().any(|t| glob(p, t) || glob(p, t.rsplit_once(':').map_or(t, |x| x.0)))))
                    && vals("dangling").iter().all(|d| tags.is_empty() == (d != "false"))
                    && vals("label").iter().all(|l| l.split_once('=').map_or(i["Labels"].get(l).is_some(), |(a, b)| i["Labels"][a] == b))
            })
            .collect();
        v.sort_by_key(|i| std::cmp::Reverse(i["Created"].as_i64()));
        Ok(v)
    })
    .await?;
    json(200, &v)
}
fn glob(p: &str, s: &str) -> bool {
    match p.split_once('*') {
        None => p == s,
        Some((a, rest)) => s.strip_prefix(a).is_some_and(|s| {
            let end = s.find('/').unwrap_or(s.len());
            (0..=end).filter(|i| s.is_char_boundary(*i)).any(|i| glob(rest, &s[i..]))
        }),
    }
}

pub async fn create(e: Engine, r: Req) -> Result<Resp> {
    let from = r.q("fromImage").unwrap_or("").to_string();
    let tag = r.q("tag").unwrap_or("").to_string();
    let platform = r.q("platform").filter(|p| !p.is_empty()).map(Platform::parse).transpose()?;
    if from.is_empty() {
        // Import from the request body.
        let src = r.q("fromSrc").unwrap_or("").to_string();
        if src != "-" {
            return Err(Error::Unsupported("importing from a URL is not supported: download the file and import it".into()));
        }
        let name = r
            .q("repo")
            .filter(|n| !n.is_empty())
            .map(|n| Reference::parse(&if tag.is_empty() { n.to_string() } else { format!("{n}:{tag}") }))
            .transpose()?;
        let msg = r.q("message").map(str::to_string);
        let rd = r.reader();
        let i = blocking(move || kanguro_image::archive::import(&e.store, rd, name.as_ref(), msg.as_deref(), None)).await?;
        return json(200, &j!({"status": i.id}));
    }
    let creds = Credentials::from_header(r.header("x-registry-auth"))?;
    let has_tag = Reference::parse(&from)?.digest.is_some() || from.rsplit('/').next().is_some_and(|l| l.contains(':'));
    let name = Reference::parse(&match () {
        _ if tag.is_empty() || has_tag => from,
        _ if tag.starts_with("sha256:") => format!("{from}@{tag}"),
        _ => format!("{from}:{tag}"),
    })?;
    transfer(move |p| async move {
        kanguro_image::pull::pull(&e.store, &name, platform, creds, p).await?;
        events::emit(&e.paths, "image", "pull", &name.familiar(), [("name".to_string(), name.familiar_name())].into());
        Ok(())
    })
    .await
}

pub async fn push(e: Engine, r: Req, name: String) -> Result<Resp> {
    let creds = Credentials::from_header(r.header("x-registry-auth"))?;
    let n = Reference::parse(&match r.q("tag").filter(|t| !t.is_empty()) {
        Some(t) => format!("{name}:{t}"),
        None => name,
    })?;
    transfer(move |p| async move {
        kanguro_image::pull::push(&e.store, &n, creds, p).await?;
        events::emit(&e.paths, "image", "push", &n.familiar(), [("name".to_string(), n.familiar_name())].into());
        Ok(())
    })
    .await
}

pub async fn load(e: Engine, r: Req) -> Result<Resp> {
    let rd = r.reader();
    transfer(move |p| async move {
        blocking(move || {
            for (i, names) in kanguro_image::archive::load(&e.store, rd, p.as_ref())? {
                if names.is_empty() {
                    p.status(&format!("Loaded image ID: {}", i.id));
                }
                names.iter().for_each(|n| p.status(&format!("Loaded image: {n}")));
            }
            Ok(())
        })
        .await
    })
    .await
}

pub async fn save(e: Engine, r: Req, name: Option<String>) -> Result<Resp> {
    let mut names: Vec<String> = r.all("names").iter().flat_map(|n| n.split(',').map(str::to_string).collect::<Vec<_>>()).collect();
    names.extend(name);
    if names.is_empty() {
        return Err(Error::Invalid("no image names given".into()));
    }
    let (e2, n2) = (e.clone(), names.clone());
    blocking(move || n2.iter().try_for_each(|n| e2.store.resolve(n).map(|_| ()))).await?;
    tar_stream(move |w| kanguro_image::archive::save(&e.store, &names, w)).await
}

pub async fn inspect(e: Engine, name: String) -> Result<Resp> {
    json(200, &blocking(move || image(&e, &name)).await?)
}

pub async fn history(e: Engine, name: String) -> Result<Resp> {
    let v = blocking(move || {
        let i = e.store.resolve(&name)?;
        let cfg = e.store.config(&i.id)?;
        let mut layers = i.layers.iter();
        let mut out: Vec<Value> = cfg
            .history
            .iter()
            .map(|h| {
                let size = if h.empty_layer { 0 } else { layers.next().and_then(|l| e.store.layer_meta(&l.diff_id).ok()).map(|m| m.size).unwrap_or(0) };
                j!({"Id": "<missing>", "Created": h.created.as_deref().and_then(parse_time).map(|t| t.unix()).unwrap_or(0), "CreatedBy": h.created_by.clone().unwrap_or_default(), "Tags": null, "Size": size, "Comment": h.comment.clone().unwrap_or_default()})
            })
            .collect();
        out.reverse();
        if let Some(f) = out.first_mut() {
            f["Id"] = j!(i.id);
            f["Tags"] = j!(e.store.tags_of(&i.id));
        }
        Ok(out)
    })
    .await?;
    json(200, &v)
}

pub async fn tag(e: Engine, r: Req, name: String) -> Result<Resp> {
    let repo = r.q("repo").filter(|x| !x.is_empty()).ok_or_else(|| Error::Invalid("missing parameter: repo".into()))?;
    let t = Reference::parse(&match r.q("tag").filter(|t| !t.is_empty()) {
        Some(t) => format!("{repo}:{t}"),
        None => repo.to_string(),
    })?;
    blocking(move || e.store.tag(&name, &t)).await?;
    crate::http::empty(201)
}

pub async fn remove(e: Engine, r: Req, name: String) -> Result<Resp> {
    let force = r.flag("force");
    let v = blocking(move || {
        let (u, d) = e.store.remove(&name, force, |id| e.image_user(id))?;
        for x in &d {
            events::emit(&e.paths, "image", "delete", x, Default::default());
        }
        Ok(u.into_iter().map(|x| j!({"Untagged": x})).chain(d.into_iter().map(|x| j!({"Deleted": x}))).collect::<Vec<_>>())
    })
    .await?;
    json(200, &v)
}

pub async fn prune(e: Engine, r: Req) -> Result<Resp> {
    // `dangling=false` asks for every unused image.
    let f = r.filters(Prune::FILTERS)?;
    let all = f.iter().any(|(k, v)| k == "dangling" && matches!(v.as_str(), "false" | "0"));
    let f = Prune::new(&f)?;
    let v = blocking(move || {
        let mut out = Vec::new();
        let before = kanguro_image::fsutil::free_space(&e.store.root);
        for i in e.store.images()? {
            let c = e.store.config(&i.id)?;
            if !f.takes(&c.config.labels, c.created.as_deref()) {
                continue;
            }
            if (all || e.store.tags_of(&i.id).is_empty()) && e.image_user(&i.id).is_none() {
                let (u, d) = e.store.remove(i.id.hex(), true, |id| e.image_user(id))?;
                out.extend(u.into_iter().map(|x| j!({"Untagged": x})));
                out.extend(d.into_iter().map(|x| j!({"Deleted": x})));
            }
        }
        e.store.gc()?;
        Ok(j!({"ImagesDeleted": out, "SpaceReclaimed": kanguro_image::fsutil::free_space(&e.store.root).saturating_sub(before)}))
    })
    .await?;
    json(200, &v)
}

pub async fn search(r: Req) -> Result<Resp> {
    let _ = r;
    Err(Error::Unsupported("image search is not supported; use the website of the registry".into()))
}

pub async fn distribution(r: Req, name: String) -> Result<Resp> {
    let creds = Credentials::from_header(r.header("x-registry-auth"))?;
    let n = Reference::parse(&name)?;
    let c = Client::new(creds.or_else(|| kanguro_image::creds::lookup(&n.registry)))?;
    let (body, mt, d) = c.manifest(&n, &n.target()).await?;
    let v: Value = serde_json::from_slice(&body)?;
    let platforms: Vec<Value> =
        v["manifests"].as_array().into_iter().flatten().map(|m| m["platform"].clone()).filter(|p| p["os"] != "unknown").collect();
    json(200, &j!({"Descriptor": {"mediaType": mt, "digest": d, "size": body.len()}, "Platforms": platforms}))
}

struct BuildLog(JsonProgress);
impl kanguro_build::Log for BuildLog {
    fn line(&self, text: &str) {
        let v = j!({"stream": text});
        self.0.started.store(true, Ordering::Release);
        self.0.wake.notify_one();
        let _ = self.0.tx.blocking_send(Ok(format!("{v}\r\n").into()));
    }
    fn progress(&self) -> Arc<dyn Progress> {
        Arc::new(JsonProgress { tx: self.0.tx.clone(), started: self.0.started.clone(), wake: self.0.wake.clone() })
    }
}

pub async fn build(e: Engine, r: Req) -> Result<Resp> {
    if r.q("version") == Some("2") {
        return Err(Error::Unsupported(
            "BuildKit builds are not supported through the API; use DOCKER_BUILDKIT=0 or `kanguro build`".into(),
        ));
    }
    if r.q("remote").is_some_and(|x| !x.is_empty()) {
        return Err(Error::Unsupported("remote build contexts are not supported; send the files".into()));
    }
    let map = |k: &str| -> Result<BTreeMap<String, String>> {
        match r.q(k).filter(|s| !s.is_empty()) {
            None => Ok(BTreeMap::new()),
            Some(s) => {
                let m: BTreeMap<String, Option<String>> = serde_json::from_str(s).map_err(|_| Error::Invalid(format!("invalid {k}")))?;
                Ok(m.into_iter().filter_map(|(k, v)| Some((k, v?))).collect())
            }
        }
    };
    let mut o = kanguro_build::Options {
        dockerfile: r.q("dockerfile").filter(|d| !d.is_empty()).unwrap_or("Dockerfile").into(),
        tags: r.all("t").iter().filter(|t| !t.is_empty()).map(|t| Reference::parse(t)).collect::<Result<_>>()?,
        args: map("buildargs")?,
        labels: map("labels")?,
        target: r.q("target").filter(|t| !t.is_empty()).map(str::to_string),
        no_cache: r.flag("nocache"),
        pull: r.flag("pull"),
        network: r.q("networkmode").filter(|n| !n.is_empty() && *n != "default").map(str::to_string),
        platform: r.q("platform").filter(|p| !p.is_empty()).map(Platform::parse).transpose()?,
        ..Default::default()
    };
    let quiet = r.flag("q");
    let rd = r.reader();
    let started = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let cancel = o.cancel.clone();
    let (tx, body) = stream_with(move || cancel.store(true, Ordering::Release));
    let log = Arc::new(BuildLog(JsonProgress { tx: tx.clone(), started, wake: wake.clone() }));
    tokio::task::spawn_blocking(move || {
        let dir = e.store.tmp("context");
        let r = (|| {
            std::fs::create_dir_all(&dir)?;
            kanguro_image::layer::extract(
                rd,
                &dir,
                &kanguro_image::layer::ExtractOpts {
                    whiteouts: kanguro_image::layer::Whiteouts::Keep,
                    chown: false,
                    allow_devices: false,
                    owner: None,
                },
            )?;
            o.context = dir.clone();
            let l: Arc<dyn kanguro_build::Log> = if quiet { Arc::new(kanguro_build::Silent) } else { log.clone() };
            kanguro_build::build(&e, o, l)
        })();
        let _ = std::fs::remove_dir_all(&dir);
        use kanguro_build::Log;
        match r {
            Ok(i) => {
                let _ = tx.blocking_send(Ok(format!("{}\r\n", j!({"aux": {"ID": i.id}})).into()));
                if quiet {
                    log.line(&format!("{}\n", i.id));
                } else {
                    log.line(&format!("Successfully built {}\n", i.id.short()));
                    e.store.tags_of(&i.id).iter().for_each(|t| log.line(&format!("Successfully tagged {t}\n")));
                }
            }
            Err(x) => {
                let _ =
                    tx.blocking_send(Ok(format!("{}\r\n", j!({"errorDetail": {"message": x.to_string()}, "error": x.to_string()})).into()));
            }
        }
    });
    Ok(resp(200, "application/json", body))
}

pub async fn build_prune(e: Engine) -> Result<Resp> {
    let n = blocking(move || kanguro_build::prune_cache(&e)).await?;
    json(200, &j!({"CachesDeleted": [], "SpaceReclaimed": n}))
}
