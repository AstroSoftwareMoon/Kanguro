//! Network definitions on disk, address allocation and container attachment.

use crate::dns::{Answer, Resolve};
use crate::firewall;
use crate::model::*;
use crate::netlink::Netlink;
use kanguro_image::error::Ctx;
use kanguro_image::fsutil::{FileLock, random_hex, read_json, write_atomic, write_json};
use kanguro_image::{Error, Result};
use std::collections::BTreeSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const DEFAULT_BRIDGE: &str = "kanguro0";

#[derive(Clone, Debug)]
pub struct NetManager {
    data: PathBuf,
    run: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct CreateNetwork {
    pub name: String,
    pub driver: String,
    pub enable_ipv6: bool,
    pub internal: bool,
    pub attachable: bool,
    pub ipam: Ipam,
    pub options: StrMap,
    pub labels: StrMap,
}

pub struct AttachOpts {
    pub container_id: String,
    pub container_name: String,
    pub netns: PathBuf,
    pub ifname: String,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    pub mac: Option<String>,
    pub aliases: Vec<String>,
    /// Already bound ports; empty when this is not the main network.
    pub ports: Vec<PortMapping>,
    pub default_route: bool,
}

pub fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let v: Option<Vec<u8>> = s.split([':', '-']).map(|x| u8::from_str_radix(x, 16).ok()).collect();
    v.and_then(|v| v.try_into().ok()).ok_or_else(|| Error::Invalid(format!("invalid MAC address {s:?}")))
}
fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && n.as_bytes()[0].is_ascii_alphanumeric()
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
fn sysctl(key: &str, val: &str) -> std::io::Result<()> {
    let p = format!("/proc/sys/{key}");
    if fs::read_to_string(&p)?.trim() == val { Ok(()) } else { fs::write(p, val) }
}

impl NetManager {
    pub fn open(data_root: &Path, run_root: &Path) -> Result<Self> {
        let m = Self { data: data_root.join("networks"), run: run_root.join("net") };
        fs::create_dir_all(&m.data).ctx(m.data.display())?;
        fs::create_dir_all(&m.run).ctx(m.run.display())?;
        Ok(m)
    }
    fn lock(&self) -> Result<FileLock> {
        FileLock::exclusive(&self.run.join(".lock"))
    }
    fn file(&self, id: &str) -> PathBuf {
        self.data.join(format!("{id}.json"))
    }
    fn state_file(&self, id: &str) -> PathBuf {
        self.run.join(format!("{id}.json"))
    }
    pub fn state(&self, id: &str) -> NetState {
        read_json(&self.state_file(id)).unwrap_or_default()
    }

    /// Create `bridge`, `host` and `none` the first time.
    pub fn ensure_defaults(&self) -> Result<()> {
        if self.data.join(".defaults").exists() {
            return Ok(());
        }
        let _l = self.lock()?;
        let have: BTreeSet<String> = self.list()?.into_iter().map(|n| n.name).collect();
        for (name, driver) in [("bridge", "bridge"), ("host", "host"), ("none", "null")] {
            if have.contains(name) {
                continue;
            }
            let mut c = CreateNetwork { name: name.into(), driver: driver.into(), ..Default::default() };
            if name == "bridge" {
                for (k, v) in [
                    ("com.docker.network.bridge.default_bridge", "true"),
                    ("com.docker.network.bridge.enable_icc", "true"),
                    ("com.docker.network.bridge.enable_ip_masquerade", "true"),
                    ("com.docker.network.bridge.host_binding_ipv4", "0.0.0.0"),
                    ("com.docker.network.bridge.name", DEFAULT_BRIDGE),
                    ("com.docker.network.driver.mtu", "1500"),
                ] {
                    c.options.insert(k.into(), v.into());
                }
            }
            self.insert(c)?;
        }
        write_atomic(&self.data.join(".defaults"), b"1")
    }

