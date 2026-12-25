//! `exec` instances. The record is a small file under `/run`; the process itself
//! belongs to the container's supervisor.

use crate::client::{Conn, ExecReq, Reply, Request};
use crate::types::Status;
use crate::{Engine, Error, Result};
use kanguro_image::fsutil::{random_hex, read_json, write_json};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExecRecord {
    pub id: String,
    pub container_id: String,
    pub req: ExecReq,
    pub started: bool,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub pid: i32,
}

impl Engine {
    pub fn exec_create(&self, key: &str, mut req: ExecReq) -> Result<String> {
        let c = self.find(key)?;
        match self.state(&c.id).status {
            Status::Running => {}
            Status::Paused => return Err(Error::Conflict(format!("container {} is paused, unpause the container before exec", c.name))),
            _ => return Err(Error::Conflict(format!("container {} is not running", c.id))),
        }
        if req.argv.first().is_none_or(String::is_empty) {
            return Err(Error::Invalid("No exec command specified".into()));
        }
        self.exec_sweep();
        req.id = random_hex(32);
        let r = ExecRecord { id: req.id.clone(), container_id: c.id.clone(), req, ..Default::default() };
        write_json(&self.paths.exec_file(&r.id), &r)?;
        self.container_event(&c, &format!("exec_create: {}", r.req.argv.join(" ")), &[("execID", r.id.clone())]);
        Ok(r.id)
    }
    pub fn exec_get(&self, id: &str) -> Result<ExecRecord> {
        let missing = || Error::NotFound(format!("No such exec instance: {id}"));
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(missing());
        }
        let mut r: ExecRecord = read_json(&self.paths.exec_file(id)).map_err(|_| missing())?;
        if r.running && !self.state(&r.container_id).status.is_up() {
            (r.running, r.exit_code) = (false, r.exit_code.or(Some(137)));
        }
        Ok(r)
    }
    /// Start it. The process talks directly to `fd` when there is one.
    pub fn exec_start(&self, id: &str, fd: Option<OwnedFd>, tweak: impl FnOnce(&mut ExecReq)) -> Result<i32> {
        let mut r = self.exec_get(id)?;
        if r.started {
            return Err(Error::Conflict(format!("exec instance {id} has already run")));
        }
        tweak(&mut r.req);
        r.started = true;
        write_json(&self.paths.exec_file(id), &r)?;
        let mut c = Conn::open(&self.paths.shim_socket(&r.container_id))
            .ok_or_else(|| Error::Conflict(format!("container {} is not running", r.container_id)))?;
        let raw: Vec<i32> = fd.iter().map(|f| f.as_raw_fd()).collect();
        c.send(&Request::Exec(r.req), &raw)?;
        match c.recv()? {
            Reply::Pid(p) => Ok(p),
            _ => Err(Error::Conflict(format!("container {} is not running", r.container_id))),
        }
    }
    pub fn exec_resize(&self, id: &str, h: u16, w: u16) -> Result<()> {
        let r = self.exec_get(id)?;
        let mut c =
            Conn::open(&self.paths.shim_socket(&r.container_id)).ok_or_else(|| Error::Conflict("container is not running".into()))?;
        c.call(&Request::ExecResize { id: id.into(), h, w }).map(|_| ())
    }
    /// Wait for the end and return the exit code.
    pub fn exec_wait(&self, id: &str) -> Result<i32> {
        let mut nap = 2;
        loop {
            let r = self.exec_get(id)?;
            if let Some(c) = r.exit_code {
                return Ok(c);
            }
            std::thread::sleep(Duration::from_millis(nap));
            nap = (nap * 2).min(100);
        }
    }

    // Called by the supervisor. Health probes have no record: ignored.
    pub(crate) fn exec_started(&self, id: &str, pid: i32) {
        self.exec_edit(id, |r| (r.started, r.running, r.pid) = (true, true, pid));
    }
    pub(crate) fn exec_finished(&self, id: &str, code: i32) {
        self.exec_edit(id, |r| (r.started, r.running, r.pid, r.exit_code) = (true, false, 0, Some(code)));
    }
    fn exec_edit(&self, id: &str, f: impl FnOnce(&mut ExecRecord)) {
        let p = self.paths.exec_file(id);
        if let Ok(mut r) = read_json::<ExecRecord>(&p) {
            f(&mut r);
            let _ = write_json(&p, &r);
        }
    }
    /// Forget finished instances after five minutes, like Docker.
    fn exec_sweep(&self) {
        for e in fs::read_dir(self.paths.run.join("exec")).into_iter().flatten().flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 300);
            if old && read_json::<ExecRecord>(&e.path()).is_ok_and(|r| !r.running || !self.paths.container(&r.container_id).exists()) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}
