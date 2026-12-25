//! `/containers`, `/exec` and `/commit`.

use crate::http::{BodyWriter, Prune, Req, Resp, blocking, empty, full, hijack, json, resp, stream, stream_with};
use base64::Engine as _;
use bytes::Bytes;
use kanguro_image::{ContainerConfig, Reference};
use kanguro_runtime::client::{AttachReq, ExecReq};
use kanguro_runtime::engine::WaitFor;
use kanguro_runtime::inspect::parse_time;
use kanguro_runtime::logs::ReadOpts;
use kanguro_runtime::shim::frame;
use kanguro_runtime::{Container, CreateBody, Engine, Error, Resources, RestartPolicy, Result, State, Status, stats as st};
use serde::Deserialize;
use serde_json::{Value, json as j};
use std::time::Duration;

pub async fn list(e: Engine, r: Req) -> Result<Resp> {
    let f = r.filters(&[
        "ancestor",
        "before",
        "expose",
        "exited",
        "health",
        "id",
        "isolation",
        "is-task",
        "label",
        "name",
        "network",
        "publish",
        "since",
        "status",
        "volume",
    ])?;
    let all = r.flag("all") || f.iter().any(|(k, _)| k == "status" || k == "exited");
    let limit = r.num("limit")?.filter(|n| *n > 0);
    let size = r.flag("size");
    let v = blocking(move || {
        let mut v: Vec<(Container, State)> = Vec::new();
        for c in e.containers()? {
            let s = e.state(&c.id);
            if (all || limit.is_some() || s.status.is_up() || s.status == Status::Restarting) && matches(&e, &c, &s, &f) {
                v.push((c, s));
            }
        }
        if let Some(n) = limit {
            v.truncate(n as usize);
        }
        Ok(v.iter().map(|(c, s)| e.summary(c, s, size)).collect::<Vec<_>>())
    })
    .await?;
    json(200, &v)
}

fn matches(e: &Engine, c: &Container, s: &State, f: &[(String, String)]) -> bool {
    kanguro_runtime::inspect::matches(e, c, s, f)
}

pub async fn create(e: Engine, r: Req) -> Result<Resp> {
    let name = r.q("name").map(str::to_string);
    let b: CreateBody = r.json().await?;
    let c = blocking(move || e.create(name.as_deref(), b)).await?;
    json(201, &j!({"Id": c.id, "Warnings": c.warnings}))
}

pub async fn inspect(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let (id, size) = (id.to_string(), r.flag("size"));
    json(200, &blocking(move || e.inspect(&id, size)).await?)
}

pub async fn remove(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let (id, force, v) = (id.to_string(), r.flag("force"), r.flag("v"));
    blocking(move || e.remove(&id, force, v)).await?;
    empty(204)
}

pub async fn prune(e: Engine, r: Req) -> Result<Resp> {
    let f = Prune::new(&r.filters(Prune::FILTERS)?)?;
    let v = blocking(move || {
        let (mut out, mut n) = (Vec::new(), 0);
        for c in e.containers()? {
            let s = e.state(&c.id);
            if matches!(s.status, Status::Exited | Status::Created | Status::Dead) && f.takes(&c.config.labels, Some(&c.created)) {
                n += kanguro_image::fsutil::dir_size(&e.paths.container(&c.id));
                e.remove(&c.id, false, false)?;
                out.push(c.id);
            }
        }
        Ok(j!({"ContainersDeleted": out, "SpaceReclaimed": n}))
    })
    .await?;
    json(200, &v)
}

/// start, stop, restart, kill, rename, pause, unpause and resize.
pub async fn act(e: Engine, r: Req, id: &str, verb: &str) -> Result<Resp> {
    let id = id.to_string();
    let signal = r.q("signal").filter(|s| !s.is_empty()).map(str::to_string);
    let t = r.num("t")?;
    match verb {
        "start" => blocking(move || e.start(&id)).await?,
        "stop" => blocking(move || e.stop(&id, signal, t).map(|_| ())).await?,
        "restart" => blocking(move || e.restart(&id, signal, t)).await?,
        "kill" => blocking(move || e.kill(&id, signal.as_deref().unwrap_or("SIGKILL"))).await?,
        "pause" => blocking(move || e.pause(&id, true)).await?,
        "unpause" => blocking(move || e.pause(&id, false)).await?,
        "rename" => {
            let n = r.q("name").unwrap_or("").to_string();
            blocking(move || e.rename(&id, &n)).await?
        }
        "resize" => {
            let (h, w) = (r.num("h")?.unwrap_or(0) as u16, r.num("w")?.unwrap_or(0) as u16);
            blocking(move || e.resize(&id, h, w)).await?;
            return empty(200);
        }
        _ => return Err(Error::NotFound("page not found".into())),
    }
    empty(204)
}

