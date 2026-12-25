//! Named volumes and the translation of `-v`, `--mount` and image `VOLUME`s
//! into concrete mount points.

use crate::types::{Container, CreateBody, Mount, MountPoint, StrMap};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{clean_abs, random_hex, read_json, remove_tree, write_json};
use kanguro_image::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub created_at: String,
    pub labels: Option<StrMap>,
    pub scope: String,
    pub options: Option<StrMap>,
}
pub const ANON_LABEL: &str = "com.docker.volume.anonymous";
impl Volume {
    pub fn is_anonymous(&self) -> bool {
        self.labels.as_ref().is_some_and(|l| l.contains_key(ANON_LABEL))
    }
}

#[derive(Clone, Debug)]
pub struct Volumes {
    dir: PathBuf,
}
impl Volumes {
    pub fn new(root: &Path) -> Self {
        Self { dir: root.join("volumes") }
    }
    fn meta(&self, n: &str) -> PathBuf {
        self.dir.join(n).join("volume.json")
    }
    pub fn data(&self, n: &str) -> PathBuf {
        self.dir.join(n).join("_data")
    }
    pub fn get(&self, n: &str) -> Result<Volume> {
        check_name(n).and_then(|()| read_json(&self.meta(n))).map_err(|_| Error::NotFound(format!("get {n}: no such volume")))
    }
    pub fn list(&self) -> Result<Vec<Volume>> {
        let mut v: Vec<Volume> = fs::read_dir(&self.dir)?.flatten().filter_map(|e| read_json(&e.path().join("volume.json")).ok()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }
    /// Create, or return the existing one with the same name.
    pub fn create(&self, name: &str, driver: &str, options: StrMap, mut labels: StrMap) -> Result<Volume> {
        let name = if name.is_empty() {
            labels.insert(ANON_LABEL.into(), String::new());
            random_hex(32)
        } else {
            check_name(name)?;
            name.to_string()
        };
        if !matches!(driver, "" | "local") {
            return Err(Error::NotFound(format!(
                "volume driver {driver:?} is not available: Kanguro only has \"local\" (which also mounts NFS and CIFS with type/o/device options)"
            )));
        }
        if let Some(k) = options.keys().find(|k| !matches!(k.as_str(), "type" | "o" | "device" | "size")) {
            return Err(Error::Invalid(format!("create {name}: invalid option: {k:?}")));
        }
        if let Ok(v) = self.get(&name) {
            if !options.is_empty() && v.options.as_ref() != Some(&options) {
                return Err(Error::Conflict(format!("volume {name} already exists with different options")));
            }
            return Ok(v);
        }
        fs::create_dir_all(self.data(&name)).ctx("creating volume")?;
        let v = Volume {
            mountpoint: self.data(&name).display().to_string(),
            name,
            driver: "local".into(),
            created_at: kanguro_image::fsutil::now(),
            labels: Some(labels).filter(|l| !l.is_empty()),
            scope: "local".into(),
            options: Some(options).filter(|o| !o.is_empty()),
        };
        write_json(&self.meta(&v.name), &v)?;
        Ok(v)
    }
    /// The caller has already checked that nobody uses it.
    pub fn remove(&self, name: &str) -> Result<()> {
        self.get(name)?;
        let _ = fs::remove_file(self.meta(name));
        remove_tree(&self.dir.join(name))
    }
    /// Mount a volume that has `type`/`device` options (NFS, CIFS, bind, tmpfs).
    /// Runs inside the supervisor's private mount namespace, so the kernel
    /// unmounts it when the container ends.
    pub fn mount_options(&self, name: &str) -> Result<()> {
        let v = self.get(name)?;
        let Some(o) = v.options else { return Ok(()) };
        let Some(dev) = o.get("device").filter(|d| !d.is_empty()) else { return Ok(()) };
        let typ = o.get("type").map(String::as_str).unwrap_or("none");
        let mut c = Command::new("mount");
        if typ != "none" && !typ.is_empty() {
            c.args(["-t", typ]);
        }
        if let Some(opts) = o.get("o").filter(|o| !o.is_empty()) {
            c.args(["-o", opts]);
        }
        let out = c.arg("--").arg(dev).arg(self.data(name)).output().ctx("mount")?;
        if !out.status.success() {
            // Options may carry a CIFS password: never echo them.
            return Err(Error::Other(format!(
                "failed to mount volume {name} ({typ} {dev}): {}",
                String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("mount failed")
            )));
        }
        Ok(())
    }
}
fn check_name(n: &str) -> Result<()> {
    let ok = n.len() >= 2
        && n.len() < 256
        && n.as_bytes()[0].is_ascii_alphanumeric()
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{n:?} is not a valid volume name: use letters, digits, '_', '.' and '-' (at least 2 characters). For a folder use an absolute path"
        )))
    }
}

