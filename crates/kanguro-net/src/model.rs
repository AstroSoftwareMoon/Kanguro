//! Networks, endpoints and port mappings.

use kanguro_image::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub type StrMap = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Proto {
    Tcp,
    Udp,
    Sctp,
}
impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
            Proto::Sctp => "sctp",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "tcp" => Ok(Proto::Tcp),
            "udp" => Ok(Proto::Udp),
            "sctp" => Ok(Proto::Sctp),
            _ => Err(Error::Invalid(format!("invalid protocol {s:?} (use tcp, udp or sctp)"))),
        }
    }
}

/// One published port. `host_ip == None` means every address, IPv4 and IPv6.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_ip: Option<IpAddr>,
    /// 0 asks for any free port.
    pub host_port: u16,
    pub container_port: u16,
    pub proto: Proto,
}

fn range(s: &str) -> Result<(u16, u16)> {
    let bad = || Error::Invalid(format!("invalid port {s:?}"));
    let n = |x: &str| x.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad);
    let (a, b) = match s.split_once('-') {
        Some((a, b)) => (n(a)?, n(b)?),
        None => (n(s)?, n(s)?),
    };
    if b < a { Err(bad()) } else { Ok((a, b)) }
}
/// Split `80/tcp`; the protocol defaults to TCP.
pub fn split_port(s: &str) -> Result<(u16, u16, Proto)> {
    let (p, proto) = s.split_once('/').unwrap_or((s, "tcp"));
    let (a, b) = range(p)?;
    Ok((a, b, Proto::parse(proto)?))
}

