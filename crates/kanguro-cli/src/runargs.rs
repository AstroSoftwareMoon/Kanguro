//! `run` and `create` options, named as in Docker.

use kanguro_image::{ContainerConfig, HealthConfig};
use kanguro_net::PortMapping;
use kanguro_runtime::spec::parse_size;
use kanguro_runtime::{
    CreateBody, DeviceMapping, DeviceRequest, EndpointIpam, EndpointSettings, Error, HostConfig, LogConfig, PortBinding, Resources,
    RestartPolicy, Result, Ulimit,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::net::IpAddr;

#[derive(clap::Args, Debug, Clone, Default)]
pub struct RunArgs {
    /// Assign a name to the container
    #[arg(long)]
    pub name: Option<String>,
    /// Keep STDIN open even if not attached
    #[arg(short, long)]
    pub interactive: bool,
    /// Allocate a pseudo-TTY
    #[arg(short, long)]
    pub tty: bool,
    /// Set environment variables
    #[arg(short, long, value_name = "NAME[=VALUE]")]
    pub env: Vec<String>,
    /// Read environment variables from a file
    #[arg(long)]
    pub env_file: Vec<String>,
    /// Publish a port ([ip:]host:container[/proto]); without an address only this machine can reach it
    #[arg(short, long)]
    pub publish: Vec<String>,
    /// Publish all exposed ports to random ports
    #[arg(short = 'P', long)]
    pub publish_all: bool,
    /// Expose a port to other containers
    #[arg(long)]
    pub expose: Vec<String>,
    /// Bind mount a folder or attach a volume (source:target[:ro])
    #[arg(short, long)]
    pub volume: Vec<String>,
    /// Attach a filesystem mount (type=bind,source=...,target=...)
    #[arg(long)]
    pub mount: Vec<String>,
    /// Mount a tmpfs directory
    #[arg(long)]
    pub tmpfs: Vec<String>,
    /// Mount volumes from another container
    #[arg(long)]
    pub volumes_from: Vec<String>,
    /// Connect to a network (bridge, host, none, container:<name> or your own)
    #[arg(long, alias = "net")]
    pub network: Vec<String>,
    /// Extra DNS name on the network
    #[arg(long, alias = "net-alias")]
    pub network_alias: Vec<String>,
    /// IPv4 address
    #[arg(long)]
    pub ip: Option<String>,
    /// IPv6 address
    #[arg(long)]
    pub ip6: Option<String>,
    /// MAC address
    #[arg(long)]
    pub mac_address: Option<String>,
    /// Link to another container
    #[arg(long)]
    pub link: Vec<String>,
    /// Hostname
    #[arg(short = 'h', long)]
    pub hostname: Option<String>,
    /// Domain name
    #[arg(long)]
    pub domainname: Option<String>,
    /// DNS server
    #[arg(long)]
    pub dns: Vec<String>,
    /// DNS search domain
    #[arg(long)]
    pub dns_search: Vec<String>,
    /// DNS option
    #[arg(long, alias = "dns-opt")]
    pub dns_option: Vec<String>,
    /// Add a host to /etc/hosts (name:ip)
    #[arg(long)]
    pub add_host: Vec<String>,
    /// User (name|uid[:group|gid])
    #[arg(short, long)]
    pub user: Option<String>,
    /// Additional groups
    #[arg(long)]
    pub group_add: Vec<String>,
    /// Working directory
    #[arg(short, long)]
    pub workdir: Option<String>,
    /// Replace the image's entrypoint
    #[arg(long)]
    pub entrypoint: Option<String>,
    /// Restart policy (no, always, unless-stopped, on-failure[:n])
    #[arg(long, default_value = "no")]
    pub restart: String,
    /// Remove the container when it exits
    #[arg(long)]
    pub rm: bool,
    /// Run a small init that forwards signals and reaps processes
    #[arg(long)]
    pub init: bool,
    /// Metadata
    #[arg(short, long)]
    pub label: Vec<String>,
    /// Read labels from a file
    #[arg(long)]
    pub label_file: Vec<String>,
    /// Memory limit (512m, 2g)
    #[arg(short, long)]
    pub memory: Option<String>,
    /// Memory soft limit
    #[arg(long)]
    pub memory_reservation: Option<String>,
    /// Memory plus swap limit (-1 for unlimited swap)
    #[arg(long, allow_hyphen_values = true)]
    pub memory_swap: Option<String>,
    /// Memory swappiness (0 to 100)
    #[arg(long, allow_hyphen_values = true)]
    pub memory_swappiness: Option<i64>,
    /// Number of CPUs (1.5)
    #[arg(long)]
    pub cpus: Option<f64>,
    /// CPU shares (relative weight)
    #[arg(short, long)]
    pub cpu_shares: Option<i64>,
    /// CPU CFS period
    #[arg(long)]
    pub cpu_period: Option<i64>,
    /// CPU CFS quota
    #[arg(long, allow_hyphen_values = true)]
    pub cpu_quota: Option<i64>,
    /// CPUs allowed (0-3, 0,1)
    #[arg(long)]
    pub cpuset_cpus: Option<String>,
    /// Memory nodes allowed
    #[arg(long)]
    pub cpuset_mems: Option<String>,
    /// Maximum number of processes (-1 for unlimited)
    #[arg(long, allow_hyphen_values = true)]
    pub pids_limit: Option<i64>,
    /// Block I/O weight (10 to 1000)
    #[arg(long)]
    pub blkio_weight: Option<u16>,
    /// Limit read rate of a device (/dev/sda:10mb)
    #[arg(long)]
    pub device_read_bps: Vec<String>,
    /// Limit write rate of a device
    #[arg(long)]
    pub device_write_bps: Vec<String>,
    /// Size of /dev/shm
    #[arg(long)]
    pub shm_size: Option<String>,
    /// Ulimit (nofile=65536:65536)
    #[arg(long)]
    pub ulimit: Vec<String>,
    /// Kernel parameter for the container
    #[arg(long)]
    pub sysctl: Vec<String>,
    /// Add a host device, or a CDI device such as nvidia.com/gpu=all
    #[arg(long)]
    pub device: Vec<String>,
    /// Add a device cgroup rule
    #[arg(long)]
    pub device_cgroup_rule: Vec<String>,
    /// GPUs to add ('all', a number or device=ID), through CDI
    #[arg(long)]
    pub gpus: Option<String>,
    /// Add a Linux capability
    #[arg(long)]
    pub cap_add: Vec<String>,
    /// Drop a Linux capability
    #[arg(long)]
    pub cap_drop: Vec<String>,
    /// Security options (no-new-privileges, seccomp=file.json, apparmor=...)
    #[arg(long)]
    pub security_opt: Vec<String>,
    /// Give the container full access to the machine
    #[arg(long)]
    pub privileged: bool,
    /// Read-only root filesystem
    #[arg(long)]
    pub read_only: bool,
    /// PID namespace (host, container:<name>)
    #[arg(long)]
    pub pid: Option<String>,
    /// IPC namespace (host, private, shareable, container:<name>)
    #[arg(long)]
    pub ipc: Option<String>,
    /// UTS namespace (host)
    #[arg(long)]
    pub uts: Option<String>,
    /// User namespace (host)
    #[arg(long)]
    pub userns: Option<String>,
    /// Cgroup namespace (host, private)
    #[arg(long)]
    pub cgroupns: Option<String>,
    /// Parent cgroup
    #[arg(long)]
    pub cgroup_parent: Option<String>,
    /// OCI runtime name (accepted for compatibility)
    #[arg(long)]
    pub runtime: Option<String>,
    /// OOM score adjustment
    #[arg(long, allow_hyphen_values = true)]
    pub oom_score_adj: Option<i64>,
    /// Disable the OOM killer (no effect on cgroup v2)
    #[arg(long)]
    pub oom_kill_disable: bool,
    /// Signal that stops the container
    #[arg(long)]
    pub stop_signal: Option<String>,
    /// Seconds to wait before killing it
    #[arg(long, allow_hyphen_values = true)]
    pub stop_timeout: Option<i64>,
    /// Log driver (json-file, local, none)
    #[arg(long)]
    pub log_driver: Option<String>,
    /// Log option (max-size=10m)
    #[arg(long)]
    pub log_opt: Vec<String>,
    /// Command to check health
    #[arg(long)]
    pub health_cmd: Option<String>,
    /// Time between checks (30s)
    #[arg(long)]
    pub health_interval: Option<String>,
    /// Maximum time of one check
    #[arg(long)]
    pub health_timeout: Option<String>,
    /// Failures needed to report unhealthy
    #[arg(long)]
    pub health_retries: Option<i64>,
    /// Start period during which failures do not count
    #[arg(long)]
    pub health_start_period: Option<String>,
    /// Time between checks during the start period
    #[arg(long)]
    pub health_start_interval: Option<String>,
    /// Disable any health check of the image
    #[arg(long)]
    pub no_healthcheck: bool,
    /// Platform (linux/arm64)
    #[arg(long)]
    pub platform: Option<String>,
    /// When to pull the image (always, missing, never)
    #[arg(long, default_value = "missing")]
    pub pull: String,
    /// Write the container ID to a file
    #[arg(long)]
    pub cidfile: Option<String>,
    /// Image
    pub image: String,
    /// Command and arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

/// `1h30m`, `500ms`, `10s`, `10` (seconds) -> nanoseconds.
pub fn duration(s: &str) -> Result<i64> {
    kanguro_runtime::spec::parse_duration(s)
}

/// Address used by `-p` when none is given. Loopback unless the administrator
/// decided otherwise.
pub fn default_ip() -> Option<IpAddr> {
    let v = std::env::var("KANGURO_DEFAULT_IP").ok().or_else(|| {
        let t = std::fs::read("/etc/kanguro/config.json").ok()?;
        serde_json::from_slice::<serde_json::Value>(&t).ok()?["default_ip"].as_str().map(str::to_string)
    });
    match v.as_deref() {
        Some("0.0.0.0" | "all") => None,
        Some(v) => v.parse().ok().or(Some(IpAddr::from([127, 0, 0, 1]))),
        None => Some(IpAddr::from([127, 0, 0, 1])),
    }
}

pub fn port_map(specs: &[String], ip: Option<IpAddr>) -> Result<(kanguro_runtime::PortMap, Vec<PortMapping>)> {
    let mut m = kanguro_runtime::PortMap::new();
    let mut all = Vec::new();
    for s in specs {
        for p in PortMapping::parse(s, ip)? {
            m.entry(format!("{}/{}", p.container_port, p.proto.as_str())).or_insert_with(|| Some(vec![])).get_or_insert_default().push(
                PortBinding {
                    host_ip: p.host_ip.map(|i| i.to_string()).unwrap_or_default(),
                    host_port: if p.host_port == 0 { String::new() } else { p.host_port.to_string() },
                },
            );
            all.push(p);
        }
    }
    Ok((m, all))
}

fn kv(l: &[String]) -> BTreeMap<String, String> {
    l.iter().map(|s| s.split_once('=').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((s.clone(), String::new()))).collect()
}
fn lines(f: &str) -> Result<Vec<String>> {
    let t = std::fs::read_to_string(f).map_err(|e| Error::Invalid(format!("cannot read {f}: {e}")))?;
    Ok(t.lines().map(str::trim_start).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect())
}
/// `NAME` alone takes the value from our environment, if set.
pub fn env_list(files: &[String], vars: &[String]) -> Result<Vec<String>> {
    let mut v = Vec::new();
    for f in files {
        v.extend(lines(f)?);
    }
    v.extend(vars.iter().cloned());
    Ok(v.into_iter().filter_map(|e| if e.contains('=') { Some(e) } else { std::env::var(&e).ok().map(|x| format!("{e}={x}")) }).collect())
}
pub fn gpus(s: &str) -> DeviceRequest {
    let caps = vec![vec!["gpu".to_string()]];
    if s == "all" {
        return DeviceRequest { count: -1, capabilities: caps, ..Default::default() };
    }
    if let Some(d) = s.trim_matches('"').strip_prefix("device=") {
        return DeviceRequest { device_ids: d.split(',').map(str::to_string).collect(), capabilities: caps, ..Default::default() };
    }
    DeviceRequest { count: s.parse().unwrap_or(-1), capabilities: caps, ..Default::default() }
}

impl RunArgs {
    pub fn to_body(&self, attached: bool) -> Result<CreateBody> {
        let o = |s: &Option<String>| s.clone().unwrap_or_default();
        let size = |s: &Option<String>| s.as_deref().map(parse_size).transpose().map(|v| v.unwrap_or(0));
        let some = |v: &Vec<String>| Some(v.clone()).filter(|v| !v.is_empty());
        let (port_bindings, _) = port_map(&self.publish, default_ip())?;
        let mut exposed: BTreeMap<String, serde_json::Value> = port_bindings.keys().map(|k| (k.clone(), json!({}))).collect();
        for e in &self.expose {
            let (a, b, p) = kanguro_net::model::split_port(e)?;
            exposed.extend((a..=b).map(|n| (format!("{n}/{}", p.as_str()), json!({}))));
        }
        let mut labels = BTreeMap::new();
        for f in &self.label_file {
            labels.extend(kv(&lines(f)?));
        }
        labels.extend(kv(&self.label));
        let dur = |s: &Option<String>| s.as_deref().map(duration).transpose().map(|v| v.unwrap_or(0));
        let healthcheck = if self.no_healthcheck {
            Some(HealthConfig { test: vec!["NONE".into()], ..Default::default() })
        } else {
            let h = HealthConfig {
                test: self.health_cmd.iter().flat_map(|c| ["CMD-SHELL".to_string(), c.clone()]).collect(),
                interval: dur(&self.health_interval)?,
                timeout: dur(&self.health_timeout)?,
                start_period: dur(&self.health_start_period)?,
                start_interval: dur(&self.health_start_interval)?,
                retries: self.health_retries.unwrap_or(0),
            };
            Some(h).filter(|h| *h != HealthConfig::default())
        };
        let config = ContainerConfig {
            hostname: o(&self.hostname),
            domainname: o(&self.domainname),
            user: o(&self.user),
            attach_stdin: attached && self.interactive,
            attach_stdout: attached,
            attach_stderr: attached,
            exposed_ports: exposed,
            tty: self.tty,
            open_stdin: self.interactive,
            stdin_once: attached && self.interactive,
            env: env_list(&self.env_file, &self.env)?,
            cmd: some(&self.command),
            healthcheck,
            image: self.image.clone(),
            working_dir: o(&self.workdir),
            entrypoint: self.entrypoint.clone().map(|e| vec![e]),
            labels,
            stop_signal: self.stop_signal.clone(),
            stop_timeout: self.stop_timeout,
            ..Default::default()
        };
        let mut volumes = BTreeMap::new();
        let mut binds = Vec::new();
        for v in &self.volume {
            if v.starts_with('/') && !v.contains(':') {
                volumes.insert(v.clone(), json!({}));
            } else {
                binds.push(absolute_bind(v)?);
            }
        }
        let mut security = Vec::new();
        for s in &self.security_opt {
            match s.strip_prefix("seccomp=").filter(|p| *p != "unconfined" && *p != "builtin") {
                Some(f) => security.push(format!(
                    "seccomp={}",
                    std::fs::read_to_string(f).map_err(|e| Error::Invalid(format!("opening seccomp profile ({f}) failed: {e}")))?
                )),
                None => security.push(s.clone()),
            }
        }
        let mut ulimits = Vec::new();
        for u in &self.ulimit {
            let bad = || Error::Invalid(format!("invalid ulimit argument: {u} (example: nofile=65536:65536)"));
            let (n, v) = u.split_once('=').ok_or_else(bad)?;
            let (s, h) = v.split_once(':').unwrap_or((v, v));
            ulimits.push(Ulimit { name: n.into(), soft: s.parse().map_err(|_| bad())?, hard: h.parse().map_err(|_| bad())? });
        }
        let throttle = |l: &[String]| -> Result<Vec<kanguro_runtime::ThrottleDevice>> {
            l.iter()
                .map(|s| {
                    let (p, r) = s.rsplit_once(':').ok_or_else(|| Error::Invalid(format!("bad format: {s} (example: /dev/sda:10mb)")))?;
                    Ok(kanguro_runtime::ThrottleDevice { path: p.into(), rate: parse_size(r)? as u64 })
                })
                .collect()
        };
        let resources = Resources {
            memory: size(&self.memory)?,
            memory_reservation: size(&self.memory_reservation)?,
            memory_swap: size(&self.memory_swap)?,
            memory_swappiness: self.memory_swappiness,
            nano_cpus: self.cpus.map(|c| (c * 1e9).round() as i64).unwrap_or(0),
            cpu_shares: self.cpu_shares.unwrap_or(0),
            cpu_period: self.cpu_period.unwrap_or(0),
            cpu_quota: self.cpu_quota.unwrap_or(0),
            cpuset_cpus: o(&self.cpuset_cpus),
            cpuset_mems: o(&self.cpuset_mems),
            pids_limit: self.pids_limit,
            blkio_weight: self.blkio_weight.unwrap_or(0),
            blkio_device_read_bps: throttle(&self.device_read_bps)?,
            blkio_device_write_bps: throttle(&self.device_write_bps)?,
            cgroup_parent: o(&self.cgroup_parent),
            devices: self
                .device
                .iter()
                .map(|d| {
                    if d.contains('=') {
                        Ok(DeviceMapping { path_on_host: d.clone(), ..Default::default() })
                    } else {
                        DeviceMapping::parse(d)
                    }
                })
                .collect::<Result<_>>()?,
            device_cgroup_rules: some(&self.device_cgroup_rule),
            device_requests: self.gpus.as_deref().map(|g| vec![gpus(g)]),
            oom_kill_disable: self.oom_kill_disable.then_some(true),
            ulimits: Some(ulimits).filter(|u| !u.is_empty()),
            ..Default::default()
        };
        let mode = self.network.first().cloned().unwrap_or_else(|| "default".into());
        let host_config = HostConfig {
            binds: Some(binds).filter(|b| !b.is_empty()),
            log_config: LogConfig { typ: o(&self.log_driver), config: kv(&self.log_opt) },
            network_mode: mode.clone(),
            port_bindings,
            restart_policy: RestartPolicy::parse(&self.restart)?,
            auto_remove: self.rm,
            volumes_from: some(&self.volumes_from),
            cap_add: some(&self.cap_add),
            cap_drop: some(&self.cap_drop),
            cgroupns_mode: o(&self.cgroupns),
            dns: self.dns.clone(),
            dns_options: self.dns_option.clone(),
            dns_search: self.dns_search.clone(),
            extra_hosts: some(&self.add_host),
            group_add: some(&self.group_add),
            ipc_mode: self.ipc.clone().unwrap_or_else(|| "private".into()),
            links: some(&self.link),
            oom_score_adj: self.oom_score_adj.unwrap_or(0),
            pid_mode: o(&self.pid),
            privileged: self.privileged,
            publish_all_ports: self.publish_all,
            readonly_rootfs: self.read_only,
            security_opt: Some(security).filter(|s| !s.is_empty()),
            tmpfs: Some(
                self.tmpfs
                    .iter()
                    .map(|t| t.split_once(':').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((t.clone(), String::new())))
                    .collect::<BTreeMap<_, _>>(),
            )
            .filter(|t| !t.is_empty()),
            uts_mode: o(&self.uts),
            userns_mode: o(&self.userns),
            shm_size: size(&self.shm_size)?,
            sysctls: Some(kv(&self.sysctl)).filter(|s| !s.is_empty()),
            runtime: o(&self.runtime),
            init: self.init.then_some(true),
            mounts: Some(self.mount.iter().map(|m| kanguro_runtime::volumes::parse_mount_flag(m)).collect::<Result<Vec<_>>>()?)
                .filter(|m| !m.is_empty()),
            resources,
            ..Default::default()
        };
        let mut body = CreateBody { host_config, config: ContainerConfig { volumes, ..config }, ..Default::default() };
        for (i, n) in self.network.iter().enumerate() {
            if n.starts_with("container:") || n == "host" || n == "none" {
                continue;
            }
            let first = i == 0;
            let ipam = EndpointIpam { ipv4_address: o(&self.ip), ipv6_address: o(&self.ip6), ..Default::default() };
            let s = EndpointSettings {
                aliases: some(&self.network_alias).filter(|_| first),
                ipam_config: Some(ipam).filter(|i| first && *i != EndpointIpam::default()),
                mac_address: if first { o(&self.mac_address) } else { String::new() },
                ..Default::default()
            };
            body.networking_config.endpoints_config.insert(n.clone(), Some(s));
        }
        Ok(body)
    }
}

/// Relative folders are resolved against the current directory, like Docker.
fn absolute_bind(v: &str) -> Result<String> {
    let (src, rest) = v.split_once(':').unwrap_or((v, ""));
    if src.starts_with("./") || src.starts_with("../") || src == "." || src == ".." || src.starts_with("~/") {
        let p = match src.strip_prefix("~/") {
            Some(r) => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(r),
            None => std::env::current_dir()?.join(src),
        };
        return Ok(format!("{}:{rest}", kanguro_image::fsutil::clean_abs(p).display()));
    }
    Ok(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    #[command(disable_help_flag = true)]
    struct T {
        #[command(flatten)]
        r: RunArgs,
    }
    fn body(a: &str) -> Result<CreateBody> {
        T::parse_from(std::iter::once("t").chain(a.split_whitespace())).r.to_body(false)
    }
    #[test]
    fn docker_flags() {
        let b = body("-p 8080:80 -p 0.0.0.0:53:53/udp -m 512m --cpus 1.5 -v data:/d --restart always -e A=b --network web --ip 10.0.0.9 nginx sh -c x").unwrap();
        assert_eq!(b.host_config.port_bindings["80/tcp"].as_ref().unwrap()[0].host_ip, "127.0.0.1");
        assert_eq!(b.host_config.port_bindings["53/udp"].as_ref().unwrap()[0].host_ip, "0.0.0.0");
        assert_eq!((b.host_config.resources.memory, b.host_config.resources.nano_cpus), (512 << 20, 1_500_000_000));
        assert_eq!(b.config.cmd.unwrap(), ["sh", "-c", "x"]);
        assert_eq!(b.networking_config.endpoints_config["web"].as_ref().unwrap().ipam_config.as_ref().unwrap().ipv4_address, "10.0.0.9");
        assert!(body("--ulimit nofile img").is_err());
        assert!(body("-v ./x:/y img").unwrap().host_config.binds.unwrap()[0].starts_with('/'));
    }
}
