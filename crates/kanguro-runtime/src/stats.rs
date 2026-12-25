//! Usage counters with Docker's field names and units.

use crate::cgroup::{self, kv, num};
use serde_json::{Map, Value, json};
use std::fs;

/// Host CPU time in nanoseconds, the reference for CPU percentages.
fn system_cpu() -> (u64, usize) {
    let s = fs::read_to_string("/proc/stat").unwrap_or_default();
    let hz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK).ok().flatten().unwrap_or(100) as u64;
    let total: u64 = s.lines().next().unwrap_or("").split_whitespace().skip(1).take(8).filter_map(|v| v.parse::<u64>().ok()).sum();
    let cpus = s.lines().filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit)).count();
    (total * 1_000_000_000 / hz, cpus)
}
fn host_memory() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

fn cpu(path: &str) -> Value {
    let (sys, n) = system_cpu();
    let (total, user, kernel, thr) = if cgroup::is_v2() {
        let s = kv(&cgroup::stat_dir(path, "cpu").join("cpu.stat"));
        let g = |k: &str| s.get(k).copied().unwrap_or(0);
        (
            g("usage_usec") * 1000,
            g("user_usec") * 1000,
            g("system_usec") * 1000,
            (g("nr_periods"), g("nr_throttled"), g("throttled_usec") * 1000),
        )
    } else {
        let d = cgroup::stat_dir(path, "cpuacct");
        let s = kv(&d.join("cpuacct.stat"));
        let t = |k: &str| s.get(k).copied().unwrap_or(0) * 10_000_000;
        (num(&d.join("cpuacct.usage")).unwrap_or(0), t("user"), t("system"), (0, 0, 0))
    };
    json!({
        "cpu_usage": {"total_usage": total, "usage_in_kernelmode": kernel, "usage_in_usermode": user},
        "system_cpu_usage": sys,
        "online_cpus": n,
        "throttling_data": {"periods": thr.0, "throttled_periods": thr.1, "throttled_time": thr.2},
    })
}

fn memory(path: &str) -> Value {
    let d = cgroup::stat_dir(path, "memory");
    let (usage, limit) =
        if cgroup::is_v2() { ("memory.current", "memory.max") } else { ("memory.usage_in_bytes", "memory.limit_in_bytes") };
    let host = host_memory();
    // `memory.max` reads "max" when unlimited: Docker then reports the host's RAM.
    let lim = num(&d.join(limit)).filter(|l| *l < host).unwrap_or(host);
    let stats: Map<String, Value> = kv(&d.join("memory.stat")).into_iter().map(|(k, v)| (k, json!(v))).collect();
    json!({"usage": num(&d.join(usage)).unwrap_or(0), "stats": stats, "limit": lim})
}

fn blkio(path: &str) -> Value {
    let mut v = Vec::new();
    if cgroup::is_v2() {
        for l in fs::read_to_string(cgroup::stat_dir(path, "io").join("io.stat")).unwrap_or_default().lines() {
            let mut w = l.split_whitespace();
            let Some((a, b)) = w.next().and_then(|d| d.split_once(':')) else { continue };
            let (a, b) = (a.parse::<u64>().unwrap_or(0), b.parse::<u64>().unwrap_or(0));
            for f in w {
                match f.split_once('=') {
                    Some(("rbytes", n)) => v.push(json!({"major": a, "minor": b, "op": "read", "value": n.parse::<u64>().unwrap_or(0)})),
                    Some(("wbytes", n)) => v.push(json!({"major": a, "minor": b, "op": "write", "value": n.parse::<u64>().unwrap_or(0)})),
                    _ => {}
                }
            }
        }
    }
    json!({"io_service_bytes_recursive": if v.is_empty() { Value::Null } else { json!(v) }, "io_serviced_recursive": null, "io_queue_recursive": null,
        "io_service_time_recursive": null, "io_wait_time_recursive": null, "io_merged_recursive": null, "io_time_recursive": null, "sectors_recursive": null})
}

/// Per-interface counters as seen from inside the container.
fn networks(pid: i32) -> Value {
    let mut out = Map::new();
    for l in fs::read_to_string(format!("/proc/{pid}/net/dev")).unwrap_or_default().lines().skip(2) {
        let Some((name, rest)) = l.split_once(':') else { continue };
        let n: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        let name = name.trim();
        if name == "lo" || n.len() < 12 {
            continue;
        }
        out.insert(
            name.into(),
            json!({"rx_bytes": n[0], "rx_packets": n[1], "rx_errors": n[2], "rx_dropped": n[3], "tx_bytes": n[8], "tx_packets": n[9], "tx_errors": n[10], "tx_dropped": n[11]}),
        );
    }
    Value::Object(out)
}

pub const ZERO: &str = "0001-01-01T00:00:00Z";

/// One sample. `prev` is the previous one, used for the `pre*` fields.
pub fn sample(id: &str, name: &str, path: &str, pid: i32, own_net: bool, prev: Option<&Value>) -> Value {
    let pids = cgroup::stat_dir(path, "pids");
    let empty = json!({"cpu_usage": {"total_usage": 0, "usage_in_kernelmode": 0, "usage_in_usermode": 0}, "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}});
    let mut v = json!({
        "id": id,
        "name": format!("/{name}"),
        "os_type": "linux",
        "read": kanguro_image::fsutil::now(),
        "preread": prev.map(|p| p["read"].clone()).unwrap_or(json!(ZERO)),
        "pids_stats": {"current": num(&pids.join("pids.current")).unwrap_or(0), "limit": num(&pids.join("pids.max")).unwrap_or(u64::MAX)},
        "num_procs": 0,
        "storage_stats": {},
        "cpu_stats": cpu(path),
        "precpu_stats": prev.map(|p| p["cpu_stats"].clone()).unwrap_or(empty),
        "memory_stats": memory(path),
        "blkio_stats": blkio(path),
    });
    if own_net {
        v["networks"] = networks(pid);
    }
    v
}
/// Sample of a stopped container: everything zero, like Docker.
pub fn stopped(id: &str, name: &str) -> Value {
    let z = json!({"cpu_usage": {"total_usage": 0, "usage_in_kernelmode": 0, "usage_in_usermode": 0}, "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}});
    json!({"id": id, "name": format!("/{name}"), "os_type": "linux", "read": ZERO, "preread": ZERO, "pids_stats": {}, "blkio_stats": {}, "num_procs": 0,
        "storage_stats": {}, "cpu_stats": z, "precpu_stats": z, "memory_stats": {}})
}

/// CPU percentage and memory in use, with the formulas of the Docker CLI.
pub fn summary(v: &Value) -> (f64, u64, u64) {
    let u = |p: &Value| p.as_u64().unwrap_or(0);
    let cd = u(&v["cpu_stats"]["cpu_usage"]["total_usage"]) as f64 - u(&v["precpu_stats"]["cpu_usage"]["total_usage"]) as f64;
    let sd = u(&v["cpu_stats"]["system_cpu_usage"]) as f64 - u(&v["precpu_stats"]["system_cpu_usage"]) as f64;
    let n = u(&v["cpu_stats"]["online_cpus"]).max(1) as f64;
    let pct = if cd > 0.0 && sd > 0.0 { cd / sd * n * 100.0 } else { 0.0 };
    let m = &v["memory_stats"];
    let usage = u(&m["usage"]);
    let cache = m["stats"]["total_inactive_file"].as_u64().or_else(|| m["stats"]["inactive_file"].as_u64()).unwrap_or(0);
    (pct, if cache < usage { usage - cache } else { usage }, u(&m["limit"]))
}
