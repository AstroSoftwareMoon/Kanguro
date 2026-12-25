//! `kanguro pouch`: a project in one file, with images, settings and data.
//!
//! The file is a plain tar. `manifest.json` comes first and lists the SHA-256 of
//! every other member; restoring checks them all before touching anything.

use crate::{open, term};
use kanguro_image::fsutil::random_hex;
use kanguro_image::layer::{ExtractOpts, TarOpts, Whiteouts, extract, write_tree};
use kanguro_net::CreateNetwork;
use kanguro_runtime::client::ExecReq;
use kanguro_runtime::{Container, CreateBody, Engine, Error, NetworkingConfig, Result, StrMap};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub enum Pouch {
    /// Save a Compose project or some containers to a file
    Save {
        /// Output file (<name>.pouch by default)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Leave the images out (they will be downloaded when restoring)
        #[arg(long)]
        no_images: bool,
        /// Compose project or containers
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Restore a project from a file
    Restore {
        /// Replace volumes and containers that already exist
        #[arg(long)]
        force: bool,
        /// Do not start the containers
        #[arg(long)]
        no_start: bool,
        file: PathBuf,
    },
    /// Show what is inside a file and check it
    Inspect { file: PathBuf },
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    created: String,
    name: String,
    containers: Vec<Saved>,
    networks: Vec<kanguro_net::Network>,
    /// volume -> labels and options
    volumes: BTreeMap<String, (StrMap, StrMap)>,
    /// member -> sha256
    files: BTreeMap<String, String>,
    /// Folders of the host that are used but not included.
    host_folders: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Saved {
    record: Container,
    running: bool,
}

fn pick(e: &Engine, names: &[String]) -> Result<Vec<Container>> {
    let mut v = Vec::new();
    for n in names {
        let p = kanguro_compose::containers(e, n, false)?;
        if p.is_empty() {
            v.push(e.find(n).map_err(|_| Error::NotFound(format!("no project or container named {n}")))?);
        } else {
            v.extend(p);
        }
    }
    let mut seen = BTreeSet::new();
    v.retain(|c| seen.insert(c.id.clone()));
    Ok(v)
}

/// Logical dump command for a database image. Passwords are read from the
/// container's own variables, inside it.
fn dump_command(image: &str) -> Option<(&'static str, &'static str)> {
    let n = image.to_lowercase();
    if n.contains("mariadb") || n.contains("mysql") {
        Some((
            "sql",
            "D=$(command -v mariadb-dump || command -v mysqldump); P=\"${MARIADB_ROOT_PASSWORD:-$MYSQL_ROOT_PASSWORD}\"; MYSQL_PWD=\"$P\" exec $D -uroot --all-databases --single-transaction --quick --routines --events",
        ))
    } else if n.contains("postgres") || n.contains("timescale") {
        Some(("sql", "exec pg_dumpall -U \"${POSTGRES_USER:-postgres}\""))
    } else if n.contains("mongo") {
        Some((
            "archive",
            "exec mongodump --archive --quiet ${MONGO_INITDB_ROOT_USERNAME:+-u \"$MONGO_INITDB_ROOT_USERNAME\" -p \"$MONGO_INITDB_ROOT_PASSWORD\" --authenticationDatabase admin}",
        ))
    } else {
        None
    }
}

fn dump(e: &Engine, c: &Container, script: &str, to: &Path) -> Result<()> {
    let x = e.exec_create(
        &c.id,
        ExecReq { argv: vec!["sh".into(), "-c".into(), script.into()], stdout: true, stderr: true, ..Default::default() },
    )?;
    let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
    e.exec_start(&x, Some(theirs.into()), |_| {})?;
    let mut err = Vec::new();
    crate::attach::demux(&mut &mine, &mut BufWriter::new(File::create(to)?), &mut err)?;
    match e.exec_wait(&x)? {
        0 => Ok(()),
        n => Err(Error::Other(format!(
            "the dump of {} failed (code {n}): {}",
            c.name,
            String::from_utf8_lossy(&err).lines().last().unwrap_or("")
        ))),
    }
}

fn hash(p: &Path) -> Result<String> {
    let mut h = kanguro_image::digest::Hashing::new(std::io::sink());
    std::io::copy(&mut File::open(p)?, &mut h)?;
    Ok(h.finish().1.hex().to_string())
}

fn save(names: &[String], output: Option<PathBuf>, no_images: bool) -> Result<i32> {
    let e = open()?;
    let list = pick(&e, names)?;
    let name = kanguro_compose::model::normalize_name(&names[0]);
    let out = output.unwrap_or_else(|| format!("{name}.pouch").into());
    let work = out.with_file_name(format!(".{}-{}", name, random_hex(4)));
    std::fs::create_dir(&work).map_err(|x| Error::Other(format!("cannot write to {}: {x}", work.display())))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700))?;
    let r = (|| -> Result<Manifest> {
        let mut m = Manifest {
            version: 1,
            created: kanguro_image::fsutil::now(),
            name: name.clone(),
            containers: vec![],
            networks: vec![],
            volumes: BTreeMap::new(),
            files: BTreeMap::new(),
            host_folders: vec![],
        };
        let running: Vec<bool> = list.iter().map(|c| e.state(&c.id).status.is_up()).collect();
        // Logical dumps while the databases still run.
        for (c, up) in list.iter().zip(&running) {
            if let Some((ext, script)) = dump_command(&c.config.image).filter(|_| *up) {
                term::note(tr!("Dumping database {}", c.name));
                let f = format!("dump-{}.{ext}", c.name);
                match dump(&e, c, script, &work.join(&f)) {
                    Ok(()) => drop(m.files.insert(f, String::new())),
                    Err(x) => {
                        let _ = std::fs::remove_file(work.join(&f));
                        term::warn(tr!("{}. Its files are still saved, with the database stopped", x));
                    }
                }
            }
        }
        // Files are copied with everything stopped, so they are consistent.
        for (c, _) in list.iter().zip(&running).filter(|x| *x.1).rev() {
            e.stop(&c.id, None, Some(c.stop_timeout().max(30)))?;
        }
        let copied = (|| -> Result<()> {
            for c in &list {
                for v in c.mounts.iter().filter(|x| x.typ == "volume") {
                    if m.volumes.contains_key(&v.name) {
                        continue;
                    }
                    let d = e.volumes.get(&v.name)?;
                    term::note(tr!("Saving volume {}", v.name));
                    let f = format!("volume-{}.tar.zst", v.name);
                    pack(&e.volumes.data(&v.name), &work.join(&f))?;
                    m.files.insert(f, String::new());
                    m.volumes.insert(v.name.clone(), (d.labels.unwrap_or_default(), d.options.unwrap_or_default()));
                }
                m.host_folders.extend(c.mounts.iter().filter(|x| x.typ == "bind").map(|x| x.source.clone()));
            }
            Ok(())
        })();
        // Whatever happened, the service comes back.
        for (c, _) in list.iter().zip(&running).filter(|x| *x.1) {
            match e.start(&c.id) {
                Ok(()) | Err(Error::NotModified(_)) => {}
                Err(x) => term::warn(format!("{}: {x}", c.name)),
            }
        }
        copied?;
        let mut nets = BTreeSet::new();
        for (c, up) in list.iter().zip(&running) {
            nets.extend(c.networks.keys().filter(|n| *n != "bridge").cloned());
            let mut record = c.clone();
            record.user_stopped = !up;
            m.containers.push(Saved { record, running: *up });
        }
        for n in nets {
            m.networks.push(e.nets.get(&n)?);
        }
        if !no_images {
            let imgs: BTreeSet<String> = list
                .iter()
                .map(|c| {
                    if e.store.resolve(&c.config.image).is_ok() {
                        c.config.image.clone()
                    } else {
                        c.image_id.as_ref().map(|i| i.to_string()).unwrap_or_default()
                    }
                })
                .collect();
            term::note(tr!("Saving {} images", imgs.len()));
            kanguro_image::archive::save(
                &e.store,
                &imgs.into_iter().collect::<Vec<_>>(),
                BufWriter::new(File::create(work.join("images.tar"))?),
            )?;
            m.files.insert("images.tar".into(), String::new());
        }
        m.host_folders.sort();
        m.host_folders.dedup();
        for (f, h) in m.files.iter_mut() {
            *h = hash(&work.join(f))?;
        }
        let part = out.with_extension("part");
        let mut b = tar::Builder::new(BufWriter::new(std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&part)?));
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))?;
        let j = serde_json::to_vec_pretty(&m)?;
        let mut h = tar::Header::new_gnu();
        h.set_size(j.len() as u64);
        h.set_mode(0o600);
        b.append_data(&mut h, "manifest.json", &j[..])?;
        for f in m.files.keys() {
            b.append_path_with_name(work.join(f), f)?;
        }
        b.into_inner()?.into_inner().map_err(|x| Error::Other(x.to_string()))?.sync_all()?;
        std::fs::rename(&part, &out)?;
        Ok(m)
    })();
    let _ = std::fs::remove_dir_all(&work);
    let m = r?;
    let size = std::fs::metadata(&out)?.len();
    term::ok(tr!("Saved {} containers and {} volumes in {} ({})", m.containers.len(), m.volumes.len(), out.display(), term::size(size)));
    if !m.host_folders.is_empty() {
        term::warn(tr!("These folders of the machine are used but not included: {}", m.host_folders.join(", ")));
    }
    term::note(tr!("The file contains the variables of the containers, passwords included. It is readable only by you."));
    Ok(0)
}

