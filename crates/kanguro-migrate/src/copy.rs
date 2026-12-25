//! Mirror a directory tree: reflinks when possible, otherwise parallel copies,
//! and on a second pass only what changed.

use kanguro_image::error::Ctx;
use kanguro_image::layer::{clone_or_copy, copy_meta};
use kanguro_image::{Error, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default, Debug)]
pub struct Stats {
    pub copied: u64,
    pub bytes: u64,
    pub removed: u64,
    pub same: u64,
}

/// Can files be cloned between these two folders?
pub fn reflinks(src: &Path, dst: &Path) -> bool {
    // Docker's folders are never written to: the devices are compared and the
    // clone is tried inside the destination.
    let b = dst.join(format!(".kanguro-probe-{}", std::process::id()));
    let same_dev = fs::metadata(src).ok().map(|m| m.dev()) == fs::metadata(dst).ok().map(|m| m.dev());
    if !same_dev {
        return false;
    }
    let c = b.with_extension("2");
    let ok = (|| -> std::io::Result<bool> {
        fs::write(&b, vec![1u8; 8192])?;
        let d = File::create(&c)?;
        // SAFETY: two valid descriptors; FICLONE takes the source fd by value.
        Ok(unsafe { libc::ioctl(d.as_raw_fd(), libc::FICLONE, File::open(&b)?.as_raw_fd()) } == 0)
    })()
    .unwrap_or(false);
    let _ = (fs::remove_file(&b), fs::remove_file(&c));
    ok
}

struct Job {
    src: PathBuf,
    dst: PathBuf,
}

