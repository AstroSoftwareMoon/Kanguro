//! `kanguro doctor` and `kanguro slim`.

use crate::{open, term};
use kanguro_image::Reference;
use kanguro_runtime::{Paths, Result, cgroup, security};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn has(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).chain(["/usr/sbin".into(), "/sbin".into()]).any(|d| d.join(cmd).exists()))
}
fn read(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default().trim().to_string()
}

pub fn run() -> Result<i32> {
    let p = Paths::from_env();
    let mut l: Vec<(&str, Option<bool>, String)> = Vec::new();
    let mut add = |n: &'static str, ok: Option<bool>, m: String| l.push((n, ok, m));
    let rel = read("/proc/sys/kernel/osrelease");
    let mut v = rel.split(['.', '-']).filter_map(|x| x.parse::<u32>().ok());
    let ver = (v.next().unwrap_or(0), v.next().unwrap_or(0));
    let need = if p.rootless { (5, 13) } else { (5, 6) };
    add(
        "Kernel",
        Some(ver >= need),
        format!("{rel}{}", if ver >= need { String::new() } else { format!(" (needs {}.{} or newer)", need.0, need.1) }),
    );
    let wsl = rel.to_lowercase().contains("microsoft");
    if wsl {
        add(
            "WSL2",
            Some(rel.contains("WSL2") || ver >= (5, 10)),
            if rel.contains("WSL2") { "yes".into() } else { "WSL1 cannot run containers: wsl --set-version <distro> 2".into() },
        );
    }
    let v2 = cgroup::is_v2();
    add(
        "cgroup v2",
        Some(v2),
        if v2 {
            read("/sys/fs/cgroup/cgroup.controllers")
        } else if wsl {
            "missing: add `kernelCommandLine = cgroup_no_v1=all` to .wslconfig".into()
        } else {
            "missing: limits will not work. Boot with systemd.unified_cgroup_hierarchy=1".into()
        },
    );
    if p.rootless {
        add(
            "Limits without root",
            Some(cgroup::delegated().is_some()),
            if cgroup::delegated().is_some() {
                "delegated by systemd".into()
            } else {
                "no delegated cgroup: memory and CPU limits are ignored. Log in through a normal session with systemd".into()
            },
        );
        add(
            "pasta",
            Some(has("pasta")),
            if has("pasta") { "installed".into() } else { "missing: containers have no internet. Install the package passt".into() },
        );
        add(
            "newuidmap",
            Some(has("newuidmap")),
            if has("newuidmap") { "installed".into() } else { "missing: install the package uidmap".into() },
        );
    }
    let ov = read("/proc/filesystems").contains("overlay") || Command::new("modprobe").arg("overlay").status().is_ok_and(|s| s.success());
    add(
        "overlayfs",
        Some(ov || has("fuse-overlayfs")),
        if ov { "available".into() } else { "missing in the kernel; fuse-overlayfs is an alternative".into() },
    );
    for (t, why) in
        [("nft", "container networks need it: install nftables"), ("iptables", "needed next to UFW or Docker: install iptables")]
    {
        add(t, Some(has(t)), if has(t) { "installed".into() } else { why.into() });
    }
    add(
        "conntrack",
        Some(has("conntrack")).filter(|x| *x),
        if has("conntrack") { "installed".into() } else { "optional: makes UDP ports recover at once after a restart".into() },
    );
    add(
        "IP forwarding",
        None,
        if read("/proc/sys/net/ipv4/ip_forward") == "1" {
            "on".into()
        } else {
            "off: Kanguro turns it on when a network is created".into()
        },
    );
    add("Seccomp", Some(read("/proc/self/status").contains("Seccomp")), "available".into());
    let aa = security::apparmor_enabled();
    add("AppArmor", Some(aa).filter(|x| *x), if aa { "active".into() } else { "not active: the other protections still apply".into() });
    if read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") == "1" && p.rootless {
        let ok = Path::new("/etc/apparmor.d/kanguro").exists();
        add(
            "User namespaces",
            Some(ok),
            if ok {
                "allowed by Kanguro's AppArmor profile".into()
            } else {
                "restricted by Ubuntu: install the Kanguro package, which includes the profile".into()
            },
        );
    }
    let free = kanguro_image::fsutil::free_space(p.root.parent().unwrap_or(Path::new("/")));
    add("Free space", Some(free > 2 << 30), format!("{} in {}", term::size(free), p.root.display()));
    match open() {
        Ok(e) => {
            add("Data folder", Some(true), e.paths.root.display().to_string());
            let sock = std::os::unix::net::UnixStream::connect(e.paths.api_socket()).is_ok();
            add(
                "Service",
                Some(sock).filter(|x| *x),
                if sock {
                    "running".into()
                } else {
                    "not running: only needed for the API, Pterodactyl and starting containers at boot".into()
                },
            );
            if sock && let Ok(m) = std::fs::metadata(e.paths.api_socket()) {
                use std::os::unix::fs::PermissionsExt;
                let bad = m.permissions().mode() & 0o007 != 0;
                add(
                    "Socket",
                    Some(!bad),
                    if bad { "any user can reach it, which is the same as being root".into() } else { "restricted".into() },
                );
            }
            if !p.rootless {
                let miss = kanguro_net::firewall::is_missing();
                add(
                    "Firewall rules",
                    Some(!miss).filter(|x| *x),
                    if miss { "not loaded yet, or removed by another program: the service restores them".into() } else { "loaded".into() },
                );
            }
        }
        Err(e) => add("Data folder", Some(false), e.to_string()),
    }
    let r = crate::block_on(async {
        let c = kanguro_image::registry::Client::new(None)?;
        c.manifest(&Reference::parse("alpine")?, "latest").await
    });
    add("Docker Hub", Some(r.is_ok()), r.map(|_| "reachable".into()).unwrap_or_else(|e| e.to_string()));
    let bad = l.iter().filter(|x| x.1 == Some(false)).count();
    if term::json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&l.iter().map(|(n, ok, m)| json!({"check": n, "ok": ok, "detail": m})).collect::<Vec<_>>())?
        );
    } else {
        for (n, ok, m) in &l {
            let mark = match ok {
                Some(true) => term::green("✔"),
                Some(false) => term::red("✘"),
                None => term::dim("•"),
            };
            println!("{mark} {:<20} {m}", crate::i18n::t(n));
        }
        println!();
        if bad == 0 { term::ok(tr!("Everything needed is here")) } else { term::warn(tr!("{} problems to fix", bad)) }
    }
    Ok((bad > 0) as i32)
}

