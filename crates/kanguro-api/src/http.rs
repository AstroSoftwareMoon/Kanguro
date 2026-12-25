//! HTTP plumbing: versions, query strings, streaming bodies and upgrades.

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use kanguro_image::time::Time;
use kanguro_runtime::inspect::{API_VERSION, MIN_API_VERSION};
use kanguro_runtime::{Engine, Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

pub type Body = UnsyncBoxBody<Bytes, io::Error>;
pub type Resp = Response<Body>;

pub fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|e| match e {}).boxed_unsync()
}
pub fn json<T: Serialize>(status: u16, v: &T) -> Result<Resp> {
    Ok(resp(status, "application/json", full(serde_json::to_vec(v)?)))
}
pub fn empty(status: u16) -> Result<Resp> {
    let mut r = Response::new(full(Bytes::new()));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Ok(r)
}
pub fn resp(status: u16, ctype: &str, b: Body) -> Resp {
    let mut r = Response::new(b);
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Ok(v) = ctype.parse() {
        r.headers_mut().insert("content-type", v);
    }
    r
}
pub fn error(status: u16, msg: &str) -> Resp {
    resp(status, "application/json", full(json!({"message": msg}).to_string()))
}

/// Body fed by a channel. Dropping it (client gone) runs `on_drop`.
struct Chan {
    rx: mpsc::Receiver<io::Result<Bytes>>,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}
impl hyper::body::Body for Chan {
    type Data = Bytes;
    type Error = io::Error;
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        self.rx.poll_recv(cx).map(|o| o.map(|r| r.map(Frame::data)))
    }
}
impl Drop for Chan {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f()
        }
    }
}
pub type Tx = mpsc::Sender<io::Result<Bytes>>;
pub fn stream() -> (Tx, Body) {
    let (tx, rx) = mpsc::channel(32);
    (tx, Chan { rx, on_drop: None }.boxed_unsync())
}
pub fn stream_with(on_drop: impl FnOnce() + Send + 'static) -> (Tx, Body) {
    let (tx, rx) = mpsc::channel(32);
    (tx, Chan { rx, on_drop: Some(Box::new(on_drop)) }.boxed_unsync())
}
/// `io::Write` into a streaming body, for blocking producers.
pub struct BodyWriter(pub Tx);
impl io::Write for BodyWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.blocking_send(Ok(Bytes::copy_from_slice(b))).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Req {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    /// (major, minor) asked for in the path.
    pub version: (u32, u32),
    pub inner: Request<Incoming>,
}
impl Req {
    pub fn q(&self, k: &str) -> Option<&str> {
        self.query.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }
    pub fn all(&self, k: &str) -> Vec<String> {
        self.query.iter().filter(|(a, _)| a == k).map(|(_, v)| v.clone()).collect()
    }
    /// Docker's booleans: anything but empty, 0, no, false and none.
    pub fn flag(&self, k: &str) -> bool {
        self.q(k).is_some_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "no" | "false" | "none"))
    }
    pub fn num(&self, k: &str) -> Result<Option<i64>> {
        self.q(k)
            .filter(|v| !v.is_empty())
            .map(|v| v.parse().map_err(|_| Error::Invalid(format!("invalid value for {k}: {v:?}"))))
            .transpose()
    }
    pub fn header(&self, k: &str) -> &str {
        self.inner.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("")
    }
    /// `filters={"label":["a=b"]}` or the older `{"label":{"a=b":true}}`.
    /// Filters of a list or prune request. One that is not in `known` is an error:
    /// ignoring it would list, or delete, more than was asked.
    pub fn filters(&self, known: &[&str]) -> Result<Vec<(String, String)>> {
        let Some(f) = self.q("filters").filter(|f| !f.is_empty()) else { return Ok(vec![]) };
        let m: BTreeMap<String, Value> = serde_json::from_str(f).map_err(|_| Error::Invalid(format!("invalid filters: {f}")))?;
        let mut out = Vec::new();
        for (k, v) in m {
            if !known.contains(&k.as_str()) {
                return Err(Error::Invalid(format!("invalid filter '{k}'")));
            }
            match v {
                Value::Array(a) => out.extend(a.into_iter().filter_map(|x| x.as_str().map(|x| (k.clone(), x.to_string())))),
                Value::Object(o) => out.extend(o.into_iter().filter(|(_, on)| on != &json!(false)).map(|(x, _)| (k.clone(), x))),
                _ => return Err(Error::Invalid(format!("invalid filter {k:?}"))),
            }
        }
        Ok(out)
    }
    pub async fn body(self, max: usize) -> Result<Bytes> {
        let b =
            Limited::new(self.inner.into_body(), max).collect().await.map_err(|e| Error::Invalid(format!("reading request body: {e}")))?;
        Ok(b.to_bytes())
    }
    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        let b = self.body(16 << 20).await?;
        if b.is_empty() {
            return Err(Error::Invalid("invalid JSON: got EOF while reading request body".into()));
        }
        serde_json::from_slice(&b).map_err(|e| Error::Invalid(format!("invalid JSON: {e}")))
    }
    /// Same, but an empty body gives the default.
    pub async fn json_or_default<T: DeserializeOwned + Default>(self) -> Result<T> {
        let b = self.body(16 << 20).await?;
        if b.is_empty() { Ok(T::default()) } else { serde_json::from_slice(&b).map_err(|e| Error::Invalid(format!("invalid JSON: {e}"))) }
    }
    /// The body as a blocking reader.
    pub fn reader(self) -> BodyReader {
        BodyReader { body: self.inner.into_body(), rt: tokio::runtime::Handle::current(), cur: Bytes::new() }
    }
}
pub struct BodyReader {
    body: Incoming,
    rt: tokio::runtime::Handle,
    cur: Bytes,
}
impl io::Read for BodyReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.cur.is_empty() {
            match self.rt.block_on(self.body.frame()) {
                None => return Ok(0),
                Some(Err(e)) => return Err(io::Error::other(e)),
                Some(Ok(f)) => self.cur = f.into_data().unwrap_or_default(),
            }
        }
        let n = out.len().min(self.cur.len());
        out[..n].copy_from_slice(&self.cur.split_to(n));
        Ok(n)
    }
}

