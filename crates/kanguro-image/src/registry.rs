//! OCI distribution client: token auth, manifests, resumable blob downloads
//! and uploads. Works with Docker Hub, GHCR and any registry that follows the
//! specification. TLS is always verified; plain HTTP is only used for loopback
//! registries or those listed in `KANGURO_INSECURE_REGISTRIES`.

use crate::creds::Credentials;
use crate::error::Ctx;
use crate::{Digest, Error, Reference, Result};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION, RANGE, WWW_AUTHENTICATE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::Mutex;

pub const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const MT_OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub const MT_OCI_LAYER_GZ: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const MT_OCI_LAYER_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
pub const MT_OCI_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
pub const MT_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const MAX_MANIFEST: usize = 8 << 20;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Platform {
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}
impl Platform {
    pub fn host() -> Self {
        Self { architecture: crate::config::host_arch().into(), os: "linux".into(), variant: None }
    }
    /// `linux/arm64/v8`, `arm64`...
    pub fn parse(s: &str) -> Result<Self> {
        let norm = |a: &str| match a {
            "x86_64" => "amd64".to_string(),
            "aarch64" => "arm64".to_string(),
            a => a.to_string(),
        };
        let p: Vec<&str> = s.split('/').collect();
        match p[..] {
            [a] if !a.is_empty() => Ok(Self { architecture: norm(a), os: "linux".into(), variant: None }),
            [os, a] => Ok(Self { architecture: norm(a), os: os.into(), variant: None }),
            [os, a, v] => Ok(Self { architecture: norm(a), os: os.into(), variant: Some(v.into()) }),
            _ => Err(Error::Invalid(format!("invalid platform {s:?} (example: linux/amd64)"))),
        }
    }
    fn score(&self, want: &Platform) -> Option<u8> {
        if self.os != want.os || self.architecture != want.architecture {
            return None;
        }
        match (&self.variant, &want.variant) {
            (a, b) if a == b => Some(3),
            (Some(v), None) if (self.architecture == "arm64" && v == "v8") || (self.architecture == "arm" && v == "v7") => Some(2),
            (_, None) => Some(1),
            _ => None,
        }
    }
}
impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        self.variant.as_ref().map_or(Ok(()), |v| write!(f, "/{v}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    #[serde(default)]
    pub media_type: String,
    pub digest: Digest,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Map<String, Value>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub schema_version: u32,
    #[serde(default)]
    pub media_type: Option<String>,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    pub schema_version: u32,
    #[serde(default)]
    pub media_type: Option<String>,
    pub manifests: Vec<Descriptor>,
}
impl Index {
    pub fn select(&self, want: &Platform) -> Result<&Descriptor> {
        self.manifests
            .iter()
            .filter_map(|d| Some((d.platform.as_ref()?.score(want)?, d)))
            .max_by_key(|(s, _)| *s)
            .map(|(_, d)| d)
            .ok_or_else(|| {
                let have: Vec<String> = self
                    .manifests
                    .iter()
                    .filter_map(|m| m.platform.as_ref())
                    .filter(|p| p.os != "unknown")
                    .map(|p| p.to_string())
                    .collect();
                Error::NotFound(format!("no matching manifest for {want} in the manifest list entries (available: {})", have.join(", ")))
            })
    }
}

pub struct Client {
    http: reqwest::Client,
    creds: Option<Credentials>,
    tokens: Mutex<HashMap<String, String>>,
}

pub fn base_url(host: &str) -> String {
    let name = host.rsplit_once(':').map_or(host, |(h, p)| if p.bytes().all(|b| b.is_ascii_digit()) { h } else { host });
    let loopback = name == "localhost" || name.starts_with("127.") || name == "[::1]";
    let listed = std::env::var("KANGURO_INSECURE_REGISTRIES").is_ok_and(|v| v.split(',').any(|x| x.trim() == host));
    format!("{}://{host}", if loopback || listed { "http" } else { "https" })
}

/// Parse `Bearer realm="...",service="...",scope="..."`.
fn parse_challenge(h: &str) -> Option<(String, HashMap<String, String>)> {
    let (scheme, rest) = h.split_once(' ').unwrap_or((h, ""));
    let mut m = HashMap::new();
    let mut s = rest.trim();
    while let Some((k, after)) = s.split_once('=') {
        let k = k.trim_start_matches([',', ' ']).to_ascii_lowercase();
        if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            m.insert(k, q[..end].to_string());
            s = &q[end + 1..];
        } else {
            let end = after.find(',').unwrap_or(after.len());
            m.insert(k, after[..end].trim().to_string());
            s = &after[end..];
        }
    }
    Some((scheme.to_ascii_lowercase(), m))
}

