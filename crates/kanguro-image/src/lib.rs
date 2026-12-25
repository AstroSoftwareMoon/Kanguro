//! Image references, registry access, layer extraction and local storage.

pub mod archive;
pub mod config;
pub mod creds;
pub mod digest;
pub mod error;
pub mod fsutil;
pub mod layer;
pub mod overlay;
pub mod progress;
pub mod pull;
pub mod reference;
pub mod registry;
pub mod store;
pub mod time;

pub use config::{ContainerConfig, HealthConfig, History, ImageConfig, StrOrVec};
pub use digest::Digest;
pub use error::{Error, Result};
pub use progress::{NoProgress, Progress};
pub use reference::Reference;
pub use store::{Image, Store};
