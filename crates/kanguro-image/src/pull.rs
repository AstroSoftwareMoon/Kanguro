//! Pull and push: parallel, resumable, verified by digest.

use crate::creds::Credentials;
use crate::error::Ctx;
use crate::fsutil::FileLock;
use crate::registry::{self, Client, Descriptor, Index, Manifest, Platform};
use crate::store::LayerRef;
use crate::{Digest, Error, Image, Progress, Reference, Result, Store};
use futures_util::stream::{FuturesUnordered, StreamExt};
use sha2::{Digest as _, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::sync::Arc;
use tokio::sync::Semaphore;

const PARALLEL_DOWNLOADS: usize = 4;

pub struct Pulled {
    pub image: Image,
    pub digest: Digest,
    pub newer: bool,
}

pub async fn pull(
    store: &Store,
    r: &Reference,
    platform: Option<Platform>,
    creds: Option<Credentials>,
    progress: Arc<dyn Progress>,
) -> Result<Pulled> {
    let _guard = store.in_use()?;
    let creds = creds.or_else(|| crate::creds::lookup(&r.registry));
    let client = Arc::new(Client::new(creds)?);
    let want = platform.unwrap_or_else(Platform::host);
    let (body, mt, top) = client.manifest(r, &r.target()).await?;
    progress.update(&r.tag.clone().unwrap_or_else(|| top.to_string()), &format!("Pulling from {}", r.repository), 0, 0);

    let is_index = mt == registry::MT_OCI_INDEX || mt == registry::MT_DOCKER_LIST || serde_json::from_slice::<Index>(&body).is_ok();
    let (raw, mdigest) = if is_index {
        let ix: Index = serde_json::from_slice(&body).ctx("image index")?;
        let d = ix.select(&want)?;
        let (b, _, dg) = client.manifest(r, d.digest.as_str()).await?;
        (b, dg)
    } else {
        (body, top.clone())
    };
    let m: Manifest = serde_json::from_slice(&raw).ctx("image manifest")?;
    if m.layers.len() > 127 {
        return Err(Error::Invalid("image has more than 127 layers".into()));
    }

    // The config first: it names the uncompressed digest of every layer.
    let cfg_raw = match store.read_blob(&m.config.digest) {
        Ok(b) => b,
        Err(_) => {
            let b = registry::retry(|| async {
                let mut resp = client.blob(r, &m.config.digest, 0).await?;
                let mut b = Vec::new();
                while let Some(c) = resp.chunk().await? {
                    b.extend_from_slice(&c);
                    if b.len() > 8 << 20 {
                        return Err(Error::Invalid("image config is larger than 8 MB".into()));
                    }
                }
                Ok(b)
            })
            .await?;
            if Digest::of(&b) != m.config.digest {
                return Err(Error::Other("image config does not match its digest".into()));
            }
            b
        }
    };
    let cfg: crate::ImageConfig = serde_json::from_slice(&cfg_raw).ctx("image config")?;
    if cfg.rootfs.diff_ids.len() != m.layers.len() {
        return Err(Error::Unsupported(format!("{} is not a runnable image (it has no matching filesystem layers)", r.familiar())));
    }
    if cfg.os != "linux" && !cfg.os.is_empty() {
        return Err(Error::Unsupported(format!("{} is an image for {}, only Linux images can run", r.familiar(), cfg.os)));
    }

    let known = store.image(&m.config.digest).is_ok();
    let sem = Arc::new(Semaphore::new(PARALLEL_DOWNLOADS));
    let mut tasks = FuturesUnordered::new();
    let mut seen = std::collections::HashSet::new();
    for (l, diff) in m.layers.iter().zip(&cfg.rootfs.diff_ids) {
        if !seen.insert(diff.clone()) {
            continue;
        }
        let short = l.digest.short().to_string();
        if store.has_layer(diff) && (store.has_blob(&l.digest) || known) {
            progress.update(&short, "Already exists", 0, 0);
            continue;
        }
        progress.update(&short, "Pulling fs layer", 0, 0);
        tasks.push(layer_task(store.clone(), client.clone(), r.clone(), l.clone(), diff.clone(), sem.clone(), progress.clone()));
    }
    // The first failure drops the remaining futures; partial files stay for resume.
    while let Some(res) = tasks.next().await {
        res?;
    }

    store.put_blob(&cfg_raw)?;
    store.put_blob(&raw)?;
    let newer = !known || store.refs()?.get(&r.to_string()) != Some(&m.config.digest);
    let image = Image {
        id: m.config.digest.clone(),
        repo_digests: [format!("{}@{top}", r.name())].into(),
        layers: m
            .layers
            .iter()
            .zip(&cfg.rootfs.diff_ids)
            .map(|(l, d)| LayerRef {
                diff_id: d.clone(),
                blob: Some(l.digest.clone()),
                media_type: l.media_type.clone(),
                blob_size: l.size,
            })
            .collect(),
        manifest: Some(mdigest),
        size: 0,
        parent: None,
        last_tagged: None,
    };
    let names = if r.tag.is_some() { vec![Reference { digest: None, ..r.clone() }] } else { vec![] };
    let image = store.put_image(image, &names)?;
    progress.status(&format!("Digest: {top}"));
    progress.status(&format!("Status: {} for {}", if newer { "Downloaded newer image" } else { "Image is up to date" }, r.familiar()));
    Ok(Pulled { image, digest: top, newer })
}

async fn layer_task(
    store: Store,
    client: Arc<Client>,
    r: Reference,
    l: Descriptor,
    diff: Digest,
    sem: Arc<Semaphore>,
    p: Arc<dyn Progress>,
) -> Result<()> {
    if l.media_type.contains("foreign") || l.media_type.contains("nondistributable") {
        return Err(Error::Unsupported("image uses non-distributable (Windows) layers".into()));
    }
    let short = l.digest.short().to_string();
    let lock_path = store.root.join("blobs/partial").join(format!("{}.lock", l.digest.hex()));
    // Another process may be fetching the same layer: wait for it off-thread.
    let _lock = tokio::task::spawn_blocking(move || FileLock::exclusive(&lock_path)).await.map_err(Error::other)??;
    if !store.has_blob(&l.digest) {
        let _permit = sem.acquire().await.map_err(Error::other)?;
        let mut tries = 0;
        loop {
            match download(&store, &client, &r, &l, p.as_ref()).await {
                Ok(()) => break,
                Err(Error::Other(m)) if tries < 5 && !m.contains("No space left") => {
                    tries += 1;
                    tracing::warn!("layer {short}: {m}; retry {tries}/5");
                    p.update(&short, &format!("Retrying in {tries} seconds"), 0, 0);
                    tokio::time::sleep(std::time::Duration::from_secs(tries)).await;
                }
                Err(e) => return Err(e.ctx(format!("layer {short}"))),
            }
        }
    }
    p.update(&short, "Download complete", 0, 0);
    if !store.has_layer(&diff) {
        let (s, p2, sh, blob) = (store.clone(), p.clone(), short.clone(), l.digest.clone());
        tokio::task::spawn_blocking(move || -> Result<()> {
            let f = File::open(s.blob_path(&blob))?;
            let total = f.metadata()?.len();
            let rd = Reporting { inner: f, p: p2.as_ref(), id: &sh, done: 0, total, next: 0 };
            if let Err(e) = s.add_layer(rd, Some(&diff)) {
                // A blob that does not expand to the promised content is useless.
                if e.to_string().contains("does not match") || e.to_string().contains("corrupt") {
                    let _ = fs::remove_file(s.blob_path(&blob));
                }
                return Err(e.ctx(format!("layer {sh}")));
            }
            Ok(())
        })
        .await
        .map_err(Error::other)??;
    }
    p.update(&short, "Pull complete", 0, 0);
    let _ = fs::remove_file(store.root.join("blobs/partial").join(format!("{}.lock", l.digest.hex())));
    Ok(())
}

struct Reporting<'a> {
    inner: File,
    p: &'a dyn Progress,
    id: &'a str,
    done: u64,
    total: u64,
    next: u64,
}
impl Read for Reporting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        if self.done >= self.next {
            self.next = self.done + (4 << 20);
            self.p.update(self.id, "Extracting", self.done, self.total);
        }
        Ok(n)
    }
}

