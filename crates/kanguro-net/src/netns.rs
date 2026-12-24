//! Named network namespaces: a bind mount keeps each one alive independently of
//! any process, so containers can share or outlive it.

use kanguro_image::error::Ctx;
use kanguro_image::{Error, Result};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, setns, unshare};
use std::fs::{self, File};
use std::path::Path;

/// Create a namespace pinned at `path` with loopback up. Reuses a live one.
pub fn create(path: &Path) -> Result<()> {
    if is_netns(path) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    File::create(path)?;
    let p = path.to_path_buf();
    std::thread::spawn(move || -> Result<()> {
        unshare(CloneFlags::CLONE_NEWNET).ctx("creating network namespace")?;
        let me = format!("/proc/self/task/{}/ns/net", nix::unistd::gettid());
        mount(Some(me.as_str()), &p, None::<&str>, MsFlags::MS_BIND, None::<&str>).ctx("pinning network namespace")?;
        crate::netlink::Netlink::new()?.set_up("lo")
    })
    .join()
    .map_err(|_| Error::Other("network namespace thread failed".into()))?
}

pub fn is_netns(path: &Path) -> bool {
    const NSFS_MAGIC: i64 = 0x6e736673;
    nix::sys::statfs::statfs(path).is_ok_and(|s| s.filesystem_type().0 as i64 == NSFS_MAGIC)
}

pub fn remove(path: &Path) {
    let _ = umount2(path, MntFlags::MNT_DETACH);
    let _ = fs::remove_file(path);
}

/// Run `f` on a thread that has entered the namespace at `path`.
pub fn run_in<T: Send + 'static>(path: &Path, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let ns = File::open(path).ctx(format!("opening network namespace {}", path.display()))?;
    std::thread::spawn(move || {
        setns(&ns, CloneFlags::CLONE_NEWNET).ctx("entering network namespace")?;
        f()
    })
    .join()
    .map_err(|_| Error::Other("network namespace thread failed".into()))?
}
