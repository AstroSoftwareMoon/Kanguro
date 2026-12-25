//! Small blocking client for the Docker Engine API. Read-mostly: the only
//! changes ever made are stopping, starting and the restart policy, plus the
//! explicit deletions of `switch cleanup`.

use kanguro_image::error::Ctx;
use kanguro_image::registry::urlenc;
use kanguro_image::{Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Docker {
    pub socket: PathBuf,
}

pub struct Response {
    pub status: u16,
    body: Body,
}
enum Body {
    Sized(BufReader<UnixStream>, u64),
    Chunked(BufReader<UnixStream>, u64, bool),
    Eof(BufReader<UnixStream>),
}
impl Read for Response {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.body {
            Body::Eof(r) => r.read(b),
            Body::Sized(r, left) => {
                let n = b.len().min(*left as usize);
                let n = if n == 0 { 0 } else { r.read(&mut b[..n])? };
                if n == 0 && *left > 0 && !b.is_empty() {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                *left -= n as u64;
                Ok(n)
            }
            Body::Chunked(r, left, done) => {
                if *done || b.is_empty() {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut l = String::new();
                    r.read_line(&mut l)?;
                    if l.trim().is_empty() {
                        l.clear();
                        r.read_line(&mut l)?;
                    }
                    // An empty size line means Docker cut the stream on an error.
                    *left = u64::from_str_radix(l.trim().split(';').next().unwrap_or(""), 16)
                        .map_err(|_| std::io::Error::other("Docker interrupted the transfer"))?;
                    if *left == 0 {
                        *done = true;
                        return Ok(0);
                    }
                }
                let n = b.len().min(*left as usize);
                let n = r.read(&mut b[..n])?;
                if n == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                *left -= n as u64;
                Ok(n)
            }
        }
    }
}

impl Docker {
    /// The local Docker, honouring `DOCKER_HOST=unix://...`.
    pub fn local() -> Self {
        let env = std::env::var("DOCKER_HOST")
            .ok()
            .and_then(|h| h.strip_prefix("unix://").map(PathBuf::from))
            .filter(|p| !p.to_string_lossy().contains("kanguro"));
        Self { socket: env.unwrap_or_else(|| "/var/run/docker.sock".into()) }
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Response> {
        let mut s = UnixStream::connect(&self.socket).map_err(|e| {
            Error::Other(format!("cannot reach Docker at {}: {e}. Is it running? (`sudo systemctl start docker`)", self.socket.display()))
        })?;
        s.set_read_timeout(Some(Duration::from_secs(900)))?;
        let b = body.map(|b| b.to_string()).unwrap_or_default();
        write!(
            s,
            "{method} /v1.44{path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
            b.len()
        )?;
        let mut r = BufReader::with_capacity(256 << 10, s);
        let mut l = String::new();
        r.read_line(&mut l).ctx("Docker API")?;
        let status = l
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| Error::Other(format!("unexpected answer from Docker: {l:?}")))?;
        let (mut len, mut chunked) = (None, false);
        loop {
            l.clear();
            r.read_line(&mut l)?;
            let t = l.trim();
            if t.is_empty() {
                break;
            }
            let (k, v) = t.split_once(':').unwrap_or((t, ""));
            match k.to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().ok(),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                _ => {}
            }
        }
        let body = match (chunked, len) {
            (true, _) => Body::Chunked(r, 0, false),
            (_, Some(n)) => Body::Sized(r, n),
            _ if matches!(status, 204 | 304) => Body::Sized(r, 0),
            _ => Body::Eof(r),
        };
        let mut resp = Response { status, body };
        if status >= 400 {
            let mut t = String::new();
            let _ = resp.read_to_string(&mut t);
            let m = serde_json::from_str::<Value>(&t).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or(t);
            return Err(match status {
                404 => Error::NotFound(format!("Docker: {m}")),
                409 => Error::Conflict(format!("Docker: {m}")),
                _ => Error::Other(format!("Docker: {m}")),
            });
        }
        Ok(resp)
    }
    pub fn get(&self, path: &str) -> Result<Value> {
        serde_json::from_reader(self.request("GET", path, None)?).ctx("Docker API")
    }
    fn act(&self, method: &str, path: &str, body: Option<&Value>) -> Result<()> {
        let mut r = self.request(method, path, body)?;
        std::io::copy(&mut r, &mut std::io::sink())?;
        Ok(())
    }

    pub fn inspect(&self, id: &str) -> Result<Value> {
        self.get(&format!("/containers/{id}/json"))
    }
    pub fn stop(&self, id: &str, timeout: i64) -> Result<()> {
        self.act("POST", &format!("/containers/{id}/stop?t={timeout}"), None)
    }
    pub fn start(&self, id: &str) -> Result<()> {
        self.act("POST", &format!("/containers/{id}/start"), None)
    }
    /// Change only the restart policy.
    pub fn set_restart(&self, id: &str, policy: &Value) -> Result<()> {
        self.act("POST", &format!("/containers/{id}/update"), Some(&json!({"RestartPolicy": policy})))
    }
    pub fn save_image(&self, id: &str) -> Result<Response> {
        self.request("GET", &format!("/images/{}/get", urlenc(id)), None)
    }
    pub fn archive(&self, id: &str, path: &str) -> Result<Response> {
        self.request("GET", &format!("/containers/{id}/archive?path={}", urlenc(path)), None)
    }
    pub fn changes(&self, id: &str) -> Result<Vec<(u64, String)>> {
        let v = self.get(&format!("/containers/{id}/changes"))?;
        Ok(v.as_array()
            .into_iter()
            .flatten()
            .map(|c| (c["Kind"].as_u64().unwrap_or(0), c["Path"].as_str().unwrap_or("").to_string()))
            .collect())
    }
    pub fn delete(&self, what: &str, id: &str) -> Result<()> {
        self.act("DELETE", &format!("/{what}/{}", urlenc(id)), None)
    }
}
