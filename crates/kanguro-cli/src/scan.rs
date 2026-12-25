//! `kanguro scan` and `kanguro pterodactyl check`. Both only read.

use crate::term;
use kanguro_runtime::{Paths, Result, cgroup};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;

fn out(cmd: &str, args: &[&str]) -> Option<String> {
    Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Listening ports with the program that owns them.
fn ports() -> Vec<(String, String, String)> {
    let t = out("ss", &["-H", "-lntup"]).unwrap_or_default();
    let mut v: Vec<_> = t
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let prog = l.split("((\"").nth(1).and_then(|x| x.split('"').next()).unwrap_or("?");
            Some((w.first()?.to_string(), w.get(4)?.to_string(), prog.to_string()))
        })
        .collect();
    v.sort_by_key(|(p, a, _)| (a.rsplit(':').next().and_then(|n| n.parse::<u16>().ok()).unwrap_or(0), p.clone()));
    v.dedup();
    v
}

const SERVICES: &[(&str, &str)] = &[
    ("nginx", "web server: left as it is; Kanguro only uses the ports you publish"),
    ("apache2", "web server: left as it is"),
    ("php*-fpm", "PHP: left as it is"),
    ("certbot.timer", "certificates: left as they are"),
    ("mariadb", "database on the host: left as it is"),
    ("mysql", "database on the host: left as it is"),
    ("mongod", "database on the host: left as it is"),
    ("redis-server", "database on the host: left as it is"),
    ("postgresql", "database on the host: left as it is"),
    ("wings", "Pterodactyl Wings: `kanguro switch` can move it"),
    ("docker", "Docker: both can run at the same time"),
    ("podman", "Podman: both can run at the same time"),
    ("pm2-*", "Node.js processes: left as they are"),
];