pub async fn update(e: Engine, r: Req, id: &str) -> Result<Resp> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct U {
        #[serde(flatten)]
        res: Resources,
        restart_policy: Option<RestartPolicy>,
    }
    let id = id.to_string();
    let u: U = r.json().await?;
    let w = blocking(move || e.update(&id, &u.res, u.restart_policy)).await?;
    json(200, &j!({"Warnings": w}))
}

pub async fn wait(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let what = match r.q("condition").unwrap_or("") {
        "" | "not-running" => WaitFor::NotRunning,
        "next-exit" => WaitFor::NextExit,
        "removed" => WaitFor::Removed,
        c => return Err(Error::Invalid(format!("invalid condition: {c:?}"))),
    };
    let e2 = e.clone();
    let w = blocking(move || {
        let c = e2.find(&id)?;
        e2.wait_begin(&c.id, what)
    })
    .await?;
    // Headers go out now: clients rely on them to know the wait is registered.
    let fd = w.fd().and_then(|f| nix::unistd::dup(borrow(&f)).ok());
    let (tx, body) = stream_with(move || {
        if let Some(f) = fd {
            use std::os::fd::AsRawFd;
            let _ = nix::sys::socket::shutdown(f.as_raw_fd(), nix::sys::socket::Shutdown::Both);
        }
    });
    tokio::task::spawn_blocking(move || {
        let v = match w.finish() {
            Ok(c) => j!({"StatusCode": c}),
            Err(e) => j!({"StatusCode": -1, "Error": {"Message": e.to_string()}}),
        };
        let _ = tx.blocking_send(Ok(format!("{v}\n").into()));
    });
    Ok(resp(200, "application/json", body))
}
fn borrow(f: &i32) -> std::os::fd::BorrowedFd<'_> {
    // SAFETY: the waiter that owns this descriptor is alive in the caller.
    unsafe { std::os::fd::BorrowedFd::borrow_raw(*f) }
}

/// Without an upgrade, Docker always answers attach and exec with this type.
const RAW: &str = "application/vnd.docker.raw-stream";
fn log_ctype(tty: bool, v: (u32, u32)) -> &'static str {
    if tty || v < (1, 42) { "application/vnd.docker.raw-stream" } else { "application/vnd.docker.multiplexed-stream" }
}
fn timestamp(s: Option<&str>) -> Option<kanguro_image::time::Time> {
    let s = s.filter(|s| !s.is_empty() && *s != "0")?;
    if let Some(t) = parse_time(s) {
        return Some(t);
    }
    let (sec, frac) = s.split_once('.').unwrap_or((s, "0"));
    let mut n = frac.chars().take(9).collect::<String>();
    while n.len() < 9 {
        n.push('0');
    }
    kanguro_image::time::Time::from_unix(sec.parse().ok()?, n.parse().ok()?)
}

