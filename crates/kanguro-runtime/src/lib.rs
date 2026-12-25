//! Container lifecycle for Kanguro.
//!
//! [`Engine`] is a plain library over on-disk state, used directly by the CLI,
//! the API server, Compose and the builder. Each running container is owned by a
//! small supervisor process (`shim`) that survives its caller, so nothing stops
//! when the daemon restarts, and basic commands work without a daemon at all.

#![recursion_limit = "256"]

pub mod cdi;
pub mod cgroup;
pub mod client;
pub mod cp;
pub mod devices_bpf;
pub mod engine;
pub mod events;
pub mod exec;
pub mod inspect;
pub mod logs;
pub mod names;
pub mod oci;
pub mod paths;
pub mod rootless;
pub mod security;
pub mod shim;
pub mod spec;
pub mod stats;
pub mod types;
pub mod users;
pub mod volumes;

pub use engine::Engine;
pub use kanguro_image::{Error, Result};
pub use paths::Paths;
pub use types::*;