/// Folders that are safe to leave out of an image, with the way to do it.
const WASTE: &[(&str, &str)] = &[
    ("var/lib/apt/lists", "end the apt line with `&& rm -rf /var/lib/apt/lists/*`"),
    ("var/cache/apt", "end the apt line with `&& apt-get clean`"),
    ("var/cache/apk", "use `apk add --no-cache`"),
    ("var/cache/dnf", "end the dnf line with `&& dnf clean all`"),
    ("root/.cache/pip", "use `pip install --no-cache-dir`"),
    ("root/.npm", "use `RUN --mount=type=cache,target=/root/.npm npm ci`"),
    ("usr/local/share/.cache", "end the yarn line with `&& yarn cache clean`"),
    ("root/.cargo/registry", "build in one stage and copy only the program to the final one"),
    ("root/go/pkg", "build in one stage and copy only the program to the final one"),
    ("root/.m2", "build in one stage and copy only the .jar to the final one"),
    ("usr/share/doc", "use a -slim base image"),
    ("usr/share/man", "use a -slim base image"),
];

pub fn slim(name: &str) -> Result<i32> {
    use std::os::unix::fs::MetadataExt;
    let e = open()?;
    let i = e.store.resolve(name)?;
    let cfg = e.store.config(&i.id)?;
    let mut by = cfg.history.iter().filter(|h| !h.empty_layer).map(|h| h.created_by.clone().unwrap_or_default());
    // path -> (layer, size): the last writer is what the user sees.
    let mut seen: BTreeMap<PathBuf, (usize, u64)> = BTreeMap::new();
    let mut wasted: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut layers = Vec::new();
    for (n, l) in i.layers.iter().enumerate() {
        let root = e.store.layer_diff(&l.diff_id);
        let mut size = 0;
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            for x in std::fs::read_dir(root.join(&rel)).into_iter().flatten().flatten() {
                let r = rel.join(x.file_name());
                let Ok(m) = std::fs::symlink_metadata(x.path()) else { continue };
                if kanguro_image::layer::is_whiteout(&m) {
                    // Deleted here, but still shipped in the earlier layer.
                    let gone: Vec<PathBuf> =
                        seen.range(r.clone()..).take_while(|(p, _)| p.starts_with(&r)).map(|(p, _)| p.clone()).collect();
                    for g in gone {
                        if let Some((_, s)) = seen.remove(&g) {
                            *wasted.entry(g).or_default() += s;
                        }
                    }
                } else if m.is_dir() {
                    stack.push(r);
                } else if m.is_file() {
                    size += m.size();
                    if let Some((_, s)) = seen.insert(r.clone(), (n, m.size())) {
                        *wasted.entry(r).or_default() += s;
                    }
                }
            }
        }
        layers.push((size, by.next().unwrap_or_default()));
    }
    let total: u64 = layers.iter().map(|l| l.0).sum();
    let waste: u64 = wasted.values().sum();
    let mut dirs: BTreeMap<String, u64> = BTreeMap::new();
    for (p, (_, s)) in &seen {
        let d: Vec<_> = p.components().take(3).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        *dirs.entry(d[..d.len().saturating_sub(1).max(1)].join("/")).or_default() += s;
    }
    let mut dirs: Vec<_> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.1));
    let mut files: Vec<_> = seen.iter().map(|(p, (_, s))| (p.display().to_string(), *s)).collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    let mut tips: Vec<(u64, String)> = Vec::new();
    for (d, tip) in WASTE {
        let n: u64 = seen.range(PathBuf::from(d)..).take_while(|(p, _)| p.starts_with(d)).map(|(_, (_, s))| s).sum();
        if n > 1 << 20 {
            tips.push((n, format!("/{d}: {tip}")));
        }
    }
    if waste > 1 << 20 {
        let top = wasted.iter().max_by_key(|w| w.1).map(|w| w.0.display().to_string()).unwrap_or_default();
        tips.push((waste, format!("files replaced or deleted by a later step still take space (largest: /{top}): create and delete them in the same RUN, or use a second stage")));
    }
    let compilers: u64 = files.iter().filter(|f| ["/cc1", "/cc1plus", "/lto1"].iter().any(|c| f.0.ends_with(c))).map(|f| f.1).sum();
    if compilers > 0 {
        tips.push((compilers, "compilers are only needed to build: use a second stage without them".into()));
    }
    tips.sort_by_key(|t| std::cmp::Reverse(t.0));
    if term::json() {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"image": name, "size": total, "wasted": waste, "layers": layers.iter().map(|(s, b)| json!({"size": s, "created_by": b})).collect::<Vec<_>>(), "largest_files": files.iter().take(20).map(|(p, s)| json!({"path": format!("/{p}"), "size": s})).collect::<Vec<_>>(), "advice": tips.iter().map(|(n, t)| json!({"saves": n, "how": t})).collect::<Vec<_>>()})
            )?
        );
        return Ok(0);
    }
    println!("{} {}\n", term::bold(name), term::brand(&term::size(total)));
    println!("{}", term::bold(&tr!("By step")));
    for (s, b) in &layers {
        let bar = "█".repeat((*s as f64 / total.max(1) as f64 * 24.0).ceil() as usize);
        let b: String =
            b.split_whitespace().collect::<Vec<_>>().join(" ").replace("/bin/sh -c ", "").replace("#(nop) ", "").chars().take(70).collect();
        println!("  {:>9} {:<24} {}", term::size(*s), term::brand(&bar), term::dim(&b));
    }
    println!("\n{}", term::bold(&tr!("By folder")));
    for (d, s) in dirs.iter().take(6) {
        println!("  {:>9} /{d}", term::size(*s));
    }
    println!("\n{}", term::bold(&tr!("Largest files")));
    for (p, s) in files.iter().take(6) {
        println!("  {:>9} /{p}", term::size(*s));
    }
    println!();
    if tips.is_empty() {
        term::ok(tr!("There is nothing obvious to trim"));
    } else {
        println!("{}", term::bold(&tr!("How to shrink it")));
        for (n, t) in tips {
            println!("  {} {:>9}  {t}", term::brand("→"), term::size(n));
        }
    }
    Ok(0)
}
