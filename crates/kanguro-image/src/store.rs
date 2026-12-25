//! Content-addressed local storage.
//!
//! ```text
//! blobs/sha256/<hex>       manifests, configs and compressed layers, as received
//! layers/<diff hex>/diff   extracted layer, shared by every image that uses it
//! layers/<diff hex>/meta.json
//! l/<12 hex>               short links that keep overlay mount options small
//! images/<config hex>.json one record per image
//! refs.json                "docker.io/library/alpine:latest" -> image id
//! ```
//! Every file appears by rename, so an interrupted operation never leaves a
//! half-written layer or image behind.

use crate::error::Ctx;
use crate::fsutil::{FileLock, random_hex, read_json, remove_tree, write_atomic, write_json};
use crate::layer::{self, ExtractOpts, TarOpts};
use crate::{Digest, Error, ImageConfig, Reference, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerRef {
    pub diff_id: Digest,
    /// Compressed blob, absent for layers built locally (their tar can be
    /// regenerated bit by bit from the extracted tree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<Digest>,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub blob_size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Image {
    /// Digest of the image configuration, i.e. Docker's image ID.
    pub id: Digest,
    #[serde(default)]
    pub repo_digests: BTreeSet<String>,
    pub layers: Vec<LayerRef>,
    /// Manifest exactly as received, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Digest>,
    pub size: u64,
    #[serde(default)]
    pub parent: Option<Digest>,
    #[serde(default)]
    pub last_tagged: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerMeta {
    pub diff_id: Digest,
    pub size: u64,
    pub tar_size: u64,
    /// True when `write_tree` on `diff` reproduces the exact tar.
    pub regenerable: bool,
}

type Refs = BTreeMap<String, Digest>;

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    pub rootless: bool,
}

#[derive(Default, Debug)]
pub struct GcReport {
    pub layers: Vec<Digest>,
    pub bytes: u64,
}

impl Store {
    pub fn open(root: &Path, rootless: bool) -> Result<Self> {
        for d in ["blobs/sha256", "blobs/partial", "layers", "l", "images", "tmp"] {
            fs::create_dir_all(root.join(d)).ctx(format!("creating {}", root.join(d).display()))?;
        }
        Ok(Self { root: root.to_path_buf(), rootless })
    }
    /// Held while content is being added; blocks garbage collection.
    pub fn in_use(&self) -> Result<FileLock> {
        FileLock::shared(&self.root.join("gc.lock"))
    }
    fn lock_refs(&self) -> Result<FileLock> {
        FileLock::exclusive(&self.root.join("images/.lock"))
    }
    pub fn tmp(&self, prefix: &str) -> PathBuf {
        self.root.join("tmp").join(format!("{prefix}-{}", random_hex(6)))
    }

    // --- blobs -------------------------------------------------------------
    pub fn blob_path(&self, d: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(d.hex())
    }
    pub fn has_blob(&self, d: &Digest) -> bool {
        self.blob_path(d).exists()
    }
    pub fn read_blob(&self, d: &Digest) -> Result<Vec<u8>> {
        let b = fs::read(self.blob_path(d)).map_err(|_| Error::NotFound(format!("blob {d} is missing from local storage")))?;
        if Digest::of(&b) != *d {
            return Err(Error::Other(format!("blob {d} is corrupt on disk; remove the image and pull it again")));
        }
        Ok(b)
    }
    pub fn put_blob(&self, data: &[u8]) -> Result<Digest> {
        let d = Digest::of(data);
        if !self.has_blob(&d) {
            write_atomic(&self.blob_path(&d), data)?;
        }
        Ok(d)
    }

    // --- layers ------------------------------------------------------------
    pub fn layer_dir(&self, d: &Digest) -> PathBuf {
        self.root.join("layers").join(d.hex())
    }
    pub fn layer_diff(&self, d: &Digest) -> PathBuf {
        self.layer_dir(d).join("diff")
    }
    pub fn has_layer(&self, d: &Digest) -> bool {
        self.layer_dir(d).join("meta.json").exists()
    }
    pub fn layer_meta(&self, d: &Digest) -> Result<LayerMeta> {
        read_json(&self.layer_dir(d).join("meta.json"))
    }
    fn link_name(d: &Digest) -> String {
        d.hex()[..12].to_string()
    }
    /// Short name under `l/` for overlay's `lowerdir=`.
    pub fn short_link(&self, d: &Digest) -> Result<String> {
        let name = Self::link_name(d);
        let p = self.root.join("l").join(&name);
        if fs::symlink_metadata(&p).is_err() {
            match std::os::unix::fs::symlink(format!("../layers/{}/diff", d.hex()), &p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).ctx("layer link"),
            }
        }
        Ok(name)
    }

    /// Extract `src` as a layer. `expect` is verified against the real content.
    pub fn add_layer(&self, src: impl Read, expect: Option<&Digest>) -> Result<LayerMeta> {
        if let Some(d) = expect
            && self.has_layer(d)
        {
            return self.layer_meta(d);
        }
        let tmp = self.tmp("layer");
        fs::create_dir_all(tmp.join("diff"))?;
        let r = (|| {
            let mut counted = 0u64;
            let x = layer::extract(src, &tmp.join("diff"), &ExtractOpts::layer(self.rootless))?;
            if let Some(d) = expect
                && x.diff_id != *d
            {
                return Err(Error::Other(format!("layer content does not match its digest: expected {d}, got {}", x.diff_id)));
            }
            counted += x.size;
            let meta = LayerMeta { diff_id: x.diff_id, size: counted, tar_size: 0, regenerable: false };
            self.finish_layer(&tmp, meta)
        })();
        if r.is_err() {
            let _ = remove_tree(&tmp);
        }
        r
    }
    fn finish_layer(&self, tmp: &Path, meta: LayerMeta) -> Result<LayerMeta> {
        let dst = self.layer_dir(&meta.diff_id);
        write_json(&tmp.join("meta.json"), &meta)?;
        match fs::rename(tmp, &dst) {
            Ok(()) => {}
            Err(_) if self.has_layer(&meta.diff_id) => remove_tree(tmp)?, // someone else was faster
            Err(e) => return Err(e).ctx(dst.display()),
        }
        self.short_link(&meta.diff_id)?;
        Ok(meta)
    }
    /// Turn a container or build upper directory into a layer. The directory is
    /// moved when `consume` is set and copied otherwise.
    pub fn commit_layer(&self, upper: &Path, consume: bool, mtime: Option<i64>) -> Result<LayerMeta> {
        let opts = TarOpts { overlay: true, mtime, one_fs: false };
        let tmp = self.tmp("layer");
        fs::create_dir_all(&tmp)?;
        let r = (|| {
            let diff = tmp.join("diff");
            if !consume || fs::rename(upper, &diff).is_err() {
                layer::copy_tree(upper, &diff)?;
            }
            let w = layer::write_tree(&diff, Path::new(""), &opts, crate::digest::Hashing::new(io::sink()))?;
            let (_, diff_id, tar_size) = w.finish();
            let size = crate::fsutil::dir_size(&diff);
            self.finish_layer(&tmp, LayerMeta { diff_id, size, tar_size, regenerable: mtime.is_none() })
        })();
        if r.is_err() {
            let _ = remove_tree(&tmp);
        }
        r
    }
    /// Uncompressed tar of a layer, exactly as hashed in its diff id.
    pub fn layer_tar(&self, l: &LayerRef, mut out: impl Write) -> Result<u64> {
        if let Some(b) = &l.blob
            && let Ok(f) = File::open(self.blob_path(b))
        {
            return io::copy(&mut layer::decompress(f)?, &mut out).ctx("reading layer blob");
        }
        let meta = self.layer_meta(&l.diff_id)?;
        if !meta.regenerable {
            return Err(Error::NotFound(format!(
                "the original archive of layer {} is not available; pull the image again",
                l.diff_id.short()
            )));
        }
        let w = layer::write_tree(
            &self.layer_diff(&l.diff_id),
            Path::new(""),
            &TarOpts { overlay: true, mtime: None, one_fs: false },
            crate::digest::Hashing::new(out),
        )?;
        let (_, d, n) = w.finish();
        if d != l.diff_id {
            return Err(Error::Other(format!("layer {} was modified on disk (now {d})", l.diff_id)));
        }
        Ok(n)
    }

    // --- images ------------------------------------------------------------
    fn image_file(&self, id: &Digest) -> PathBuf {
        self.root.join("images").join(format!("{}.json", id.hex()))
    }
    pub fn image(&self, id: &Digest) -> Result<Image> {
        read_json(&self.image_file(id)).map_err(|_| Error::NotFound(format!("No such image: {id}")))
    }
    pub fn images(&self) -> Result<Vec<Image>> {
        let mut v = Vec::new();
        for e in fs::read_dir(self.root.join("images"))?.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                match read_json::<Image>(&e.path()) {
                    Ok(i) => v.push(i),
                    Err(e) => tracing::warn!("ignoring damaged image record: {e}"),
                }
            }
        }
        Ok(v)
    }
    pub fn refs(&self) -> Result<Refs> {
        match read_json(&self.root.join("refs.json")) {
            Err(Error::NotFound(_)) => Ok(Refs::new()),
            r => r,
        }
    }
    fn write_refs(&self, r: &Refs) -> Result<()> {
        write_json(&self.root.join("refs.json"), r)
    }
    /// Familiar tags (`nginx:latest`) of an image.
    pub fn tags_of(&self, id: &Digest) -> Vec<String> {
        self.refs()
            .unwrap_or_default()
            .iter()
            .filter(|(_, v)| *v == id)
            .filter_map(|(k, _)| Reference::parse(k).ok())
            .filter(|r| r.tag.is_some())
            .map(|r| r.familiar())
            .collect()
    }
    pub fn config(&self, id: &Digest) -> Result<ImageConfig> {
        serde_json::from_slice(&self.read_blob(id)?).ctx(format!("image config {id}"))
    }

    /// Register an image whose config, layers and blobs are already stored.
    pub fn put_image(&self, mut img: Image, names: &[Reference]) -> Result<Image> {
        let _l = self.lock_refs()?;
        if let Ok(old) = self.image(&img.id) {
            img.repo_digests.extend(old.repo_digests);
            img.parent = img.parent.or(old.parent);
            // Keep the richest layer records (those with a blob).
            for (n, o) in img.layers.iter_mut().zip(old.layers) {
                if n.blob.is_none() && o.blob.as_ref().is_some_and(|b| self.has_blob(b)) {
                    *n = o;
                }
            }
            img.manifest = img.manifest.or(old.manifest);
        }
        img.size = img.layers.iter().filter_map(|l| self.layer_meta(&l.diff_id).ok()).map(|m| m.size).sum();
        if !names.is_empty() {
            img.last_tagged = Some(crate::fsutil::now());
        }
        write_json(&self.image_file(&img.id), &img)?;
        if !names.is_empty() {
            let mut refs = self.refs()?;
            for n in names {
                refs.insert(n.to_string(), img.id.clone());
            }
            self.write_refs(&refs)?;
        }
        Ok(img)
    }

    /// Find an image by name, digest, full id or unique id prefix.
    pub fn resolve(&self, name: &str) -> Result<Image> {
        let missing = || {
            // Like Docker, say which tag was looked for.
            let full = Reference::parse(name).ok().filter(|r| r.digest.is_none()).map(|r| r.familiar());
            Error::NotFound(format!("No such image: {}", full.as_deref().unwrap_or(name)))
        };
        if let Ok(d) = Digest::parse(name)
            && let Ok(i) = self.image(&d)
        {
            return Ok(i);
        }
        if let Ok(r) = Reference::parse(name) {
            let refs = self.refs()?;
            if let Some(d) = refs.get(&r.to_string()) {
                return self.image(d);
            }
            if let Some(dg) = &r.digest {
                let want = format!("{}@{dg}", r.name());
                if let Some(i) = self.images()?.into_iter().find(|i| i.repo_digests.contains(&want)) {
                    return Ok(i);
                }
            }
        }
        let hex = name.strip_prefix("sha256:").unwrap_or(name);
        if hex.len() >= 2 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut hits = self.images()?.into_iter().filter(|i| i.id.hex().starts_with(hex));
            if let Some(first) = hits.next() {
                return match hits.next() {
                    None => Ok(first),
                    Some(_) => Err(Error::Invalid(format!("image id prefix {name} is ambiguous"))),
                };
            }
        }
        Err(missing())
    }

    pub fn tag(&self, src: &str, dst: &Reference) -> Result<()> {
        if dst.digest.is_some() {
            return Err(Error::Invalid("refusing to create a tag with a digest reference".into()));
        }
        let img = self.resolve(src)?;
        self.put_image(img, std::slice::from_ref(dst)).map(|_| ())
    }

    /// Remove a name, or the whole image when `name` is an id or its last tag.
    /// Returns Docker-style `(untagged, deleted)` lists.
    pub fn remove(&self, name: &str, force: bool, used_by: impl Fn(&Digest) -> Option<String>) -> Result<(Vec<String>, Vec<String>)> {
        let img = self.resolve(name)?;
        let lock = self.lock_refs()?;
        let mut refs = self.refs()?;
        let mine: Vec<String> = refs.iter().filter(|(_, v)| **v == img.id).map(|(k, _)| k.clone()).collect();
        let by_name = Reference::parse(name).ok().map(|r| r.to_string()).filter(|r| mine.contains(r));
        let victims = match &by_name {
            Some(r) => vec![r.clone()],
            None if mine.len() > 1 && !force => {
                return Err(Error::Conflict(format!(
                    "conflict: unable to delete {} (must be forced) - image is referenced in multiple repositories",
                    img.id.short()
                )));
            }
            None => mine.clone(),
        };
        let last = victims.len() == mine.len();
        if last && let Some(c) = used_by(&img.id) {
            if !force {
                return Err(Error::Conflict(format!(
                    "conflict: unable to remove repository reference {name:?} (must force) - container {c} is using its referenced image {}",
                    img.id.short()
                )));
            }
            if by_name.is_none() {
                return Err(Error::Conflict(format!(
                    "conflict: unable to delete {} (cannot be forced) - image is being used by container {c}",
                    img.id.short()
                )));
            }
        }
        for v in &victims {
            refs.remove(v);
        }
        self.write_refs(&refs)?;
        let untagged = victims.iter().filter_map(|v| Reference::parse(v).ok()).map(|r| r.familiar()).collect();
        let mut deleted = Vec::new();
        if last && used_by(&img.id).is_none() {
            fs::remove_file(self.image_file(&img.id))?;
            deleted.push(img.id.to_string());
        }
        drop(lock);
        if !deleted.is_empty() {
            deleted.extend(self.gc()?.layers.into_iter().map(|d| d.to_string()));
        }
        Ok((untagged, deleted))
    }

    /// Delete layers and blobs no image or container refers to. Skipped when
    /// another process is adding content.
    pub fn gc(&self) -> Result<GcReport> {
        let mut rep = GcReport::default();
        let Some(_g) = FileLock::try_exclusive(&self.root.join("gc.lock"))? else { return Ok(rep) };
        let mut layers = BTreeSet::new();
        let mut blobs = BTreeSet::new();
        for i in self.images()? {
            blobs.insert(i.id.clone());
            blobs.extend(i.manifest);
            for l in i.layers {
                layers.insert(l.diff_id);
                blobs.extend(l.blob);
            }
        }
        // Containers pin their layers even if the image is gone.
        if let Ok(rd) = fs::read_dir(self.root.join("containers")) {
            #[derive(Deserialize)]
            struct Pins {
                image_id: Option<Digest>,
                #[serde(default)]
                layers: Vec<Digest>,
            }
            for e in rd.flatten() {
                let f = e.path().join("container.json");
                match read_json::<Pins>(&f) {
                    Ok(p) => {
                        layers.extend(p.layers);
                        blobs.extend(p.image_id);
                    }
                    Err(Error::NotFound(_)) => {}
                    // Never guess: an unreadable container could need anything.
                    Err(e) => return Err(e.ctx("skipping cleanup, container record unreadable")),
                }
            }
        }
        for e in fs::read_dir(self.root.join("layers"))?.flatten() {
            let Ok(d) = Digest::from_hex(&e.file_name().to_string_lossy()) else { continue };
            if !layers.contains(&d) {
                rep.bytes += self.layer_meta(&d).map(|m| m.size).unwrap_or(0);
                let _ = fs::remove_file(self.root.join("l").join(Self::link_name(&d)));
                let trash = self.tmp("trash");
                fs::rename(e.path(), &trash)?;
                remove_tree(&trash)?;
                rep.layers.push(d);
            }
        }
        for e in fs::read_dir(self.root.join("blobs/sha256"))?.flatten() {
            let Ok(d) = Digest::from_hex(&e.file_name().to_string_lossy()) else { continue };
            if !blobs.contains(&d) {
                rep.bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                let _ = fs::remove_file(e.path());
            }
        }
        // Leftovers of interrupted operations. Partial downloads are kept for a
        // day so they can be resumed.
        for (dir, age) in [("tmp", 0), ("blobs/partial", 86_400)] {
            for e in fs::read_dir(self.root.join(dir))?.flatten() {
                let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_none_or(|d| d.as_secs() >= age);
                if old {
                    let _ = if e.path().is_dir() { remove_tree(&e.path()) } else { fs::remove_file(e.path()).map_err(Into::into) };
                }
            }
        }
        Ok(rep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_root() -> bool {
        nix::unistd::geteuid().is_root()
    }
    fn mk(store: &Store, content: &str) -> Image {
        let up = store.tmp("up");
        fs::create_dir_all(&up).unwrap();
        fs::write(up.join("f"), content).unwrap();
        let m = store.commit_layer(&up, true, None).unwrap();
        let mut cfg = ImageConfig { architecture: "amd64".into(), os: "linux".into(), ..Default::default() };
        cfg.rootfs.diff_ids = vec![m.diff_id.clone()];
        let id = store.put_blob(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        Image {
            id,
            repo_digests: Default::default(),
            layers: vec![LayerRef { diff_id: m.diff_id, blob: None, media_type: String::new(), blob_size: 0 }],
            manifest: None,
            size: 0,
            parent: None,
            last_tagged: None,
        }
    }

    #[test]
    fn tag_resolve_remove_and_gc() {
        if !is_root() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(t.path(), false).unwrap();
        let a = s.put_image(mk(&s, "a"), &[Reference::parse("app:1").unwrap()]).unwrap();
        s.put_image(mk(&s, "b"), &[Reference::parse("other").unwrap()]).unwrap();
        s.tag("app:1", &Reference::parse("app:2").unwrap()).unwrap();
        assert_eq!(s.resolve(&a.id.hex()[..8]).unwrap().id, a.id);
        assert!(matches!(s.remove(a.id.hex(), false, |_| None), Err(Error::Conflict(_))));
        let (u, d) = s.remove("app:2", false, |_| None).unwrap();
        assert_eq!((u.len(), d.len()), (1, 0));
        assert!(matches!(s.remove("app:1", false, |_| Some("web".into())), Err(Error::Conflict(_))));
        let (_, d) = s.remove("app:1", false, |_| None).unwrap();
        assert_eq!(d.len(), 2, "image and its layer");
        assert!(s.resolve("other").is_ok());
        assert!(!s.layer_dir(&a.layers[0].diff_id).exists());
    }

    #[test]
    fn regenerated_tar_matches_and_tampering_is_detected() {
        if !is_root() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(t.path(), false).unwrap();
        let i = mk(&s, "hello");
        let mut out = Vec::new();
        s.layer_tar(&i.layers[0], &mut out).unwrap();
        assert_eq!(Digest::of(&out), i.layers[0].diff_id);
        fs::write(s.layer_diff(&i.layers[0].diff_id).join("f"), "HELLO").unwrap();
        assert!(s.layer_tar(&i.layers[0], io::sink()).is_err());
    }

    #[test]
    fn wrong_digest_is_rejected_without_residue() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(t.path(), false).unwrap();
        let tar = tar::Builder::new(Vec::new()).into_inner().unwrap();
        assert!(s.add_layer(&tar[..], Some(&Digest::of(b"nope"))).is_err());
        assert_eq!(fs::read_dir(t.path().join("tmp")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(t.path().join("layers")).unwrap().count(), 0);
    }
}