async fn download(store: &Store, client: &Client, r: &Reference, l: &Descriptor, p: &dyn Progress) -> Result<()> {
    let part = store.root.join("blobs/partial").join(l.digest.hex());
    let short = l.digest.short();
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    if let Ok(mut f) = File::open(&part) {
        let mut buf = vec![0; 1 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            have += n as u64;
        }
    }
    if l.size > 0 && have > l.size {
        fs::remove_file(&part)?;
        (hasher, have) = (Sha256::new(), 0);
    }
    if l.size == 0 || have < l.size {
        let mut resp = client.blob(r, &l.digest, have).await?;
        if have > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            (hasher, have) = (Sha256::new(), 0); // server ignored the range
        }
        let mut f = OpenOptions::new().create(true).append(have > 0).write(true).truncate(have == 0).open(&part)?;
        let mut next = 0;
        while let Some(c) = resp.chunk().await? {
            f.write_all(&c)?;
            hasher.update(&c);
            have += c.len() as u64;
            if l.size > 0 && have > l.size {
                let _ = fs::remove_file(&part);
                return Err(Error::Invalid(format!("the registry sent more data than announced for layer {short}")));
            }
            if have >= next {
                next = have + (512 << 10);
                p.update(short, "Downloading", have, l.size);
            }
        }
        f.sync_data()?;
        if l.size > 0 && have < l.size {
            return Err(Error::Other(format!("connection closed after {have} of {} bytes", l.size)));
        }
    }
    p.update(short, "Verifying Checksum", 0, 0);
    let got = Digest::from_hasher(hasher);
    if got != l.digest {
        let _ = fs::remove_file(&part);
        return Err(Error::Other(format!("downloaded data is corrupt: expected {}, got {got}", l.digest)));
    }
    fs::rename(&part, store.blob_path(&l.digest)).ctx("storing layer")
}