/// Make `dst` identical to `src`. A file is skipped only if size, times, owner
/// and mode match and it was not being written around `started` (when an earlier
/// pass read it).
pub fn mirror(src: &Path, dst: &Path, earlier: Option<SystemTime>, progress: &(dyn Fn(u64) + Sync)) -> Result<Stats> {
    let mut st = Stats::default();
    let mut jobs = Vec::new();
    let mut dirs = Vec::new();
    let mut links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut late_links = Vec::new();
    // Two seconds cover the coarsest timestamps in use.
    let safe = earlier.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64 - 2);
    fs::create_dir_all(dst).ctx(dst.display())?;
    plan(src, dst, safe, &mut st, &mut jobs, &mut dirs, &mut links, &mut late_links)?;
    let queue = Mutex::new(jobs.into_iter());
    let (n, bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    let err: Mutex<Option<Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let Some(j) = queue.lock().ok().and_then(|mut q| q.next()) else { return };
                    if err.lock().is_ok_and(|e| e.is_some()) {
                        return;
                    }
                    match copy_file(&j.src, &j.dst) {
                        Ok(b) => {
                            n.fetch_add(1, Ordering::Relaxed);
                            bytes.fetch_add(b, Ordering::Relaxed);
                            progress(b);
                        }
                        // It vanished while Docker was still running: the final
                        // pass, with everything stopped, settles it.
                        Err(_) if earlier.is_none() && !j.src.exists() => {}
                        Err(e) => {
                            if let Ok(mut x) = err.lock() {
                                x.get_or_insert(e);
                            }
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = err.into_inner().ok().flatten() {
        return Err(e);
    }
    for (a, b) in late_links {
        let _ = fs::remove_file(&b);
        fs::hard_link(&a, &b).ctx(b.display())?;
    }
    // Folders last, so writing inside does not change their dates.
    for (a, b) in dirs.into_iter().rev() {
        if let Ok(m) = fs::symlink_metadata(&a) {
            copy_meta(&a, &b, &m)?;
        }
    }
    st.copied = n.into_inner();
    st.bytes = bytes.into_inner();
    Ok(st)
}

fn same(a: &fs::Metadata, b: &fs::Metadata, safe: Option<i64>) -> bool {
    a.len() == b.len()
        && (a.mtime(), a.mtime_nsec()) == (b.mtime(), b.mtime_nsec())
        && a.mode() == b.mode()
        && (a.uid(), a.gid()) == (b.uid(), b.gid())
        && safe.is_some_and(|s| a.mtime() < s && a.ctime() < s)
}

#[allow(clippy::too_many_arguments)]
fn plan(
    src: &Path,
    dst: &Path,
    safe: Option<i64>,
    st: &mut Stats,
    jobs: &mut Vec<Job>,
    dirs: &mut Vec<(PathBuf, PathBuf)>,
    links: &mut HashMap<(u64, u64), PathBuf>,
    late: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    dirs.push((src.into(), dst.into()));
    let mut names = std::collections::HashSet::new();
    for e in fs::read_dir(src).ctx(src.display())? {
        let e = e?;
        let (a, b) = (e.path(), dst.join(e.file_name()));
        names.insert(e.file_name());
        let Ok(m) = fs::symlink_metadata(&a) else { continue };
        let old = fs::symlink_metadata(&b).ok();
        if m.is_dir() {
            if old.as_ref().is_some_and(|o| !o.is_dir()) {
                fs::remove_file(&b)?;
            }
            if !b.is_dir() {
                fs::create_dir(&b).ctx(b.display())?;
            }
            plan(&a, &b, safe, st, jobs, dirs, links, late)?;
            continue;
        }
        if old.as_ref().is_some_and(|o| o.is_dir()) {
            fs::remove_dir_all(&b)?;
        }
        if m.nlink() > 1 {
            if let Some(first) = links.get(&(m.dev(), m.ino())) {
                late.push((first.clone(), b));
                continue;
            }
            links.insert((m.dev(), m.ino()), b.clone());
        }
        if m.file_type().is_socket() {
            continue; // recreated by whoever listens on it
        }
        if m.is_file() && old.as_ref().is_some_and(|o| o.is_file() && same(&m, o, safe)) {
            st.same += 1;
            continue;
        }
        jobs.push(Job { src: a, dst: b });
    }
    for e in fs::read_dir(dst).ctx(dst.display())? {
        let e = e?;
        if !names.contains(&e.file_name()) {
            let p = e.path();
            if e.file_type()?.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) }.ctx(p.display())?;
            st.removed += 1;
        }
    }
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<u64> {
    let m = fs::symlink_metadata(src).ctx(src.display())?;
    let tmp = dst.with_file_name(format!(".kanguro-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = fs::remove_file(&tmp);
    let r = (|| {
        if m.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(src)?, &tmp)?;
        } else if m.is_file() {
            let (s, d) = (File::open(src).ctx(src.display())?, File::create_new(&tmp).ctx(dst.display())?);
            let sparse = m.len() > 1 << 20 && m.blocks() * 512 < m.len() / 10 * 9;
            if sparse { copy_sparse(&s, &d, m.len()) } else { clone_or_copy(&s, &d) }.ctx(dst.display())?;
        } else {
            let t = nix::sys::stat::SFlag::from_bits_truncate(m.mode()) & nix::sys::stat::SFlag::S_IFMT;
            nix::sys::stat::mknod(&tmp, t, nix::sys::stat::Mode::from_bits_truncate(0o600), m.rdev()).ctx(dst.display())?;
        }
        copy_meta(src, &tmp, &m)?;
        fs::rename(&tmp, dst).ctx(dst.display())
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r.map(|()| if m.is_file() { m.len() } else { 0 })
}

/// Keep holes: a 10 GB disk image with 1 GB of data stays at 1 GB.
fn copy_sparse(s: &File, d: &File, len: u64) -> std::io::Result<()> {
    // SAFETY: valid descriptors, FICLONE takes an fd by value.
    if unsafe { libc::ioctl(d.as_raw_fd(), libc::FICLONE, s.as_raw_fd()) } == 0 {
        return Ok(());
    }
    d.set_len(len)?;
    let (mut s2, mut d2) = (s, d);
    let mut off = 0i64;
    while (off as u64) < len {
        // SAFETY: lseek on a valid descriptor.
        let data = unsafe { libc::lseek(s.as_raw_fd(), off, libc::SEEK_DATA) };
        if data < 0 {
            break; // only holes left
        }
        // SAFETY: as above.
        let hole = unsafe { libc::lseek(s.as_raw_fd(), data, libc::SEEK_HOLE) };
        let end = if hole < 0 { len as i64 } else { hole };
        s2.seek(SeekFrom::Start(data as u64))?;
        d2.seek(SeekFrom::Start(data as u64))?;
        std::io::copy(&mut Read::by_ref(&mut s2).take((end - data) as u64), &mut d2)?;
        off = end;
    }
    d2.flush()
}

/// Hash of names, types, owners, modes and contents of a tree.
pub fn tree_hash(root: &Path) -> Result<String> {
    fn go(p: &Path, rel: &str, h: &mut Sha256) -> Result<()> {
        let mut v: Vec<_> = fs::read_dir(p).ctx(p.display())?.flatten().map(|e| e.file_name()).collect();
        v.sort();
        for n in v {
            let f = p.join(&n);
            let m = fs::symlink_metadata(&f)?;
            if m.file_type().is_socket() {
                continue;
            }
            let r = format!("{rel}/{}", n.to_string_lossy());
            h.update(format!("{r}\0{:o} {}:{} ", m.mode(), m.uid(), m.gid()));
            if m.file_type().is_symlink() {
                h.update(fs::read_link(&f)?.as_os_str().as_encoded_bytes());
            } else if m.is_file() {
                let mut x = Sha256::new();
                std::io::copy(&mut File::open(&f)?, &mut x)?;
                h.update(x.finalize());
            } else if m.is_dir() {
                go(&f, &r, h)?;
            }
        }
        Ok(())
    }
    let mut h = Sha256::new();
    go(root, "", &mut h)?;
    Ok(hex::encode(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mirrors_and_updates_only_changes() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        fs::create_dir_all(a.join("d")).unwrap();
        fs::write(a.join("d/x"), "one").unwrap();
        fs::write(a.join("keep"), "same").unwrap();
        fs::hard_link(a.join("keep"), a.join("hl")).unwrap();
        std::os::unix::fs::symlink("d/x", a.join("ln")).unwrap();
        let sp = File::create(a.join("sparse")).unwrap();
        sp.set_len(8 << 20).unwrap();
        (&sp).seek(SeekFrom::Start(5 << 20)).unwrap();
        (&sp).write_all(b"data").unwrap();
        let old = fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000));
        for f in ["d/x", "keep", "sparse"] {
            File::options().write(true).open(a.join(f)).unwrap().set_times(old).unwrap();
        }
        mirror(&a, &b, None, &|_| {}).unwrap();
        assert_eq!(tree_hash(&a).unwrap(), tree_hash(&b).unwrap());
        assert_eq!(fs::metadata(b.join("keep")).unwrap().ino(), fs::metadata(b.join("hl")).unwrap().ino());
        assert!(fs::metadata(b.join("sparse")).unwrap().blocks() < 2048);
        // Never a hard link to the original.
        assert_ne!(fs::metadata(a.join("keep")).unwrap().ino(), fs::metadata(b.join("keep")).unwrap().ino());
        fs::write(a.join("d/x"), "two!").unwrap();
        fs::write(b.join("extra"), "x").unwrap();
        fs::remove_file(a.join("ln")).unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(100);
        let s = mirror(&a, &b, Some(later), &|_| {}).unwrap();
        assert_eq!((s.copied, s.removed), (1, 2), "{s:?}");
        assert_eq!(tree_hash(&a).unwrap(), tree_hash(&b).unwrap());
        // Same size and date but written during the first pass: copied again.
        let s = mirror(&a, &b, Some(UNIX_EPOCH), &|_| {}).unwrap();
        assert!(s.copied >= 3);
    }
}