pub async fn logs(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    if !r.flag("stdout") && !r.flag("stderr") {
        return Err(Error::Invalid("must specify at least one of 'stdout' or 'stderr'".into()));
    }
    let tail = match r.q("tail") {
        None | Some("" | "all") => None,
        Some(n) => n.parse::<i64>().ok().filter(|n| *n >= 0).map(|n| n as usize),
    };
    let o = ReadOpts {
        stdout: r.flag("stdout"),
        stderr: r.flag("stderr"),
        follow: r.flag("follow"),
        timestamps: r.flag("timestamps"),
        tail,
        since: timestamp(r.q("since")),
        until: timestamp(r.q("until")),
    };
    let (e2, id2) = (e.clone(), id.clone());
    let c = blocking(move || e2.find(&id2)).await?;
    if c.log_driver() == "none" {
        return Err(Error::Unsupported("configured logging driver does not support reading".into()));
    }
    let tty = c.config.tty;
    let (tx, body) = stream();
    tokio::task::spawn_blocking(move || {
        let path = e.log_path(&c);
        let gone = tx.clone();
        let mut buf = Vec::with_capacity(32 << 10);
        let mut last = std::time::Instant::now();
        let follow = o.follow;
        let _ = kanguro_runtime::logs::read(
            &path,
            &o,
            || {
                let s = e.raw_state(&c.id).status;
                !gone.is_closed() && (s.is_up() || s == Status::Restarting) && e.state(&c.id).status != Status::Exited
            },
            |err, b| {
                frame(&mut buf, tty, 1 + err as u8, b);
                // Batch history, but never delay live output.
                if follow || buf.len() > 24 << 10 || last.elapsed() > Duration::from_millis(20) {
                    last = std::time::Instant::now();
                    tx.blocking_send(Ok(Bytes::copy_from_slice(&buf))).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
                    buf.clear();
                }
                Ok(())
            },
        );
        if !buf.is_empty() {
            let _ = tx.blocking_send(Ok(buf.into()));
        }
    });
    Ok(resp(200, log_ctype(tty, r.version), body))
}

pub async fn stats(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let e2 = e.clone();
    let c = blocking(move || e2.find(&id)).await?;
    let stream_it = r.q("stream").is_none_or(|_| r.flag("stream"));
    let one_shot = r.flag("one-shot");
    let sample = move |e: &Engine, c: &Container, prev: Option<&Value>| {
        let s = e.state(&c.id);
        s.status.is_up().then(|| st::sample(&c.id, &c.name, &e.cgroup_of(c), s.pid, !c.host_config.net_is_shared(), prev))
    };
    if !stream_it {
        let v = blocking(move || {
            let Some(first) = sample(&e, &c, None) else { return Ok(st::stopped(&c.id, &c.name)) };
            if one_shot {
                return Ok(first);
            }
            std::thread::sleep(Duration::from_secs(1));
            Ok(sample(&e, &c, Some(&first)).unwrap_or(first))
        })
        .await?;
        return json(200, &v);
    }
    let (tx, body) = stream();
    tokio::spawn(async move {
        let mut prev: Option<Value> = None;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (e2, c2, p) = (e.clone(), c.clone(), prev.take());
            // Sampling only reads a few files in memory: cheap enough inline.
            let Some(v) = sample(&e2, &c2, p.as_ref()) else {
                // Not started yet: wait for it. Stopped: end the stream.
                // Removed: nothing will ever come (Wings recreates containers often).
                if e.raw_state(&c.id).status == Status::Created && !tx.is_closed() && e.find(&c.id).is_ok() {
                    continue;
                }
                break;
            };
            if tx.send(Ok(format!("{v}\n").into())).await.is_err() {
                break;
            }
            prev = Some(v);
        }
    });
    Ok(resp(200, "application/json", body))
}

pub async fn top(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let (id, a) = (id.to_string(), r.q("ps_args").unwrap_or("").to_string());
    let (t, p) = blocking(move || e.top(&id, &a)).await?;
    json(200, &j!({"Titles": t, "Processes": p}))
}

pub async fn changes(e: Engine, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let v = blocking(move || e.changes(&id)).await?;
    json(200, &v.into_iter().map(|(k, p)| j!({"Kind": k, "Path": p})).collect::<Vec<_>>())
}

/// Stream the output of a blocking producer. Errors after the first byte can
/// only be signalled by cutting the connection.
pub async fn tar_stream(f: impl FnOnce(&mut dyn std::io::Write) -> Result<()> + Send + 'static) -> Result<Resp> {
    let (tx, body) = stream();
    let end = tx.clone();
    tokio::task::spawn_blocking(move || {
        let mut w = std::io::BufWriter::with_capacity(64 << 10, BodyWriter(tx));
        let r = f(&mut w).and_then(|()| std::io::Write::flush(&mut w).map_err(Into::into));
        if let Err(e) = r {
            tracing::warn!("stream failed: {e}");
            let _ = end.blocking_send(Err(std::io::Error::other(e.to_string())));
        }
    });
    Ok(resp(200, "application/x-tar", body))
}

pub async fn export(e: Engine, id: &str) -> Result<Resp> {
    let (id, e2) = (id.to_string(), e.clone());
    let c = blocking(move || e2.find(&id)).await?;
    tar_stream(move |w| e.export(&c.id, w)).await
}