impl PortMapping {
    /// Parse Docker's `-p` syntax: `[ip:][hostPort]:containerPort[/proto]`, with
    /// ranges and bracketed IPv6. `default_ip` applies when no address is given.
    pub fn parse(spec: &str, default_ip: Option<IpAddr>) -> Result<Vec<Self>> {
        let bad = |why: &str| Error::Invalid(format!("invalid port mapping {spec:?}: {why} (examples: 8080:80, 0.0.0.0:53:53/udp, 25565)"));
        let (body, proto) = match spec.rsplit_once('/') {
            Some((b, p)) => (b, Proto::parse(p)?),
            None => (spec, Proto::Tcp),
        };
        let (ip, rest) = if let Some(r) = body.strip_prefix('[') {
            let (ip, r) = r.split_once(']').ok_or_else(|| bad("missing ]"))?;
            (Some(ip.parse::<IpAddr>().map_err(|_| bad("bad address"))?), r.strip_prefix(':').ok_or_else(|| bad("missing port"))?)
        } else {
            let n = body.matches(':').count();
            match n {
                0 | 1 => (default_ip, body),
                2 => {
                    let (ip, r) = body.split_once(':').expect("two colons");
                    (if ip.is_empty() { default_ip } else { Some(ip.parse().map_err(|_| bad("bad address"))?) }, r)
                }
                _ => return Err(bad("wrap IPv6 addresses in brackets")),
            }
        };
        let (host, cont) = rest.rsplit_once(':').unwrap_or(("", rest));
        let (c0, c1) = range(cont)?;
        let count = c1 - c0;
        let h = if host.is_empty() || host == "0" { None } else { Some(range(host)?) };
        if let Some((a, b)) = h
            && b - a != count
        {
            if count == 0 {
                // Docker picks any free port of the host range.
                for p in a..=b {
                    if port_is_free(ip, p, proto) {
                        return Ok(vec![Self { host_ip: ip, host_port: p, container_port: c0, proto }]);
                    }
                }
                return Err(Error::Conflict(format!("all ports in {a}-{b} are in use")));
            }
            return Err(bad("host and container ranges have different sizes"));
        }
        Ok((0..=count).map(|i| Self { host_ip: ip, host_port: h.map_or(0, |(a, _)| a + i), container_port: c0 + i, proto }).collect())
    }
}
fn port_is_free(ip: Option<IpAddr>, port: u16, proto: Proto) -> bool {
    let a = (ip.unwrap_or(Ipv4Addr::UNSPECIFIED.into()), port);
    match proto {
        Proto::Udp => std::net::UdpSocket::bind(a).is_ok(),
        _ => std::net::TcpListener::bind(a).is_ok(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct IpamConfig {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub subnet: String,
    #[serde(rename = "IPRange", skip_serializing_if = "String::is_empty")]
    pub ip_range: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub gateway: String,
    #[serde(skip_serializing_if = "Option::is_none", alias = "AuxAddress")]
    pub auxiliary_addresses: Option<StrMap>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Ipam {
    pub driver: String,
    pub options: Option<StrMap>,
    #[serde(deserialize_with = "kanguro_image::config::de_null_default")]
    pub config: Vec<IpamConfig>,
}
impl Default for Ipam {
    fn default() -> Self {
        Self { driver: "default".into(), options: None, config: vec![] }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub created: String,
    pub driver: String,
    pub enable_ipv6: bool,
    pub internal: bool,
    pub attachable: bool,
    pub ipam: Ipam,
    pub options: StrMap,
    pub labels: StrMap,
}

impl Network {
    pub fn opt(&self, k: &str) -> Option<&str> {
        self.options.get(k).map(String::as_str).filter(|v| !v.is_empty())
    }
    fn flag(&self, k: &str, default: bool) -> bool {
        self.opt(k).map_or(default, |v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "t"))
    }
    pub fn is_bridge(&self) -> bool {
        self.driver == "bridge"
    }
    /// Host interface name (at most 15 characters).
    pub fn bridge_name(&self) -> String {
        match self.opt("com.docker.network.bridge.name") {
            Some(n) => n.to_string(),
            None => format!("kg-{}", &self.id[..12]),
        }
    }
    pub fn icc(&self) -> bool {
        self.flag("com.docker.network.bridge.enable_icc", true)
    }
    pub fn masquerade(&self) -> bool {
        self.flag("com.docker.network.bridge.enable_ip_masquerade", true)
    }
    pub fn mtu(&self) -> Option<u32> {
        self.opt("com.docker.network.driver.mtu").and_then(|v| v.parse().ok()).filter(|m| *m >= 68)
    }
    pub fn host_binding(&self) -> Option<IpAddr> {
        let ip: IpAddr = self.opt("com.docker.network.bridge.host_binding_ipv4")?.parse().ok()?;
        (!ip.is_unspecified()).then_some(ip)
    }
    /// Source address for outgoing traffic (used by Wings' `ip-*` networks).
    pub fn egress_ipv4(&self) -> Option<Ipv4Addr> {
        self.opt("com.docker.network.host_ipv4").and_then(|v| v.parse().ok())
    }
    /// The user-defined networks get DNS by name; Docker's default one does not.
    pub fn has_dns(&self) -> bool {
        self.is_bridge() && self.name != "bridge"
    }
    pub fn v4(&self) -> Option<(Cidr, IpAddr)> {
        self.family(true)
    }
    pub fn v6(&self) -> Option<(Cidr, IpAddr)> {
        if self.enable_ipv6 { self.family(false) } else { None }
    }
    fn family(&self, v4: bool) -> Option<(Cidr, IpAddr)> {
        self.ipam.config.iter().find_map(|c| {
            let net = Cidr::parse(&c.subnet).ok().filter(|n| n.addr.is_ipv4() == v4)?;
            let gw = c.gateway.split('/').next().and_then(|g| g.parse().ok()).unwrap_or_else(|| net.nth(1));
            Some((net, gw))
        })
    }
    pub fn config_for(&self, v4: bool) -> Option<&IpamConfig> {
        self.ipam.config.iter().find(|c| Cidr::parse(&c.subnet).is_ok_and(|n| n.addr.is_ipv4() == v4))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: String,
    pub container_id: String,
    pub container_name: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub mac: String,
    /// Extra DNS names on this network.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Published ports. Only on the endpoint that carries the default route.
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    pub host_if: String,
    pub cont_if: String,
}
/// Runtime state of one network (kept under `/run`, gone after a reboot).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NetState {
    pub endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    pub addr: IpAddr,
    pub prefix: u8,
}
impl Cidr {
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || Error::Invalid(format!("invalid subnet {s:?} (example: 172.20.0.0/16)"));
        let (a, p) = s.trim().split_once('/').ok_or_else(bad)?;
        let addr: IpAddr = a.parse().map_err(|_| bad())?;
        let prefix: u8 = p.parse().map_err(|_| bad())?;
        if prefix > if addr.is_ipv4() { 32 } else { 128 } {
            return Err(bad());
        }
        let c = Self { addr, prefix };
        Ok(Self { addr: c.from_bits(c.bits(addr) & c.mask()), prefix })
    }
    fn width(&self) -> u32 {
        if self.addr.is_ipv4() { 32 } else { 128 }
    }
    fn mask(&self) -> u128 {
        let host = self.width() - self.prefix as u32;
        if host >= 128 { 0 } else { (u128::MAX << host) & if self.width() == 32 { u32::MAX as u128 } else { u128::MAX } }
    }
    fn bits(&self, a: IpAddr) -> u128 {
        match a {
            IpAddr::V4(v) => u32::from(v) as u128,
            IpAddr::V6(v) => v.into(),
        }
    }
    fn from_bits(&self, b: u128) -> IpAddr {
        if self.addr.is_ipv4() { Ipv4Addr::from(b as u32).into() } else { Ipv6Addr::from(b).into() }
    }
    pub fn contains(&self, a: IpAddr) -> bool {
        a.is_ipv4() == self.addr.is_ipv4() && self.bits(a) & self.mask() == self.bits(self.addr)
    }
    pub fn overlaps(&self, o: &Cidr) -> bool {
        self.contains(o.addr) || o.contains(self.addr)
    }
    pub fn nth(&self, n: u128) -> IpAddr {
        self.from_bits(self.bits(self.addr) + n)
    }
    /// Number of addresses, saturated.
    pub fn size(&self) -> u128 {
        1u128.checked_shl(self.width() - self.prefix as u32).unwrap_or(u128::MAX)
    }
}
impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(s: &str) -> Vec<(Option<String>, u16, u16, &'static str)> {
        PortMapping::parse(s, None)
            .unwrap()
            .into_iter()
            .map(|m| (m.host_ip.map(|i| i.to_string()), m.host_port, m.container_port, m.proto.as_str()))
            .collect()
    }
    #[test]
    fn docker_port_syntax() {
        assert_eq!(p("80"), [(None, 0, 80, "tcp")]);
        assert_eq!(p("8080:80"), [(None, 8080, 80, "tcp")]);
        assert_eq!(p("127.0.0.1:53:53/udp"), [(Some("127.0.0.1".into()), 53, 53, "udp")]);
        assert_eq!(p("127.0.0.1::80"), [(Some("127.0.0.1".into()), 0, 80, "tcp")]);
        assert_eq!(p("[::1]:9:80"), [(Some("::1".into()), 9, 80, "tcp")]);
        assert_eq!(p("9000-9002:80-82").len(), 3);
        for bad in ["", "a", "1:2:3:4", "70000:1", "80-70:1-2", "1-3:1-2", "8080:80/xyz", "0:0"] {
            assert!(PortMapping::parse(bad, None).is_err(), "{bad}");
        }
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(PortMapping::parse("8080:80", Some(lo)).unwrap()[0].host_ip, Some(lo));
        assert_eq!(PortMapping::parse("0.0.0.0:8080:80", Some(lo)).unwrap()[0].host_ip.unwrap().to_string(), "0.0.0.0");
    }
    #[test]
    fn cidr_math() {
        let c = Cidr::parse("172.18.5.9/16").unwrap();
        assert_eq!(c.to_string(), "172.18.0.0/16");
        assert_eq!(c.nth(1).to_string(), "172.18.0.1");
        assert!(c.contains("172.18.255.1".parse().unwrap()) && !c.contains("172.19.0.1".parse().unwrap()));
        assert!(c.overlaps(&Cidr::parse("172.0.0.0/8").unwrap()));
        let c6 = Cidr::parse("fdba:17c8:6c94::/64").unwrap();
        assert_eq!(c6.nth(0x1011).to_string(), "fdba:17c8:6c94::1011");
        assert!(!c6.overlaps(&c));
        assert!(Cidr::parse("1.2.3.4/33").is_err());
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains("9.9.9.9".parse().unwrap()));
    }
}
