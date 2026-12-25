//! Pterodactyl: Wings itself is not modified. A systemd drop-in points it at
//! Kanguro's socket, and removing that file undoes everything.

use crate::docker::Docker;
use crate::plan::{Plan, Wings};
use crate::switch::{Journal, Phase, Ui, WingsEntry, image, msg, network};
use kanguro_image::{Error, Result};
use kanguro_runtime::Engine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

pub fn drop_in(unit: &str) -> PathBuf {
    PathBuf::from(format!("/etc/systemd/system/{unit}.d/kanguro.conf"))
}
fn systemctl(args: &[&str]) -> Result<()> {
    let o = Command::new("systemctl").args(args).output()?;
    if o.status.success() {
        Ok(())
    } else {
        Err(Error::Other(format!("systemctl {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim())))
    }
}

/// Wings' own API, with the credentials of its configuration file.
pub struct Api {
    base: String,
    token: String,
}
impl Api {
    pub fn from_config(p: &std::path::Path) -> Result<Self> {
        let t = std::fs::read_to_string(p).map_err(|e| Error::NotFound(format!("{}: {e}", p.display())))?;
        let v: Value = serde_yaml_ng::from_str(&t).map_err(|e| Error::Invalid(format!("{}: {e}", p.display())))?;
        let port = v["api"]["port"].as_u64().unwrap_or(8080);
        let host = v["api"]["host"].as_str().filter(|h| !matches!(*h, "0.0.0.0" | "::" | "")).unwrap_or("127.0.0.1").to_string();
        let tls = v["api"]["ssl"]["enabled"] == true;
        let token = v["token"].as_str().unwrap_or("").to_string();
        // `file://` tokens are supported by recent versions.
        let token = match token.strip_prefix("file://") {
            Some(f) => std::fs::read_to_string(f)?.trim().to_string(),
            None => token,
        };
        Ok(Self { base: format!("{}://{host}:{port}", if tls { "https" } else { "http" }), token })
    }
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        // curl is on every server that runs Wings. The token goes through stdin,
        // so it never shows up in the process list.
        use std::io::Write;
        let mut c = Command::new("curl")
            .args(["-sk", "--noproxy", "*", "--max-time", "40", "-K", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let mut conf = format!(
            "url = \"{}{path}\"\nrequest = \"{method}\"\nheader = \"Authorization: Bearer {}\"\nheader = \"Content-Type: application/json\"\nheader = \"Accept: application/json\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            self.base, self.token
        );
        if let Some(b) = body {
            conf.push_str(&format!("data = \"{}\"\n", b.to_string().replace('\\', "\\\\").replace('"', "\\\"")));
        }
        if let Some(mut i) = c.stdin.take() {
            i.write_all(conf.as_bytes())?;
        }
        let o = String::from_utf8_lossy(&c.wait_with_output()?.stdout).into_owned();
        let (b, code) = o.rsplit_once('\n').unwrap_or(("", &o));
        match code.trim() {
            "200" | "202" | "204" => Ok(serde_json::from_str(b).unwrap_or(Value::Null)),
            "000" => Err(Error::Other("Wings does not answer".into())),
            c => Err(Error::Other(format!("Wings answered {c} to {method} {path}"))),
        }
    }
    pub fn state(&self, id: &str) -> Result<String> {
        Ok(self.call("GET", &format!("/api/servers/{id}"), None)?["state"].as_str().unwrap_or("").to_string())
    }
    pub fn servers(&self) -> Result<Vec<(String, String)>> {
        let v = self.call("GET", "/api/servers", None)?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .map(|s| (s["configuration"]["uuid"].as_str().unwrap_or("").to_string(), s["state"].as_str().unwrap_or("").to_string()))
            .collect())
    }
    pub fn power(&self, id: &str, action: &str) -> Result<()> {
        self.call("POST", &format!("/api/servers/{id}/power"), Some(json!({"action": action, "wait_seconds": 30}))).map(|_| ())
    }
    fn wait_ready(&self, secs: u64) -> Result<()> {
        let t0 = Instant::now();
        while self.call("GET", "/api/system", None).is_err() {
            if t0.elapsed() > Duration::from_secs(secs) {
                return Err(Error::Other(format!("Wings did not answer in {secs} s; see `journalctl -u wings`")));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(())
    }
}

/// Stop the servers through Wings, so each one uses its own stop command and
/// saves its world.
fn stop_servers(api: &Api, running: &[String], ui: &dyn Ui) -> Result<()> {
    for s in running {
        api.power(s, "stop")?;
    }
    let t0 = Instant::now();
    for s in running {
        while api.state(s)? != "offline" {
            if t0.elapsed() > Duration::from_secs(120) {
                ui.warn(msg!("server {} did not stop in two minutes; closing it", s));
                api.power(s, "kill")?;
                std::thread::sleep(Duration::from_secs(2));
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    Ok(())
}
/// `patience`: seconds a server may stay stopped after being told to start.
fn start_servers(api: &Api, running: &[String], patience: u64, ui: &dyn Ui) -> Result<()> {
    for s in running {
        if api.state(s).is_ok_and(|x| x == "offline") {
            api.power(s, "start")?;
        }
    }
    let t0 = Instant::now();
    for s in running {
        loop {
            match api.state(s)?.as_str() {
                "running" => break,
                // Big worlds and modpacks take minutes to report ready; being up
                // and starting for a while is good enough.
                "starting" if t0.elapsed() > Duration::from_secs(60) => {
                    ui.info(msg!("server {} is still loading", s));
                    break;
                }
                "offline" if t0.elapsed() > Duration::from_secs(patience.max(45)) => {
                    return Err(Error::Other(format!("server {s} does not start")));
                }
                _ => std::thread::sleep(Duration::from_millis(500)),
            }
            if t0.elapsed() > Duration::from_secs(300 + patience) {
                return Err(Error::Other(format!("server {s} did not start in {} s", 300 + patience)));
            }
        }
    }
    Ok(())
}

pub fn to_kanguro(e: &Engine, d: &Docker, plan: &Plan, j: &mut Journal, w: &Wings, patience: u64, ui: &dyn Ui) -> Result<u64> {
    let api = Api::from_config(&w.config)?;
    let running: Vec<String> =
        if w.active { api.servers()?.into_iter().filter(|(_, s)| s != "offline").map(|x| x.0).collect() } else { vec![] };
    ui.info(msg!("Pterodactyl: {} servers, {} running", w.servers.len(), running.len()));
    // Images first, while everything still runs.
    for s in &w.servers {
        if let Err(x) = image(e, d, s, ui) {
            ui.warn(msg!("image {} will be downloaded again: {}", s.image, x));
        }
    }
    j.wings = Some(WingsEntry { wings: w.clone(), phase: Phase::Moving, running: running.clone(), error: None, finished: None });
    j.save(e)?;
    let t0 = Instant::now();
    if w.active {
        stop_servers(&api, &running, ui)?;
        systemctl(&["stop", &w.unit])?;
    }
    // Anything Wings did not know about.
    for s in &w.servers {
        if d.inspect(&s.id).is_ok_and(|v| v["State"]["Running"] == true) {
            d.stop(&s.id, 30)?;
        }
    }
    if let Ok(n) = plan.networks.get(&w.network).cloned().map_or_else(|| d.get(&format!("/networks/{}", w.network)), Ok) {
        network(e, &n, &BTreeMap::new())?;
    }
    let f = drop_in(&w.unit);
    if let Some(p) = f.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(
        &f,
        format!(
            "# Written by `kanguro switch`. Delete this file and run `systemctl daemon-reload`\n# to make Wings use Docker again, or run `kanguro switch rollback pterodactyl`.\n[Unit]\nAfter=kanguro.service kanguro-containers.service\nWants=kanguro.service\n\n[Service]\nEnvironment=DOCKER_HOST=unix://{}\n",
            e.paths.api_socket().display()
        ),
    )?;
    systemctl(&["daemon-reload"])?;
    if w.active {
        systemctl(&["start", &w.unit])?;
        api.wait_ready(patience.max(60))?;
        start_servers(&api, &running, patience, ui)?;
    }
    let ms = t0.elapsed().as_millis() as u64;
    if let Some(x) = &mut j.wings {
        (x.phase, x.finished) = (Phase::Done, Some(kanguro_image::fsutil::now()));
    }
    j.save(e)?;
    ui.done(msg!("Pterodactyl now runs on Kanguro ({} servers started)", running.len()));
    Ok(ms)
}

pub fn to_docker(e: &Engine, j: &mut Journal, phase: Phase, ui: &dyn Ui) -> Result<()> {
    let Some(x) = j.wings.clone() else { return Ok(()) };
    let api = Api::from_config(&x.wings.config)?;
    let mut running = x.running.clone();
    if api.servers().is_ok() && drop_in(&x.wings.unit).exists() {
        if x.phase == Phase::Done {
            running = api.servers()?.into_iter().filter(|(_, s)| s != "offline").map(|x| x.0).collect();
        }
        stop_servers(&api, &running, ui)?;
    }
    let _ = systemctl(&["stop", &x.wings.unit]);
    for c in e.containers()? {
        if c.config.labels.get("Service").is_some_and(|s| s == "Pterodactyl") {
            e.remove(&c.id, true, true)?;
        }
    }
    let _ = std::fs::remove_file(drop_in(&x.wings.unit));
    if let Some(p) = drop_in(&x.wings.unit).parent() {
        let _ = std::fs::remove_dir(p); // only if nothing else is there
    }
    systemctl(&["daemon-reload"])?;
    if x.wings.active {
        systemctl(&["start", &x.wings.unit])?;
        api.wait_ready(300)?;
        start_servers(&api, &running, 120, ui)?;
    }
    if let Some(w) = &mut j.wings {
        (w.phase, w.finished) = (phase, Some(kanguro_image::fsutil::now()));
    }
    j.save(e)?;
    ui.done(msg!("Pterodactyl is back on Docker"));
    Ok(())
}