    pub fn list(&self) -> Result<Vec<Network>> {
        let mut v = Vec::new();
        for e in fs::read_dir(&self.data)?.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                v.push(read_json::<Network>(&e.path())?);
            }
        }
        v.sort_by(|a, b| a.created.cmp(&b.created).then(a.name.cmp(&b.name)));
        Ok(v)
    }
    /// Find by name, id or unique id prefix.
    pub fn get(&self, key: &str) -> Result<Network> {
        let all = self.list()?;
        let key = if key == "default" { "bridge" } else { key };
        if let Some(n) = all.iter().find(|n| n.name == key || n.id == key) {
            return Ok(n.clone());
        }
        let hits: Vec<_> = all.iter().filter(|n| !key.is_empty() && n.id.starts_with(key)).collect();
        match hits[..] {
            [n] => Ok(n.clone()),
            [] => Err(Error::NotFound(format!("network {key} not found"))),
            _ => Err(Error::Invalid(format!("network id prefix {key} is ambiguous"))),
        }
    }

    pub fn create(&self, c: CreateNetwork) -> Result<Network> {
        let _l = self.lock()?;
        let n = self.insert(c)?;
        if n.is_bridge() {
            let up = self.ensure_bridge(&n).and_then(|()| self.sync_firewall());
            if let Err(e) = up {
                let _ = self.delete_bridge(&n);
                let _ = fs::remove_file(self.file(&n.id));
                return Err(e);
            }
        }
        Ok(n)
    }

    fn insert(&self, mut c: CreateNetwork) -> Result<Network> {
        if !valid_name(&c.name) {
            return Err(Error::Invalid(format!("invalid network name {:?}: use letters, digits, '_', '.' and '-'", c.name)));
        }
        let all = self.list()?;
        if all.iter().any(|n| n.name == c.name) {
            return Err(Error::Conflict(format!("network with name {} already exists", c.name)));
        }
        if c.driver.is_empty() || c.driver == "default" {
            c.driver = "bridge".into();
        }
        match c.driver.as_str() {
            "bridge" => {}
            "host" | "null" if !all.iter().any(|n| n.driver == c.driver) => {}
            "host" | "null" => return Err(Error::Forbidden(format!("only one instance of \"{}\" network is allowed", c.driver))),
            d => return Err(Error::NotFound(format!("network driver {d:?} is not supported by Kanguro (available: bridge, host, none)"))),
        }
        if c.driver == "bridge" {
            let used: Vec<Cidr> = all.iter().flat_map(|n| n.ipam.config.iter()).filter_map(|i| Cidr::parse(&i.subnet).ok()).collect();
            for i in &mut c.ipam.config {
                if i.subnet.is_empty() {
                    i.subnet = free_v4(&used)?.to_string();
                }
                let net = Cidr::parse(&i.subnet)?;
                if let Some(o) = used.iter().find(|o| o.overlaps(&net)) {
                    return Err(Error::Forbidden(format!(
                        "invalid pool request: Pool overlaps with other one on this address space ({net} and {o})"
                    )));
                }
                if net.addr.is_ipv6() {
                    c.enable_ipv6 = true;
                }
                if net.size() < 4 {
                    return Err(Error::Invalid(format!("subnet {net} is too small")));
                }
                if i.gateway.is_empty() {
                    i.gateway = net.nth(1).to_string();
                } else {
                    let g: IpAddr = i
                        .gateway
                        .split('/')
                        .next()
                        .and_then(|g| g.parse().ok())
                        .ok_or_else(|| Error::Invalid(format!("invalid gateway {:?}", i.gateway)))?;
                    if !net.contains(g) {
                        return Err(Error::Invalid(format!("gateway {g} is not inside subnet {net}")));
                    }
                }
                if !i.ip_range.is_empty() && !net.contains(Cidr::parse(&i.ip_range)?.addr) {
                    return Err(Error::Invalid(format!("ip range {} is not inside subnet {net}", i.ip_range)));
                }
            }
            let has = |v4: bool, l: &[IpamConfig]| l.iter().any(|i| Cidr::parse(&i.subnet).is_ok_and(|n| n.addr.is_ipv4() == v4));
            if !has(true, &c.ipam.config) {
                let n = free_v4(&used)?;
                c.ipam.config.insert(0, IpamConfig { subnet: n.to_string(), gateway: n.nth(1).to_string(), ..Default::default() });
            }
            if c.enable_ipv6 && !has(false, &c.ipam.config) {
                let r = random_hex(5);
                let n = Cidr::parse(&format!("fd{}:{}:{}::/64", &r[..2], &r[2..6], &r[6..10]))?;
                c.ipam.config.push(IpamConfig { subnet: n.to_string(), gateway: n.nth(1).to_string(), ..Default::default() });
            }
            if let Some(b) = c.options.get("com.docker.network.bridge.name") {
                if b.is_empty() || b.len() > 15 || !b.bytes().all(|x| x.is_ascii_alphanumeric() || b"_.-".contains(&x)) {
                    return Err(Error::Invalid(format!("invalid bridge name {b:?} (15 characters at most)")));
                }
                if all.iter().any(|n| n.is_bridge() && n.bridge_name() == *b) {
                    return Err(Error::Forbidden(format!(
                        "cannot create network {}: bridge name {b} is already used by another network",
                        c.name
                    )));
                }
            }
        }
        let n = Network {
            id: random_hex(32),
            name: c.name,
            created: kanguro_image::fsutil::now(),
            driver: c.driver,
            enable_ipv6: c.enable_ipv6,
            internal: c.internal,
            attachable: c.attachable,
            ipam: c.ipam,
            options: c.options,
            labels: c.labels,
        };
        write_json(&self.file(&n.id), &n)?;
        Ok(n)
    }

    pub fn remove(&self, key: &str) -> Result<Network> {
        let _l = self.lock()?;
        let n = self.get(key)?;
        if matches!(n.name.as_str(), "bridge" | "host" | "none") {
            return Err(Error::Forbidden(format!("{} is a pre-defined network and cannot be removed", n.name)));
        }
        let st = self.state(&n.id);
        if !st.endpoints.is_empty() {
            let who: Vec<_> = st.endpoints.values().map(|e| e.container_name.clone()).collect();
            return Err(Error::Forbidden(format!(
                "error while removing network: network {} has active endpoints (in use by: {})",
                n.name,
                who.join(", ")
            )));
        }
        fs::remove_file(self.file(&n.id))?;
        let _ = fs::remove_file(self.state_file(&n.id));
        if n.is_bridge() {
            self.delete_bridge(&n)?;
            self.sync_firewall()?;
        }
        Ok(n)
    }

    fn owned_marker(&self, n: &Network) -> PathBuf {
        self.run.join(format!("{}.owned", n.id))
    }
    fn delete_bridge(&self, n: &Network) -> Result<()> {
        // A bridge that existed before us (taken over from Docker) is not ours to delete.
        // One with our own kind of name is ours even if the record was lost.
        let name = n.bridge_name();
        if fs::remove_file(self.owned_marker(n)).is_ok() || name == "kanguro0" || name.starts_with("kg-") {
            Netlink::new()?.delete(&name)?;
        }
        Ok(())
    }
    /// Bridge up with its gateway addresses. Idempotent; needed after a reboot.
    fn ensure_bridge(&self, n: &Network) -> Result<()> {
        let name = n.bridge_name();
        let mut nl = Netlink::new()?;
        if nl.link_index(&name)?.is_some() && self.run.join(format!("{}.up", n.id)).exists() {
            return Ok(());
        }
        if nl.ensure_bridge(&name, n.mtu())? {
            write_atomic(&self.owned_marker(n), b"")?;
        }
        let _ = sysctl(&format!("net/ipv6/conf/{name}/accept_ra"), "0");
        if let Some((net, gw)) = n.v4() {
            nl.add_addr(&name, gw, net.prefix)?;
            if !n.internal {
                sysctl("net/ipv4/ip_forward", "1").ctx("enabling IPv4 forwarding")?;
            }
        }
        match n.v6() {
            Some((net, gw)) if ipv6_available() => {
                let _ = sysctl(&format!("net/ipv6/conf/{name}/disable_ipv6"), "0");
                nl.add_addr(&name, gw, net.prefix)?;
                if !n.internal {
                    enable_v6_forwarding();
                }
            }
            Some(_) => tracing::warn!("IPv6 is disabled on this host: network {} works with IPv4 only", n.name),
            None => {}
        }
        nl.set_up(&name)?;
        write_atomic(&self.run.join(format!("{}.up", n.id)), b"")
    }

    /// Re-create bridges and rules from state (boot, or after something else
    /// flushed the firewall).
    pub fn restore(&self) -> Result<()> {
        let _l = self.lock()?;
        for n in self.list()?.iter().filter(|n| n.is_bridge()) {
            let _ = fs::remove_file(self.run.join(format!("{}.up", n.id)));
            if let Err(e) = self.ensure_bridge(n) {
                tracing::error!("network {}: {e}", n.name);
            }
        }
        self.sync_firewall()
    }
    pub fn repair_firewall(&self) -> Result<bool> {
        if !firewall::is_missing() {
            return Ok(false);
        }
        let _l = self.lock()?;
        self.sync_firewall()?;
        Ok(true)
    }
    fn sync_firewall(&self) -> Result<()> {
        let v: Vec<_> = self
            .list()?
            .into_iter()
            .filter(|n| self.run.join(format!("{}.up", n.id)).exists())
            .map(|n| {
                let eps = self.state(&n.id).endpoints.into_values().collect();
                (n, eps)
            })
            .collect();
        firewall::apply(&v, &self.run)
    }

    /// Connect a container namespace to a network.
    pub fn attach(&self, net: &str, o: AttachOpts) -> Result<Endpoint> {
        let _l = self.lock()?;
        let n = self.get(net)?;
        if !n.is_bridge() {
            return Err(Error::Invalid(format!("network {} cannot be attached to a container namespace", n.name)));
        }
        self.ensure_bridge(&n)?;
        let mut st = self.state(&n.id);
        st.endpoints.remove(&o.container_id);
        let v4 = allocate(&n, true, &st, o.ipv4.map(Into::into))?;
        // Hosts booted without IPv6 still run dual-stack networks, IPv4 only.
        let v6 = if ipv6_available() { allocate(&n, false, &st, o.ipv6.map(Into::into))? } else { None };
        let mac = match &o.mac {
            Some(m) => parse_mac(m)?,
            None => {
                let b = match v4 {
                    Some(IpAddr::V4(a)) => a.octets(),
                    _ => rand::random(),
                };
                [0x02, 0x42, b[0], b[1], b[2], b[3]]
            }
        };
        let id = random_hex(32);
        let ep = Endpoint {
            host_if: format!("veth{}", &id[..8]),
            id,
            container_id: o.container_id.clone(),
            container_name: o.container_name,
            ipv4: v4.and_then(|a| if let IpAddr::V4(a) = a { Some(a) } else { None }),
            ipv6: v6.and_then(|a| if let IpAddr::V6(a) = a { Some(a) } else { None }),
            mac: mac.map(|b| format!("{b:02x}")).join(":"),
            aliases: o.aliases,
            ports: o.ports,
            cont_if: o.ifname,
        };
        let ns = fs::File::open(&o.netns).ctx("container network namespace")?;
        let mut nl = Netlink::new()?;
        nl.create_veth(&ep.host_if, &ep.cont_if, ns.as_raw_fd(), n.mtu(), Some(mac))?;
        let r = (|| {
            nl.enslave(&ep.host_if, &n.bridge_name(), !n.icc())?;
            let _ = sysctl(&format!("net/ipv6/conf/{}/disable_ipv6", ep.host_if), "1");
            nl.set_up(&ep.host_if)?;
            let (e, n2, dr) = (ep.clone(), n.clone(), o.default_route);
            crate::netns::run_in(&o.netns, move || configure(&n2, &e, dr))?;
            st.endpoints.insert(o.container_id.clone(), ep.clone());
            write_json(&self.state_file(&n.id), &st)?;
            self.sync_firewall()
        })();
        if let Err(e) = r {
            let _ = nl.delete(&ep.host_if);
            st.endpoints.remove(&o.container_id);
            let _ = write_json(&self.state_file(&n.id), &st);
            return Err(e.ctx(format!("connecting to network {}", n.name)));
        }
        if !ep.ports.is_empty() {
            firewall::forget_udp(&ep);
        }
        Ok(ep)
    }

    pub fn detach(&self, net_id: &str, container_id: &str) -> Result<Option<Endpoint>> {
        let _l = self.lock()?;
        let mut st = self.state(net_id);
        let Some(ep) = st.endpoints.remove(container_id) else { return Ok(None) };
        write_json(&self.state_file(net_id), &st)?;
        Netlink::new()?.delete(&ep.host_if)?;
        if !ep.ports.is_empty() {
            self.sync_firewall()?;
        }
        Ok(Some(ep))
    }
    /// Drop every endpoint of a container (crash recovery).
    pub fn detach_all(&self, container_id: &str) -> Result<()> {
        for n in self.list()? {
            if self.state(&n.id).endpoints.contains_key(container_id) {
                self.detach(&n.id, container_id)?;
            }
        }
        Ok(())
    }
    pub fn rename_container(&self, container_id: &str, name: &str) -> Result<()> {
        let _l = self.lock()?;
        for n in self.list()? {
            let mut st = self.state(&n.id);
            if let Some(e) = st.endpoints.get_mut(container_id) {
                e.container_name = name.into();
                write_json(&self.state_file(&n.id), &st)?;
            }
        }
        Ok(())
    }
    /// Remove interfaces and rules, keeping the definitions (uninstall).
    pub fn teardown(&self) -> Result<()> {
        let _l = self.lock()?;
        for n in self.list()?.iter().filter(|n| n.is_bridge()) {
            self.delete_bridge(n)?;
            let _ = fs::remove_file(self.run.join(format!("{}.up", n.id)));
        }
        firewall::cleanup();
        Ok(())
    }
}

