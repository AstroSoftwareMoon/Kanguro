//! Event log: one JSON object per line, appended by whichever process causes the
//! event, so `events` works the same with and without the daemon.

use crate::types::StrMap;
use crate::{Paths, Result};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

const ROTATE: u64 = 4 << 20;

fn file(p: &Paths) -> PathBuf {
    p.run.join("events.jsonl")
}

pub fn emit(p: &Paths, typ: &str, action: &str, id: &str, attrs: StrMap) {
    let t = chrono::Utc::now();
    let mut v = json!({"Type": typ, "Action": action, "Actor": {"ID": id, "Attributes": attrs}, "scope": "local",
        "time": t.timestamp(), "timeNano": t.timestamp_nanos_opt().unwrap_or(0)});
    if typ == "container" {
        // Legacy fields still used by older clients.
        v["status"] = json!(action);
        v["id"] = json!(id);
        v["from"] = json!(attrs.get("image").cloned().unwrap_or_default());
    }
    let f = file(p);
    if fs::metadata(&f).is_ok_and(|m| m.len() > ROTATE) {
        let _ = fs::rename(&f, f.with_extension("old"));
    }
    if let Ok(mut o) = OpenOptions::new().create(true).append(true).open(&f) {
        // A single write keeps lines whole between processes.
        let _ = o.write_all(format!("{v}\n").as_bytes());
    }
}

/// Follows the event file across rotations.
pub struct Tail {
    path: PathBuf,
    rd: Option<BufReader<fs::File>>,
    ino: u64,
    part: String,
}
impl Tail {
    /// Start at the end, or at the beginning when `past` is set.
    pub fn new(p: &Paths, past: bool) -> Self {
        let mut t = Self { path: file(p), rd: None, ino: 0, part: String::new() };
        t.open();
        if !past && let Some(r) = &mut t.rd {
            let _ = r.seek(SeekFrom::End(0));
        }
        t
    }
    fn open(&mut self) {
        if let Ok(f) = fs::File::open(&self.path) {
            self.ino = f.metadata().map(|m| m.ino()).unwrap_or(0);
            self.rd = Some(BufReader::new(f));
        }
    }
    /// Everything new since the last call.
    pub fn poll(&mut self) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for _ in 0..2 {
            if self.rd.is_none() {
                self.open();
            }
            let Some(r) = &mut self.rd else { return Ok(out) };
            while r.read_line(&mut self.part)? > 0 {
                if self.part.ends_with('\n') {
                    if let Ok(v) = serde_json::from_str(&self.part) {
                        out.push(v);
                    }
                    self.part.clear();
                }
            }
            if fs::metadata(&self.path).is_ok_and(|m| m.ino() != self.ino) {
                self.rd = None; // rotated: read the new file too
                continue;
            }
            break;
        }
        Ok(out)
    }
}

/// Docker's event filters: `type`, `event`, `container`, `image`, `label`...
pub fn matches(v: &Value, filters: &[(String, String)]) -> bool {
    let attr = &v["Actor"]["Attributes"];
    let mut keys: Vec<&str> = filters.iter().map(|f| f.0.as_str()).collect();
    keys.dedup();
    keys.iter().all(|k| {
        let mut vals = filters.iter().filter(|f| f.0 == **k).map(|f| f.1.as_str());
        match *k {
            "type" => vals.any(|x| v["Type"] == x),
            "event" => vals.any(|x| v["Action"].as_str().is_some_and(|a| a == x || a.split(':').next() == Some(x))),
            "container" | "network" | "volume" => vals.any(|x| {
                v["Type"] == **k && (attr["name"] == x || v["Actor"]["ID"].as_str().is_some_and(|i| i.starts_with(x))) || attr[*k] == x
            }),
            "image" => vals.any(|x| attr["image"] == x || v["Type"] == "image" && attr["name"] == x),
            "label" => vals.all(|x| match x.split_once('=') {
                Some((a, b)) => attr[a] == b,
                None => attr.get(x).is_some(),
            }),
            _ => true,
        }
    })
}