/// Build (or reuse) a manifest whose blobs are all present as files.
/// Locally built layers are compressed on demand.
pub fn prepare_manifest(store: &Store, img: &Image) -> Result<(Vec<u8>, String, Manifest)> {
    if let Some(d) = &img.manifest
        && let Ok(raw) = store.read_blob(d)
    {
        let m: Manifest = serde_json::from_slice(&raw)?;
        if m.layers.iter().all(|l| store.has_blob(&l.digest)) {
            let mt = m.media_type.clone().unwrap_or_else(|| registry::MT_OCI_MANIFEST.into());
            return Ok((raw, mt, m));
        }
    }
    let mut layers = Vec::new();
    let mut img2 = img.clone();
    for l in &mut img2.layers {
        if l.blob.as_ref().is_none_or(|b| !store.has_blob(b)) {
            let tmp = store.tmp("gz");
            let mut enc = flate2::write::GzEncoder::new(crate::digest::Hashing::new(File::create(&tmp)?), flate2::Compression::new(6));
            store.layer_tar(l, &mut enc)?;
            let (_, d, n) = enc.finish()?.finish();
            fs::rename(&tmp, store.blob_path(&d))?;
            (l.blob, l.blob_size, l.media_type) = (Some(d), n, registry::MT_OCI_LAYER_GZ.into());
        }
        let digest = l.blob.clone().expect("set above");
        let size = fs::metadata(store.blob_path(&digest))?.len();
        let media_type = if l.media_type.is_empty() { registry::MT_OCI_LAYER_GZ.into() } else { l.media_type.clone() };
        layers.push(Descriptor { media_type, digest, size, platform: None, annotations: None });
    }
    let config = Descriptor {
        media_type: registry::MT_OCI_CONFIG.into(),
        digest: img.id.clone(),
        size: fs::metadata(store.blob_path(&img.id))?.len(),
        platform: None,
        annotations: None,
    };
    let m = Manifest { schema_version: 2, media_type: Some(registry::MT_OCI_MANIFEST.into()), config, layers };
    let raw = serde_json::to_vec(&m)?;
    img2.manifest = Some(store.put_blob(&raw)?);
    store.put_image(img2, &[])?;
    Ok((raw, registry::MT_OCI_MANIFEST.into(), m))
}

pub async fn push(store: &Store, r: &Reference, creds: Option<Credentials>, progress: Arc<dyn Progress>) -> Result<Digest> {
    let _guard = store.in_use()?;
    let img = store
        .resolve(&r.to_string())
        .map_err(|_| Error::NotFound(format!("An image does not exist locally with the tag: {}", r.familiar_name())))?;
    let tag = r.tag.clone().ok_or_else(|| Error::Invalid("push needs a tag, not a digest".into()))?;
    progress.status(&format!("The push refers to repository [{}]", r.name()));
    let (s, i) = (store.clone(), img.clone());
    let (raw, mt, m) = tokio::task::spawn_blocking(move || prepare_manifest(&s, &i)).await.map_err(Error::other)??;
    let creds = creds.or_else(|| crate::creds::lookup(&r.registry));
    let client = Client::new(creds)?;
    let mut done = std::collections::HashSet::new();
    for l in m.layers.iter().chain([&m.config]) {
        if !done.insert(l.digest.clone()) {
            continue;
        }
        let id = l.digest.short();
        if client.has_blob(r, &l.digest).await? {
            progress.update(id, "Layer already exists", 0, 0);
            continue;
        }
        progress.update(id, "Pushing", 0, l.size);
        let path = store.blob_path(&l.digest);
        registry::retry(|| client.push_blob(r, &l.digest, &path)).await?;
        progress.update(id, "Pushed", 0, 0);
    }
    let d = client.push_manifest(r, &tag, &mt, raw.clone()).await?;
    let mut img = store.image(&img.id)?;
    img.repo_digests.insert(format!("{}@{d}", r.name()));
    store.put_image(img, &[])?;
    progress.status(&format!("{tag}: digest: {d} size: {}", raw.len()));
    Ok(d)
}