pub fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'%' => match b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(x) => {
                    out.push(x);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Run a blocking engine call off the event loop.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Other(format!("internal error: {e}")))?
}

fn parse_version(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

async fn handle(e: Engine, req: Request<Incoming>) -> Resp {
    let raw = req.uri().path().to_string();
    let max = parse_version(API_VERSION).expect("constant");
    let min = parse_version(MIN_API_VERSION).expect("constant");
    let (version, path) =
        match raw.strip_prefix("/v").and_then(|r| r.split_once('/')).and_then(|(v, p)| parse_version(v).map(|v| (v, format!("/{p}")))) {
            Some(x) => x,
            None => (max, raw.clone()),
        };
    let head = req.method() == Method::HEAD;
    let quiet = path == "/_ping";
    let method = req.method().clone();
    let mut r = if version > max {
        error(400, &format!("client version {}.{} is too new. Maximum supported API version is {API_VERSION}", version.0, version.1))
    } else if version < min {
        error(
            400,
            &format!(
                "client version {}.{} is too old. Minimum supported API version is {MIN_API_VERSION}, please upgrade your client to a newer version",
                version.0, version.1
            ),
        )
    } else {
        let query = req
            .uri()
            .query()
            .unwrap_or("")
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| p.split_once('=').unwrap_or((p, "")))
            .map(|(a, b)| (decode(a), decode(b)))
            .collect();
        let r = Req { method: method.clone(), path: path.split('/').map(decode).collect::<Vec<_>>().join("/"), query, version, inner: req };
        match crate::route(e, r).await {
            Ok(r) => r,
            Err(Error::NotModified(_)) => empty(304).unwrap_or_else(|e| error(500, &e.to_string())),
            Err(e) => {
                tracing::debug!("{method} {path}: {} {e}", e.status());
                error(e.status(), &e.to_string())
            }
        }
    };
    if !quiet {
        tracing::debug!("{method} {raw} -> {}", r.status().as_u16());
    }
    let h = r.headers_mut();
    for (k, v) in [
        ("api-version", API_VERSION),
        ("docker-experimental", "false"),
        ("ostype", "linux"),
        ("server", concat!("Kanguro/", env!("CARGO_PKG_VERSION"), " (linux)")),
    ] {
        h.insert(k, v.parse().expect("static header"));
    }
    if head {
        *r.body_mut() = full(Bytes::new());
    }
    r
}

/// Completes when the other end has closed the connection completely. A client may
/// finish sending and keep reading, so hyper is told to accept half-closed
/// connections; the price is that it cannot tell when nobody is left to read a
/// stream that happens to be silent (`logs -f`, `events`, `stats`).
async fn hung_up(fd: OwnedFd) {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    // SAFETY: the descriptor is owned by the wrapper and stays open as long as it lives.
    let watch = unsafe { tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::PRIORITY) };
    let Ok(watch) = watch else { return std::future::pending().await };
    loop {
        // Urgent data does not exist on these sockets: only a hang-up wakes us.
        let Ok(mut g) = watch.ready(tokio::io::Interest::PRIORITY).await else { return std::future::pending().await };
        let mut p = [PollFd::new(watch.get_ref().as_fd(), PollFlags::empty())];
        if poll(&mut p, PollTimeout::ZERO).is_ok() && p[0].revents().is_some_and(|r| r.contains(PollFlags::POLLHUP)) {
            return;
        }
        g.clear_ready();
    }
}