pub fn run() -> Result<i32> {
    let mut risks: Vec<String> = Vec::new();
    let services: Vec<Value> = SERVICES
        .iter()
        .flat_map(|(n, note)| {
            let t = out("systemctl", &["list-units", "--all", "--plain", "--no-legend", &format!("{n}*")]).unwrap_or_default();
            t.lines()
                .filter_map(|l| {
                    let w: Vec<&str> = l.split_whitespace().collect();
                    (w.get(1) == Some(&"loaded") && (w[0].ends_with(".service") || w[0].ends_with(".timer")))
                        .then(|| json!({"unit": w[0], "state": w.get(2), "note": note}))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let p = ports();

    let d = kanguro_migrate::Docker::local();
    let mut docker = Value::Null;
    if let Ok(v) = d.get("/version") {
        let list = d.get("/containers/json?all=1").unwrap_or_default();
        let mut cs = Vec::new();
        let mut projects: BTreeMap<String, usize> = BTreeMap::new();
        for c in list.as_array().into_iter().flatten() {
            if let Some(p) = c["Labels"][kanguro_migrate::switch::project_label()].as_str() {
                *projects.entry(p.into()).or_default() += 1;
            }
            cs.push(
                json!({"name": c["Names"][0].as_str().unwrap_or("").trim_start_matches('/'), "image": c["Image"], "state": c["State"]}),
            );
        }
        let vols = d.get("/volumes").unwrap_or_default()["Volumes"].as_array().map_or(0, Vec::len);
        docker = json!({"version": v["Version"], "containers": cs, "projects": projects, "volumes": vols});
        if let Ok(e) = crate::open()
            && let Ok(pl) = kanguro_migrate::examine(&d, &e, &[], &[])
        {
            for i in &pl.skipped {
                risks.push(format!("{}: {}", i.name, i.blocked.as_deref().unwrap_or("")));
            }
            for (i, n) in pl.groups.iter().flat_map(|g| &g.items).flat_map(|i| i.notes.iter().map(move |n| (i, n))) {
                risks.push(format!("{}: {n}", i.name));
            }
        }
    }
    let ufw = out("ufw", &["status"]).map(|s| s.contains("Status: active"));
    let nft = out("nft", &["list", "tables"])
        .map(|t| t.lines().map(|l| l.trim_start_matches("table ").to_string()).collect::<Vec<_>>())
        .unwrap_or_default();
    let fw = json!({"ufw_active": ufw, "nft_tables": nft, "forward_policy": out("iptables", &["-S", "FORWARD"]).and_then(|t| t.lines().next().map(str::to_string))});
    if ufw == Some(true) {
        risks.push("UFW is active. As with Docker, ports published by containers on 0.0.0.0 are reachable even if UFW does not allow them; publish on 127.0.0.1 what should stay private".into());
    }
    if Path::new("/run/firewalld").exists() {
        risks.push("firewalld is running: add Kanguro's bridges to its trusted zone".into());
    }
    if !cgroup::is_v2() {
        risks.push(
            "this machine uses cgroup v1: memory and CPU limits are not guaranteed. Boot with systemd.unified_cgroup_hierarchy=1".into(),
        );
    }
    for (_, a, prog) in p.iter().filter(|(_, a, prog)| {
        (a.starts_with("0.0.0.0:") || a.starts_with("*:") || a.starts_with("[::]:"))
            && ["mongod", "redis-server", "mysqld", "mariadbd", "postgres"].contains(&prog.as_str())
    }) {
        risks.push(format!("{prog} listens on {a}, reachable from the network. Unrelated to containers, but worth checking"));
    }
    let v = json!({"docker": docker, "services": services, "ports": p.iter().map(|(a, b, c)| json!({"protocol": a, "address": b, "program": c})).collect::<Vec<_>>(), "firewall": fw, "risks": risks});
    if term::json() {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    println!("{} {}\n", term::brand("Kanguro scan"), term::dim(&tr!("read-only: nothing is changed")));
    if let Some(cs) = docker["containers"].as_array() {
        println!("{} {}", term::bold("Docker"), docker["version"].as_str().unwrap_or(""));
        term::table(
            &[&tr!("CONTAINER"), &tr!("IMAGE"), &tr!("STATE")],
            &cs.iter()
                .map(|c| ["name", "image", "state"].iter().map(|k| c[*k].as_str().unwrap_or("").to_string()).collect())
                .collect::<Vec<_>>(),
        );
        println!(
            "{}\n",
            term::dim(&tr!("{} volumes, {} Compose projects", docker["volumes"], docker["projects"].as_object().map_or(0, |p| p.len())))
        );
    }
    if !services.is_empty() {
        println!("{}", term::bold(&tr!("Services on this machine")));
        for s in &services {
            println!(
                "  {:<28} {:<9} {}",
                s["unit"].as_str().unwrap_or(""),
                s["state"].as_str().unwrap_or(""),
                term::dim(&crate::i18n::t(s["note"].as_str().unwrap_or("")))
            );
        }
        println!();
    }
    if !p.is_empty() {
        println!("{}", term::bold(&tr!("Ports in use")));
        for (a, b, c) in &p {
            println!("  {a:<4} {b:<28} {c}");
        }
        println!();
    }
    println!(
        "{}  UFW: {}  nftables: {}\n",
        term::bold(&tr!("Firewall")),
        match ufw {
            Some(true) => tr!("active"),
            Some(false) => tr!("inactive"),
            None => tr!("not installed"),
        },
        if nft.is_empty() { "-".into() } else { nft.join(", ") }
    );
    if risks.is_empty() {
        term::ok(tr!("No conflicts found"));
    } else {
        println!("{}", term::bold(&tr!("Worth knowing")));
        risks.iter().for_each(term::warn);
    }
    if docker.is_object() {
        println!("\n{} {}", term::brand("→"), tr!("See what would move with `kanguro switch --dry-run`"));
    }
    Ok(0)
}

#[derive(clap::Subcommand)]
pub enum Ptero {
    /// Version, socket, network, cgroups, permissions and ports
    Check,
}

pub fn ptero(c: Ptero) -> Result<i32> {
    let Ptero::Check = c;
    let mut l: Vec<(&str, Option<bool>, String)> = Vec::new();
    let p = Paths::from_env();
    // Some(true) good, Some(false) broken, None only a remark.
    let mut add = |n: &'static str, ok: Option<bool>, m: String| l.push((n, ok, m));
    let root = nix::unistd::geteuid().is_root();
    add("User", Some(root), if root { "root".into() } else { "Wings needs the server mode: run this as root".into() });

    let unit = ["wings.service", "pterodactyl-wings.service"]
        .iter()
        .find(|u| out("systemctl", &["show", u, "-p", "LoadState", "--value"]).is_some_and(|s| s.trim() == "loaded"));
    match unit {
        Some(u) => {
            let env = out("systemctl", &["show", u, "-p", "Environment", "--value"]).unwrap_or_default();
            let want = format!("DOCKER_HOST=unix://{}", p.api_socket().display());
            let active = out("systemctl", &["is-active", u]).is_some();
            add("Wings service", Some(active), format!("{u} {}", if active { "active" } else { "is not running: systemctl start wings" }));
            let set = env.split_whitespace().any(|x| x == want);
            add(
                "Wings connection",
                Some(set),
                if set {
                    want
                } else {
                    tr!("{} still uses Docker. `kanguro switch` changes it, or add Environment={} with `systemctl edit {}`", u, want, u)
                },
            );
        }
        None => add("Wings service", None, tr!("no systemd service named wings was found")),
    }
    let ver = out("wings", &["version"]).or_else(|| out("/usr/local/bin/wings", &["version"]));
    add(
        "Wings version",
        ver.as_ref().map(|_| true),
        ver.map(|v| v.lines().next().unwrap_or("").to_string()).unwrap_or_else(|| tr!("the wings binary is not in the PATH")),
    );

    let sock = UnixStream::connect(p.api_socket()).is_ok();
    add(
        "Kanguro socket",
        Some(sock),
        if sock {
            p.api_socket().display().to_string()
        } else {
            tr!("{} does not answer: systemctl start kanguro", p.api_socket().display())
        },
    );
    if let Some(m) = std::fs::metadata(p.api_socket()).ok().map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777) {
        add(
            "Socket permissions",
            Some(m & 0o007 == 0),
            format!("{m:o}{}", if m & 0o007 != 0 { tr!(": any user of this machine has root through it") } else { String::new() }),
        );
    }
    let v2 = cgroup::is_v2();
    add(
        "cgroup v2",
        Some(v2),
        if v2 { tr!("available") } else { tr!("missing: limits will not work. Boot with systemd.unified_cgroup_hierarchy=1") },
    );
    if v2 {
        let c = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
        let miss: Vec<&str> =
            ["cpu", "cpuset", "io", "memory", "pids"].into_iter().filter(|x| !c.split_whitespace().any(|y| y == *x)).collect();
        add("Controllers", Some(miss.is_empty()), if miss.is_empty() { c.trim().into() } else { tr!("missing: {}", miss.join(", ")) });
        let sw = cgroup::swap_supported();
        add(
            "Swap limit",
            Some(sw).filter(|x| *x),
            if sw {
                tr!("available")
            } else {
                tr!("not available: add swapaccount=1 to the kernel command line if your servers use swap limits")
            },
        );
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        let mut k = kernel.trim().split(['.', '-']).filter_map(|x| x.parse::<u32>().ok());
        let burst = (k.next().unwrap_or(0), k.next().unwrap_or(0)) >= (5, 14);
        add(
            "CPU burst",
            Some(burst).filter(|x| *x),
            format!("kernel {}{}", kernel.trim(), if burst { String::new() } else { tr!(": needs 5.14 or newer; Wings works without it") }),
        );
    }
    if root && let Ok(e) = crate::open() {
        match e.nets.get("pterodactyl_nw") {
            Ok(n) => {
                let up = Path::new("/sys/class/net").join(n.bridge_name()).exists();
                add(
                    "Network",
                    Some(up),
                    format!("pterodactyl_nw ({}, {})", n.bridge_name(), n.v4().map(|v| v.0.to_string()).unwrap_or_default()),
                );
            }
            Err(_) => add("Network", None, tr!("pterodactyl_nw does not exist yet: Wings creates it when it starts")),
        }
        let n = e.containers()?.iter().filter(|c| c.config.labels.get("Service").is_some_and(|s| s == "Pterodactyl")).count();
        add("Servers", None, tr!("{} containers", n));
    }
    if let Ok(t) = std::fs::read_to_string("/etc/pterodactyl/config.yml")
        && let Ok(c) = serde_yaml_ng::from_str::<Value>(&t)
    {
        let data = c["system"]["data"].as_str().unwrap_or("/var/lib/pterodactyl/volumes").to_string();
        let ok = Path::new(&data).is_dir();
        add("Server data", Some(ok), if ok { data } else { tr!("{} does not exist", data) });
        let used = ports();
        for (what, port) in [
            ("API port", c["api"]["port"].as_u64().unwrap_or(8080)),
            ("SFTP port", c["system"]["sftp"]["bind_port"].as_u64().unwrap_or(2022)),
        ] {
            let who = used.iter().find(|(pr, a, _)| pr == "tcp" && a.ends_with(&format!(":{port}"))).map(|x| x.2.clone());
            let ok = who.as_deref().is_none_or(|w| w == "wings");
            add(
                if what == "API port" { "API port" } else { "SFTP port" },
                Some(ok),
                match who {
                    None => tr!("{} is free (Wings is not listening)", port),
                    Some(w) if ok => format!("{port} ({w})"),
                    Some(w) => tr!("{} is used by {}", port, w),
                },
            );
        }
    } else {
        add("Wings configuration", None, tr!("/etc/pterodactyl/config.yml not found or not readable"));
    }
    let bad = l.iter().filter(|x| x.1 == Some(false)).count();
    if term::json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&l.iter().map(|(n, ok, m)| json!({"check": n, "ok": ok, "detail": m})).collect::<Vec<_>>())?
        );
        return Ok((bad > 0) as i32);
    }
    for (n, ok, m) in &l {
        let mark = match ok {
            Some(true) => term::green("✔"),
            Some(false) => term::red("✘"),
            None => term::dim("•"),
        };
        println!("{mark} {:<20} {}", crate::i18n::t(n), m);
    }
    println!();
    if bad == 0 {
        term::ok(tr!("Ready for Pterodactyl"))
    } else {
        term::warn(tr!("Problems to fix: {}", bad))
    }
    Ok((bad > 0) as i32)
}
