//! Docker-compatible HTTP API over Unix sockets.
//!
//! Handlers translate between HTTP and [`kanguro_runtime::Engine`]. Consoles are
//! handed over: after the HTTP upgrade the client's socket goes to the
//! container's supervisor, so it survives a daemon restart.

mod containers;
pub mod http;
mod images;
mod system;

pub use http::{Body, serve_connection};

use http::{Req, Resp};
use kanguro_runtime::{Engine, Error, Result};

/// Route one request. The path no longer has its `/v1.xx` prefix.
async fn route(e: Engine, r: Req) -> Result<Resp> {
    let path = r.path.clone();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let m = r.method.as_str().to_string();
    match (m.as_str(), &seg[..]) {
        ("GET" | "HEAD", ["_ping"]) => system::ping(),
        ("GET", ["version"]) => http::json(200, &kanguro_runtime::inspect::version()),
        ("GET", ["info"]) => system::info(e).await,
        ("GET", ["events"]) => system::events(e, r).await,
        ("GET", ["system", "df"]) => system::df(e).await,
        ("POST", ["auth"]) => system::auth(r).await,

        ("GET", ["containers", "json"]) => containers::list(e, r).await,
        ("POST", ["containers", "create"]) => containers::create(e, r).await,
        ("POST", ["containers", "prune"]) => containers::prune(e, r).await,
        ("DELETE", ["containers", id]) => containers::remove(e, r, id).await,
        ("GET", ["containers", id, "json"]) => containers::inspect(e, r, id).await,
        ("GET", ["containers", id, "logs"]) => containers::logs(e, r, id).await,
        ("GET", ["containers", id, "stats"]) => containers::stats(e, r, id).await,
        ("GET", ["containers", id, "top"]) => containers::top(e, r, id).await,
        ("GET", ["containers", id, "changes"]) => containers::changes(e, id).await,
        ("GET", ["containers", id, "export"]) => containers::export(e, id).await,
        ("GET" | "HEAD" | "PUT", ["containers", id, "archive"]) => containers::archive(e, r, id).await,
        ("POST", ["containers", id, "attach"]) => containers::attach(e, r, id).await,
        ("POST", ["containers", id, "wait"]) => containers::wait(e, r, id).await,
        ("POST", ["containers", id, "exec"]) => containers::exec_create(e, r, id).await,
        ("POST", ["containers", id, "update"]) => containers::update(e, r, id).await,
        ("POST", ["containers", id, verb]) => containers::act(e, r, id, verb).await,
        ("POST", ["exec", id, "start"]) => containers::exec_start(e, r, id).await,
        ("POST", ["exec", id, "resize"]) => containers::exec_resize(e, r, id).await,
        ("GET", ["exec", id, "json"]) => containers::exec_inspect(e, id).await,
        ("POST", ["commit"]) => containers::commit(e, r).await,

        ("GET", ["images", "json"]) => images::list(e, r).await,
        ("POST", ["images", "create"]) => images::create(e, r).await,
        ("POST", ["images", "load"]) => images::load(e, r).await,
        ("GET", ["images", "get"]) => images::save(e, r, None).await,
        ("GET", ["images", "search"]) => images::search(r).await,
        ("POST", ["images", "prune"]) => images::prune(e, r).await,
        // Image names contain slashes.
        ("GET", ["images", name @ .., "json"]) if !name.is_empty() => images::inspect(e, name.join("/")).await,
        ("GET", ["images", name @ .., "history"]) if !name.is_empty() => images::history(e, name.join("/")).await,
        ("GET", ["images", name @ .., "get"]) if !name.is_empty() => images::save(e, r, Some(name.join("/"))).await,
        ("POST", ["images", name @ .., "push"]) if !name.is_empty() => images::push(e, r, name.join("/")).await,
        ("POST", ["images", name @ .., "tag"]) if !name.is_empty() => images::tag(e, r, name.join("/")).await,
        ("DELETE", ["images", name @ ..]) if !name.is_empty() => images::remove(e, r, name.join("/")).await,
        ("GET", ["distribution", name @ .., "json"]) if !name.is_empty() => images::distribution(r, name.join("/")).await,
        ("POST", ["build"]) => images::build(e, r).await,
        ("POST", ["build", "prune"]) => images::build_prune(e).await,

        ("GET", ["networks"]) => system::networks(e, r).await,
        ("POST", ["networks", "create"]) => system::network_create(e, r).await,
        ("POST", ["networks", "prune"]) => system::network_prune(e, r).await,
        ("GET", ["networks", id]) => system::network_inspect(e, id).await,
        ("DELETE", ["networks", id]) => system::network_remove(e, id).await,
        ("POST", ["networks", id, "connect"]) => system::network_connect(e, r, id, true).await,
        ("POST", ["networks", id, "disconnect"]) => system::network_connect(e, r, id, false).await,

        ("GET", ["volumes"]) => system::volumes(e, r).await,
        ("POST", ["volumes", "create"]) => system::volume_create(e, r).await,
        ("POST", ["volumes", "prune"]) => system::volume_prune(e, r).await,
        ("GET", ["volumes", n]) => system::volume_inspect(e, n).await,
        ("DELETE", ["volumes", n]) => system::volume_remove(e, r, n).await,

        ("GET", ["plugins"]) => http::json(200, &serde_json::json!([])),
        (_, ["swarm" | "nodes" | "services" | "tasks" | "secrets" | "configs", ..]) => {
            Ok(http::error(503, "This node is not a swarm manager. Kanguro does not implement Swarm; use Compose instead."))
        }
        (_, ["session" | "grpc", ..]) => {
            Ok(http::error(404, "BuildKit sessions are not supported; build with DOCKER_BUILDKIT=0 or `kanguro build`"))
        }
        _ => Err(Error::NotFound("page not found".into())),
    }
}