fn target(p: &str) -> Result<String> {
    if !p.starts_with('/') {
        return Err(Error::Invalid(format!("invalid mount path: {p:?} mount path must be absolute")));
    }
    let c = clean_abs(p).display().to_string();
    if c == "/" {
        return Err(Error::Invalid("invalid volume specification: destination can't be '/'".into()));
    }
    Ok(c)
}

/// Parse `source:target[:options]` or a lone `target` (anonymous volume).
pub fn parse_bind(s: &str) -> Result<(MountPoint, bool)> {
    let p: Vec<&str> = s.split(':').collect();
    let (src, dst, opts) = match p[..] {
        [d] => ("", d, ""),
        [a, b] => (a, b, ""),
        [a, b, o] => (a, b, o),
        _ => return Err(Error::Invalid(format!("invalid volume specification: {s:?}"))),
    };
    let mut m = MountPoint { destination: target(dst)?, rw: true, mode: opts.into(), ..Default::default() };
    let mut nocopy = false;
    for o in opts.split(',').filter(|o| !o.is_empty()) {
        match o {
            "ro" | "readonly" => m.rw = false,
            "rw" | "z" | "Z" | "consistent" | "cached" | "delegated" => {}
            "nocopy" => nocopy = true,
            "shared" | "slave" | "private" | "rshared" | "rslave" | "rprivate" => m.propagation = o.into(),
            o => return Err(Error::Invalid(format!("invalid mode {o:?} in volume {s:?}"))),
        }
    }
    if src.starts_with('/') {
        m.typ = "bind".into();
        m.source = clean_abs(src).display().to_string();
        if m.propagation.is_empty() {
            m.propagation = "rprivate".into();
        }
    } else {
        if src.starts_with('.') || src.contains('/') {
            return Err(Error::Invalid(format!(
                "{src:?} includes invalid characters for a local volume name. If you intended to pass a host directory, use absolute path"
            )));
        }
        m.typ = "volume".into();
        m.name = src.into();
        m.driver = "local".into();
    }
    Ok((m, nocopy))
}

/// Resolved mounts plus the volumes that must be filled from the image.
pub struct Resolved {
    pub mounts: Vec<MountPoint>,
    pub copy_up: Vec<String>,
}

pub fn resolve(vols: &Volumes, body: &CreateBody, image_volumes: &[String], other: impl Fn(&str) -> Result<Container>) -> Result<Resolved> {
    let h = &body.host_config;
    let mut by_dest: BTreeMap<String, MountPoint> = BTreeMap::new();
    let mut nocopy = std::collections::BTreeSet::new();
    let mut explicit = std::collections::BTreeSet::new();
    for f in h.volumes_from.iter().flatten() {
        let (c, mode) = f.split_once(':').unwrap_or((f, ""));
        for mut m in other(c)?.mounts {
            if mode == "ro" {
                m.rw = false;
            }
            by_dest.insert(m.destination.clone(), m);
        }
    }
    let mut add = |m: MountPoint| -> Result<()> {
        if !explicit.insert(m.destination.clone()) {
            return Err(Error::Invalid(format!("Duplicate mount point: {}", m.destination)));
        }
        by_dest.insert(m.destination.clone(), m);
        Ok(())
    };
    for b in h.binds.iter().flatten() {
        let (m, nc) = parse_bind(b)?;
        if nc {
            nocopy.insert(m.destination.clone());
        }
        add(m)?;
    }
    for m in h.mounts.iter().flatten() {
        let (p, nc) = from_mount(vols, m)?;
        if nc {
            nocopy.insert(p.destination.clone());
        }
        add(p)?;
    }
    for d in body.config.volumes.keys().chain(image_volumes) {
        let d = target(d)?;
        let tmpfs = h.tmpfs.as_ref().is_some_and(|t| t.keys().any(|k| clean_abs(k).display().to_string() == d));
        if !tmpfs {
            by_dest.entry(d.clone()).or_insert(MountPoint {
                typ: "volume".into(),
                destination: d,
                driver: "local".into(),
                rw: true,
                ..Default::default()
            });
        }
    }
    let mut copy_up = Vec::new();
    for m in by_dest.values_mut() {
        if m.typ == "volume" {
            let v = vols.create(&m.name, "local", StrMap::new(), StrMap::new())?;
            m.name = v.name.clone();
            m.source = v.mountpoint;
            if !nocopy.contains(&m.destination) && v.options.is_none() {
                copy_up.push(m.destination.clone());
            }
        }
    }
    Ok(Resolved { mounts: by_dest.into_values().collect(), copy_up })
}