/// DNS view of one container: the names of everything on its networks.
pub struct ContainerDns {
    pub nets: NetManager,
    pub container_id: String,
}
impl ContainerDns {
    fn peers(&self) -> Vec<(String, Endpoint)> {
        let mut v = Vec::new();
        for n in self.nets.list().unwrap_or_default().into_iter().filter(Network::has_dns) {
            let st = self.nets.state(&n.id);
            if st.endpoints.contains_key(&self.container_id) {
                v.extend(st.endpoints.into_values().map(|e| (n.name.clone(), e)));
            }
        }
        v
    }
}
impl Resolve for ContainerDns {
    fn name(&self, q: &str) -> Answer {
        let mut ips = Vec::new();
        for (net, e) in self.peers() {
            let base = q.strip_suffix(&format!(".{}", net.to_lowercase())).unwrap_or(q);
            let hit = |n: &str| n.eq_ignore_ascii_case(base) || n.eq_ignore_ascii_case(q);
            if hit(&e.container_name) || hit(&e.container_id[..12.min(e.container_id.len())]) || e.aliases.iter().any(|a| hit(a)) {
                ips.extend(e.ipv4.map(IpAddr::from));
                ips.extend(e.ipv6.map(IpAddr::from));
            }
        }
        if ips.is_empty() {
            return Answer::Forward;
        }
        // Spread load between replicas that share an alias.
        let k = rand::random::<u32>() as usize % ips.len();
        ips.rotate_left(k);
        Answer::Local(ips)
    }
    fn reverse(&self, ip: IpAddr) -> Answer {
        self.peers()
            .into_iter()
            .find(|(_, e)| e.ipv4.map(IpAddr::from) == Some(ip) || e.ipv6.map(IpAddr::from) == Some(ip))
            .map_or(Answer::Forward, |(n, e)| Answer::Name(format!("{}.{n}", e.container_name)))
    }
}