fn pack(src: &Path, dst: &Path) -> Result<()> {
    // Level 3 zstd through the image crate's writer keeps xattrs and links.
    let f = BufWriter::new(File::create(dst)?);
    kanguro_image::archive::compress(f, |w| {
        write_tree(src, Path::new(""), &TarOpts { overlay: false, mtime: None, one_fs: false }, w).map(|_| ())
    })
}

/// Unpack to a temporary folder, verifying every hash.
fn open_pouch(file: &Path, to: &Path) -> Result<Manifest> {
    let bad = |m: String| Error::Invalid(format!("{} is damaged or is not a pouch: {m}", file.display()));
    let mut ar = tar::Archive::new(File::open(file).map_err(|x| Error::NotFound(format!("{}: {x}", file.display())))?);
    let mut m: Option<Manifest> = None;
    let mut seen = BTreeSet::new();
    for x in ar.entries()? {
        let mut x = x.map_err(|e| bad(e.to_string()))?;
        let n = x.path()?.display().to_string();
        let Some(man) = &m else {
            if n != "manifest.json" || x.size() > 64 << 20 {
                return Err(bad("no manifest".into()));
            }
            let mut b = Vec::new();
            x.read_to_end(&mut b)?;
            let v: Manifest = serde_json::from_slice(&b).map_err(|e| bad(e.to_string()))?;
            if v.version != 1 {
                return Err(Error::Unsupported(format!("this pouch was made by a newer Kanguro (format {})", v.version)));
            }
            m = Some(v);
            continue;
        };
        let want = man.files.get(&n).filter(|_| !n.contains('/')).ok_or_else(|| bad(format!("unexpected member {n}")))?;
        let mut h = kanguro_image::digest::Hashing::new(BufWriter::new(File::create(to.join(&n))?));
        std::io::copy(&mut x, &mut h).map_err(|e| bad(e.to_string()))?;
        h.flush()?;
        if h.finish().1.hex() != want {
            return Err(bad(format!("{n} does not match its hash")));
        }
        seen.insert(n);
    }
    let m = m.ok_or_else(|| bad("empty".into()))?;
    match m.files.keys().find(|f| !seen.contains(*f)) {
        Some(f) => Err(bad(format!("{f} is missing"))),
        None => Ok(m),
    }
}