pub async fn archive(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let path = r.q("path").filter(|p| !p.is_empty()).ok_or_else(|| Error::Invalid("missing parameter: path".into()))?.to_string();
    if r.method == hyper::Method::PUT {
        let keep = r.flag("copyUIDGID");
        let mut rd = r.reader();
        blocking(move || {
            e.copy_in(&id, &path, &mut rd, keep)?;
            std::io::copy(&mut rd, &mut std::io::sink())?;
            Ok(())
        })
        .await?;
        return empty(200);
    }
    let (e2, id2, p2) = (e.clone(), id.clone(), path.clone());
    let stat = blocking(move || e2.path_stat(&id2, &p2)).await?;
    let h = base64::engine::general_purpose::STANDARD.encode(stat.to_string());
    let mut out = if r.method == hyper::Method::HEAD {
        resp(200, "application/json", full(Bytes::new()))
    } else {
        tar_stream(move |w| e.copy_out(&id, &path, w)).await?
    };
    out.headers_mut().insert("x-docker-container-path-stat", h.parse().map_err(|_| Error::Other("bad header".into()))?);
    Ok(out)
}

pub async fn attach(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let (id, e2) = (id.to_string(), e.clone());
    let c = blocking(move || e2.find(&id)).await?;
    let a = AttachReq {
        stdin: r.flag("stdin") && c.config.open_stdin,
        stdout: r.flag("stdout"),
        stderr: r.flag("stderr"),
        logs: r.flag("logs"),
        stream: r.flag("stream"),
        detach_keys: r.q("detachKeys").filter(|k| !k.is_empty()).map(str::to_string),
        leftover: vec![],
    };
    let cid = c.id.clone();
    // The slot is reserved before answering: nothing printed between our reply
    // and the hand-over is lost.
    let slot = blocking(move || e.attach_begin(&cid, a)).await?;
    if !r.header("upgrade").is_empty() {
        let (resp, fut) = hijack(r.inner, c.config.tty, r.version)?;
        tokio::spawn(async move {
            match fut.await {
                Ok((fd, left)) => {
                    if let Err(e) = blocking(move || slot.hand_over(fd, left)).await {
                        tracing::warn!("attach: {e}");
                    }
                }
                Err(e) => tracing::debug!("attach: {e}"),
            }
        });
        return Ok(resp);
    }
    // No upgrade requested (curl, very old clients): output only.
    let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
    blocking(move || slot.hand_over(theirs.into(), vec![])).await?;
    let (tx, body) = stream();
    pump(mine, tx)?;
    Ok(resp(200, RAW, body))
}
fn pump(s: std::os::unix::net::UnixStream, tx: crate::http::Tx) -> Result<()> {
    s.set_nonblocking(true)?;
    let mut s = tokio::net::UnixStream::from_std(s)?;
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut b = vec![0u8; 32 << 10];
        while let Ok(n) = s.read(&mut b).await
            && n > 0
            && tx.send(Ok(Bytes::copy_from_slice(&b[..n]))).await.is_ok()
        {}
    });
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ExecCreate {
    attach_stdin: bool,
    attach_stdout: bool,
    attach_stderr: bool,
    detach_keys: Option<String>,
    tty: bool,
    #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
    env: Vec<String>,
    #[serde(deserialize_with = "kanguro_image::config::de_opt_vec")]
    cmd: Option<Vec<String>>,
    #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
    privileged: bool,
    #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
    user: String,
    #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
    working_dir: String,
}
pub async fn exec_create(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let b: ExecCreate = r.json().await?;
    let x = ExecReq {
        argv: b.cmd.unwrap_or_default(),
        env: b.env,
        user: b.user,
        cwd: b.working_dir,
        tty: b.tty,
        privileged: b.privileged,
        stdin: b.attach_stdin,
        stdout: b.attach_stdout,
        stderr: b.attach_stderr,
        detach_keys: b.detach_keys.filter(|k| !k.is_empty()),
        ..Default::default()
    };
    json(201, &j!({"Id": blocking(move || e.exec_create(&id, x)).await?}))
}

