//! Default hardening: capabilities, seccomp, masked paths and AppArmor.
//!
//! The seccomp profile is the upstream one from the Moby project
//! (Apache-2.0, <https://github.com/moby/profiles>), stored in `assets/`.

use kanguro_image::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::process::Command;

const DEFAULT_CAPS: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_NET_RAW",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];
const ALL_CAPS: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];
pub const MASKED: &[&str] = &[
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/sys/devices/virtual/powercap",
    "/sys/firmware",
];
pub const READONLY: &[&str] = &["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"];

fn norm_cap(c: &str) -> Result<String> {
    let u = c.to_ascii_uppercase();
    let n = if u.starts_with("CAP_") { u } else { format!("CAP_{u}") };
    if ALL_CAPS.contains(&n.as_str()) { Ok(n) } else { Err(Error::Invalid(format!("invalid capability {c:?}"))) }
}

/// Capabilities this kernel and process can hand out.
fn available() -> BTreeSet<String> {
    let bnd = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("CapBnd:").and_then(|v| u64::from_str_radix(v.trim(), 16).ok())))
        .unwrap_or(u64::MAX);
    ALL_CAPS.iter().enumerate().filter(|(i, _)| bnd & (1 << i) != 0).map(|(_, c)| c.to_string()).collect()
}

pub fn capabilities(add: &[String], drop: &[String], privileged: bool) -> Result<Vec<String>> {
    let is_all = |l: &[String]| l.iter().any(|c| c.eq_ignore_ascii_case("all") || c.eq_ignore_ascii_case("cap_all"));
    let named = |l: &[String]| {
        l.iter()
            .filter(|c| !c.eq_ignore_ascii_case("all") && !c.eq_ignore_ascii_case("cap_all"))
            .map(|c| norm_cap(c))
            .collect::<Result<BTreeSet<_>>>()
    };
    let (add_n, drop_n) = (named(add)?, named(drop)?);
    let avail = available();
    let mut set: BTreeSet<String> = if privileged || is_all(add) {
        avail.clone()
    } else if is_all(drop) {
        BTreeSet::new()
    } else {
        DEFAULT_CAPS.iter().map(|c| c.to_string()).collect()
    };
    if !privileged {
        if !is_all(drop) || is_all(add) {
            set.retain(|c| !drop_n.contains(c));
        }
        set.extend(add_n);
    }
    Ok(ALL_CAPS.iter().map(|c| c.to_string()).filter(|c| set.contains(c) && avail.contains(c)).collect())
}

