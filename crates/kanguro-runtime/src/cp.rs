//! Copy files in and out of containers (`cp`, `/archive`).
//!
//! Paths are resolved by the kernel inside the container's root, so links and
//! `..` prepared by a hostile container cannot reach the host.

use crate::types::Container;
use crate::{Engine, Error, Result};
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{clean_abs, open_in_root};
use kanguro_image::layer::{ExtractOpts, TarOpts, Whiteouts, extract, write_tree};
use nix::errno::Errno;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn open(root: &File, p: &Path, shown: &str) -> Result<OwnedFd> {
    open_in_root(root, p, OFlag::O_PATH, Mode::empty()).map_err(|e| match e {
        Errno::ENOENT | Errno::ENOTDIR => Error::NotFound(format!("Could not find the file {shown} in container")),
        e => Error::Other(format!("{shown}: {}", e.desc())),
    })
}
/// Without following a final symlink.
fn open_nofollow(root: &File, p: &Path, shown: &str) -> Result<OwnedFd> {
    open_in_root(root, p, OFlag::O_PATH | OFlag::O_NOFOLLOW, Mode::empty()).map_err(|e| match e {
        Errno::ENOENT | Errno::ENOTDIR => Error::NotFound(format!("Could not find the file {shown} in container")),
        e => Error::Other(format!("{shown}: {}", e.desc())),
    })
}
fn via(fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

impl Engine {
    /// Call `f` with a root directory and the path relative to it. On a stopped
    /// container, volumes are reached directly.
    fn with_path<T>(&self, c: &Container, path: &str, f: impl FnOnce(&File, &Path) -> Result<T>) -> Result<T> {
        let abs = clean_abs(path);
        if !self.state(&c.id).status.is_up()
            && let Some(m) =
                c.mounts.iter().filter(|m| m.typ != "tmpfs" && abs.starts_with(&m.destination)).max_by_key(|m| m.destination.len())
        {
            let rel = abs.strip_prefix(&m.destination).unwrap_or(Path::new("")).to_path_buf();
            let src = Path::new(&m.source);
            if src.is_dir() {
                return f(&File::open(src).ctx(&m.source)?, &rel);
            }
            if rel.as_os_str().is_empty() {
                let dir = File::open(src.parent().unwrap_or(Path::new("/")))?;
                return f(&dir, Path::new(src.file_name().unwrap_or_default()));
            }
        }
        self.with_rootfs(c, |root| f(&File::open(root.join(".")).ctx("container filesystem")?, abs.strip_prefix("/").unwrap_or(&abs)))
    }

    /// Value of the `X-Docker-Container-Path-Stat` header.
    pub fn path_stat(&self, key: &str, path: &str) -> Result<Value> {
        let c = self.find(key)?;
        self.with_path(&c, path, |root, rel| {
            let fd = open_nofollow(root, rel, path)?;
            let st = nix::sys::stat::fstat(&fd)?;
            let kind = st.st_mode & libc::S_IFMT;
            // Go's os.FileMode bits.
            let mut mode = st.st_mode & 0o777;
            mode |= match kind {
                libc::S_IFDIR => 1 << 31,
                libc::S_IFLNK => 1 << 27,
                libc::S_IFIFO => 1 << 25,
                libc::S_IFSOCK => 1 << 24,
                libc::S_IFBLK => 1 << 26,
                libc::S_IFCHR => 1 << 26 | 1 << 21,
                _ => 0,
            };
            for (bit, go) in [(libc::S_ISUID, 1 << 23), (libc::S_ISGID, 1 << 22), (libc::S_ISVTX, 1 << 20)] {
                if st.st_mode & bit != 0 {
                    mode |= go;
                }
            }
            let link = if kind == libc::S_IFLNK {
                let t = nix::fcntl::readlinkat(&fd, "").map(PathBuf::from).unwrap_or_default();
                let base = clean_abs(path);
                clean_abs(if t.is_absolute() { t } else { base.parent().unwrap_or(Path::new("/")).join(t) }).display().to_string()
            } else {
                String::new()
            };
            let name = clean_abs(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
            let t = kanguro_image::time::Time::from_unix(st.st_mtime, st.st_mtime_nsec as u32).unwrap_or_default();
            Ok(json!({"name": name, "size": st.st_size, "mode": mode, "mtime": t.to_string(), "linkTarget": link}))
        })
    }

    /// Tar stream of a file or directory.
    pub fn copy_out(&self, key: &str, path: &str, out: impl Write) -> Result<()> {
        let c = self.find(key)?;
        self.with_path(&c, path, |root, rel| {
            let contents = path.ends_with("/.");
            let slash = path.ends_with('/');
            let fd = if contents || slash { open(root, rel, path)? } else { open_nofollow(root, rel, path)? };
            let name =
                if contents { PathBuf::from(".") } else { clean_abs(path).file_name().map(PathBuf::from).unwrap_or_else(|| ".".into()) };
            let opts = TarOpts { overlay: false, mtime: None, one_fs: false };
            let st = nix::sys::stat::fstat(&fd)?;
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => write_tree(&via(&fd).join("."), &name, &opts, out).map(|_| ()),
                _ => {
                    // Files and links are read through their directory.
                    let parent = open(root, rel.parent().unwrap_or(Path::new("")), path)?;
                    let base = rel.file_name().ok_or_else(|| Error::Invalid("bad path".into()))?;
                    write_tree(&via(&parent).join(base), &name, &opts, out).map(|_| ())
                }
            }
        })
    }

    /// Unpack a tar into an existing directory of the container.
    pub fn copy_in(&self, key: &str, path: &str, src: impl Read, keep_owner: bool) -> Result<()> {
        let c = self.find(key)?;
        self.with_path(&c, path, |root, rel| {
            let fd = open(root, rel, path)?;
            let dir = via(&fd);
            if !fs::metadata(&dir)?.is_dir() {
                return Err(Error::Invalid("extraction point is not a directory".into()));
            }
            // Fail like Docker instead of writing under a read-only mount.
            let probe = dir.join(".");
            if nix::unistd::access(&probe, nix::unistd::AccessFlags::W_OK) == Err(Errno::EROFS) {
                return Err(Error::Forbidden("mounted volume is marked read-only".into()));
            }
            let o = ExtractOpts {
                whiteouts: Whiteouts::Keep,
                chown: true,
                allow_devices: false,
                owner: if keep_owner { None } else { Some((0, 0)) },
            };
            extract(src, &probe, &o).map(|_| ())
        })
    }
}

/// Tar of a local path for `cp` into a container, under `name`.
pub fn pack_local(src: &Path, name: &Path, out: impl Write) -> Result<()> {
    let m = fs::symlink_metadata(src).ctx(src.display())?;
    let _ = m.dev();
    write_tree(src, name, &TarOpts { overlay: false, mtime: None, one_fs: false }, out).map(|_| ())
}
