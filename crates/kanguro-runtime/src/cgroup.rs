//! cgroup v2 control: limits changed on a live container, freezing, killing and
//! accounting. v1/hybrid hosts get creation through libcgroups plus basic stats,
//! enough for development machines; limits are only guaranteed on v2.

use crate::types::{Resources, ThrottleDevice};
use kanguro_image::error::Ctx;
use kanguro_image::{Error, Result};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ROOT: &str = "/sys/fs/cgroup";

pub fn is_v2() -> bool {
    Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
}

/// Path of a container inside the hierarchy, e.g. `/kanguro/<id>`.
pub fn path_for(id: &str, parent: &str, rootless: bool) -> String {
    let base = match parent.trim_matches('/') {
        "" => "kanguro".to_string(),
        p => p.split('/').filter(|c| !c.is_empty() && *c != ".." && *c != ".").collect::<Vec<_>>().join("/"),
    };
    let prefix = if rootless { delegated().unwrap_or_default() } else { String::new() };
    format!("{prefix}/{base}/{id}")
}
/// In rootless mode, the systemd-delegated cgroup we were started in.
pub fn delegated() -> Option<String> {
    std::env::var("KANGURO_CGROUP").ok().filter(|p| p.starts_with('/') && !p.contains(".."))
}
fn abs(path: &str) -> PathBuf {
    Path::new(ROOT).join(path.trim_start_matches('/'))
}
/// Directory of `path` for one controller (`memory`, `cpu`...).
fn dir(path: &str, v1_ctrl: &str) -> PathBuf {
    if is_v2() { abs(path) } else { Path::new(ROOT).join(v1_ctrl).join(path.trim_start_matches('/')) }
}
fn write(p: PathBuf, v: impl std::fmt::Display) -> Result<()> {
    fs::write(&p, v.to_string()).map_err(|e| {
        let f = p.file_name().unwrap_or_default().to_string_lossy();
        Error::Other(format!("cannot set {f} to {v}: {e}"))
    })
}

/// Move the calling process out of the caller's (systemd service) cgroup so it
/// is not killed with it.
pub fn escape_service(rootless: bool) {
    if !is_v2() {
        return;
    }
    let d = abs(&path_for("_shims", "", rootless));
    if fs::create_dir_all(&d).is_ok()
        && let Err(e) = fs::write(d.join("cgroup.procs"), "0")
    {
        tracing::debug!("staying in the current cgroup: {e}");
    }
}

/// cgroup v1 shares (2..262144) to v2 weight (1..10000), as runc does.
pub fn shares_to_weight(shares: i64) -> i64 {
    if shares == 0 { 0 } else { 1 + ((shares.clamp(2, 262_144) - 2) * 9999) / 262_142 }
}

fn devnum(p: &str) -> Option<(u64, u64)> {
    let m = fs::metadata(p).ok()?;
    let t = m.file_type();
    (t.is_block_device() || t.is_char_device()).then(|| (nix::sys::stat::major(m.rdev()), nix::sys::stat::minor(m.rdev())))
}

/// Total memory+swap limit the way Docker computes it.
pub fn effective_swap(r: &Resources) -> Option<i64> {
    match (r.memory, r.memory_swap) {
        (m, 0) if m > 0 => Some(m.saturating_mul(2)),
        (_, 0) => None,
        (_, s) => Some(s),
    }
}

