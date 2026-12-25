//! Layer tarballs: hardened extraction and deterministic creation.
//!
//! Extraction never trusts the archive. Every parent directory is resolved with
//! `openat2(RESOLVE_IN_ROOT)`, so `../`, absolute paths and symlink tricks end up
//! inside the layer; the final component is always created with `O_NOFOLLOW`
//! semantics relative to that descriptor. Device nodes are skipped and the
//! expanded size is bounded.

use crate::digest::Hashing;
use crate::error::Ctx;
use crate::fsutil::{clean_abs, fd_path, free_space, open_in_root};
use crate::{Digest, Error, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{FchmodatFlags, Mode, SFlag, UtimensatFlags, fchmodat, mkdirat, mknodat, utimensat};
use nix::sys::time::TimeSpec;
use nix::unistd::{Gid, LinkatFlags, Uid, UnlinkatFlags, fchownat, linkat, symlinkat, unlinkat};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const WHITEOUT_PREFIX: &str = ".wh.";
pub const OPAQUE_MARKER: &str = ".wh..wh..opq";

/// Upper bound for one expanded layer. Override with `KANGURO_MAX_LAYER_GIB`.
fn max_layer_bytes() -> u64 {
    std::env::var("KANGURO_MAX_LAYER_GIB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(100) << 30
}
const MAX_ENTRIES: u64 = 5_000_000;

/// How deletions and opaque directories are written on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Whiteouts {
    /// overlayfs format with `trusted.overlay.*` (real root)
    Trusted,
    /// overlayfs format with `user.overlay.*` (rootless)
    User,
    /// apply to the directory itself (flattened root filesystem)
    Apply,
    /// `.wh.` files have no special meaning (`cp`)
    Keep,
}

pub struct ExtractOpts {
    pub whiteouts: Whiteouts,
    /// Apply uid/gid from the archive.
    pub chown: bool,
    /// Restore device nodes (never for images; used by nothing else today).
    pub allow_devices: bool,
    /// Force every entry to this owner (`COPY --chown`, `docker cp`).
    pub owner: Option<(u32, u32)>,
}
impl ExtractOpts {
    pub fn layer(rootless: bool) -> Self {
        Self { whiteouts: if rootless { Whiteouts::User } else { Whiteouts::Trusted }, chown: true, allow_devices: false, owner: None }
    }
    pub fn plain() -> Self {
        Self { whiteouts: Whiteouts::Apply, chown: true, allow_devices: false, owner: None }
    }
}

/// Aborts on decompression bombs and before the disk is completely full.
struct Bounded<R> {
    inner: R,
    left: u64,
    since_check: u64,
    dir: PathBuf,
}
impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.left = self.left.checked_sub(n as u64).ok_or_else(|| {
            io::Error::other(
                "layer expands beyond the allowed size (possible decompression bomb); raise KANGURO_MAX_LAYER_GIB if this is expected",
            )
        })?;
        self.since_check += n as u64;
        if self.since_check > 64 << 20 {
            self.since_check = 0;
            if free_space(&self.dir) < 200 << 20 {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "less than 200 MB left on the storage disk"));
            }
        }
        Ok(n)
    }
}

/// Detects gzip, zstd or plain tar from the magic bytes.
pub fn decompress<'a, R: Read + 'a>(r: R) -> io::Result<Box<dyn Read + 'a>> {
    let mut r = BufReader::with_capacity(256 << 10, r);
    let magic = io::BufRead::fill_buf(&mut r)?;
    if magic.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(flate2::bufread::MultiGzDecoder::new(r)))
    } else if magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
        || (magic.len() >= 4 && magic[1..4] == [0x2a, 0x4d, 0x18] && magic[0] & 0xf0 == 0x50)
    {
        Ok(Box::new(zstd::stream::read::Decoder::with_buffer(r)?))
    } else if magic.starts_with(b"BZh") || magic.starts_with(&[0xfd, b'7', b'z', b'X', b'Z']) {
        Err(io::Error::new(io::ErrorKind::Unsupported, "bzip2 and xz archives are not supported; use gzip, zstd or plain tar"))
    } else {
        Ok(Box::new(r))
    }
}

pub struct Extracted {
    pub diff_id: Digest,
    /// Sum of regular file sizes.
    pub size: u64,
    pub skipped_devices: u64,
}