impl Client {
    pub fn new(creds: Option<Credentials>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("kanguro/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { http, creds, tokens: Mutex::new(HashMap::new()) })
    }

    async fn authenticate(&self, r: &Reference, challenge: &str, push: bool) -> Result<String> {
        let (scheme, p) =
            parse_challenge(challenge).ok_or_else(|| Error::Other("registry sent an invalid authentication challenge".into()))?;
        if scheme == "basic" {
            let c = self.creds.as_ref().filter(|c| !c.username.is_empty());
            let c = c.ok_or_else(|| Error::Unauthorized(format!("{} requires a login: run `kanguro login {}`", r.registry, r.registry)))?;
            use base64::Engine;
            return Ok(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", c.username, c.password))));
        }
        if let Some(c) = &self.creds
            && !c.registry_token.is_empty()
        {
            return Ok(format!("Bearer {}", c.registry_token));
        }
        let realm = p.get("realm").ok_or_else(|| Error::Other("registry authentication has no realm".into()))?;
        let scope = format!("repository:{}:{}", r.repository, if push { "pull,push" } else { "pull" });
        let service = p.get("service").cloned().unwrap_or_default();
        let resp = match &self.creds {
            Some(c) if !c.identity_token.is_empty() => {
                let form = [
                    ("grant_type", "refresh_token"),
                    ("service", &service),
                    ("scope", &scope),
                    ("client_id", "kanguro"),
                    ("refresh_token", &c.identity_token),
                ];
                let body = form.iter().map(|(k, v)| format!("{k}={}", urlenc(v))).collect::<Vec<_>>().join("&");
                self.http.post(realm).header(CONTENT_TYPE, "application/x-www-form-urlencoded").body(body).send().await?
            }
            c => {
                let sep = if realm.contains('?') { '&' } else { '?' };
                let mut q = self.http.get(format!("{realm}{sep}service={}&scope={}", urlenc(&service), urlenc(&scope)));
                if let Some(c) = c.as_ref().filter(|c| !c.username.is_empty()) {
                    q = q.basic_auth(&c.username, Some(&c.password));
                }
                q.send().await?
            }
        };
        if !resp.status().is_success() {
            return Err(Error::Unauthorized(format!(
                "pull access denied for {}, repository does not exist or may require 'kanguro login': login rejected by {}",
                r.familiar_name(),
                r.registry
            )));
        }
        let v: Value = resp.json().await?;
        let t =
            v["token"].as_str().or_else(|| v["access_token"].as_str()).ok_or_else(|| Error::Other("registry returned no token".into()))?;
        Ok(format!("Bearer {t}"))
    }

    /// Send with authentication, transparently answering one 401.
    async fn send(&self, r: &Reference, push: bool, build: impl Fn(&reqwest::Client) -> RequestBuilder) -> Result<Response> {
        let key = format!("{}/{}:{push}", r.registry, r.repository);
        let mut tok = self.tokens.lock().await.get(&key).cloned();
        for attempt in 0..2 {
            let mut q = build(&self.http);
            if let Some(t) = &tok {
                q = q.header(AUTHORIZATION, t);
            }
            let resp = q.send().await?;
            if resp.status() != StatusCode::UNAUTHORIZED || attempt == 1 {
                return Ok(resp);
            }
            let ch = resp.headers().get(WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            let t = self.authenticate(r, &ch, push).await?;
            self.tokens.lock().await.insert(key.clone(), t.clone());
            tok = Some(t);
        }
        unreachable!("loop always returns on its second pass")
    }

    async fn fail(r: &Reference, what: &str, resp: Response) -> Error {
        let st = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&body).unwrap_or_default();
        let detail = v["errors"][0]["message"].as_str().map(str::to_string).unwrap_or_else(|| st.to_string());
        let name = r.familiar();
        match st {
            StatusCode::NOT_FOUND => Error::NotFound(format!("{what} {name} not found: {detail}")),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Error::Forbidden(format!(
                "access denied for {}, the repository does not exist or needs 'kanguro login': {detail}",
                r.familiar_name()
            )),
            StatusCode::TOO_MANY_REQUESTS => {
                Error::Other(format!("{} is rate limiting this address: {detail}. Log in with `kanguro login` or wait", r.registry))
            }
            _ => Error::Other(format!("{what} {name}: {detail}")),
        }
    }

    /// Fetch a manifest or index: `(bytes, media type, digest)`.
    pub async fn manifest(&self, r: &Reference, target: &str) -> Result<(Vec<u8>, String, Digest)> {
        let url = format!("{}/v2/{}/manifests/{target}", base_url(r.api_host()), r.repository);
        let accept = [MT_OCI_INDEX, MT_DOCKER_LIST, MT_OCI_MANIFEST, MT_DOCKER_MANIFEST].join(", ");
        let mut resp = retry(|| self.send(r, false, |h| h.get(&url).header(ACCEPT, &accept))).await?;
        if !resp.status().is_success() {
            return Err(Self::fail(r, "manifest for", resp).await);
        }
        let mt = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").split(';').next().unwrap_or("").to_string();
        let mut body = Vec::new();
        while let Some(c) = resp.chunk().await? {
            if body.len() + c.len() > MAX_MANIFEST {
                return Err(Error::Invalid("manifest is larger than 8 MB".into()));
            }
            body.extend_from_slice(&c);
        }
        let d = Digest::of(&body);
        if let Ok(want) = Digest::parse(target)
            && want != d
        {
            return Err(Error::Other(format!("the registry returned a manifest that does not match its digest: wanted {want}, got {d}")));
        }
        let v: Value = serde_json::from_slice(&body).ctx("manifest")?;
        let mt = v["mediaType"].as_str().map(str::to_string).unwrap_or(mt);
        if v["schemaVersion"] == 1 {
            return Err(Error::Unsupported(format!("{} uses the obsolete schema 1 manifest format", r.familiar())));
        }
        Ok((body, mt, d))
    }

    /// Start (or resume) a blob download at `offset`.
    pub async fn blob(&self, r: &Reference, d: &Digest, offset: u64) -> Result<Response> {
        let url = format!("{}/v2/{}/blobs/{d}", base_url(r.api_host()), r.repository);
        let resp = self
            .send(r, false, |h| {
                let q = h.get(&url);
                if offset > 0 { q.header(RANGE, format!("bytes={offset}-")) } else { q }
            })
            .await?;
        if !resp.status().is_success() {
            return Err(Self::fail(r, "blob in", resp).await);
        }
        Ok(resp)
    }

    pub async fn has_blob(&self, r: &Reference, d: &Digest) -> Result<bool> {
        let url = format!("{}/v2/{}/blobs/{d}", base_url(r.api_host()), r.repository);
        Ok(self.send(r, true, |h| h.head(&url)).await?.status().is_success())
    }

    /// Upload a blob from a file, streaming it.
    pub async fn push_blob(&self, r: &Reference, d: &Digest, path: &std::path::Path) -> Result<()> {
        let base = base_url(r.api_host());
        let resp = self.send(r, true, |h| h.post(format!("{base}/v2/{}/blobs/uploads/", r.repository)).header(CONTENT_LENGTH, 0)).await?;
        if resp.status() != StatusCode::ACCEPTED {
            return Err(Self::fail(r, "push to", resp).await);
        }
        let loc = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Error::Other("registry sent no upload location".into()))?;
        let loc = if loc.starts_with('/') { format!("{base}{loc}") } else { loc.to_string() };
        let url = format!("{loc}{}digest={}", if loc.contains('?') { '&' } else { '?' }, urlenc(d.as_str()));
        let len = std::fs::metadata(path)?.len();
        let key = format!("{}/{}:true", r.registry, r.repository);
        let f = tokio::fs::File::open(path).await?;
        let mut q = self
            .http
            .request(Method::PUT, url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, len)
            .body(reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(f, 256 << 10)));
        if let Some(t) = self.tokens.lock().await.get(&key) {
            q = q.header(AUTHORIZATION, t);
        }
        let resp = q.send().await?;
        if resp.status() != StatusCode::CREATED {
            return Err(Self::fail(r, "push to", resp).await);
        }
        Ok(())
    }