fn configure(n: &Network, e: &Endpoint, default_route: bool) -> Result<()> {
    let mut nl = Netlink::new()?;
    if let (Some(ip), Some((net, gw))) = (e.ipv4, n.v4()) {
        nl.add_addr(&e.cont_if, ip.into(), net.prefix)?;
        nl.set_up(&e.cont_if)?;
        if default_route && !n.internal {
            nl.add_default_route(gw, &e.cont_if)?;
        }
    }
    let v6 = format!("net/ipv6/conf/{}", e.cont_if);
    match (e.ipv6, n.v6()) {
        (Some(ip), Some((net, gw))) => {
            let _ = sysctl(&format!("{v6}/disable_ipv6"), "0");
            let _ = sysctl(&format!("{v6}/accept_ra"), "0");
            nl.add_addr(&e.cont_if, ip.into(), net.prefix)?;
            nl.set_up(&e.cont_if)?;
            if default_route && !n.internal {
                nl.add_default_route(gw, &e.cont_if)?;
            }
        }
        // Without IPv6 on the network, avoid a lonely link-local address.
        _ => drop(sysctl(&format!("{v6}/disable_ipv6"), "1")),
    }
    Ok(())
}

fn allocate(n: &Network, v4: bool, st: &NetState, want: Option<IpAddr>) -> Result<Option<IpAddr>> {
    let Some((net, gw)) = (if v4 { n.v4() } else { n.v6() }) else {
        return match want {
            Some(ip) => {
                Err(Error::Invalid(format!("network {} has no {} subnet for address {ip}", n.name, if v4 { "IPv4" } else { "IPv6" })))
            }
            None => Ok(None),
        };
    };
    let cfg = n.config_for(v4);
    let mut used: BTreeSet<IpAddr> =
        st.endpoints.values().flat_map(|e| [e.ipv4.map(IpAddr::from), e.ipv6.map(IpAddr::from)]).flatten().collect();
    used.insert(gw);
    if let Some(aux) = cfg.and_then(|c| c.auxiliary_addresses.as_ref()) {
        used.extend(aux.values().filter_map(|a| a.parse::<IpAddr>().ok()));
    }
    if let Some(ip) = want {
        if !net.contains(ip) {
            return Err(Error::Invalid(format!("invalid address {ip}: it does not belong to {} subnet {net}", n.name)));
        }
        if used.contains(&ip) {
            return Err(Error::Forbidden(format!("Address already in use: {ip} on network {}", n.name)));
        }
        return Ok(Some(ip));
    }
    let pool = cfg.filter(|c| !c.ip_range.is_empty()).and_then(|c| Cidr::parse(&c.ip_range).ok()).unwrap_or(net);
    let start = if pool == net { 1 } else { 0 };
    let end = if v4 && pool == net { pool.size() - 1 } else { pool.size().min(1 << 20) };
    (start..end)
        .map(|i| pool.nth(i))
        .find(|a| !used.contains(a))
        .map(Some)
        .ok_or_else(|| Error::Other(format!("no available IPv{} addresses on network {}", if v4 { 4 } else { 6 }, n.name)))
}