fn from_mount(vols: &Volumes, m: &Mount) -> Result<(MountPoint, bool)> {
    let get = |v: &Option<serde_json::Value>, k: &str| v.as_ref().map(|v| v[k].clone()).unwrap_or_default();
    let mut p = MountPoint { typ: m.typ.clone(), destination: target(&m.target)?, rw: !m.read_only, ..Default::default() };
    let mut nocopy = false;
    match m.typ.as_str() {
        "bind" => {
            if !m.source.starts_with('/') {
                return Err(Error::Invalid(format!(
                    "invalid mount config for type \"bind\": invalid mount path: {:?} mount path must be absolute",
                    m.source
                )));
            }
            p.source = clean_abs(&m.source).display().to_string();
            p.propagation = get(&m.bind_options, "Propagation").as_str().filter(|s| !s.is_empty()).unwrap_or("rprivate").into();
            if get(&m.bind_options, "NonRecursive") == true {
                p.kanguro_options.push("bind".into());
            }
            if !Path::new(&p.source).exists() {
                if get(&m.bind_options, "CreateMountpoint") == true {
                    fs::create_dir_all(&p.source).ctx(&p.source)?;
                } else {
                    return Err(Error::Invalid(format!(
                        "invalid mount config for type \"bind\": bind source path does not exist: {}",
                        p.source
                    )));
                }
            }
        }
        "volume" | "" => {
            p.typ = "volume".into();
            p.driver = "local".into();
            p.mode = "z".into();
            nocopy = get(&m.volume_options, "NoCopy") == true;
            let map = |v: serde_json::Value| serde_json::from_value::<Option<StrMap>>(v).ok().flatten().unwrap_or_default();
            let drv = get(&m.volume_options, "DriverConfig");
            if !m.source.is_empty() {
                vols.create(
                    &m.source,
                    drv["Name"].as_str().unwrap_or(""),
                    map(drv["Options"].clone()),
                    map(get(&m.volume_options, "Labels")),
                )?;
            }
            p.name = m.source.clone();
            if let Some(s) = get(&m.volume_options, "Subpath").as_str().filter(|s| !s.is_empty()) {
                p.kanguro_options.push(format!("subpath={s}"));
                nocopy = true;
            }
        }
        "tmpfs" => {
            if let Some(n) = get(&m.tmpfs_options, "SizeBytes").as_i64().filter(|n| *n > 0) {
                p.kanguro_options.push(format!("size={n}"));
            }
            if let Some(n) = get(&m.tmpfs_options, "Mode").as_u64().filter(|n| *n > 0) {
                p.kanguro_options.push(format!("mode={n:o}"));
            }
            for o in get(&m.tmpfs_options, "Options").as_array().into_iter().flatten() {
                let s: Vec<&str> = o.as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
                p.kanguro_options.push(s.join("="));
            }
        }
        t => return Err(Error::Invalid(format!("invalid mount type {t:?}: supported types are bind, volume and tmpfs"))),
    }
    Ok((p, nocopy))
}