pub async fn exec_start(e: Engine, mut r: Req, id: &str) -> Result<Resp> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct S {
        detach: bool,
        tty: bool,
        console_size: Option<Vec<u16>>,
    }
    use http_body_util::BodyExt;
    let id = id.to_string();
    let upgrade = !r.header("upgrade").is_empty();
    let body =
        http_body_util::Limited::new(r.inner.body_mut(), 1 << 20).collect().await.map_err(|e| Error::Invalid(e.to_string()))?.to_bytes();
    let s: S = if body.is_empty() {
        S::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| Error::Invalid(format!("invalid JSON: {e}")))?
    };
    let (e2, id2) = (e.clone(), id.clone());
    let x = blocking(move || e2.exec_get(&id2)).await?;
    if x.started {
        return Err(Error::Conflict(format!("exec instance {id} has already run")));
    }
    let size = s.console_size.filter(|v| v.len() == 2 && v[0] > 0).map(|v| (v[0], v[1]));
    if s.detach {
        blocking(move || e.exec_start(&id, None, |_| {}).map(|_| ())).await?;
        return empty(200);
    }
    let tty = s.tty || x.req.tty;
    if upgrade {
        let (resp, fut) = hijack(r.inner, tty, r.version)?;
        tokio::spawn(async move {
            match fut.await {
                Ok((fd, left)) => {
                    // A failure to start is written to the stream and recorded.
                    if let Err(e) = blocking(move || e.exec_start(&id, Some(fd), |q| (q.leftover, q.size) = (left, size))).await {
                        tracing::debug!("exec: {e}");
                    }
                }
                Err(e) => tracing::debug!("exec: {e}"),
            }
        });
        return Ok(resp);
    }
    let (mine, theirs) = std::os::unix::net::UnixStream::pair()?;
    let (tx, body) = stream();
    pump(mine, tx)?;
    tokio::spawn(blocking(move || e.exec_start(&id, Some(theirs.into()), |q| (q.stdin, q.size) = (false, size))));
    Ok(resp(200, RAW, body))
}

pub async fn exec_resize(e: Engine, r: Req, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let (h, w) = (r.num("h")?.unwrap_or(0) as u16, r.num("w")?.unwrap_or(0) as u16);
    // The CLI may resize a moment before the process exists.
    blocking(move || {
        for _ in 0..50 {
            match e.exec_resize(&id, h, w) {
                Err(Error::NotFound(_)) if e.exec_get(&id).is_ok_and(|x| x.exit_code.is_none()) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                r => return r,
            }
        }
        Ok(())
    })
    .await?;
    empty(200)
}

pub async fn exec_inspect(e: Engine, id: &str) -> Result<Resp> {
    let id = id.to_string();
    let x = blocking(move || e.exec_get(&id)).await?;
    json(
        200,
        &j!({"ID": x.id, "Running": x.running, "ExitCode": x.exit_code, "Pid": x.pid, "ContainerID": x.container_id, "CanRemove": x.exit_code.is_some(), "DetachKeys": "",
            "OpenStdin": x.req.stdin, "OpenStdout": x.req.stdout, "OpenStderr": x.req.stderr,
            "ProcessConfig": {"tty": x.req.tty, "entrypoint": x.req.argv.first(), "arguments": x.req.argv.get(1..), "privileged": x.req.privileged, "user": x.req.user}}),
    )
}

pub async fn commit(e: Engine, r: Req) -> Result<Resp> {
    let g = |k: &str| r.q(k).filter(|v| !v.is_empty()).map(str::to_string);
    let id = g("container").ok_or_else(|| Error::Invalid("missing parameter: container".into()))?;
    let name = g("repo").map(|n| Reference::parse(&format!("{n}:{}", g("tag").unwrap_or_else(|| "latest".into())))).transpose()?;
    let (author, msg, pause) = (g("author"), g("comment"), r.q("pause").is_none_or(|_| r.flag("pause")));
    let cfg: Option<ContainerConfig> = r.json_or_default().await?;
    let i = blocking(move || {
        // An empty object means "keep the container's configuration".
        let cfg = cfg.filter(|c| c.cmd.is_some() || c.entrypoint.is_some() || !c.env.is_empty() || !c.labels.is_empty());
        e.commit(&id, name.as_ref(), author, msg, cfg, pause)
    })
    .await?;
    json(201, &j!({"Id": i.id}))
}