/// Pick a /20 from 10.208.0.0/12 that no other network or host route uses.
fn free_v4(used: &[Cidr]) -> Result<Cidr> {
    let mut taken = used.to_vec();
    if let Ok(t) = fs::read_to_string("/proc/net/route") {
        for l in t.lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            if let (Some(Ok(d)), Some(Ok(m))) = (f.get(1).map(|x| u32::from_str_radix(x, 16)), f.get(7).map(|x| u32::from_str_radix(x, 16)))
                && m != 0
            {
                taken.push(Cidr { addr: Ipv4Addr::from(u32::from_be(d)).into(), prefix: m.count_ones() as u8 });
            }
        }
    }
    let base = Cidr::parse("10.208.0.0/12").expect("constant");
    (0..256u128)
        .map(|i| Cidr { addr: base.nth(i << 12), prefix: 20 })
        .find(|c| !taken.iter().any(|t| t.overlaps(c)))
        .ok_or_else(|| Error::Other("could not find a free IPv4 address pool; pass --subnet".into()))
}

pub fn ipv6_available() -> bool {
    Path::new("/proc/sys/net/ipv6").exists()
}

/// Turning on IPv6 forwarding makes the kernel ignore router advertisements,
/// which would cut the host's own IPv6. Interfaces that rely on them are told to
/// keep listening first.
fn enable_v6_forwarding() {
    let all = "/proc/sys/net/ipv6/conf";
    if fs::read_to_string(format!("{all}/all/forwarding")).is_ok_and(|v| v.trim() == "1") {
        return;
    }
    for e in fs::read_dir(all).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n != "all" && n != "default" && fs::read_to_string(e.path().join("accept_ra")).is_ok_and(|v| v.trim() == "1") {
            let _ = sysctl(&format!("net/ipv6/conf/{n}/accept_ra"), "2");
        }
    }
    if let Err(e) = sysctl("net/ipv6/conf/all/forwarding", "1") {
        tracing::warn!("cannot enable IPv6 forwarding: {e}");
    }
}
