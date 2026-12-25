//! Firewall rules, rendered from state and applied in one transaction.
//!
//! Everything lives in our own nftables table (`inet kanguro`), so rules from
//! UFW, Docker or the administrator are never edited or flushed. An `accept` in
//! our table cannot override a `drop` elsewhere, and both UFW and Docker set the
//! iptables FORWARD policy to DROP, so a single jump to a chain of ours
//! (`KANGURO-FORWARD`) is added there. Filtering still happens in nftables.

use crate::model::{Endpoint, Network, Proto};
use kanguro_image::error::Ctx;
use kanguro_image::{Error, Result};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::IpAddr;
use std::process::{Command, Stdio};

pub const TABLE: &str = "kanguro";
pub const IPT_CHAIN: &str = "KANGURO-FORWARD";

pub fn render(nets: &[(Network, Vec<Endpoint>)]) -> String {
    let mut maps: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let (mut fwd, mut post) = (String::new(), String::new());
    for (n, eps) in nets.iter().filter(|(n, _)| n.is_bridge()) {
        let br = n.bridge_name();
        let icc = if n.icc() { "accept" } else { "drop" };
        let _ = writeln!(fwd, "    iifname \"{br}\" oifname \"{br}\" ct status dnat accept");
        let _ = writeln!(fwd, "    iifname \"{br}\" oifname \"{br}\" {icc}");
        if n.internal {
            let _ = writeln!(fwd, "    iifname \"{br}\" drop\n    oifname \"{br}\" drop");
            continue;
        }
        // Only replies and published ports may enter: networks stay isolated from
        // each other and unpublished ports are unreachable from the LAN.
        let _ = writeln!(fwd, "    oifname \"{br}\" ct state established,related accept");
        let _ = writeln!(fwd, "    oifname \"{br}\" ct status dnat accept\n    oifname \"{br}\" drop");
        for (fam, net) in [("ip", n.v4()), ("ip6", n.v6())] {
            let Some((net, _)) = net else { continue };
            // A container reaching a published port of its own network.
            let _ = writeln!(post, "    oifname \"{br}\" {fam} saddr {net} ct status dnat masquerade");
            match n.egress_ipv4() {
                Some(ip) if fam == "ip" => {
                    let _ = writeln!(post, "    oifname != \"{br}\" ip saddr {net} snat ip to {ip}");
                }
                _ if n.masquerade() => {
                    let _ = writeln!(post, "    oifname != \"{br}\" {fam} saddr {net} masquerade");
                }
                _ => {}
            }
        }
        for e in eps {
            for p in &e.ports {
                if p.host_ip.is_some_and(|i| i.is_loopback()) {
                    continue; // served by the userland forwarder only
                }
                let pr = p.proto.as_str();
                if let Some(c4) = e.ipv4 {
                    match p.host_ip {
                        Some(IpAddr::V4(h)) if !h.is_unspecified() => {
                            maps.entry("dnat4").or_default().push(format!("{h} . {pr} . {} : {c4} . {}", p.host_port, p.container_port))
                        }
                        None | Some(IpAddr::V4(_)) => {
                            maps.entry("dnat4_any").or_default().push(format!("{pr} . {} : {c4} . {}", p.host_port, p.container_port))
                        }
                        _ => {}
                    }
                }
                if let Some(c6) = e.ipv6 {
                    match p.host_ip {
                        Some(IpAddr::V6(h)) if !h.is_unspecified() => {
                            maps.entry("dnat6").or_default().push(format!("{h} . {pr} . {} : {c6} . {}", p.host_port, p.container_port))
                        }
                        None | Some(IpAddr::V6(_)) => {
                            maps.entry("dnat6_any").or_default().push(format!("{pr} . {} : {c6} . {}", p.host_port, p.container_port))
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let mut s = format!("table inet {TABLE} {{}}\ndelete table inet {TABLE}\n");
    if nets.iter().all(|(n, _)| !n.is_bridge()) {
        return s;
    }
    let _ = writeln!(s, "table inet {TABLE} {{");
    for (name, a) in [("dnat4", "ipv4_addr . "), ("dnat4_any", ""), ("dnat6", "ipv6_addr . "), ("dnat6_any", "")] {
        let out = if name.starts_with("dnat4") { "ipv4_addr" } else { "ipv6_addr" };
        let _ = write!(s, "  map {name} {{\n    type {a}inet_proto . inet_service : {out} . inet_service\n");
        if let Some(els) = maps.get_mut(name) {
            els.sort();
            els.dedup_by_key(|e| e.split(" : ").next().map(str::to_string));
            let _ = writeln!(s, "    elements = {{ {} }}", els.join(", "));
        }
        s.push_str("  }\n");
    }
    let dnat = "    fib daddr type local dnat ip to ip daddr . meta l4proto . th dport map @dnat4\n    fib daddr type local dnat ip to meta l4proto . th dport map @dnat4_any\n    fib daddr type local dnat ip6 to ip6 daddr . meta l4proto . th dport map @dnat6\n    fib daddr type local dnat ip6 to meta l4proto . th dport map @dnat6_any\n";
    // Priorities as numbers: old versions (Ubuntu 22.04) know the names in some chains only.
    let _ = write!(s, "  chain prerouting {{\n    type nat hook prerouting priority -100; policy accept;\n{dnat}  }}\n");
    // Loopback stays with the forwarder, which needs no route_localnet.
    let _ = write!(
        s,
        "  chain output {{\n    type nat hook output priority -100; policy accept;\n    ip daddr 127.0.0.0/8 return\n    ip6 daddr ::1 return\n{dnat}  }}\n"
    );
    let _ = write!(s, "  chain postrouting {{\n    type nat hook postrouting priority 100; policy accept;\n{post}  }}\n");
    let _ = write!(s, "  chain forward {{\n    type filter hook forward priority 0; policy accept;\n{fwd}  }}\n}}\n");
    s
}

fn feed(cmd: &str, args: &[&str], input: &str) -> Result<()> {
    let mut c = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::Other(format!("`{cmd}` is not installed; container networking needs it (install the package that provides it)"))
        } else {
            e.into()
        }
    })?;
    if let Some(mut i) = c.stdin.take() {
        i.write_all(input.as_bytes()).ctx(cmd)?;
    }
    let o = c.wait_with_output()?;
    if o.status.success() { Ok(()) } else { Err(Error::Other(format!("{cmd}: {}", String::from_utf8_lossy(&o.stderr).trim()))) }
}
pub fn nft(script: &str) -> Result<()> {
    feed("nft", &["-f", "-"], script)
}

fn ipt(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).arg("-w").arg("5").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Keep our jump in the iptables FORWARD chain. Best effort: systems without
/// iptables have no FORWARD policy to get past.
fn sync_iptables(bridges: &[String]) {
    for cmd in ["iptables", "ip6tables"] {
        if bridges.is_empty() {
            remove_iptables(cmd);
            continue;
        }
        let mut s = format!("*filter\n:{IPT_CHAIN} - [0:0]\n");
        for b in bridges {
            let _ = writeln!(s, "-A {IPT_CHAIN} -i {b} -j ACCEPT\n-A {IPT_CHAIN} -o {b} -j ACCEPT");
        }
        s.push_str("COMMIT\n");
        if let Err(e) = feed(&format!("{cmd}-restore"), &["--noflush", "-w", "5"], &s) {
            tracing::debug!("{cmd}: {e}");
            continue;
        }
        if !ipt(cmd, &["-C", "FORWARD", "-j", IPT_CHAIN]) {
            ipt(cmd, &["-I", "FORWARD", "-j", IPT_CHAIN]);
        }
    }
}
fn remove_iptables(cmd: &str) {
    while ipt(cmd, &["-D", "FORWARD", "-j", IPT_CHAIN]) {}
    if ipt(cmd, &["-F", IPT_CHAIN]) {
        ipt(cmd, &["-X", IPT_CHAIN]);
    }
}

/// The kernel's counter of nftables changes, by any program. `None` if it cannot be read.
fn generation() -> Option<u32> {
    use nix::sys::socket::{AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, recv, sendto, socket};
    use std::os::fd::AsRawFd;
    let s = socket(AddressFamily::Netlink, SockType::Raw, SockFlag::SOCK_CLOEXEC, SockProtocol::NetlinkNetFilter).ok()?;
    // nlmsghdr (length, type = subsystem 10 << 8 | NFT_MSG_GETGEN, NLM_F_REQUEST) and an empty nfgenmsg.
    let mut m = Vec::with_capacity(20);
    m.extend(20u32.to_ne_bytes());
    m.extend((10u16 << 8 | 16).to_ne_bytes());
    m.extend(1u16.to_ne_bytes());
    m.extend([0u8; 12]);
    sendto(s.as_raw_fd(), &m, &NetlinkAddr::new(0, 0), MsgFlags::empty()).ok()?;
    let mut b = [0u8; 512];
    let n = recv(s.as_raw_fd(), &mut b, MsgFlags::MSG_DONTWAIT).ok()?;
    parse_generation(&b[..n])
}
fn parse_generation(b: &[u8]) -> Option<u32> {
    // Header (16) + nfgenmsg (4), then attributes: length, type, data padded to 4.
    if u16::from_ne_bytes(b.get(4..6)?.try_into().ok()?) != (10 << 8 | 15) {
        return None;
    }
    let mut at = b.get(20..)?;
    loop {
        let (len, typ) = (u16::from_ne_bytes(at.get(..2)?.try_into().ok()?) as usize, u16::from_ne_bytes(at.get(2..4)?.try_into().ok()?));
        if typ & 0x3fff == 1 {
            return Some(u32::from_be_bytes(at.get(4..8)?.try_into().ok()?));
        }
        at = at.get(len.max(4).next_multiple_of(4)..)?;
    }
}

/// Load the rules. `run` keeps a note of the last change that was ours. Every change
/// makes the kernel wait some 20 ms, so while nobody else touches the firewall, what
/// is already there is neither rewritten nor checked: a container without published
/// ports changes nothing.
pub fn apply(nets: &[(Network, Vec<Endpoint>)], run: &std::path::Path) -> Result<()> {
    let br: Vec<String> = nets.iter().filter(|(n, _)| n.is_bridge()).map(|(n, _)| n.bridge_name()).collect();
    let note = run.join("iptables.ok");
    let rules = render(nets);
    let line = |g: u32| {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        rules.hash(&mut h);
        format!("{g} {} {:x}", br.join(","), h.finish())
    };
    let before = generation();
    let old = std::fs::read_to_string(&note).unwrap_or_default();
    if before.is_some_and(|g| old == line(g)) {
        return Ok(());
    }
    let known = before.is_some_and(|g| old.rsplit_once(' ').is_some_and(|(o, _)| line(g).starts_with(&format!("{o} "))));
    // Gone until everything worked.
    let _ = std::fs::remove_file(&note);
    nft(&rules).ctx("applying firewall rules")?;
    if !known {
        sync_iptables(&br);
    }
    let after = generation();
    // The old iptables does not go through nftables: its changes are not counted.
    let counted = || Command::new("iptables").arg("-V").output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("nf_tables"));
    if let (Some(a), Some(b)) = (before, after)
        && if known { b == a.wrapping_add(1) } else { counted() }
    {
        let _ = std::fs::write(&note, line(b));
    }
    Ok(())
}
/// True when another program (for example `systemctl restart nftables`, which
/// flushes everything) has removed our table or our jump.
pub fn is_missing() -> bool {
    let table = Command::new("nft").args(["list", "chain", "inet", TABLE, "forward"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let gone = table.is_ok_and(|s| !s.success());
    gone || (ipt("iptables", &["-S", "FORWARD"]) && !ipt("iptables", &["-C", "FORWARD", "-j", IPT_CHAIN]))
}
/// Remove every rule we ever added, and nothing else.
pub fn cleanup() {
    let _ = nft(&format!("table inet {TABLE} {{}}\ndelete table inet {TABLE}\n"));
    remove_iptables("iptables");
    remove_iptables("ip6tables");
}

/// Forget stale UDP flows so a client that kept sending while the container was
/// down is redirected again.
pub fn forget_udp(ep: &Endpoint) {
    for p in ep.ports.iter().filter(|p| p.proto == Proto::Udp) {
        let _ = Command::new("conntrack")
            .args(["-D", "-p", "udp", "--orig-port-dst", &p.host_port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    fn net(internal: bool, opts: &[(&str, &str)]) -> Network {
        Network {
            id: "a".repeat(64),
            name: "n".into(),
            created: String::new(),
            driver: "bridge".into(),
            enable_ipv6: false,
            internal,
            attachable: false,
            ipam: Ipam { config: vec![IpamConfig { subnet: "172.18.0.0/16".into(), ..Default::default() }], ..Default::default() },
            options: opts.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            labels: Default::default(),
        }
    }
    #[test]
    fn generation_message() {
        let mut m = vec![0u8; 20];
        m[4..6].copy_from_slice(&(10u16 << 8 | 15).to_ne_bytes());
        // Another attribute first (5 bytes, padded to 8), then the counter.
        for (len, typ, data) in [(5u16, 2u16, vec![7u8, 0, 0, 0]), (8, 1, 1234u32.to_be_bytes().to_vec())] {
            m.extend(len.to_ne_bytes());
            m.extend(typ.to_ne_bytes());
            m.extend(data);
        }
        assert_eq!(parse_generation(&m), Some(1234));
        for n in 0..m.len() {
            assert_eq!(parse_generation(&m[..n]), None, "cut at {n}");
        }
    }
    #[test]
    fn rules_cover_ports_isolation_and_egress() {
        let ports = [
            PortMapping::parse("0.0.0.0:25565:25565", None),
            PortMapping::parse("203.0.113.5:19132:19132/udp", None),
            PortMapping::parse("127.0.0.1:80:80", None),
        ];
        let ep = Endpoint {
            ipv4: Some("172.18.0.2".parse().unwrap()),
            ports: ports.into_iter().flat_map(|p| p.unwrap()).collect(),
            ..Default::default()
        };
        let r = render(&[(net(false, &[("com.docker.network.host_ipv4", "203.0.113.5")]), vec![ep])]);
        assert!(r.contains("tcp . 25565 : 172.18.0.2 . 25565"));
        assert!(r.contains("203.0.113.5 . udp . 19132 : 172.18.0.2 . 19132"));
        assert!(!r.contains(". 80 : "), "loopback ports must not be reachable from outside");
        assert!(r.contains("snat ip to 203.0.113.5"));
        let r = render(&[(net(true, &[("com.docker.network.bridge.enable_icc", "false")]), vec![])]);
        assert!(!r.contains("masquerade") && r.contains("oifname \"kg-aaaaaaaaaaaa\" drop"));
        assert!(!render(&[]).contains("chain"));
    }
}