/// `linux.resources` of the OCI spec.
pub fn to_oci(r: &Resources, warnings: &mut Vec<String>) -> Value {
    let mut mem = json!({});
    if r.memory > 0 {
        mem["limit"] = json!(r.memory);
    }
    if r.memory_reservation > 0 {
        mem["reservation"] = json!(r.memory_reservation);
    }
    if let Some(s) = effective_swap(r).filter(|_| r.memory > 0) {
        if swap_supported() {
            mem["swap"] = json!(s);
        } else if s != -1 && r.memory_swap != 0 {
            warnings.push("the kernel does not support swap limits; the memory limit applies without swap".into());
        }
    }
    if let Some(s) = r.memory_swappiness.filter(|s| *s >= 0) {
        if is_v2() {
            warnings.push("memory swappiness is not available on cgroup v2 and was ignored".into());
        } else {
            mem["swappiness"] = json!(s);
        }
    }
    if r.oom_kill_disable == Some(true) {
        if is_v2() {
            warnings.push("OomKillDisable is not available on cgroup v2 and was ignored".into());
        } else {
            mem["disableOOMKiller"] = json!(true);
        }
    }
    let mut cpu = json!({});
    if r.cpu_shares > 0 {
        cpu["shares"] = json!(r.cpu_shares);
    }
    if r.nano_cpus > 0 {
        cpu["period"] = json!(100_000);
        cpu["quota"] = json!(r.nano_cpus / 10_000);
    } else {
        if r.cpu_quota != 0 {
            cpu["quota"] = json!(r.cpu_quota);
        }
        if r.cpu_period > 0 {
            cpu["period"] = json!(r.cpu_period);
        }
    }
    if !r.cpuset_cpus.is_empty() {
        cpu["cpus"] = json!(r.cpuset_cpus);
    }
    if !r.cpuset_mems.is_empty() {
        cpu["mems"] = json!(r.cpuset_mems);
    }
    let mut out = json!({"memory": mem, "cpu": cpu});
    if let Some(p) = r.pids_limit.filter(|p| *p != 0) {
        out["pids"] = json!({"limit": p});
    }
    let mut bio = json!({});
    if r.blkio_weight > 0 {
        if io_weight_supported() {
            bio["weight"] = json!(r.blkio_weight);
        } else {
            warnings.push("the kernel does not support block I/O weight; BlkioWeight was ignored".into());
        }
    }
    let thr = |l: &[ThrottleDevice]| -> Vec<Value> {
        l.iter().filter_map(|t| devnum(&t.path).map(|(a, b)| json!({"major": a, "minor": b, "rate": t.rate}))).collect()
    };
    for (k, l) in [
        ("throttleReadBpsDevice", &r.blkio_device_read_bps),
        ("throttleWriteBpsDevice", &r.blkio_device_write_bps),
        ("throttleReadIOPSDevice", &r.blkio_device_read_iops),
        ("throttleWriteIOPSDevice", &r.blkio_device_write_iops),
    ] {
        let v = thr(l);
        if !v.is_empty() {
            bio[k] = json!(v);
        }
    }
    if bio.as_object().is_some_and(|o| !o.is_empty()) {
        out["blockIO"] = bio;
    }
    out
}
fn probe(file: &str) -> bool {
    // Knobs only exist below the root; systemd slices are always there.
    ["system.slice", "init.scope", "user.slice", "kanguro"].iter().any(|d| Path::new(ROOT).join(d).join(file).exists())
}
pub fn swap_supported() -> bool {
    if is_v2() { probe("memory.swap.max") } else { Path::new("/sys/fs/cgroup/memory/memory.memsw.limit_in_bytes").exists() }
}
pub fn io_weight_supported() -> bool {
    if is_v2() { probe("io.weight") || probe("io.bfq.weight") } else { Path::new("/sys/fs/cgroup/blkio/blkio.weight").exists() }
}

/// Change limits of a running container. Fields left at zero are untouched.
pub fn update(path: &str, r: &Resources) -> Result<()> {
    if !is_v2() {
        return Err(Error::Unsupported("changing limits on a running container needs cgroup v2 on this host".into()));
    }
    let d = abs(path);
    if r.memory_reservation != 0 {
        write(d.join("memory.low"), max_or(r.memory_reservation))?;
    }
    if r.memory != 0 || r.memory_swap != 0 {
        let cur = |f: &str| fs::read_to_string(d.join(f)).ok().and_then(|s| s.trim().parse::<i64>().ok());
        let mem = if r.memory != 0 { r.memory } else { cur("memory.max").unwrap_or(-1) };
        if let Some(total) = effective_swap(r)
            && d.join("memory.swap.max").exists()
        {
            let swap = if total < 0 || mem < 0 { -1 } else { (total - mem).max(0) };
            write(d.join("memory.swap.max"), max_or2(swap))?;
        }
        if r.memory != 0 {
            write(d.join("memory.max"), max_or(r.memory))?;
        }
    }
    let (quota, period) = if r.nano_cpus > 0 { (r.nano_cpus / 10_000, 100_000) } else { (r.cpu_quota, r.cpu_period) };
    if quota != 0 || period != 0 {
        let cur = fs::read_to_string(d.join("cpu.max")).unwrap_or_default();
        let mut it = cur.split_whitespace();
        let (cq, cp) = (it.next().unwrap_or("max").to_string(), it.next().unwrap_or("100000").to_string());
        let q = match quota {
            0 => cq,
            n if n < 0 => "max".into(),
            n => n.to_string(),
        };
        let p = if period > 0 { period.to_string() } else { cp };
        // The kernel refuses a quota below the current burst.
        if let (Ok(q), Ok(b)) = (q.parse::<i64>(), fs::read_to_string(d.join("cpu.max.burst")).unwrap_or_default().trim().parse::<i64>())
            && b > q
        {
            write(d.join("cpu.max.burst"), 0)?;
        }
        write(d.join("cpu.max"), format!("{q} {p}"))?;
    }
    if r.cpu_shares > 0 {
        write(d.join("cpu.weight"), shares_to_weight(r.cpu_shares))?;
    }
    if !r.cpuset_cpus.is_empty() {
        write(d.join("cpuset.cpus"), &r.cpuset_cpus)?;
    }
    if !r.cpuset_mems.is_empty() {
        write(d.join("cpuset.mems"), &r.cpuset_mems)?;
    }
    if let Some(p) = r.pids_limit.filter(|p| *p != 0) {
        write(d.join("pids.max"), max_or(p))?;
    }
    if r.blkio_weight > 0 {
        if d.join("io.bfq.weight").exists() {
            write(d.join("io.bfq.weight"), r.blkio_weight)?;
        } else if d.join("io.weight").exists() {
            write(d.join("io.weight"), 1 + (r.blkio_weight as u64 - 10) * 9999 / 990)?;
        }
    }
    for (k, l) in [
        ("rbps", &r.blkio_device_read_bps),
        ("wbps", &r.blkio_device_write_bps),
        ("riops", &r.blkio_device_read_iops),
        ("wiops", &r.blkio_device_write_iops),
    ] {
        for t in l.iter() {
            let (a, b) = devnum(&t.path).ok_or_else(|| Error::Invalid(format!("{} is not a block device", t.path)))?;
            write(d.join("io.max"), format!("{a}:{b} {k}={}", if t.rate == 0 { "max".into() } else { t.rate.to_string() }))?;
        }
    }
    Ok(())
}
fn max_or(v: i64) -> String {
    if v <= 0 { "max".into() } else { v.to_string() }
}
fn max_or2(v: i64) -> String {
    if v < 0 { "max".into() } else { v.to_string() }
}

