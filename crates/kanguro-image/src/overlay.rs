//! Union mounts for container root filesystems.

use crate::error::Ctx;
use crate::{Digest, Error, Result, Store};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

/// Mount `layers` (base first) plus a writable `upper` on `target`.
pub fn mount_overlay(store: &Store, layers: &[Digest], upper: &Path, work: &Path, target: &Path) -> Result<()> {
    for d in [upper, work, target] {
        fs::create_dir_all(d).ctx(d.display())?;
    }
    for l in layers {
        if !store.has_layer(l) {
            return Err(Error::NotFound(format!("layer {l} is missing from local storage; pull the image again")));
        }
    }
    // Mount options must fit in one page. Referring to the short links through a
    // directory descriptor keeps each layer at about 28 bytes (127 layers fit).
    let links = File::open(store.root.join("l")).ctx("layer links")?;
    let empty = store.root.join("empty");
    let mut lower: Vec<String> = Vec::with_capacity(layers.len());
    for l in layers.iter().rev() {
        lower.push(format!("/proc/self/fd/{}/{}", links.as_raw_fd(), store.short_link(l)?));
    }
    if lower.is_empty() {
        fs::create_dir_all(&empty)?;
        lower.push(empty.display().to_string());
    }
    let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\").replace(',', "\\,").replace(':', "\\:");
    let mut opts = format!("lowerdir={},upperdir={},workdir={}", lower.join(":"), esc(upper), esc(work));
    if store.rootless {
        opts.push_str(",userxattr");
    }
    match mount(Some("overlay"), target, Some("overlay"), MsFlags::empty(), Some(opts.as_str())) {
        Ok(()) => Ok(()),
        Err(e) => {
            let real: Vec<String> = layers.iter().rev().map(|l| esc(&store.layer_diff(l))).collect();
            let fuse = format!("lowerdir={},upperdir={},workdir={}", real.join(":"), esc(upper), esc(work));
            let ok = Command::new("fuse-overlayfs").arg("-o").arg(fuse).arg(target).output().is_ok_and(|o| o.status.success());
            if ok {
                return Ok(());
            }
            Err(Error::Other(format!(
                "cannot mount the container filesystem: overlayfs: {}. The kernel needs overlayfs support{} and the storage directory {} must not itself be on overlayfs; installing fuse-overlayfs is an alternative",
                e.desc(),
                if store.rootless { " in user namespaces (Linux 5.11 or newer)" } else { "" },
                store.root.display()
            )))
        }
    }
}

pub fn is_mounted(target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(a), Some(Ok(b))) = (fs::metadata(target), target.parent().map(fs::metadata)) else { return false };
    a.dev() != b.dev()
}

/// Unmount, retrying briefly while the last processes let go of it.
pub fn unmount(target: &Path) -> Result<()> {
    for i in 0..20 {
        match umount2(target, MntFlags::UMOUNT_NOFOLLOW) {
            Ok(()) | Err(nix::errno::Errno::EINVAL | nix::errno::Errno::ENOENT) => return Ok(()),
            Err(nix::errno::Errno::EBUSY) if i < 19 => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    umount2(target, MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW).ctx(format!("unmounting {}", target.display()))
}
