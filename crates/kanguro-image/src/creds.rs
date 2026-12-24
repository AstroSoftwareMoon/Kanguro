//! Registry credentials. Reads Docker's own `config.json` format (so existing
//! logins keep working) and prefers a `docker-credential-*` helper, which is how
//! the system keyring is reached (secretservice, pass, osxkeychain, wincred).

use crate::error::Ctx;
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD as B64, engine::general_purpose::URL_SAFE as B64URL};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    #[serde(rename = "identitytoken")]
    pub identity_token: String,
    #[serde(rename = "registrytoken")]
    pub registry_token: String,
    pub serveraddress: String,
}
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials({}, <redacted>)", self.username)
    }
}

impl Credentials {
    /// Decode the `X-Registry-Auth` header sent by Docker API clients.
    pub fn from_header(h: &str) -> Result<Option<Self>> {
        if h.is_empty() {
            return Ok(None);
        }
        let trimmed = h.trim_end_matches('=');
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
            .map_err(|_| Error::Invalid("X-Registry-Auth is not valid base64".into()))?;
        let c: Credentials = serde_json::from_slice(&raw).map_err(|_| Error::Invalid("X-Registry-Auth is not valid JSON".into()))?;
        let empty = c.username.is_empty() && c.identity_token.is_empty() && c.registry_token.is_empty();
        Ok((!empty).then_some(c))
    }
    pub fn to_header(&self) -> String {
        B64URL.encode(serde_json::to_vec(self).unwrap_or_default())
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/root".into())
}
pub fn own_config_path() -> PathBuf {
    std::env::var_os("KANGURO_CONFIG").map(PathBuf::from).unwrap_or_else(|| home().join(".config/kanguro")).join("auth.json")
}
fn docker_config_path() -> PathBuf {
    std::env::var_os("DOCKER_CONFIG").map(PathBuf::from).unwrap_or_else(|| home().join(".docker")).join("config.json")
}
fn key_for(registry: &str) -> &str {
    if registry == "docker.io" { "https://index.docker.io/v1/" } else { registry }
}

fn helper(name: &str, verb: &str, input: &str) -> Result<Vec<u8>> {
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(Error::Invalid(format!("bad credential helper name {name:?}")));
    }
    let mut child = Command::new(format!("docker-credential-{name}"))
        .arg(verb)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ctx(format!("credential helper docker-credential-{name}"))?;
    if let Some(mut i) = child.stdin.take() {
        i.write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if out.status.success() { Ok(out.stdout) } else { Err(Error::NotFound("credentials not found".into())) }
}

fn from_file(path: &PathBuf, registry: &str) -> Option<Credentials> {
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let key = key_for(registry);
    let alt = format!("https://{registry}");
    for k in [key, registry, &alt] {
        let h = v["credHelpers"][k].as_str().or_else(|| v["credsStore"].as_str());
        if let Some(h) = h
            && let Ok(out) = helper(h, "get", k)
            && let Ok(c) = serde_json::from_slice::<Value>(&out)
        {
            let user = c["Username"].as_str().unwrap_or_default().to_string();
            let secret = c["Secret"].as_str().unwrap_or_default().to_string();
            if user == "<token>" {
                return Some(Credentials { identity_token: secret, ..Default::default() });
            }
            return Some(Credentials { username: user, password: secret, ..Default::default() });
        }
        let a = &v["auths"][k];
        if let Some(t) = a["identitytoken"].as_str().filter(|t| !t.is_empty()) {
            return Some(Credentials { identity_token: t.into(), ..Default::default() });
        }
        if let Some(b) = a["auth"].as_str()
            && let Ok(raw) = B64.decode(b)
            && let Some((u, p)) = String::from_utf8_lossy(&raw).split_once(':')
        {
            return Some(Credentials { username: u.into(), password: p.trim_end_matches('\0').into(), ..Default::default() });
        }
    }
    None
}

pub fn lookup(registry: &str) -> Option<Credentials> {
    from_file(&own_config_path(), registry).or_else(|| from_file(&docker_config_path(), registry))
}

fn write_own(v: &Value) -> Result<()> {
    let p = own_config_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(v)?)?;
    f.sync_all()?;
    std::fs::rename(tmp, p)?;
    Ok(())
}
fn read_own() -> Value {
    std::fs::read(own_config_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}))
}

/// Save a login. Returns a description of where the secret went.
pub fn save(registry: &str, user: &str, password: &str) -> Result<String> {
    let mut v = read_own();
    let key = key_for(registry);
    for h in ["secretservice", "osxkeychain", "wincred", "pass"] {
        let payload = json!({"ServerURL": key, "Username": user, "Secret": password}).to_string();
        if helper(h, "list", "").is_ok() && helper(h, "store", &payload).is_ok() {
            v["credHelpers"][key] = json!(h);
            if let Some(a) = v["auths"].as_object_mut() {
                a.remove(key);
            }
            write_own(&v)?;
            return Ok(format!("the system keyring ({h})"));
        }
    }
    v["auths"][key] = json!({"auth": B64.encode(format!("{user}:{password}"))});
    write_own(&v)?;
    Ok(format!("{} (no system keyring helper found; the file is readable only by you)", own_config_path().display()))
}

pub fn erase(registry: &str) -> Result<bool> {
    let mut v = read_own();
    let key = key_for(registry);
    let mut found = false;
    if let Some(h) = v["credHelpers"][key].as_str().map(str::to_string) {
        let _ = helper(&h, "erase", key);
        found = true;
    }
    for sect in ["credHelpers", "auths"] {
        if let Some(m) = v[sect].as_object_mut() {
            found |= m.remove(key).is_some();
        }
    }
    write_own(&v)?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn header_roundtrip_and_redaction() {
        let c = Credentials { username: "u".into(), password: "s3cret".into(), ..Default::default() };
        let back = Credentials::from_header(&c.to_header()).unwrap().unwrap();
        assert_eq!(back.password, "s3cret");
        assert!(!format!("{c:?}").contains("s3cret"));
        assert!(Credentials::from_header("").unwrap().is_none());
        assert!(Credentials::from_header("e30=").unwrap().is_none());
        assert!(Credentials::from_header("!!").is_err());
    }
}
