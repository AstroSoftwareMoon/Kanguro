//! System, events, networks and volumes.

use crate::http::{Prune, Req, Resp, blocking, empty, full, json, resp, stream};
use kanguro_image::creds::Credentials;
use kanguro_net::{CreateNetwork, Ipam};
use kanguro_runtime::inspect::{disk_usage, info as engine_info};
use kanguro_runtime::{EndpointSettings, Engine, Error, Result, StrMap, events as ev};
use serde::Deserialize;
use serde_json::json as j;
use std::time::Duration;

pub fn ping() -> Result<Resp> {
    let mut r = resp(200, "text/plain; charset=utf-8", full("OK"));
    let h = r.headers_mut();
    for (k, v) in
        [("builder-version", "1"), ("swarm", "inactive"), ("cache-control", "no-cache, no-store, must-revalidate"), ("pragma", "no-cache")]
    {
        h.insert(k, v.parse().expect("static"));
    }
    Ok(r)
}
pub async fn info(e: Engine) -> Result<Resp> {
    json(200, &blocking(move || engine_info(&e)).await?)
}
pub async fn df(e: Engine) -> Result<Resp> {
    json(200, &blocking(move || disk_usage(&e)).await?)
}
pub async fn auth(r: Req) -> Result<Resp> {
    let c: Credentials = r.json().await?;
    let server = c.serveraddress.trim_start_matches("https://").split('/').next().unwrap_or("").replace("index.docker.io", "docker.io");
    let server = if server.is_empty() { "docker.io".into() } else { server };
    kanguro_image::registry::Client::new(Some(c))?.check_login(&server).await?;
    json(200, &j!({"Status": "Login Succeeded", "IdentityToken": ""}))
}

