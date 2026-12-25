//! Control protocol between the engine and a container's supervisor.
//!
//! Length-prefixed JSON over a Unix socket. File descriptors travel with the
//! messages: an attached client's own connection is handed to the supervisor,
//! which then talks to it directly. That is why a console opened through the API
//! keeps working while the daemon restarts.

use crate::{Error, Result};
use nix::cmsg_space;
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
use serde::{Deserialize, Serialize};
use std::io::{IoSlice, IoSliceMut, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AttachReq {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    /// Replay the log first.
    pub logs: bool,
    /// Keep streaming live output.
    pub stream: bool,
    pub detach_keys: Option<String>,
    /// Bytes the client sent before its socket was handed over (base64).
    pub leftover: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Start,
    /// Reserve a slot. The descriptor comes with this message or, when the HTTP
    /// upgrade must be answered first, in a later `AttachFd`; output produced in
    /// between is buffered.
    Attach(AttachReq),
    AttachFd(Vec<u8>),
    Exec(ExecReq),
    Resize {
        h: u16,
        w: u16,
    },
    ExecResize {
        id: String,
        h: u16,
        w: u16,
    },
    Stop {
        signal: Option<String>,
        timeout: Option<i64>,
    },
    Kill {
        signal: String,
    },
    Pause(bool),
    /// Answered when the container exits.
    Wait {
        removed: bool,
    },
    Ping,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecReq {
    pub id: String,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    pub user: String,
    pub cwd: String,
    pub tty: bool,
    pub privileged: bool,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub detach_keys: Option<String>,
    pub size: Option<(u16, u16)>,
    pub leftover: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
    Ok,
    Pid(i32),
    Exit(i32),
    Err {
        status: u16,
        msg: String,
    },
    /// The supervisor is shutting down; ask again.
    Retry,
}
impl Reply {
    pub fn err(e: &Error) -> Self {
        Reply::Err { status: e.status(), msg: e.to_string() }
    }
    pub fn into_result(self) -> Result<Reply> {
        match self {
            Reply::Err { status, msg } => Err(match status {
                304 => Error::NotModified(msg),
                400 => Error::Invalid(msg),
                403 => Error::Forbidden(msg),
                404 => Error::NotFound(msg),
                409 => Error::Conflict(msg),
                501 => Error::Unsupported(msg),
                _ => Error::Other(msg),
            }),
            r => Ok(r),
        }
    }
}

const MAX: usize = 4 << 20;

/// Encode and send in one go; `fds` ride on the first bytes.
pub fn send<T: Serialize>(sock: &impl AsRawFd, msg: &T, fds: &[RawFd]) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    let mut data = (body.len() as u32).to_le_bytes().to_vec();
    data.extend(body);
    let mut off = 0;
    while off < data.len() {
        let cm = [ControlMessage::ScmRights(fds)];
        let cmsgs: &[ControlMessage] = if off == 0 && !fds.is_empty() { &cm } else { &[] };
        match sendmsg::<()>(sock.as_raw_fd(), &[IoSlice::new(&data[off..])], cmsgs, MsgFlags::MSG_NOSIGNAL, None) {
            Ok(n) => off += n,
            Err(nix::errno::Errno::EINTR) => {}
            Err(nix::errno::Errno::EAGAIN) => std::thread::sleep(std::time::Duration::from_millis(1)),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Incremental decoder shared by the blocking and async sides.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}
impl Decoder {
    /// One `recvmsg`. Returns false at end of stream.
    pub fn fill(&mut self, fd: RawFd) -> nix::Result<bool> {
        let mut b = [0u8; 16 << 10];
        let mut cm = cmsg_space!([RawFd; 4]);
        let mut iov = [IoSliceMut::new(&mut b)];
        let m = recvmsg::<()>(fd, &mut iov, Some(&mut cm), MsgFlags::MSG_CMSG_CLOEXEC)?;
        for c in m.cmsgs()? {
            if let ControlMessageOwned::ScmRights(v) = c {
                // SAFETY: the kernel just installed these descriptors for us.
                self.fds.extend(v.into_iter().map(|f| unsafe { OwnedFd::from_raw_fd(f) }));
            }
        }
        let n = m.bytes;
        self.buf.extend_from_slice(&b[..n]);
        Ok(n > 0)
    }
    pub fn message<T: for<'a> Deserialize<'a>>(&mut self) -> Result<Option<T>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if n > MAX {
            return Err(Error::Other("oversized control message".into()));
        }
        if self.buf.len() < 4 + n {
            return Ok(None);
        }
        let v = serde_json::from_slice(&self.buf[4..4 + n])?;
        self.buf.drain(..4 + n);
        Ok(Some(v))
    }
}

/// Blocking connection to one supervisor.
pub struct Conn {
    pub sock: UnixStream,
    dec: Decoder,
}
impl Conn {
    /// None when no supervisor is running.
    pub fn open(path: &Path) -> Option<Self> {
        UnixStream::connect(path).ok().map(|sock| Self { sock, dec: Decoder::default() })
    }
    pub fn send(&self, r: &Request, fds: &[RawFd]) -> Result<()> {
        send(&self.sock, r, fds)
    }
    /// Next reply. An abrupt end means the supervisor died.
    pub fn recv(&mut self) -> Result<Reply> {
        loop {
            if let Some(r) = self.dec.message::<Reply>()? {
                return r.into_result();
            }
            match self.dec.fill(self.sock.as_raw_fd()) {
                Ok(true) | Err(nix::errno::Errno::EINTR) => {}
                Ok(false) => return Ok(Reply::Retry),
                Err(nix::errno::Errno::ECONNRESET) => return Ok(Reply::Retry),
                Err(e) => return Err(e.into()),
            }
        }
    }
    pub fn call(&mut self, r: &Request) -> Result<Reply> {
        if self.send(r, &[]).is_err() {
            return Ok(Reply::Retry);
        }
        self.recv()
    }
    /// Block until the peer closes.
    pub fn drain(mut self) {
        let _ = std::io::copy(&mut self.sock.by_ref(), &mut std::io::sink());
    }
}