    pub async fn push_manifest(&self, r: &Reference, target: &str, mt: &str, body: Vec<u8>) -> Result<Digest> {
        let url = format!("{}/v2/{}/manifests/{target}", base_url(r.api_host()), r.repository);
        let d = Digest::of(&body);
        let resp = self.send(r, true, |h| h.put(&url).header(CONTENT_TYPE, mt).body(body.clone())).await?;
        if !resp.status().is_success() {
            return Err(Self::fail(r, "push to", resp).await);
        }
        Ok(d)
    }

    /// Check credentials against `/v2/`.
    pub async fn check_login(&self, registry: &str) -> Result<()> {
        let host = if registry == "docker.io" { "registry-1.docker.io" } else { registry };
        let r = Reference { registry: registry.into(), repository: "library/alpine".into(), tag: None, digest: None };
        let url = format!("{}/v2/", base_url(host));
        let resp = self.http.get(&url).send().await?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return if resp.status().is_success() { Ok(()) } else { Err(Error::Other(format!("{registry}: {}", resp.status()))) };
        }
        let ch = resp.headers().get(WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let denied = || Error::Unauthorized("incorrect username or password".into());
        let tok = self.authenticate(&r, &ch, false).await.map_err(|_| denied())?;
        if tok.starts_with("Basic") {
            let resp = self.http.get(&url).header(AUTHORIZATION, tok).send().await?;
            if !resp.status().is_success() {
                return Err(denied());
            }
        }
        Ok(())
    }
}