fn nanos(s: Option<&str>) -> Option<i64> {
    let s = s.filter(|s| !s.is_empty())?;
    if let Some(t) = kanguro_runtime::inspect::parse_time(s) {
        return Some(t.nanos());
    }
    let (a, b) = s.split_once('.').unwrap_or((s, ""));
    let frac: String = b.chars().chain("000000000".chars()).take(9).collect();
    Some(a.parse::<i64>().ok()? * 1_000_000_000 + frac.parse::<i64>().ok()?)
}
pub async fn events(e: Engine, r: Req) -> Result<Resp> {
    let (since, until, f) = (
        nanos(r.q("since")),
        nanos(r.q("until")),
        r.filters(&[
            "config",
            "container",
            "daemon",
            "event",
            "image",
            "label",
            "network",
            "node",
            "plugin",
            "scope",
            "secret",
            "service",
            "type",
            "volume",
        ])?,
    );
    let mut t = ev::Tail::new(&e.paths, since.is_some());
    let (tx, body) = stream();
    tokio::spawn(async move {
        loop {
            for v in t.poll().unwrap_or_default() {
                let at = v["timeNano"].as_i64().unwrap_or(0);
                if since.is_some_and(|s| at < s) || !ev::matches(&v, &f) {
                    continue;
                }
                if until.is_some_and(|u| at > u) {
                    return;
                }
                if tx.send(Ok(format!("{v}\n").into())).await.is_err() {
                    return;
                }
            }
            if tx.is_closed() || until.is_some_and(|u| kanguro_image::time::Time::now().nanos() > u) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    Ok(resp(200, "application/json", body))
}

// --- networks ------------------------------------------------------------------

pub async fn networks(e: Engine, r: Req) -> Result<Resp> {
    let f = r.filters(&["dangling", "driver", "id", "label", "name", "scope", "type"])?;
    let v = blocking(move || {
        Ok(e.nets
            .list()?
            .iter()
            .filter(|n| {
                let vals = |k: &str| f.iter().filter(|x| x.0 == k).map(|x| x.1.as_str()).collect::<Vec<_>>();
                let any = |k: &str, t: &dyn Fn(&str) -> bool| {
                    let v = vals(k);
                    v.is_empty() || v.iter().any(|x| t(x))
                };
                let builtin = matches!(n.name.as_str(), "bridge" | "host" | "none");
                any("name", &|x| {
                    n.name.contains(x.trim_matches(['^', '$']))
                        && (!x.starts_with('^') || n.name.starts_with(x.trim_matches(['^', '$'])))
                        && (!x.ends_with('$') || n.name.ends_with(x.trim_matches(['^', '$'])))
                }) && any("id", &|x| n.id.starts_with(x))
                    && any("driver", &|x| n.driver == x)
                    && any("type", &|x| (x == "builtin") == builtin)
                    && any("scope", &|x| x == "local")
                    && vals("label")
                        .iter()
                        .all(|l| l.split_once('=').map_or(n.labels.contains_key(*l), |(a, b)| n.labels.get(a).is_some_and(|v| v == b)))
            })
            .map(|n| e.network_json(n, false))
            .collect::<Vec<_>>())
    })
    .await?;
    json(200, &v)
}
pub async fn network_inspect(e: Engine, id: &str) -> Result<Resp> {
    let id = id.to_string();
    json(200, &blocking(move || e.nets.get(&id).map(|n| e.network_json(&n, true))).await?)
}
pub async fn network_create(e: Engine, r: Req) -> Result<Resp> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct C {
        name: String,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        driver: String,
        internal: Option<bool>,
        attachable: Option<bool>,
        #[serde(rename = "EnableIPv6")]
        enable_ipv6: Option<bool>,
        #[serde(rename = "IPAM")]
        ipam: Option<Ipam>,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        options: StrMap,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        labels: StrMap,
    }
    let c: C = r.json().await?;
    let id = blocking(move || {
        let n = e.nets.create(CreateNetwork {
            name: c.name,
            driver: c.driver,
            enable_ipv6: c.enable_ipv6.unwrap_or(false),
            internal: c.internal.unwrap_or(false),
            attachable: c.attachable.unwrap_or(false),
            ipam: c.ipam.unwrap_or_default(),
            options: c.options,
            labels: c.labels,
        })?;
        ev::emit(&e.paths, "network", "create", &n.id, [("name".to_string(), n.name), ("type".to_string(), n.driver)].into());
        Ok(n.id)
    })
    .await?;
    json(201, &j!({"Id": id, "Warning": ""}))
}
pub async fn network_remove(e: Engine, id: &str) -> Result<Resp> {
    let id = id.to_string();
    blocking(move || {
        let n = e.nets.remove(&id)?;
        ev::emit(&e.paths, "network", "destroy", &n.id, [("name".to_string(), n.name)].into());
        Ok(())
    })
    .await?;
    empty(204)
}
pub async fn network_connect(e: Engine, r: Req, id: &str, on: bool) -> Result<Resp> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct C {
        container: String,
        force: bool,
        endpoint_config: Option<EndpointSettings>,
    }
    let id = id.to_string();
    let c: C = r.json().await?;
    blocking(move || {
        if on {
            return e.connect_network(&id, &c.container, c.endpoint_config.unwrap_or_default());
        }
        match e.disconnect_network(&id, &c.container) {
            Err(Error::Forbidden(_)) if c.force => Ok(()),
            r => r,
        }
    })
    .await?;
    empty(200)
}
pub async fn network_prune(e: Engine, r: Req) -> Result<Resp> {
    let f = Prune::new(&r.filters(Prune::FILTERS)?)?;
    let v = blocking(move || {
        let used: Vec<String> = e.containers()?.into_iter().flat_map(|c| c.networks.into_keys()).collect();
        let mut out = Vec::new();
        for n in e.nets.list()? {
            if n.is_bridge()
                && n.name != "bridge"
                && !used.contains(&n.name)
                && f.takes(&n.labels, Some(&n.created))
                && e.nets.state(&n.id).endpoints.is_empty()
            {
                e.nets.remove(&n.id)?;
                out.push(n.name);
            }
        }
        Ok(out)
    })
    .await?;
    json(200, &j!({"NetworksDeleted": v}))
}

// --- volumes --------------------------------------------------------------------

pub async fn volumes(e: Engine, r: Req) -> Result<Resp> {
    let f = r.filters(&["dangling", "driver", "label", "name"])?;
    let v = blocking(move || {
        Ok(e.volumes
            .list()?
            .into_iter()
            .filter(|v| {
                f.iter().all(|(k, x)| match k.as_str() {
                    "name" => v.name.contains(x.as_str()),
                    "driver" => v.driver == *x,
                    "dangling" => e.volume_users(&v.name).is_empty() == !matches!(x.as_str(), "false" | "0"),
                    "label" => v
                        .labels
                        .as_ref()
                        .is_some_and(|l| x.split_once('=').map_or(l.contains_key(x), |(a, b)| l.get(a).is_some_and(|y| y == b))),
                    _ => true,
                })
            })
            .collect::<Vec<_>>())
    })
    .await?;
    json(200, &j!({"Volumes": v, "Warnings": null}))
}
pub async fn volume_inspect(e: Engine, n: &str) -> Result<Resp> {
    let n = n.to_string();
    json(200, &blocking(move || e.volumes.get(&n)).await?)
}
pub async fn volume_create(e: Engine, r: Req) -> Result<Resp> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct C {
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        name: String,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        driver: String,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        driver_opts: StrMap,
        #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
        labels: StrMap,
    }
    let c: C = r.json_or_default().await?;
    let v = blocking(move || {
        let v = e.volumes.create(&c.name, &c.driver, c.driver_opts, c.labels)?;
        ev::emit(&e.paths, "volume", "create", &v.name, StrMap::new());
        Ok(v)
    })
    .await?;
    json(201, &v)
}
pub async fn volume_remove(e: Engine, r: Req, n: &str) -> Result<Resp> {
    let (n, force) = (n.to_string(), r.flag("force"));
    blocking(move || e.remove_volume(&n, force)).await?;
    empty(204)
}
pub async fn volume_prune(e: Engine, r: Req) -> Result<Resp> {
    // Since API 1.42 only anonymous volumes are pruned unless `all` is given.
    let f = r.filters(Prune::FILTERS)?;
    let all = r.version < (1, 42) || f.iter().any(|(k, v)| k == "all" && !matches!(v.as_str(), "false" | "0"));
    let f = Prune::new(&f)?;
    let v = blocking(move || {
        let (mut out, mut n) = (Vec::new(), 0);
        for x in e.volumes.list()? {
            if (all || x.is_anonymous())
                && f.takes(x.labels.as_ref().unwrap_or(&StrMap::new()), Some(&x.created_at))
                && e.volume_users(&x.name).is_empty()
            {
                n += kanguro_image::fsutil::dir_size(&e.volumes.data(&x.name));
                e.remove_volume(&x.name, false)?;
                out.push(x.name);
            }
        }
        Ok(j!({"VolumesDeleted": out, "SpaceReclaimed": n}))
    })
    .await?;
    json(200, &v)
}