/// Extract a (possibly compressed) layer into `dest`, returning its diff id.
pub fn extract(src: impl Read, dest: &Path, opts: &ExtractOpts) -> Result<Extracted> {
    let plain = decompress(src)?;
    let mut hashed = Hashing::new(Bounded { inner: plain, left: max_layer_bytes(), since_check: 0, dir: dest.to_path_buf() });
    let (size, skipped_devices) = unpack(&mut hashed, dest, opts)?;
    // Trailing padding is part of the digest.
    io::copy(&mut hashed, &mut io::sink())?;
    let (_, diff_id, _) = hashed.finish();
    Ok(Extracted { diff_id, size, skipped_devices })
}

struct Dirs {
    root: File,
    last: Option<(PathBuf, OwnedFd)>,
}
impl Dirs {
    /// Descriptor of a directory inside the root, creating missing parents.
    fn get(&mut self, p: &Path) -> Result<&OwnedFd> {
        if self.last.as_ref().is_none_or(|(l, _)| l != p) {
            let fd = match open_in_root(&self.root, p, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::ENOENT) => {
                    let (parent, name) = split(p)?;
                    let pfd = self.get(&parent)?.try_clone()?;
                    match mkdirat(&pfd, name, Mode::from_bits_truncate(0o755)) {
                        Ok(()) | Err(Errno::EEXIST) => {}
                        Err(e) => return Err(Error::Other(format!("mkdir {}: {}", p.display(), e.desc()))),
                    }
                    open_in_root(&self.root, p, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty())
                        .ctx(format!("{} is not a directory", p.display()))?
                }
                Err(e) => return Err(Error::Other(format!("{}: {}", p.display(), e.desc()))),
            };
            self.last = Some((p.to_path_buf(), fd));
        }
        Ok(&self.last.as_ref().expect("just set").1)
    }
}
fn split(p: &Path) -> Result<(PathBuf, &OsStr)> {
    match (p.parent(), p.file_name()) {
        (Some(d), Some(n)) => Ok((d.to_path_buf(), n)),
        _ => Err(Error::Invalid(format!("bad path in archive: {}", p.display()))),
    }
}
/// Remove whatever is at `name` (never follows links).
fn remove_at(dir: &OwnedFd, name: &OsStr) -> Result<()> {
    match unlinkat(dir, name, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(Errno::EISDIR | Errno::EPERM) => fs::remove_dir_all(fd_path(dir).join(name)).map_err(Into::into),
        Err(e) => Err(e.into()),
    }
}

