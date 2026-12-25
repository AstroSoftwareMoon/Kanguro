//! Docker-compatible container types. Unknown fields are preserved so that
//! `inspect` returns what the client sent.

use kanguro_image::config::{de_null_default, de_opt_vec};
use kanguro_image::{ContainerConfig, Digest};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub type StrMap = BTreeMap<String, String>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PortBinding {
    #[serde(deserialize_with = "de_null_default")]
    pub host_ip: String,
    #[serde(deserialize_with = "de_null_default")]
    pub host_port: String,
}
pub type PortMap = BTreeMap<String, Option<Vec<PortBinding>>>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RestartPolicy {
    #[serde(deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(deserialize_with = "de_null_default")]
    pub maximum_retry_count: i64,
}
impl Default for RestartPolicy {
    fn default() -> Self {
        Self { name: "no".into(), maximum_retry_count: 0 }
    }
}
impl RestartPolicy {
    /// `no`, `always`, `unless-stopped`, `on-failure[:n]`
    pub fn parse(s: &str) -> crate::Result<Self> {
        let (n, c) = s.split_once(':').unwrap_or((s, ""));
        let p = Self {
            name: if n.is_empty() { "no".into() } else { n.into() },
            maximum_retry_count: if c.is_empty() {
                0
            } else {
                c.parse().map_err(|_| crate::Error::Invalid(format!("invalid restart policy {s:?}: bad retry count")))?
            },
        };
        p.validate()?;
        Ok(p)
    }
    pub fn validate(&self) -> crate::Result<()> {
        match (self.name.as_str(), self.maximum_retry_count) {
            ("" | "no" | "always" | "unless-stopped", 0) => Ok(()),
            ("on-failure", n) if n >= 0 => Ok(()),
            ("" | "no" | "always" | "unless-stopped", _) => {
                Err(crate::Error::Invalid("invalid restart policy: maximum retry count can only be used with 'on-failure'".into()))
            }
            (n, _) => Err(crate::Error::Invalid(format!(
                "invalid restart policy {n:?}: use no, always, unless-stopped or on-failure[:max-retries]"
            ))),
        }
    }
    pub fn is_none(&self) -> bool {
        self.name.is_empty() || self.name == "no"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct LogConfig {
    #[serde(rename = "Type", deserialize_with = "de_null_default")]
    pub typ: String,
    #[serde(deserialize_with = "de_null_default")]
    pub config: StrMap,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DeviceMapping {
    pub path_on_host: String,
    pub path_in_container: String,
    pub cgroup_permissions: String,
}
impl DeviceMapping {
    /// `/dev/x[:/dev/y][:rwm]`
    pub fn parse(s: &str) -> crate::Result<Self> {
        let p: Vec<&str> = s.split(':').collect();
        let perm = |x: &str| !x.is_empty() && x.bytes().all(|b| b"rwm".contains(&b));
        let (h, c, m) = match p[..] {
            [h] => (h, h, "rwm"),
            [h, x] if perm(x) => (h, h, x),
            [h, c] => (h, c, "rwm"),
            [h, c, m] if perm(m) => (h, c, m),
            _ => return Err(crate::Error::Invalid(format!("invalid device {s:?} (example: /dev/dri:/dev/dri:rwm)"))),
        };
        Ok(Self { path_on_host: h.into(), path_in_container: c.into(), cgroup_permissions: m.into() })
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DeviceRequest {
    pub driver: String,
    pub count: i64,
    #[serde(rename = "DeviceIDs", deserialize_with = "de_null_default")]
    pub device_ids: Vec<String>,
    #[serde(deserialize_with = "de_null_default")]
    pub capabilities: Vec<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub options: StrMap,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Ulimit {
    pub name: String,
    pub hard: i64,
    pub soft: i64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct WeightDevice {
    pub path: String,
    pub weight: u16,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ThrottleDevice {
    pub path: String,
    pub rate: u64,
}

/// Resource limits: part of HostConfig and the whole body of `/update`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Resources {
    #[serde(deserialize_with = "de_null_default")]
    pub cpu_shares: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub memory: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub nano_cpus: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub cgroup_parent: String,
    #[serde(deserialize_with = "de_null_default")]
    pub blkio_weight: u16,
    #[serde(deserialize_with = "de_null_default")]
    pub blkio_weight_device: Vec<WeightDevice>,
    #[serde(deserialize_with = "de_null_default")]
    pub blkio_device_read_bps: Vec<ThrottleDevice>,
    #[serde(deserialize_with = "de_null_default")]
    pub blkio_device_write_bps: Vec<ThrottleDevice>,
    #[serde(rename = "BlkioDeviceReadIOps", deserialize_with = "de_null_default")]
    pub blkio_device_read_iops: Vec<ThrottleDevice>,
    #[serde(rename = "BlkioDeviceWriteIOps", deserialize_with = "de_null_default")]
    pub blkio_device_write_iops: Vec<ThrottleDevice>,
    #[serde(deserialize_with = "de_null_default")]
    pub cpu_period: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub cpu_quota: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub cpu_realtime_period: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub cpu_realtime_runtime: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub cpuset_cpus: String,
    #[serde(deserialize_with = "de_null_default")]
    pub cpuset_mems: String,
    #[serde(deserialize_with = "de_null_default")]
    pub devices: Vec<DeviceMapping>,
    pub device_cgroup_rules: Option<Vec<String>>,
    pub device_requests: Option<Vec<DeviceRequest>>,
    #[serde(deserialize_with = "de_null_default")]
    pub memory_reservation: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub memory_swap: i64,
    pub memory_swappiness: Option<i64>,
    pub oom_kill_disable: Option<bool>,
    pub pids_limit: Option<i64>,
    pub ulimits: Option<Vec<Ulimit>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Mount {
    #[serde(rename = "Type")]
    pub typ: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub target: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmpfs_options: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HostConfig {
    pub binds: Option<Vec<String>>,
    #[serde(rename = "ContainerIDFile", deserialize_with = "de_null_default")]
    pub container_id_file: String,
    #[serde(deserialize_with = "de_null_default")]
    pub log_config: LogConfig,
    #[serde(deserialize_with = "de_null_default")]
    pub network_mode: String,
    #[serde(deserialize_with = "de_null_default")]
    pub port_bindings: PortMap,
    #[serde(deserialize_with = "de_null_default")]
    pub restart_policy: RestartPolicy,
    #[serde(deserialize_with = "de_null_default")]
    pub auto_remove: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub volume_driver: String,
    pub volumes_from: Option<Vec<String>>,
    #[serde(deserialize_with = "de_opt_vec")]
    pub cap_add: Option<Vec<String>>,
    #[serde(deserialize_with = "de_opt_vec")]
    pub cap_drop: Option<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub cgroupns_mode: String,
    #[serde(deserialize_with = "de_null_default")]
    pub dns: Vec<String>,
    #[serde(deserialize_with = "de_null_default")]
    pub dns_options: Vec<String>,
    #[serde(deserialize_with = "de_null_default")]
    pub dns_search: Vec<String>,
    pub extra_hosts: Option<Vec<String>>,
    pub group_add: Option<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub ipc_mode: String,
    pub links: Option<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub oom_score_adj: i64,
    #[serde(deserialize_with = "de_null_default")]
    pub pid_mode: String,
    #[serde(deserialize_with = "de_null_default")]
    pub privileged: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub publish_all_ports: bool,
    #[serde(deserialize_with = "de_null_default")]
    pub readonly_rootfs: bool,
    pub security_opt: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmpfs: Option<StrMap>,
    #[serde(rename = "UTSMode", deserialize_with = "de_null_default")]
    pub uts_mode: String,
    #[serde(deserialize_with = "de_null_default")]
    pub userns_mode: String,
    #[serde(deserialize_with = "de_null_default")]
    pub shm_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sysctls: Option<StrMap>,
    #[serde(deserialize_with = "de_null_default")]
    pub runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<Mount>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub masked_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readonly_paths: Option<Vec<String>>,
    #[serde(flatten)]
    pub resources: Resources,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct EndpointIpam {
    #[serde(rename = "IPv4Address", skip_serializing_if = "String::is_empty", deserialize_with = "de_null_default")]
    pub ipv4_address: String,
    #[serde(rename = "IPv6Address", skip_serializing_if = "String::is_empty", deserialize_with = "de_null_default")]
    pub ipv6_address: String,
    #[serde(rename = "LinkLocalIPs", skip_serializing_if = "Option::is_none")]
    pub link_local_ips: Option<Vec<String>>,
}
/// What the user asked for on a network. Live addresses come from net state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct EndpointSettings {
    #[serde(rename = "IPAMConfig")]
    pub ipam_config: Option<EndpointIpam>,
    pub links: Option<Vec<String>>,
    pub aliases: Option<Vec<String>>,
    #[serde(deserialize_with = "de_null_default")]
    pub mac_address: String,
    pub driver_opts: Option<StrMap>,
    #[serde(deserialize_with = "de_null_default")]
    pub gw_priority: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct NetworkingConfig {
    #[serde(deserialize_with = "de_null_default")]
    pub endpoints_config: BTreeMap<String, Option<EndpointSettings>>,
}

/// Body of `POST /containers/create`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CreateBody {
    #[serde(deserialize_with = "de_null_default")]
    pub host_config: HostConfig,
    #[serde(deserialize_with = "de_null_default")]
    pub networking_config: NetworkingConfig,
    #[serde(flatten)]
    pub config: ContainerConfig,
}

/// A resolved mount, as shown in `inspect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MountPoint {
    #[serde(rename = "Type")]
    pub typ: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub source: String,
    pub destination: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub driver: String,
    pub mode: String,
    #[serde(rename = "RW")]
    pub rw: bool,
    pub propagation: String,
    /// Extra mount(2)-style options (tmpfs size, subpath...). Internal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kanguro_options: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub created: String,
    pub image_id: Option<Digest>,
    pub layers: Vec<Digest>,
    pub config: ContainerConfig,
    pub host_config: HostConfig,
    pub networks: BTreeMap<String, EndpointSettings>,
    pub mounts: Vec<MountPoint>,
    /// Set by an explicit stop; `unless-stopped` honours it at boot.
    #[serde(default)]
    pub user_stopped: bool,
    /// Source path -> mount point seen when it last started (see `spec::guard`).
    #[serde(default)]
    pub mount_guard: StrMap,
}
impl Container {
    pub fn short_id(&self) -> &str {
        &self.id[..12]
    }
    pub fn argv(&self) -> Vec<String> {
        let mut v = self.config.entrypoint.clone().unwrap_or_default();
        v.retain(|s| !(s.is_empty() && v_is_reset(&self.config.entrypoint)));
        v.extend(self.config.cmd.clone().unwrap_or_default());
        v
    }
    pub fn stop_signal(&self) -> &str {
        self.config.stop_signal.as_deref().filter(|s| !s.is_empty()).unwrap_or("SIGTERM")
    }
    pub fn stop_timeout(&self) -> i64 {
        self.config.stop_timeout.unwrap_or(10)
    }
    pub fn net_mode(&self) -> &str {
        match self.host_config.network_mode.as_str() {
            "" | "default" => "bridge",
            m => m,
        }
    }
    pub fn log_driver(&self) -> &str {
        match self.host_config.log_config.typ.as_str() {
            "" => "json-file",
            t => t,
        }
    }
}
/// `--entrypoint ""` arrives as `[""]` and means "no entrypoint".
fn v_is_reset(e: &Option<Vec<String>>) -> bool {
    e.as_ref().is_some_and(|v| v.len() == 1 && v[0].is_empty())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Created,
    Running,
    Paused,
    Restarting,
    Exited,
    Dead,
}
impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Created => "created",
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Restarting => "restarting",
            Status::Exited => "exited",
            Status::Dead => "dead",
        }
    }
    pub fn is_up(self) -> bool {
        matches!(self, Status::Running | Status::Paused)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct HealthLog {
    pub start: String,
    pub end: String,
    pub exit_code: i64,
    pub output: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Health {
    pub status: String,
    pub failing_streak: i64,
    pub log: Vec<HealthLog>,
}

pub const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

/// Dynamic state, written by the supervisor.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub status: Status,
    pub pid: i32,
    pub exit_code: i32,
    pub oom_killed: bool,
    pub error: String,
    pub started_at: String,
    pub finished_at: String,
    pub restart_count: u32,
    pub health: Option<Health>,
    pub shim_pid: i32,
    /// `starttime` of the shim from /proc, to tell a reused pid apart.
    pub shim_start: u64,
    /// Ports as actually bound.
    pub ports: Vec<kanguro_net::PortMapping>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            status: Status::Created,
            pid: 0,
            exit_code: 0,
            oom_killed: false,
            error: String::new(),
            started_at: ZERO_TIME.into(),
            finished_at: ZERO_TIME.into(),
            restart_count: 0,
            health: None,
            shim_pid: 0,
            shim_start: 0,
            ports: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_go_nulls_and_keeps_unknown_fields() {
        let b: CreateBody = serde_json::from_str(
            r#"{"Image":"x","Cmd":null,"Env":null,"Entrypoint":"sh","NewThing":1,
            "HostConfig":{"Memory":5,"Binds":null,"PortBindings":{"80/tcp":[{"HostIp":"","HostPort":"8080"}],"81/tcp":null},"Future":{"a":1},"RestartPolicy":null,"Mounts":[{"Type":"bind","Source":"/a","Target":"/b"}]},
            "NetworkingConfig":{"EndpointsConfig":{"n":null}}}"#,
        )
        .unwrap();
        assert_eq!(b.config.entrypoint, Some(vec!["sh".into()]));
        assert_eq!(b.host_config.resources.memory, 5);
        assert_eq!(b.host_config.extra["Future"]["a"], 1);
        assert_eq!(b.config.extra["NewThing"], 1);
        assert!(b.host_config.port_bindings["81/tcp"].is_none());
        let back = serde_json::to_value(&b.host_config).unwrap();
        assert_eq!(back["Memory"], 5);
        assert_eq!(back["RestartPolicy"]["Name"], "no");
    }
    #[test]
    fn restart_and_device_syntax() {
        assert_eq!(RestartPolicy::parse("on-failure:3").unwrap().maximum_retry_count, 3);
        assert!(RestartPolicy::parse("always:3").is_err() && RestartPolicy::parse("sometimes").is_err());
        let d = DeviceMapping::parse("/dev/dri:/dev/dri:rw").unwrap();
        assert_eq!((d.path_in_container.as_str(), d.cgroup_permissions.as_str()), ("/dev/dri", "rw"));
        assert_eq!(DeviceMapping::parse("/dev/a:rm").unwrap().path_in_container, "/dev/a");
        assert!(DeviceMapping::parse("a:b:c:d").is_err());
    }
}
