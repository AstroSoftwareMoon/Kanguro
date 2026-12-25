//! `save`/`load` (Docker archive and OCI layout in the same tar) and `import`.

use crate::digest::Hashing;
use crate::error::Ctx;
use crate::registry::{Index, MT_OCI_LAYER_TAR, MT_OCI_LAYER_ZSTD, Manifest, Platform};
use crate::store::{LayerMeta, LayerRef};
use crate::{Digest, Error, Image, ImageConfig, Progress, Reference, Result, Store};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read, Write};

/// Reader that copies everything it yields into a writer.
struct Tee<R, W> {
    r: R,
    w: W,
}
impl<R: Read, W: Write> Read for Tee<R, W> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(b)?;
        self.w.write_all(&b[..n])?;
        Ok(n)
    }
}

/// Stream a layer into the store: extracted tree plus a compressed blob, in one
/// pass and without a temporary uncompressed copy.
pub fn ingest_layer(store: &Store, src: impl Read) -> Result<LayerRef> {
    let mut head = [0u8; 4];
    let mut src = src;
    let mut n = 0;
    while n < 4 {
        match src.read(&mut head[n..])? {
            0 => break,
            k => n += k,
        }
    }
    let compressed = head.starts_with(&[0x1f, 0x8b]) || head == [0x28, 0xb5, 0x2f, 0xfd];
    let full = io::Cursor::new(head[..n].to_vec()).chain(src);
    let tmp = store.tmp("blob");
    let r = (|| {
        let out = Hashing::new(io::BufWriter::with_capacity(256 << 10, File::create(&tmp)?));
        let (meta, w): (LayerMeta, _) = if compressed {
            let mut t = Tee { r: full, w: out };
            let m = store.add_layer(&mut t, None)?;
            io::copy(&mut t, &mut io::sink())?;
            (m, t.w)
        } else {
            let enc = zstd::stream::write::Encoder::new(out, 1)?;
            let mut t = Tee { r: full, w: enc };
            let m = store.add_layer(&mut t, None)?;
            io::copy(&mut t, &mut io::sink())?;
            (m, t.w.finish()?)
        };
        let (mut f, d, blob_size) = w.finish();
        f.flush()?;
        std::fs::rename(&tmp, store.blob_path(&d))?;
        let mt = if head.starts_with(&[0x1f, 0x8b]) { crate::registry::MT_OCI_LAYER_GZ } else { MT_OCI_LAYER_ZSTD };
        Ok(LayerRef { diff_id: meta.diff_id, blob: Some(d), media_type: mt.into(), blob_size })
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

fn norm(p: &str) -> String {
    crate::fsutil::clean_abs(p).display().to_string()
}

/// Load a `docker save` / OCI layout archive. Returns the loaded images with the
/// names that were attached to them.
pub fn load(store: &Store, src: impl Read, progress: &dyn Progress) -> Result<Vec<(Image, Vec<String>)>> {
    let _guard = store.in_use()?;
    let mut ar = tar::Archive::new(crate::layer::decompress(src)?);
    let mut json_files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut layers: HashMap<String, LayerRef> = HashMap::new();
    let mut links: HashMap<String, String> = HashMap::new();
    for e in ar.entries()? {
        let mut e = e.ctx("not a valid image archive")?;
        let name = norm(&String::from_utf8_lossy(&e.path_bytes()));
        match e.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => {}
            tar::EntryType::Symlink | tar::EntryType::Link => {
                let t = String::from_utf8_lossy(&e.link_name_bytes().unwrap_or_default()).to_string();
                let base = if e.header().entry_type() == tar::EntryType::Link { "/" } else { name.rsplit_once('/').map_or("", |x| x.0) };
                let target = norm(&format!("{base}/{t}"));
                links.insert(name, target);
                continue;
            }
            _ => continue,
        }
        // A blob named after a layer we already have does not need unpacking.
        if let Some(d) = name.rsplit('/').next().and_then(|h| Digest::from_hex(h).ok())
            && store.has_layer(&d)
        {
            let blob = store.images()?.into_iter().flat_map(|i| i.layers).find(|l| l.diff_id == d);
            if let Some(l) = blob {
                progress.update(d.short(), "Already exists", 0, 0);
                layers.insert(name, l);
                continue;
            }
        }
        let mut head = [0u8; 512];
        let mut n = 0;
        while n < 512 {
            match e.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
        let is_layer = head.starts_with(&[0x1f, 0x8b])
            || head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            || &head[257..262] == b"ustar"
            || name.ends_with("layer.tar")
            || (n == 512 && head.iter().all(|b| *b == 0));
        let size = e.size();
        let full = io::Cursor::new(head[..n].to_vec()).chain(&mut e);
        if is_layer {
            let short = name.trim_start_matches("/blobs/sha256/").trim_start_matches('/').chars().take(12).collect::<String>();
            progress.update(&short, "Loading layer", 0, size);
            let l = ingest_layer(store, full).ctx(format!("layer {name}"))?;
            progress.update(&short, "Loaded", size, size);
            layers.insert(name, l);
        } else if size <= 8 << 20 {
            let mut b = Vec::new();
            full.take(8 << 20).read_to_end(&mut b)?;
            json_files.insert(name, b);
        }
    }
    let follow = |n: &str| -> String {
        let mut n = norm(n);
        for _ in 0..8 {
            match links.get(&n) {
                Some(t) => n = t.clone(),
                None => break,
            }
        }
        n
    };
    let mut out: Vec<(Image, Vec<String>)> = Vec::new();
    let mut add = |cfg_raw: &[u8], lrs: Vec<LayerRef>, names: Vec<String>, digests: Vec<String>| -> Result<()> {
        let cfg: ImageConfig = serde_json::from_slice(cfg_raw).ctx("image config")?;
        let ids: Vec<_> = lrs.iter().map(|l| l.diff_id.clone()).collect();
        if ids != cfg.rootfs.diff_ids {
            return Err(Error::Other("archive layers do not match the image configuration".into()));
        }
        let id = store.put_blob(cfg_raw)?;
        let refs: Vec<Reference> = names.iter().filter_map(|n| Reference::parse(n).ok()).filter(|r| r.tag.is_some()).collect();
        let img = Image {
            id,
            repo_digests: digests.into_iter().collect(),
            layers: lrs,
            manifest: None,
            size: 0,
            parent: None,
            last_tagged: None,
        };
        let img = store.put_image(img, &refs)?;
        match out.iter_mut().find(|(i, _)| i.id == img.id) {
            Some((_, n)) => n.extend(names),
            None => out.push((img, names)),
        }
        Ok(())
    };
    if let Some(m) = json_files.get("/manifest.json") {
        let list: Vec<Value> = serde_json::from_slice(m).ctx("manifest.json")?;
        for m in list {
            let cfg_name = follow(m["Config"].as_str().unwrap_or_default());
            let cfg = json_files.get(&cfg_name).ok_or_else(|| Error::Invalid(format!("archive has no config {cfg_name}")))?;
            let mut lrs = Vec::new();
            for l in m["Layers"].as_array().into_iter().flatten() {
                let n = follow(l.as_str().unwrap_or_default());
                lrs.push(layers.get(&n).cloned().ok_or_else(|| Error::Invalid(format!("archive has no layer {n}")))?);
            }
            let names = m["RepoTags"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
            add(cfg, lrs, names, vec![])?;
        }
    } else if let Some(ix) = json_files.get("/index.json") {
        let ix: Index = serde_json::from_slice(ix).ctx("index.json")?;
        for d in &ix.manifests {
            let name = d
                .annotations
                .as_ref()
                .and_then(|a| a.get("io.containerd.image.name").or_else(|| a.get("org.opencontainers.image.ref.name")))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let get = |dg: &Digest| {
                json_files.get(&format!("/blobs/sha256/{}", dg.hex())).ok_or_else(|| Error::Invalid(format!("archive has no blob {dg}")))
            };
            let mut raw = get(&d.digest)?;
            if let Ok(nested) = serde_json::from_slice::<Index>(raw) {
                raw = get(&nested.select(&Platform::host())?.digest)?;
            }
            let m: Manifest = serde_json::from_slice(raw).ctx("manifest")?;
            let mut lrs = Vec::new();
            for l in &m.layers {
                let n = format!("/blobs/sha256/{}", l.digest.hex());
                lrs.push(layers.get(&n).cloned().ok_or_else(|| Error::Invalid(format!("archive has no layer {n}")))?);
            }
            add(get(&m.config.digest)?, lrs, name.into_iter().collect(), vec![])?;
        }
    } else {
        return Err(Error::Invalid("this is not an image archive (no manifest.json or index.json). To turn a plain filesystem tar into an image use `kanguro import`".into()));
    }
    Ok(out)
}

fn put<W: Write>(b: &mut tar::Builder<W>, name: &str, data: &[u8]) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_mtime(0);
    b.append_data(&mut h, name, data)?;
    Ok(())
}

/// Write one or more images readable by Docker, Podman, containerd and Kanguro.
pub fn save(store: &Store, names: &[String], out: impl Write) -> Result<()> {
    let _guard = store.in_use()?;
    let mut b = tar::Builder::new(out);
    let mut written = std::collections::HashSet::new();
    let mut by_image: BTreeMap<Digest, (Image, Vec<String>)> = BTreeMap::new();
    for n in names {
        let img = store.resolve(n)?;
        let is_id = Digest::parse(n).is_ok() || img.id.hex().starts_with(n.trim_start_matches("sha256:"));
        let tags = if is_id {
            vec![]
        } else {
            let r = Reference::parse(n)?;
            if r.tag.is_some() { vec![r.familiar()] } else { vec![] }
        };
        by_image.entry(img.id.clone()).or_insert_with(|| (img, vec![])).1.extend(tags);
    }
    let (mut manifests, mut index) = (Vec::new(), Vec::new());
    for (img, tags) in by_image.values() {
        let mut paths = Vec::new();
        let mut descs = Vec::new();
        for l in &img.layers {
            let blob = l.blob.as_ref().filter(|d| store.has_blob(d));
            let (d, size, mt) = match blob {
                Some(d) => (d.clone(), std::fs::metadata(store.blob_path(d))?.len(), l.media_type.clone()),
                None => (l.diff_id.clone(), store.layer_meta(&l.diff_id)?.tar_size, MT_OCI_LAYER_TAR.to_string()),
            };
            let path = format!("blobs/sha256/{}", d.hex());
            if written.insert(d.clone()) {
                let mut h = tar::Header::new_gnu();
                h.set_size(size);
                h.set_mode(0o644);
                h.set_mtime(0);
                match blob {
                    Some(d) => b.append_data(&mut h, &path, File::open(store.blob_path(d))?)?,
                    None => {
                        // Regenerated on the fly: stream it through a pipe.
                        let (rd, wr) = io::pipe()?;
                        let (s, l2) = (store.clone(), l.clone());
                        let t = std::thread::spawn(move || s.layer_tar(&l2, io::BufWriter::with_capacity(256 << 10, wr)));
                        b.append_data(&mut h, &path, io::BufReader::with_capacity(256 << 10, rd).take(size))?;
                        t.join().map_err(|_| Error::Other("layer writer failed".into()))??;
                    }
                }
            }
            descs.push(json!({"mediaType": mt, "digest": d, "size": size}));
            paths.push(path);
        }
        let cfg = store.read_blob(&img.id)?;
        let cfg_path = format!("blobs/sha256/{}", img.id.hex());
        if written.insert(img.id.clone()) {
            put(&mut b, &cfg_path, &cfg)?;
        }
        let man = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": crate::registry::MT_OCI_MANIFEST,
            "config": {"mediaType": crate::registry::MT_OCI_CONFIG, "digest": img.id, "size": cfg.len()},
            "layers": descs,
        }))?;
        let md = Digest::of(&man);
        if written.insert(md.clone()) {
            put(&mut b, &format!("blobs/sha256/{}", md.hex()), &man)?;
        }
        let base = json!({"mediaType": crate::registry::MT_OCI_MANIFEST, "digest": md, "size": man.len()});
        if tags.is_empty() {
            index.push(base);
        }
        for t in tags {
            let full = Reference::parse(t)?;
            let mut e = json!({"mediaType": crate::registry::MT_OCI_MANIFEST, "digest": md, "size": man.len()});
            e["annotations"] = json!({"io.containerd.image.name": full.to_string(), "org.opencontainers.image.ref.name": full.tag});
            index.push(e);
        }
        manifests.push(json!({"Config": cfg_path, "RepoTags": if tags.is_empty() { Value::Null } else { json!(tags) }, "Layers": paths}));
    }
    put(
        &mut b,
        "index.json",
        &serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": crate::registry::MT_OCI_INDEX, "manifests": index}))?,
    )?;
    put(&mut b, "manifest.json", &serde_json::to_vec(&manifests)?)?;
    put(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    b.into_inner()?.flush()?;
    Ok(())
}

/// Turn a filesystem tarball into a single-layer image.
pub fn import(
    store: &Store,
    src: impl Read,
    name: Option<&Reference>,
    message: Option<&str>,
    config: Option<crate::ContainerConfig>,
) -> Result<Image> {
    let _guard = store.in_use()?;
    let l = ingest_layer(store, src)?;
    let now = chrono::Utc::now().to_rfc3339();
    let cfg = ImageConfig {
        created: Some(now.clone()),
        architecture: crate::config::host_arch().into(),
        os: "linux".into(),
        config: config.unwrap_or_default(),
        rootfs: crate::config::RootFs { typ: "layers".into(), diff_ids: vec![l.diff_id.clone()] },
        history: vec![crate::History {
            created: Some(now),
            comment: Some(message.unwrap_or("Imported from -").into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let id = store.put_blob(&serde_json::to_vec(&cfg)?)?;
    let img = Image { id, repo_digests: Default::default(), layers: vec![l], manifest: None, size: 0, parent: None, last_tagged: None };
    store.put_image(img, name.map(std::slice::from_ref).unwrap_or_default())
}

/// Run `f` writing through a zstd compressor on top of `out`.
pub fn compress<W: Write>(out: W, f: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let mut e = zstd::stream::write::Encoder::new(out, 3)?;
    f(&mut e)?;
    e.finish()?.flush()?;
    Ok(())
}