fn unpack(r: &mut impl Read, dest: &Path, opts: &ExtractOpts) -> Result<(u64, u64)> {
    let mut dirs = Dirs { root: File::open(dest).ctx(dest.display())?, last: None };
    let mut ar = tar::Archive::new(r);
    // Directory times and read-only modes are applied last, when nothing else
    // will be written inside.
    let mut late: Vec<(PathBuf, u32, TimeSpec)> = Vec::new();
    let (mut total, mut skipped, mut count) = (0u64, 0u64, 0u64);
    for entry in ar.entries()? {
        let mut e = entry.ctx("corrupt layer archive")?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(Error::Invalid("archive has too many entries".into()));
        }
        let raw = PathBuf::from(OsStr::from_bytes(&e.path_bytes()));
        if raw.as_os_str().len() > 4096 || raw.as_os_str().as_bytes().contains(&0) {
            return Err(Error::Invalid("archive entry has an invalid name".into()));
        }
        let path = clean_abs(&raw);
        let h = e.header().clone();
        let kind = h.entry_type();
        let mut mtime = TimeSpec::new(h.mtime().unwrap_or(0) as i64, 0);
        let mut xattrs: Vec<(String, Vec<u8>)> = Vec::new();
        if let Some(px) = e.pax_extensions()? {
            for x in px.flatten() {
                let Ok(k) = x.key() else { continue };
                if k == "mtime" {
                    if let Some(t) = x.value().ok().and_then(parse_pax_time) {
                        mtime = t;
                    }
                } else if let Some(name) = k.strip_prefix("SCHILY.xattr.")
                    // Overlay's own attributes must never come from an archive.
                    && !name.contains("overlay.")
                {
                    xattrs.push((name.to_string(), x.value_bytes().to_vec()));
                }
            }
        }
        let mode = h.mode().unwrap_or(0o644) & 0o7777;
        let (uid, gid) = opts.owner.unwrap_or((e.header().uid().unwrap_or(0) as u32, e.header().gid().unwrap_or(0) as u32));

        if path == Path::new("/") {
            if kind.is_dir() {
                if opts.chown || opts.owner.is_some() {
                    std::os::unix::fs::chown(dest, Some(uid), Some(gid)).ctx("chown /")?;
                }
                late.push((path, mode, mtime));
            }
            continue;
        }
        let (parent, name) = split(&path)?;
        let name = name.to_os_string();
        let dir = dirs.get(&parent)?.try_clone()?;

        if opts.whiteouts != Whiteouts::Keep
            && let Some(rest) = name.as_bytes().strip_prefix(WHITEOUT_PREFIX.as_bytes())
        {
            whiteout(&dir, &name, OsStr::from_bytes(rest), opts.whiteouts)?;
            dirs.last = None;
            continue;
        }
        if !kind.is_dir() {
            remove_at(&dir, &name)?;
        }
        let here = || format!("extracting {}", path.display());
        let mut is_link = false;
        match kind {
            tar::EntryType::Directory => {
                match mkdirat(&dir, name.as_os_str(), Mode::from_bits_truncate(0o700)) {
                    Ok(()) => {}
                    Err(Errno::EEXIST) => {
                        let st = nix::sys::stat::fstatat(&dir, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
                        if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                            remove_at(&dir, &name)?;
                            mkdirat(&dir, name.as_os_str(), Mode::from_bits_truncate(0o700)).ctx(here())?;
                        }
                    }
                    Err(e) => return Err(e).ctx(here()),
                }
                late.push((path.clone(), mode, mtime));
            }
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::GNUSparse => {
                let fd = nix::fcntl::openat(
                    &dir,
                    name.as_os_str(),
                    OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::from_bits_truncate(0o600),
                )
                .ctx(here())?;
                let mut f = File::from(fd);
                total += io::copy(&mut e, &mut f).ctx(here())?;
            }
            tar::EntryType::Symlink => {
                let target = e.link_name_bytes().ok_or_else(|| Error::Invalid(format!("{}: symlink without target", path.display())))?;
                symlinkat(OsStr::from_bytes(&target), &dir, name.as_os_str()).ctx(here())?;
                is_link = true;
            }
            tar::EntryType::Link => {
                let target = e.link_name_bytes().ok_or_else(|| Error::Invalid(format!("{}: hard link without target", path.display())))?;
                let tpath = clean_abs(OsStr::from_bytes(&target));
                let (tp, tn) = split(&tpath)?;
                // Resolve the target's parent in scope, then link without following.
                let tdir = open_in_root(&dirs.root, &tp, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty()).ctx(format!(
                    "{}: hard link target {}",
                    path.display(),
                    tpath.display()
                ))?;
                linkat(&tdir, tn, &dir, name.as_os_str(), LinkatFlags::empty()).ctx(format!(
                    "hard link {} -> {}",
                    path.display(),
                    tpath.display()
                ))?;
                continue; // shares the inode: metadata already set
            }
            tar::EntryType::Fifo => {
                mknodat(&dir, name.as_os_str(), SFlag::S_IFIFO, Mode::from_bits_truncate(0o600), 0).ctx(here())?;
            }
            tar::EntryType::Block | tar::EntryType::Char if opts.allow_devices => {
                let dev = nix::sys::stat::makedev(h.device_major()?.unwrap_or(0) as u64, h.device_minor()?.unwrap_or(0) as u64);
                let t = if kind == tar::EntryType::Block { SFlag::S_IFBLK } else { SFlag::S_IFCHR };
                mknodat(&dir, name.as_os_str(), t, Mode::from_bits_truncate(0o600), dev).ctx(here())?;
            }
            tar::EntryType::Block | tar::EntryType::Char => {
                skipped += 1;
                // Usual in /dev, which the container gets new anyway.
                if path.starts_with("dev") || path.starts_with("/dev") {
                    tracing::debug!(path = %path.display(), "device node in image layer skipped");
                } else {
                    tracing::warn!(path = %path.display(), "device node in image layer skipped");
                }
                continue;
            }
            _ => continue,
        }
        if opts.chown || opts.owner.is_some() {
            fchownat(&dir, name.as_os_str(), Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)), AtFlags::AT_SYMLINK_NOFOLLOW)
                .ctx(format!("chown {uid}:{gid} {}", path.display()))?;
        }
        if !is_link && !kind.is_dir() {
            // chmod after chown: chown clears setuid bits.
            fchmodat(&dir, name.as_os_str(), Mode::from_bits_truncate(mode), FchmodatFlags::FollowSymlink).ctx(here())?;
        }
        for (k, v) in &xattrs {
            let p = fd_path(&dir).join(&name);
            match xattr::set(&p, k, v) {
                Ok(()) => {}
                // Not every filesystem or user namespace accepts every attribute.
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EPERM | libc::EINVAL)) => {
                    tracing::debug!(path = %path.display(), attr = k, "extended attribute not applied: {e}")
                }
                Err(e) => return Err(e).ctx(here()),
            }
        }
        if !kind.is_dir() {
            utimensat(&dir, name.as_os_str(), &mtime, &mtime, UtimensatFlags::NoFollowSymlink).ctx(here())?;
        }
    }
    for (p, mode, t) in late.iter().rev() {
        let Ok(fd) = open_in_root(&dirs.root, p, OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW, Mode::empty()) else {
            continue; // replaced by a later entry
        };
        nix::sys::stat::fchmod(&fd, Mode::from_bits_truncate(*mode))?;
        nix::sys::stat::futimens(&fd, t, t)?;
    }
    Ok((total, skipped))
}