pub fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Retry transient network errors with exponential backoff.
pub async fn retry<T, F: Future<Output = Result<T>>>(mut f: impl FnMut() -> F) -> Result<T> {
    let mut wait = 300;
    for _ in 0..4 {
        match f().await {
            Err(Error::Other(m)) => tracing::warn!("network error, retrying in {wait} ms: {m}"),
            r => return r,
        }
        tokio::time::sleep(Duration::from_millis(wait)).await;
        wait *= 3;
    }
    f().await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn challenge_and_platforms() {
        let (s, m) =
            parse_challenge(r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:a:pull,push""#)
                .unwrap();
        assert_eq!((s.as_str(), m["scope"].as_str()), ("bearer", "repository:a:pull,push"));
        let ix: Index = serde_json::from_value(serde_json::json!({"schemaVersion":2,"manifests":[
            {"digest": Digest::of(b"1"), "platform":{"os":"linux","architecture":"arm","variant":"v6"}},
            {"digest": Digest::of(b"2"), "platform":{"os":"linux","architecture":"arm","variant":"v7"}},
            {"digest": Digest::of(b"3"), "platform":{"os":"linux","architecture":"amd64"}},
            {"digest": Digest::of(b"4"), "platform":{"os":"unknown","architecture":"unknown"}}]}))
        .unwrap();
        assert_eq!(ix.select(&Platform::parse("linux/amd64").unwrap()).unwrap().digest, Digest::of(b"3"));
        assert_eq!(ix.select(&Platform::parse("linux/arm").unwrap()).unwrap().digest, Digest::of(b"2"));
        assert_eq!(ix.select(&Platform::parse("linux/arm/v6").unwrap()).unwrap().digest, Digest::of(b"1"));
        assert!(ix.select(&Platform::parse("linux/s390x").unwrap()).is_err());
        assert_eq!(base_url("localhost:5000"), "http://localhost:5000");
        assert_eq!(base_url("evil-localhost.com"), "https://evil-localhost.com");
    }
}
