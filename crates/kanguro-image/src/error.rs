//! Error type shared by the whole engine. Each variant maps to one Docker API
//! status code, so the CLI, the API and Compose all agree on what went wrong.

use std::fmt::Display;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 404
    #[error("{0}")]
    NotFound(String),
    /// 409
    #[error("{0}")]
    Conflict(String),
    /// 400
    #[error("{0}")]
    Invalid(String),
    /// 304: the container is already in the requested state
    #[error("{0}")]
    NotModified(String),
    /// 401
    #[error("{0}")]
    Unauthorized(String),
    /// 403
    #[error("{0}")]
    Forbidden(String),
    /// 501
    #[error("{0}")]
    Unsupported(String),
    /// 500
    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn status(&self) -> u16 {
        match self {
            Error::NotFound(_) => 404,
            Error::Conflict(_) => 409,
            Error::Invalid(_) => 400,
            Error::NotModified(_) => 304,
            Error::Unauthorized(_) => 401,
            Error::Forbidden(_) => 403,
            Error::Unsupported(_) => 501,
            Error::Other(_) => 500,
        }
    }
    pub fn other(e: impl Display) -> Self {
        Error::Other(e.to_string())
    }
    /// Prefix the message while keeping the variant (and so the status code).
    pub fn ctx(self, what: impl Display) -> Self {
        let f = |m: String| format!("{what}: {m}");
        match self {
            Error::NotFound(m) => Error::NotFound(f(m)),
            Error::Conflict(m) => Error::Conflict(f(m)),
            Error::Invalid(m) => Error::Invalid(f(m)),
            Error::NotModified(m) => Error::NotModified(f(m)),
            Error::Unauthorized(m) => Error::Unauthorized(f(m)),
            Error::Forbidden(m) => Error::Forbidden(f(m)),
            Error::Unsupported(m) => Error::Unsupported(f(m)),
            Error::Other(m) => Error::Other(f(m)),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Other(e.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Other(format!("invalid JSON: {e}"))
    }
}
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // Keep the root cause: reqwest hides it behind `source()`.
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg = format!("{msg}: {s}");
            src = s.source();
        }
        Error::Other(msg)
    }
}
impl From<nix::errno::Errno> for Error {
    fn from(e: nix::errno::Errno) -> Self {
        Error::Other(e.desc().to_string())
    }
}
impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Other(format!("{e:#}"))
    }
}

/// `.context()`-style helper that keeps our variants.
pub trait Ctx<T> {
    fn ctx(self, what: impl Display) -> Result<T>;
}
impl<T, E: Into<Error>> Ctx<T> for std::result::Result<T, E> {
    fn ctx(self, what: impl Display) -> Result<T> {
        self.map_err(|e| e.into().ctx(what))
    }
}