fn whiteout(dir: &OwnedFd, full: &OsStr, victim: &OsStr, how: Whiteouts) -> Result<()> {
    if full == OPAQUE_MARKER {
        match how {
            Whiteouts::Apply => {
                for e in fs::read_dir(fd_path(dir))? {
                    remove_at(dir, &e?.file_name())?;
                }
            }
            _ => set_opaque(&fd_path(dir), how)?,
        }
        return Ok(());
    }
    if victim.is_empty() || victim == "." || victim == ".." {
        return Err(Error::Invalid("bad whiteout entry in layer".into()));
    }
    if victim.as_bytes().starts_with(b".wh.") {
        return Ok(()); // aufs metadata
    }
    remove_at(dir, victim)?;
    if how != Whiteouts::Apply {
        mknodat(dir, victim, SFlag::S_IFCHR, Mode::empty(), 0).ctx("creating whiteout")?;
    }
    Ok(())
}
pub fn set_opaque(dir: &Path, how: Whiteouts) -> Result<()> {
    let name = if how == Whiteouts::User { "user.overlay.opaque" } else { "trusted.overlay.opaque" };
    // `dir` may be a /proc/self/fd link, and a plain `set` would act on the link itself.
    xattr::set_deref(dir, name, b"y").ctx("marking directory opaque")
}
pub fn is_opaque(dir: &Path) -> bool {
    ["trusted.overlay.opaque", "user.overlay.opaque"].iter().any(|n| matches!(xattr::get(dir, n), Ok(Some(v)) if v == b"y"))
}
pub fn is_whiteout(m: &fs::Metadata) -> bool {
    m.file_type().is_char_device() && m.rdev() == 0
}

fn parse_pax_time(s: &str) -> Option<TimeSpec> {
    let (sec, frac) = s.split_once('.').unwrap_or((s, ""));
    let sec: i64 = sec.parse().ok()?;
    let mut n: String = frac.chars().take(9).collect();
    while n.len() < 9 {
        n.push('0');
    }
    Some(TimeSpec::new(sec, n.parse().ok()?))
}

// ---------------------------------------------------------------------------
// Creation
// ---------------------------------------------------------------------------

pub struct TarOpts {
    /// Translate overlayfs whiteouts to `.wh.` entries.
    pub overlay: bool,
    /// Clamp every timestamp (reproducible builds).
    pub mtime: Option<i64>,
    /// Do not descend into other filesystems.
    pub one_fs: bool,
}

/// Write `root` as a deterministic tar stream (sorted names, no atime/ctime).
/// Entries are stored under `prefix`. Running it twice on an unchanged tree gives
/// the same bytes, which is why built layers need no separate blob on disk.
pub fn write_tree<W: Write>(root: &Path, prefix: &Path, opts: &TarOpts, out: W) -> Result<W> {
    let mut b = tar::Builder::new(out);
    b.follow_symlinks(false);
    let mut links = HashMap::new();
    let m = fs::symlink_metadata(root).ctx(root.display())?;
    let dev = m.dev();
    append(&mut b, root, prefix, &m, opts, dev, &mut links)?;
    Ok(b.into_inner()?)
}