/// Serve one client until it hangs up.
pub async fn serve_connection(e: Engine, io: UnixStream) {
    use std::os::fd::AsFd;
    let svc = hyper::service::service_fn(move |req| {
        let e = e.clone();
        async move { Ok::<_, std::convert::Infallible>(handle(e, req).await) }
    });
    let watch = io.as_fd().try_clone_to_owned();
    let conn = hyper::server::conn::http1::Builder::new().half_close(true).serve_connection(TokioIo::new(io), svc).with_upgrades();
    let gone = async {
        match watch {
            Ok(fd) => hung_up(fd).await,
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        r = conn => if let Err(e) = r { tracing::debug!("connection ended: {e}") },
        // Dropping the connection drops the response, and with it whoever produces it.
        () = gone => tracing::debug!("client hung up"),
    }
}

/// `label`, `label!` and `until`, shared by every prune request.
#[derive(Default)]
pub struct Prune {
    with: Vec<String>,
    without: Vec<String>,
    until: Option<Time>,
}
impl Prune {
    pub const FILTERS: &[&str] = &["label", "label!", "until", "dangling", "all"];
    pub fn new(f: &[(String, String)]) -> Result<Self> {
        let mut p = Self::default();
        for (k, v) in f {
            match k.as_str() {
                "label" => p.with.push(v.clone()),
                "label!" => p.without.push(v.clone()),
                "until" => p.until = Some(moment(v)?),
                _ => {}
            }
        }
        Ok(p)
    }
    pub fn takes(&self, labels: &BTreeMap<String, String>, created: Option<&str>) -> bool {
        let has = |l: &String| l.split_once('=').map_or(labels.contains_key(l), |(k, v)| labels.get(k).is_some_and(|x| x == v));
        let old = match (self.until, created) {
            (None, _) => true,
            // Without a date nobody can say it is old enough.
            (Some(u), c) => c.and_then(Time::parse).is_some_and(|c| c <= u),
        };
        old && self.with.iter().all(has) && !self.without.iter().any(has)
    }
}
/// `24h`, a Unix time or an RFC 3339 date.
pub fn moment(s: &str) -> Result<Time> {
    if let Some(t) = Time::parse(s).or_else(|| Time::parse_date(s)) {
        return Ok(t);
    }
    if let Ok(n) = s.parse::<i64>() {
        return Time::from_unix(n, 0).ok_or_else(|| Error::Invalid(format!("invalid time {s:?}")));
    }
    Ok(Time::now().before(kanguro_runtime::spec::parse_duration(s)?))
}

/// The client's socket, and input that arrived before the upgrade finished.
pub type Upgraded = (OwnedFd, Vec<u8>);

/// Response for a hijacked stream, and the future that yields the client's
/// socket with any input that arrived early.
pub fn hijack(req: Request<Incoming>, tty: bool, version: (u32, u32)) -> Result<(Resp, impl Future<Output = Result<Upgraded>> + Send)> {
    let mut r = empty(101)?;
    let ctype = if tty || version < (1, 42) { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" };
    let h = r.headers_mut();
    h.insert("content-type", ctype.parse().expect("static"));
    h.insert("connection", "Upgrade".parse().expect("static"));
    h.insert("upgrade", "tcp".parse().expect("static"));
    let up = hyper::upgrade::on(req);
    Ok((r, async move {
        let up = up.await.map_err(|e| Error::Other(format!("upgrade: {e}")))?;
        let p = up.downcast::<TokioIo<UnixStream>>().map_err(|_| Error::Other("unexpected transport".into()))?;
        let s = p.io.into_inner().into_std()?;
        s.set_nonblocking(false)?;
        Ok((s.into(), p.read_buf.to_vec()))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prune_never_takes_more_than_asked() {
        let f = |v: &[(&str, &str)]| Prune::new(&v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>()).unwrap();
        let l: BTreeMap<String, String> = [("a".to_string(), "1".to_string())].into();
        let (old, new) = ("2020-01-01T00:00:00Z", Time::now().to_string());
        assert!(f(&[]).takes(&l, None));
        assert!(f(&[("label", "a")]).takes(&l, None) && f(&[("label", "a=1")]).takes(&l, None));
        assert!(!f(&[("label", "a=2")]).takes(&l, None) && !f(&[("label", "a"), ("label", "b")]).takes(&l, None));
        assert!(!f(&[("label!", "a")]).takes(&l, None) && f(&[("label!", "b")]).takes(&l, None));
        assert!(f(&[("until", "24h")]).takes(&l, Some(old)) && !f(&[("until", "24h")]).takes(&l, Some(&new)));
        assert!(!f(&[("until", "24h")]).takes(&l, None), "without a date it stays");
        assert!(Prune::new(&[("until".into(), "whenever".into())]).is_err());
    }
    #[test]
    fn url_decoding() {
        assert_eq!(decode("a%20b+c%2Fd"), "a b c/d");
        assert_eq!(decode("%"), "%");
        assert_eq!(decode("%zz%4"), "%zz%4");
        assert_eq!(decode("x%41"), "xA");
    }
}