fn restore(file: &Path, force: bool, no_start: bool) -> Result<i32> {
    let e = open()?;
    let work = e.store.tmp("pouch");
    std::fs::create_dir_all(&work)?;
    let r = (|| {
        let m = open_pouch(file, &work)?;
        // Look for conflicts before changing anything.
        let names: Vec<String> = m.containers.iter().map(|c| c.record.name.clone()).collect();
        let mut clash: Vec<String> =
            names.iter().filter(|n| e.find(n).is_ok_and(|c| c.name == **n)).map(|n| format!("container {n}")).collect();
        clash.extend(m.volumes.keys().filter(|v| e.volumes.get(v).is_ok()).map(|v| format!("volume {v}")));
        if !clash.is_empty() && !force {
            return Err(Error::Conflict(format!(
                "already here: {}. Use --force to replace them (their current data is lost)",
                clash.join(", ")
            )));
        }
        for f in &m.host_folders {
            if !Path::new(f).exists() {
                term::warn(tr!("The folder {} does not exist on this machine", f));
            }
        }
        for n in &names {
            if let Ok(c) = e.find(n) {
                e.remove(&c.id, true, false)?;
            }
        }
        if work.join("images.tar").exists() {
            kanguro_image::archive::load(&e.store, File::open(work.join("images.tar"))?, &term::TermProgress::new())?;
        }
        for (v, (labels, opts)) in &m.volumes {
            if e.volumes.get(v).is_ok() {
                e.remove_volume(v, true)?;
            }
            e.volumes.create(v, "", opts.clone(), labels.clone())?;
            extract(
                File::open(work.join(format!("volume-{v}.tar.zst")))?,
                &e.volumes.data(v),
                &ExtractOpts { whiteouts: Whiteouts::Keep, chown: true, allow_devices: false, owner: None },
            )?;
        }
        for n in &m.networks {
            if e.nets.get(&n.name).is_err() {
                let mk = |ipam| CreateNetwork {
                    name: n.name.clone(),
                    driver: n.driver.clone(),
                    enable_ipv6: n.enable_ipv6,
                    internal: n.internal,
                    attachable: n.attachable,
                    ipam,
                    options: n.options.clone(),
                    labels: n.labels.clone(),
                };
                if e.nets.create(mk(n.ipam.clone())).is_err() {
                    // The address range may be taken here: any other will do.
                    e.nets.create(mk(Default::default()))?;
                }
            }
        }
        let mut ids: BTreeMap<String, String> = BTreeMap::new();
        let mut list: Vec<&Saved> = m.containers.iter().collect();
        list.sort_by_key(|s| s.record.net_mode().starts_with("container:"));
        for s in list {
            let c = &s.record;
            crate::images::ensure(&e, &c.config.image, "missing", None)?;
            let mut h = c.host_config.clone();
            for k in [&mut h.network_mode, &mut h.ipc_mode, &mut h.pid_mode] {
                if let Some(n) = k.strip_prefix("container:").and_then(|x| ids.get(x)) {
                    *k = format!("container:{n}");
                }
            }
            h.mounts = h.mounts.map(|l| l.into_iter().filter(|m| m.typ == "tmpfs").collect());
            h.volumes_from = None;
            h.binds = Some(
                c.mounts
                    .iter()
                    .filter(|m| m.typ != "tmpfs")
                    .map(|m| {
                        format!(
                            "{}:{}{}",
                            if m.typ == "volume" { &m.name } else { &m.source },
                            m.destination,
                            if m.rw { "" } else { ":ro" }
                        )
                    })
                    .collect(),
            );
            let nc = NetworkingConfig { endpoints_config: c.networks.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect() };
            let mut cfg = c.config.clone();
            cfg.volumes.clear();
            let id = e.create(Some(&c.name), CreateBody { config: cfg, host_config: h, networking_config: nc })?.id;
            ids.insert(c.id.clone(), id.clone());
            ids.insert(c.name.clone(), id.clone());
            if s.running && !no_start {
                e.start(&id)?;
            }
            term::ok(c.name.clone());
        }
        for f in m.files.keys().filter(|f| f.starts_with("dump-")) {
            term::note(tr!("{} is a logical copy of the database, kept inside the pouch in case you need it", f));
        }
        Ok(0)
    })();
    let _ = std::fs::remove_dir_all(&work);
    r
}

pub fn run(c: Pouch) -> Result<i32> {
    match c {
        Pouch::Save { output, no_images, names } => save(&names, output, no_images),
        Pouch::Restore { force, no_start, file } => restore(&file, force, no_start),
        Pouch::Inspect { file } => {
            let t = std::env::temp_dir().join(format!("kanguro-pouch-{}", random_hex(4)));
            std::fs::create_dir(&t)?;
            let r = open_pouch(&file, &t);
            let _ = std::fs::remove_dir_all(&t);
            let m = r?;
            println!("{} · {}", term::bold(&m.name), m.created);
            for s in &m.containers {
                println!("  {} {} {}", term::brand("•"), s.record.name, term::dim(&s.record.config.image));
            }
            m.volumes.keys().for_each(|v| println!("  volume {v}"));
            m.networks.iter().for_each(|n| println!("  network {}", n.name));
            term::ok(tr!("All {} files match their hashes", m.files.len()));
            Ok(0)
        }
    }
}