fn append<W: Write>(
    b: &mut tar::Builder<W>,
    src: &Path,
    name: &Path,
    m: &fs::Metadata,
    opts: &TarOpts,
    dev: u64,
    links: &mut HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
    if opts.overlay && is_whiteout(m) {
        let wh = name.with_file_name(format!("{WHITEOUT_PREFIX}{}", name.file_name().unwrap_or_default().to_string_lossy()));
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(0);
        h.set_size(0);
        b.append_data(&mut h, wh, io::empty())?;
        return Ok(());
    }
    let ft = m.file_type();
    let mut pax: Vec<(String, Vec<u8>)> = Vec::new();
    if !ft.is_symlink()
        && let Ok(list) = xattr::list(src)
    {
        let mut names: Vec<_> = list.filter_map(|n| n.into_string().ok()).collect();
        names.sort();
        for n in names {
            if n.contains("overlay.") || !(n.starts_with("security.capability") || n.starts_with("user.")) {
                continue;
            }
            if let Ok(Some(v)) = xattr::get(src, &n) {
                pax.push((format!("SCHILY.xattr.{n}"), v));
            }
        }
    }
    let mut h = tar::Header::new_gnu();
    h.set_mode(m.permissions().mode() & 0o7777);
    h.set_uid(m.uid() as u64);
    h.set_gid(m.gid() as u64);
    h.set_mtime(opts.mtime.unwrap_or_else(|| m.mtime()).max(0) as u64);
    h.set_size(0);
    if ft.is_socket() {
        return Ok(()); // sockets cannot be archived
    }
    if !pax.is_empty() {
        b.append_pax_extensions(pax.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
    }
    if ft.is_dir() {
        let is_top = name.as_os_str().is_empty() || name == Path::new(".");
        h.set_entry_type(tar::EntryType::Directory);
        let n = if is_top { PathBuf::from("./") } else { PathBuf::from(format!("{}/", name.display())) };
        b.append_data(&mut h, n, io::empty())?;
        if opts.overlay && is_opaque(src) {
            let mut wh = tar::Header::new_ustar();
            wh.set_entry_type(tar::EntryType::Regular);
            wh.set_size(0);
            wh.set_mode(0);
            b.append_data(&mut wh, name.join(OPAQUE_MARKER), io::empty())?;
        }
        if opts.one_fs && m.dev() != dev {
            return Ok(());
        }
        let mut names: Vec<_> = fs::read_dir(src).ctx(src.display())?.flatten().map(|e| e.file_name()).collect();
        names.sort();
        for n in names {
            let p = src.join(&n);
            let Ok(cm) = fs::symlink_metadata(&p) else { continue };
            let child = if is_top { PathBuf::from(&n) } else { name.join(&n) };
            append(b, &p, &child, &cm, opts, dev, links)?;
        }
        return Ok(());
    }
    if m.nlink() > 1 {
        if let Some(first) = links.get(&(m.dev(), m.ino())) {
            h.set_entry_type(tar::EntryType::Link);
            b.append_link(&mut h, name, first)?;
            return Ok(());
        }
        links.insert((m.dev(), m.ino()), name.to_path_buf());
    }
    if ft.is_symlink() {
        h.set_entry_type(tar::EntryType::Symlink);
        b.append_link(&mut h, name, fs::read_link(src)?)?;
    } else if ft.is_file() {
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(m.len());
        let f = File::open(src).ctx(src.display())?;
        // A file that grows or shrinks while being read must not corrupt the archive.
        b.append_data(&mut h, name, Exact { inner: f, left: m.len() })?;
    } else if ft.is_fifo() {
        h.set_entry_type(tar::EntryType::Fifo);
        b.append_data(&mut h, name, io::empty())?;
    } else {
        h.set_entry_type(if ft.is_block_device() { tar::EntryType::Block } else { tar::EntryType::Char });
        h.set_device_major(nix::sys::stat::major(m.rdev()) as u32)?;
        h.set_device_minor(nix::sys::stat::minor(m.rdev()) as u32)?;
        b.append_data(&mut h, name, io::empty())?;
    }
    Ok(())
}

/// Yields exactly `left` bytes, padding with zeros if the file got shorter.
struct Exact {
    inner: File,
    left: u64,
}
impl Read for Exact {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        if want == 0 {
            return Ok(0);
        }
        let mut n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            buf[..want].fill(0);
            n = want;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Copy a tree preserving owner, mode, times, xattrs and hard links. Uses
/// reflinks when the filesystem supports them (`copy_file_range`/`FICLONE`).
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let mut links = HashMap::new();
    copy_node(src, dst, &mut links)
}
pub fn clone_or_copy(src: &File, dst: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: both descriptors are valid for the duration of the call and
    // FICLONE takes a plain fd as its argument.
    if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } == 0 {
        return Ok(());
    }
    let (mut s, mut d) = (src, dst);
    io::copy(&mut s, &mut d).map(|_| ())
}
/// Apply owner, mode, times and xattrs of `m`/`src` to `dst`.
pub fn copy_meta(src: &Path, dst: &Path, m: &fs::Metadata) -> Result<()> {
    std::os::unix::fs::lchown(dst, Some(m.uid()), Some(m.gid())).ctx(dst.display())?;
    if !m.file_type().is_symlink() {
        fs::set_permissions(dst, fs::Permissions::from_mode(m.permissions().mode() & 0o7777))?;
        if let Ok(l) = xattr::list(src) {
            for n in l {
                if let Ok(Some(v)) = xattr::get(src, &n) {
                    let _ = xattr::set(dst, &n, &v);
                }
            }
        }
    }
    let at = TimeSpec::new(m.atime(), m.atime_nsec());
    let mt = TimeSpec::new(m.mtime(), m.mtime_nsec());
    utimensat(nix::fcntl::AT_FDCWD, dst, &at, &mt, UtimensatFlags::NoFollowSymlink)?;
    Ok(())
}
fn copy_node(src: &Path, dst: &Path, links: &mut HashMap<(u64, u64), PathBuf>) -> Result<()> {
    let m = fs::symlink_metadata(src).ctx(src.display())?;
    let ft = m.file_type();
    if ft.is_dir() {
        if !dst.is_dir() {
            fs::create_dir(dst).ctx(dst.display())?;
        }
        for e in fs::read_dir(src).ctx(src.display())? {
            let e = e?;
            copy_node(&e.path(), &dst.join(e.file_name()), links)?;
        }
        return copy_meta(src, dst, &m);
    }
    if m.nlink() > 1 {
        if let Some(first) = links.get(&(m.dev(), m.ino())) {
            fs::hard_link(first, dst).ctx(dst.display())?;
            return Ok(());
        }
        links.insert((m.dev(), m.ino()), dst.to_path_buf());
    }
    if ft.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst).ctx(dst.display())?;
    } else if ft.is_file() {
        let d = File::create_new(dst).ctx(dst.display())?;
        clone_or_copy(&File::open(src).ctx(src.display())?, &d).ctx(dst.display())?;
    } else if ft.is_socket() {
        return Ok(());
    } else {
        let t = SFlag::from_bits_truncate(m.mode()) & SFlag::S_IFMT;
        mknodat(nix::fcntl::AT_FDCWD.as_fd(), dst, t, Mode::from_bits_truncate(0o600), m.rdev()).ctx(dst.display())?;
    }
    copy_meta(src, dst, &m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tarball(f: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        f(&mut b);
        b.into_inner().unwrap()
    }
    /// Header with an unchecked name (the tar crate refuses `..`).
    fn raw(b: &mut tar::Builder<Vec<u8>>, name: &str, kind: tar::EntryType, link: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        h.set_mode(if kind == tar::EntryType::Directory { 0o755 } else { 0o644 });
        h.set_uid(nix::unistd::getuid().as_raw() as u64);
        h.set_gid(nix::unistd::getgid().as_raw() as u64);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    fn opts() -> ExtractOpts {
        ExtractOpts { whiteouts: Whiteouts::Apply, chown: false, allow_devices: false, owner: None }
    }

    #[test]
    fn traversal_and_link_attacks_stay_inside() {
        use tar::EntryType as T;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("r");
        fs::create_dir(&root).unwrap();
        fs::write(t.path().join("victim"), "safe").unwrap();
        let outside = t.path().display().to_string();
        let data = tarball(|b| {
            raw(b, "../victim", T::Regular, "", b"pwn1");
            raw(b, "/abs", T::Regular, "", b"abs");
            raw(b, "esc", T::Symlink, "..", b"");
            raw(b, "esc/victim", T::Regular, "", b"pwn2");
            raw(b, "out", T::Symlink, &outside, b"");
            raw(b, "out/victim", T::Regular, "", b"pwn3");
            // write through a symlink that is the final component
            raw(b, "f", T::Symlink, "../victim", b"");
            raw(b, "f", T::Regular, "", b"pwn4");
        });
        let _ = extract(&data[..], &root, &opts());
        assert_eq!(fs::read_to_string(t.path().join("victim")).unwrap(), "safe");
        assert_eq!(fs::read_to_string(root.join("abs")).unwrap(), "abs");
        let hl = tarball(|b| raw(b, "hl", T::Link, "../victim2", b""));
        fs::write(t.path().join("victim2"), "x").unwrap();
        assert!(extract(&hl[..], &root, &opts()).is_err());
    }

    #[test]
    fn devices_are_skipped() {
        let t = tempfile::tempdir().unwrap();
        let data = tarball(|b| raw(b, "sda", tar::EntryType::Block, "", b""));
        let r = extract(&data[..], t.path(), &opts()).unwrap();
        assert_eq!(r.skipped_devices, 1);
        assert!(!t.path().join("sda").exists());
    }

    #[test]
    fn whiteouts_delete_when_applied() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("d")).unwrap();
        fs::write(t.path().join("d/a"), "").unwrap();
        fs::write(t.path().join("b"), "").unwrap();
        let data = tarball(|b| {
            raw(b, "d/.wh..wh..opq", tar::EntryType::Regular, "", b"");
            raw(b, "d/new", tar::EntryType::Regular, "", b"1");
            raw(b, ".wh.b", tar::EntryType::Regular, "", b"");
        });
        extract(&data[..], t.path(), &opts()).unwrap();
        assert!(!t.path().join("d/a").exists() && !t.path().join("b").exists() && t.path().join("d/new").exists());
    }
    #[test]
    fn opaque_directories_are_marked_for_overlayfs() {
        let t = tempfile::tempdir().unwrap();
        let ar = tarball(|b| {
            raw(b, "d", tar::EntryType::Directory, "", b"");
            raw(b, "d/.wh..wh..opq", tar::EntryType::Regular, "", b"");
            raw(b, "d/new", tar::EntryType::Regular, "", b"x");
        });
        extract(&ar[..], t.path(), &ExtractOpts { whiteouts: Whiteouts::User, chown: false, allow_devices: false, owner: None }).unwrap();
        assert!(is_opaque(&t.path().join("d")));
        assert!(t.path().join("d/new").exists() && !t.path().join("d/.wh..wh..opq").exists());
    }

    #[test]
    fn write_tree_is_deterministic_and_roundtrips() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("s");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/x"), "hello").unwrap();
        fs::hard_link(src.join("sub/x"), src.join("y")).unwrap();
        std::os::unix::fs::symlink("sub/x", src.join("l")).unwrap();
        fs::write(src.join("n".repeat(180)), "long").unwrap();
        let o = TarOpts { overlay: true, mtime: None, one_fs: false };
        let a = write_tree(&src, Path::new(""), &o, Vec::new()).unwrap();
        let b = write_tree(&src, Path::new(""), &o, Vec::new()).unwrap();
        assert_eq!(a, b);
        let dst = t.path().join("d");
        fs::create_dir(&dst).unwrap();
        let gz = {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(&a).unwrap();
            e.finish().unwrap()
        };
        let r = extract(&gz[..], &dst, &opts()).unwrap();
        assert_eq!(r.diff_id, Digest::of(&a));
        assert_eq!(fs::read_to_string(dst.join("y")).unwrap(), "hello");
        assert_eq!(fs::metadata(dst.join("y")).unwrap().ino(), fs::metadata(dst.join("sub/x")).unwrap().ino());
        assert!(dst.join("n".repeat(180)).exists());
        copy_tree(&src, &t.path().join("c")).unwrap();
        assert_eq!(write_tree(&t.path().join("c"), Path::new(""), &o, Vec::new()).unwrap(), a);
    }

    #[test]
    fn corrupt_input_is_an_error_not_a_panic() {
        let t = tempfile::tempdir().unwrap();
        for junk in [&b"\x1f\x8b\x08garbage"[..], &[0x28, 0xb5, 0x2f, 0xfd, 1, 2, 3], &[b'x'; 700]] {
            assert!(extract(junk, t.path(), &opts()).is_err());
        }
    }
}