#[derive(Default, Debug)]
pub struct SecurityOpts {
    pub no_new_privs: bool,
    /// None: default profile. Some(None): unconfined. Some(Some(v)): custom.
    pub seccomp: Option<Option<Value>>,
    pub apparmor: Option<String>,
    pub systempaths_unconfined: bool,
}
pub fn parse_opts(opts: &[String]) -> Result<SecurityOpts> {
    let mut o = SecurityOpts::default();
    for s in opts {
        let (k, v) = s.split_once('=').or_else(|| s.split_once(':')).unwrap_or((s, ""));
        match (k, v) {
            ("no-new-privileges", v) => o.no_new_privs = v != "false",
            ("seccomp", "unconfined") => o.seccomp = Some(None),
            ("seccomp", "builtin" | "") => {}
            // The API carries the profile inline; the CLI reads the file.
            ("seccomp", v) => {
                o.seccomp = Some(Some(
                    serde_json::from_str(v).map_err(|e| Error::Invalid(format!("opening seccomp profile failed: not valid JSON: {e}")))?,
                ))
            }
            ("apparmor", v) => o.apparmor = Some(v.to_string()),
            ("systempaths", "unconfined") => o.systempaths_unconfined = true,
            ("label", _) => {} // SELinux labels: see docs/COMPATIBILITY.md
            _ => return Err(Error::Invalid(format!("invalid --security-opt: {s:?}"))),
        }
    }
    Ok(o)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Filter {
    arches: Option<Vec<String>>,
    caps: Option<Vec<String>>,
    min_kernel: Option<String>,
}
#[derive(Deserialize)]
struct Rule {
    names: Vec<String>,
    action: String,
    #[serde(default)]
    args: Option<Vec<Value>>,
    #[serde(default, rename = "errnoRet")]
    errno_ret: Option<u32>,
    #[serde(default)]
    includes: Option<Filter>,
    #[serde(default)]
    excludes: Option<Filter>,
}

fn kernel_at_least(v: &str) -> bool {
    let num = |s: &str| {
        let mut i = s.split(['.', '-']).map(|x| x.parse::<u32>().unwrap_or(0));
        (i.next().unwrap_or(0), i.next().unwrap_or(0))
    };
    let rel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    num(rel.trim()) >= num(v)
}

/// Resolve a Moby-format profile into the OCI form for these capabilities.
pub fn seccomp(profile: Option<&Value>, caps: &[String]) -> Result<Value> {
    let default;
    let p = match profile {
        Some(p) => p,
        None => {
            default = serde_json::from_str::<Value>(include_str!("../assets/seccomp-default.json"))?;
            &default
        }
    };
    let (go, scmp) = match std::env::consts::ARCH {
        "aarch64" => ("arm64", "SCMP_ARCH_AARCH64"),
        "x86_64" => ("amd64", "SCMP_ARCH_X86_64"),
        a => return Err(Error::Unsupported(format!("no seccomp profile for architecture {a}"))),
    };
    let archs = p["archMap"]
        .as_array()
        .and_then(|m| m.iter().find(|a| a["architecture"] == scmp))
        .map(|a| {
            let mut v = vec![a["architecture"].clone()];
            v.extend(a["subArchitectures"].as_array().cloned().unwrap_or_default());
            json!(v)
        })
        .or_else(|| p.get("architectures").cloned())
        .unwrap_or_else(|| json!([scmp]));
    let mut out = Vec::new();
    for r in p["syscalls"].as_array().into_iter().flatten() {
        let r: Rule = serde_json::from_value(r.clone()).map_err(|e| Error::Invalid(format!("seccomp profile: {e}")))?;
        let i = r.includes.unwrap_or_default();
        let e = r.excludes.unwrap_or_default();
        let has = |l: &Vec<String>| l.iter().any(|c| caps.contains(c));
        let ok = i.arches.as_ref().is_none_or(|a| a.iter().any(|x| x == go))
            && i.caps.as_ref().is_none_or(|c| c.is_empty() || c.iter().all(|c| caps.contains(c)))
            && i.min_kernel.as_ref().is_none_or(|k| k.is_empty() || kernel_at_least(k))
            && !e.arches.as_ref().is_some_and(|a| a.iter().any(|x| x == go))
            && !e.caps.as_ref().is_some_and(has)
            && !e.min_kernel.as_ref().is_some_and(|k| !k.is_empty() && kernel_at_least(k));
        if !ok {
            continue;
        }
        let mut s = json!({"names": r.names, "action": r.action});
        if let Some(a) = r.args.filter(|a| !a.is_empty()) {
            s["args"] = json!(a);
        }
        if let Some(n) = r.errno_ret {
            s["errnoRet"] = json!(n);
        }
        out.push(s);
    }
    let mut v = json!({"defaultAction": p["defaultAction"], "architectures": archs, "syscalls": out});
    if let Some(n) = p.get("defaultErrnoRet").filter(|n| n.is_number()) {
        v["defaultErrnoRet"] = n.clone();
    }
    Ok(v)
}

pub const APPARMOR_PROFILE: &str = "kanguro-default";
const APPARMOR_TEXT: &str = include_str!("../assets/apparmor-default");

pub fn apparmor_enabled() -> bool {
    std::fs::read_to_string("/sys/module/apparmor/parameters/enabled").is_ok_and(|s| s.trim() == "Y")
        && std::path::Path::new("/sys/kernel/security/apparmor").exists()
}
/// Load our profile once per boot. Returns the name to use, or None when
/// AppArmor cannot be used here.
pub fn ensure_apparmor(run: &std::path::Path) -> Option<String> {
    if !apparmor_enabled() {
        return None;
    }
    let loaded = || {
        std::fs::read_to_string("/sys/kernel/security/apparmor/profiles")
            .is_ok_and(|p| p.lines().any(|l| l.starts_with("kanguro-default ")))
    };
    let f = run.join("apparmor-default");
    if !loaded() || std::fs::read_to_string(&f).map_or(true, |t| t != APPARMOR_TEXT) {
        std::fs::write(&f, APPARMOR_TEXT).ok()?;
        let out = Command::new("apparmor_parser").arg("-Kr").arg(&f).output();
        if !out.as_ref().is_ok_and(|o| o.status.success()) {
            tracing::warn!("AppArmor is active but the profile could not be loaded; containers run without it");
            return None;
        }
    }
    Some(APPARMOR_PROFILE.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    #[test]
    fn capability_math_matches_docker() {
        let d = capabilities(&[], &[], false).unwrap();
        assert!(d.contains(&"CAP_CHOWN".into()) && !d.contains(&"CAP_SYS_ADMIN".into()));
        // Wings drops these in lower case and without prefix.
        let w = capabilities(
            &[],
            &s(&[
                "setpcap",
                "mknod",
                "audit_write",
                "net_raw",
                "dac_override",
                "fowner",
                "fsetid",
                "net_bind_service",
                "sys_chroot",
                "setfcap",
            ]),
            false,
        )
        .unwrap();
        assert_eq!(w, s(&["CAP_CHOWN", "CAP_KILL", "CAP_SETGID", "CAP_SETUID"]));
        assert_eq!(capabilities(&s(&["NET_ADMIN"]), &s(&["ALL"]), false).unwrap(), s(&["CAP_NET_ADMIN"]));
        assert!(capabilities(&s(&["ALL"]), &s(&["CHOWN"]), false).unwrap().iter().all(|c| c != "CAP_CHOWN"));
        assert!(capabilities(&s(&["FLY"]), &[], false).is_err());
    }
    #[test]
    fn default_seccomp_blocks_by_capability() {
        let names = |v: &Value| {
            v["syscalls"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["action"] == "SCMP_ACT_ALLOW" && r.get("args").is_none())
                .flat_map(|r| r["names"].as_array().unwrap().clone())
                .map(|n| n.as_str().unwrap().to_string())
                .collect::<BTreeSet<_>>()
        };
        let base = names(&seccomp(None, &capabilities(&[], &[], false).unwrap()).unwrap());
        assert!(base.contains("read") && !base.contains("mount") && !base.contains("kexec_load"));
        assert!(names(&seccomp(None, &s(&["CAP_SYS_ADMIN"])).unwrap()).contains("mount"));
    }
    #[test]
    fn security_opts() {
        let o = parse_opts(&s(&["no-new-privileges", "seccomp=unconfined", "apparmor:unconfined"])).unwrap();
        assert!(o.no_new_privs && o.seccomp == Some(None) && o.apparmor.as_deref() == Some("unconfined"));
        assert!(!parse_opts(&s(&["no-new-privileges:false"])).unwrap().no_new_privs);
        assert!(parse_opts(&s(&["seccomp={bad"])).is_err() && parse_opts(&s(&["wat"])).is_err());
    }
}
