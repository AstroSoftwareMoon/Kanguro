//! Small filesystem helpers: atomic writes, advisory locks and path resolution
//! that cannot escape a root directory.

use crate::error::Ctx;
use crate::{Error, Result};
use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};
use nix::sys::stat::Mode;
use rand::Rng;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rng().fill(&mut b[..]);
    hex::encode(b)
}

/// Current time the way Docker writes it (RFC 3339 with nanoseconds).
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// Write `data` so that a crash leaves either the old or the new file.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic_mode(path, data, 0o644)
}
pub fn write_atomic_mode(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or_else(|| Error::Other("path has no parent".into()))?;
    let tmp = dir.join(format!(".tmp-{}", random_hex(6)));
    let r = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        f.sync_data()?;
        fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r.ctx(format!("writing {}", path.display()))
}
pub fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    write_atomic_mode(path, &serde_json::to_vec(v)?, 0o600)
}
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let b = fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound(format!("{} does not exist", path.display()))
        } else {
            Error::Other(format!("reading {}: {e}", path.display()))
        }
    })?;
    serde_json::from_slice(&b).ctx(path.display())
}

/// Advisory lock released on drop. Works across processes, which is what lets
/// the CLI and the daemon share state without talking to each other.
pub struct FileLock(#[allow(dead_code)] nix::fcntl::Flock<File>);
impl FileLock {
    pub fn exclusive(path: &Path) -> Result<Self> {
        Self::take(path, nix::fcntl::FlockArg::LockExclusive)
    }
    pub fn shared(path: &Path) -> Result<Self> {
        Self::take(path, nix::fcntl::FlockArg::LockShared)
    }
    pub fn try_exclusive(path: &Path) -> Result<Option<Self>> {
        let f = Self::open(path)?;
        match nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockExclusiveNonblock) {
            Ok(l) => Ok(Some(Self(l))),
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(None),
            Err((_, e)) => Err(e.into()),
        }
    }
    fn open(path: &Path) -> Result<File> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        OpenOptions::new().create(true).truncate(false).write(true).open(path).ctx(format!("lock {}", path.display()))
    }
    fn take(path: &Path, how: nix::fcntl::FlockArg) -> Result<Self> {
        let mut f = Self::open(path)?;
        loop {
            match nix::fcntl::Flock::lock(f, how) {
                Ok(l) => return Ok(Self(l)),
                Err((back, nix::errno::Errno::EINTR)) => f = back,
                Err((_, e)) => return Err(e.into()),
            }
        }
    }
}

/// Lexically clean a path: absolute, no `.` or `..`.
pub fn clean_abs(p: impl AsRef<Path>) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.as_ref().components() {
        match c {
            Component::Normal(x) => out.push(x),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

/// Open `path` inside `root` as if `root` were `/`: the kernel resolves every
/// symlink and `..` without ever leaving it, so there is no check/use race.
pub fn open_in_root(root: impl AsFd, path: &Path, flags: OFlag, mode: Mode) -> nix::Result<OwnedFd> {
    let how = OpenHow::new()
        .flags(flags | OFlag::O_CLOEXEC)
        .mode(if flags.intersects(OFlag::O_CREAT | OFlag::O_TMPFILE) { mode } else { Mode::empty() })
        .resolve(ResolveFlag::RESOLVE_IN_ROOT | ResolveFlag::RESOLVE_NO_MAGICLINKS);
    loop {
        // EAGAIN: a rename raced with the lookup of `..`; the kernel asks to retry.
        match openat2(&root, if path.as_os_str().is_empty() { Path::new(".") } else { path }, how) {
            Err(nix::errno::Errno::EAGAIN) => continue,
            r => return r,
        }
    }
}

/// The real path of an open descriptor.
pub fn fd_path(fd: &impl AsRawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// Resolve `path` inside `root` to a host path, following symlinks in scope.
pub fn resolve_in_root(root: &Path, path: &Path) -> Result<PathBuf> {
    let dir = File::open(root).ctx(root.display())?;
    let fd = open_in_root(&dir, path, OFlag::O_PATH, Mode::empty()).map_err(|e| {
        let m = format!("{}: {}", path.display(), e.desc());
        if e == nix::errno::Errno::ENOENT { Error::NotFound(m) } else { Error::Other(m) }
    })?;
    Ok(fs::read_link(fd_path(&fd))?)
}

/// `mkdir -p` inside a root, safe against symlinks that point outside.
pub fn mkdir_all_in_root(root: &Path, path: &Path, mode: u32) -> Result<PathBuf> {
    let dir = File::open(root).ctx(root.display())?;
    let mut cur = PathBuf::from("/");
    for c in clean_abs(path).components() {
        let Component::Normal(name) = c else { continue };
        let next = cur.join(name);
        match open_in_root(&dir, &next, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty()) {
            Ok(_) => {}
            Err(nix::errno::Errno::ENOENT) => {
                let parent = open_in_root(&dir, &cur, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty())?;
                match nix::sys::stat::mkdirat(&parent, name, Mode::from_bits_truncate(mode)) {
                    Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                    Err(e) => return Err(Error::Other(format!("mkdir {}: {}", next.display(), e.desc()))),
                }
            }
            Err(e) => return Err(Error::Other(format!("{}: {}", next.display(), e.desc()))),
        }
        cur = next;
    }
    resolve_in_root(root, &cur)
}

/// Bytes available to unprivileged users on the filesystem holding `path`.
pub fn free_space(path: &Path) -> u64 {
    nix::sys::statvfs::statvfs(path).map(|s| s.blocks_available() as u64 * s.fragment_size() as u64).unwrap_or(u64::MAX)
}

/// Recursive disk usage. Hard links are counted once.
pub fn dir_size(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fn walk(p: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
        let Ok(m) = fs::symlink_metadata(p) else { return 0 };
        if m.nlink() > 1 && !m.is_dir() && !seen.insert((m.dev(), m.ino())) {
            return 0;
        }
        let mut n = if m.is_dir() { 0 } else { m.len() };
        if m.is_dir()
            && let Ok(rd) = fs::read_dir(p)
        {
            n += rd.flatten().map(|e| walk(&e.path(), seen)).sum::<u64>();
        }
        n
    }
    walk(path, &mut Default::default())
}

/// `rm -rf` that also handles directories without write permission.
pub fn remove_tree(p: &Path) -> Result<()> {
    match fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Other(format!("removing {}: {e}", p.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolution_stays_in_root() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(t.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink("../../../../../..", root.join("up")).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("abs")).unwrap();
        // `..` above the root stays at the root
        assert_eq!(resolve_in_root(&root, Path::new("up")).unwrap(), root.canonicalize().unwrap());
        assert!(resolve_in_root(&root, Path::new("abs/passwd")).is_err());
        let made = mkdir_all_in_root(&root, Path::new("/up/a/b"), 0o755).unwrap();
        assert_eq!(made, root.canonicalize().unwrap().join("a/b"));
        assert_eq!(clean_abs("a/../../b/./c"), PathBuf::from("/b/c"));
    }
    #[test]
    fn atomic_write_replaces() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("f");
        write_atomic(&p, b"1").unwrap();
        write_atomic(&p, b"22").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"22");
        assert_eq!(fs::read_dir(t.path()).unwrap().count(), 1);
    }
}
