//! The image configuration, including Docker's extensions (healthcheck,
//! onbuild, shell). Unknown fields are kept so nothing is lost on a round trip.

use crate::Digest;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Docker accepts both `"cmd"` and `["cmd", "arg"]` in several places.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StrOrVec {
    Str(String),
    Vec(Vec<String>),
}
impl From<StrOrVec> for Vec<String> {
    fn from(v: StrOrVec) -> Self {
        match v {
            StrOrVec::Str(s) => vec![s],
            StrOrVec::Vec(v) => v,
        }
    }
}
pub fn de_opt_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Ok(Option::<StrOrVec>::deserialize(d)?.map(Into::into))
}
/// Go encodes empty slices and maps as `null`.
pub fn de_null_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HealthConfig {
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "Vec::is_empty")]
    pub test: Vec<String>,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "is_zero")]
    pub interval: i64,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "is_zero")]
    pub timeout: i64,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "is_zero")]
    pub start_period: i64,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "is_zero")]
    pub start_interval: i64,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "is_zero")]
    pub retries: i64,
}
fn is_zero(v: &i64) -> bool {
    *v == 0
}

type EmptyMap = BTreeMap<String, Value>;

/// Docker's `Config` object: used both in image configs and in containers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ContainerConfig {
    #[serde(deserialize_with = "de_null_default")]
    pub hostname: String,
    #[serde(deserialize_with = "de_null_default")]
    pub domainname: String,
    #[serde(deserialize_with = "de_null_default")]
    pub user: String,
    #[serde(deserialize_with = "de_null_default")]
    pub attach_stdin: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub attach_stdout: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub attach_stderr: bool,
    #[serde(deserialize_with = "de_null_default", skip_serializing_if = "BTreeMap::is_empty")]
    pub exposed_ports: EmptyMap,
    #[serde(deserialize_with = "de_null_default")]
    pub tty: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub open_stdin: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub stdin_once: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub env: Vec<String>,
    #[serde(deserialize_with = "de_opt_vec")]
    pub cmd: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthConfig>,
    #[serde(deserialize_with = "de_null_default")]
    pub image: String,
    #[serde(serialize_with = "ser_empty_as_null", deserialize_with = "de_null_default")]
    pub volumes: EmptyMap,
    #[serde(deserialize_with = "de_null_default")]
    pub working_dir: String,
    #[serde(deserialize_with = "de_opt_vec")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    #[serde(deserialize_with = "de_opt_vec")]
    pub on_build: Option<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub labels: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_timeout: Option<i64>,
    #[serde(deserialize_with = "de_opt_vec", skip_serializing_if = "Option::is_none")]
    pub shell: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
fn ser_empty_as_null<S: serde::Serializer>(m: &EmptyMap, s: S) -> Result<S::Ok, S::Error> {
    if m.is_empty() { s.serialize_none() } else { m.serialize(s) }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_layer: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RootFs {
    #[serde(rename = "type", default)]
    pub typ: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub diff_ids: Vec<Digest>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImageConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default)]
    pub os: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub config: ContainerConfig,
    #[serde(default)]
    pub rootfs: RootFs,
    #[serde(default, deserialize_with = "de_null_default", skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<History>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Go-style architecture name of this machine.
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        a => a,
    }
}