pub fn freeze(path: &str, on: bool) -> Result<()> {
    if is_v2() {
        write(abs(path).join("cgroup.freeze"), on as u8)?;
    } else {
        write(dir(path, "freezer").join("freezer.state"), if on { "FROZEN" } else { "THAWED" })?;
    }
    let (file, want) = if is_v2() {
        (abs(path).join("cgroup.events"), if on { "frozen 1" } else { "frozen 0" })
    } else {
        (dir(path, "freezer").join("freezer.state"), if on { "FROZEN" } else { "THAWED" })
    };
    for _ in 0..200 {
        if fs::read_to_string(&file).unwrap_or_default().contains(want) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(Error::Other("the container did not freeze in time".into()))
}

fn tree(d: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(d).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            tree(&e.path(), out);
        }
    }
    out.push(d.to_path_buf());
}
fn all_dirs(path: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if is_v2() {
        tree(&abs(path), &mut v);
    } else {
        for c in fs::read_dir(ROOT).into_iter().flatten().flatten() {
            let d = c.path().join(path.trim_start_matches('/'));
            if d.is_dir() {
                tree(&d, &mut v);
            }
        }
    }
    v
}
pub fn exists(path: &str) -> bool {
    is_v2() && abs(path).is_dir() || dir(path, "pids").is_dir()
}
pub fn pids(path: &str) -> Vec<i32> {
    let mut v: Vec<i32> = all_dirs(path)
        .iter()
        .filter_map(|d| fs::read_to_string(d.join("cgroup.procs")).ok())
        .flat_map(|s| s.lines().filter_map(|l| l.parse().ok()).collect::<Vec<_>>())
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}
/// Kill everything left in the cgroup and remove it.
pub fn destroy(path: &str) -> Result<()> {
    let dirs = all_dirs(path);
    if dirs.is_empty() || !dirs.iter().any(|d| d.exists()) {
        return Ok(());
    }
    for round in 0..100 {
        let left = pids(path);
        if left.is_empty() {
            break;
        }
        if is_v2() && round == 0 && fs::write(abs(path).join("cgroup.kill"), "1").is_ok() {
            // fallthrough to the wait below
        } else {
            for p in left {
                let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(p), nix::sys::signal::SIGKILL);
            }
        }
        std::thread::sleep(Duration::from_millis(5 + round));
    }
    for _ in 0..50 {
        if dirs.iter().filter(|d| d.exists()).all(|d| fs::remove_dir(d).is_ok()) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(Error::Other(format!("could not remove cgroup {path}")))
}

pub fn kv(p: &Path) -> std::collections::BTreeMap<String, u64> {
    fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter_map(|(k, v)| Some((k.to_string(), v.trim().parse().ok()?)))
        .collect()
}
pub fn num(p: &Path) -> Option<u64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}
pub fn oom_kills(path: &str) -> u64 {
    let f = if is_v2() { abs(path).join("memory.events") } else { dir(path, "memory").join("memory.oom_control") };
    kv(&f).get("oom_kill").copied().unwrap_or(0)
}
pub fn stat_dir(path: &str, ctrl: &str) -> PathBuf {
    dir(path, ctrl)
}
/// Prove the hierarchy is usable; the message goes straight to the user.
pub fn check(path: &str) -> Result<()> {
    if is_v2() {
        fs::create_dir_all(abs(path)).ctx("creating the container cgroup")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conversions() {
        assert_eq!(shares_to_weight(1024), 39);
        assert_eq!((shares_to_weight(2), shares_to_weight(262_144)), (1, 10_000));
        let r = Resources { memory: 100, ..Default::default() };
        assert_eq!(effective_swap(&r), Some(200));
        assert_eq!(effective_swap(&Resources { memory: 100, memory_swap: -1, ..Default::default() }), Some(-1));
        assert_eq!(path_for("x", "", false), "/kanguro/x");
        assert_eq!(path_for("x", "/a/../b", false), "/a/b/x");
        let o = to_oci(&Resources { nano_cpus: 1_500_000_000, pids_limit: Some(50), ..Default::default() }, &mut vec![]);
        assert_eq!((o["cpu"]["quota"].as_i64(), o["pids"]["limit"].as_i64()), (Some(150_000), Some(50)));
    }
}