/// Parse the CLI's `--mount type=bind,source=/a,target=/b,readonly`.
pub fn parse_mount_flag(s: &str) -> Result<Mount> {
    use serde_json::{Value, json};
    let mut m = Mount { typ: "volume".into(), ..Default::default() };
    let (mut bind, mut vol, mut tmp) = (json!({}), json!({}), json!({}));
    for f in s.split(',') {
        let (k, v) = f.split_once('=').unwrap_or((f, "true"));
        let yes = matches!(v, "true" | "1");
        match k {
            "type" => m.typ = v.into(),
            "source" | "src" => m.source = v.into(),
            "target" | "dst" | "destination" => m.target = v.into(),
            "readonly" | "ro" => m.read_only = yes,
            "bind-propagation" => bind["Propagation"] = json!(v),
            "bind-nonrecursive" => bind["NonRecursive"] = json!(yes),
            "bind-create-src" => bind["CreateMountpoint"] = json!(yes),
            "volume-nocopy" => vol["NoCopy"] = json!(yes),
            "volume-subpath" => vol["Subpath"] = json!(v),
            "volume-driver" => vol["DriverConfig"]["Name"] = json!(v),
            "volume-opt" => {
                let (a, b) = v.split_once('=').ok_or_else(|| Error::Invalid(format!("invalid volume-opt {v:?}")))?;
                vol["DriverConfig"]["Options"][a] = json!(b);
            }
            "volume-label" => {
                let (a, b) = v.split_once('=').unwrap_or((v, ""));
                vol["Labels"][a] = json!(b);
            }
            "tmpfs-size" => tmp["SizeBytes"] = json!(crate::spec::parse_size(v)?),
            "tmpfs-mode" => {
                tmp["Mode"] = json!(u32::from_str_radix(v, 8).map_err(|_| Error::Invalid(format!("invalid tmpfs-mode {v:?}")))?)
            }
            _ => return Err(Error::Invalid(format!("unexpected key {k:?} in --mount {s:?}"))),
        }
    }
    let some = |v: Value| Some(v).filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
    (m.bind_options, m.volume_options, m.tmpfs_options) = (some(bind), some(vol), some(tmp));
    if m.target.is_empty() {
        return Err(Error::Invalid(format!("--mount {s:?} needs a target")));
    }
    Ok(m)
}

/// First use of an empty volume: copy what the image has at that path, with its
/// owner and permissions.
pub fn populate(rootfs: &Path, dest: &str, volume: &Path) -> Result<()> {
    if fs::read_dir(volume)?.next().is_some() {
        return Ok(());
    }
    let Ok(src) = kanguro_image::fsutil::resolve_in_root(rootfs, Path::new(dest)) else { return Ok(()) };
    if src.is_dir() { kanguro_image::layer::copy_tree(&src, volume) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bind_syntax() {
        let (m, _) = parse_bind("/srv/media:/media:ro,rslave").unwrap();
        assert_eq!((m.typ.as_str(), m.rw, m.propagation.as_str()), ("bind", false, "rslave"));
        let (m, nc) = parse_bind("data:/var/lib/data:nocopy").unwrap();
        assert_eq!((m.typ.as_str(), m.name.as_str(), nc), ("volume", "data", true));
        assert_eq!(parse_bind("/only").unwrap().0.typ, "volume");
        for bad in ["./rel:/x", "a:b", "/a:/", "/a:/b:wat", "a:/b:ro:x"] {
            assert!(parse_bind(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn mount_flag_and_resolution() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("volumes")).unwrap();
        let v = Volumes::new(t.path());
        let mut b = CreateBody::default();
        b.host_config.binds = Some(vec!["named:/data".into(), format!("{}:/host", t.path().display())]);
        b.host_config.mounts = Some(vec![parse_mount_flag("type=tmpfs,dst=/scratch,tmpfs-size=1m").unwrap()]);
        b.host_config.tmpfs = Some([("/cache".to_string(), String::new())].into());
        let r = resolve(&v, &b, &["/data".into(), "/anon".into(), "/cache".into()], |_| unreachable!()).unwrap();
        let d: Vec<_> = r.mounts.iter().map(|m| (m.destination.as_str(), m.typ.as_str())).collect();
        assert_eq!(d, [("/anon", "volume"), ("/data", "volume"), ("/host", "bind"), ("/scratch", "tmpfs")]);
        assert_eq!(v.list().unwrap().len(), 2);
        assert!(v.list().unwrap().iter().any(Volume::is_anonymous));
        b.host_config.binds.as_mut().unwrap().push("other:/data".into());
        assert!(resolve(&v, &b, &[], |_| unreachable!()).err().unwrap().to_string().contains("Duplicate"));
        assert!(v.create("../evil", "", StrMap::new(), StrMap::new()).is_err());
        assert!(parse_mount_flag("type=bind,src=/x").is_err());
    }
}
