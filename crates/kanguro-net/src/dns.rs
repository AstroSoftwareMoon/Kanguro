//! Embedded DNS server, one per container, reachable at 127.0.0.11 like
//! Docker's. It listens inside the container's namespace on random ports (port
//! 53 is redirected to them, so the container may still run its own DNS server)
//! and forwards everything else to the host's resolvers from the host side.

use crate::firewall;
use kanguro_image::error::Ctx;
use kanguro_image::{Error, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

pub const ADDR: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 11);

pub enum Answer {
    /// Known name with these addresses (possibly none of the asked family).
    Local(Vec<IpAddr>),
    /// Known address -> name (PTR).
    Name(String),
    Forward,
}
pub trait Resolve: Send + Sync {
    fn name(&self, name: &str) -> Answer;
    fn reverse(&self, ip: IpAddr) -> Answer;
}

pub struct Sockets {
    udp: std::net::UdpSocket,
    tcp: std::net::TcpListener,
}

/// Create the listening sockets inside `netns` and redirect port 53 to them.
pub fn listen(netns: &Path) -> Result<Sockets> {
    crate::netns::run_in(netns, || {
        let udp = std::net::UdpSocket::bind((ADDR, 0)).ctx("DNS socket")?;
        let tcp = std::net::TcpListener::bind((ADDR, 0)).ctx("DNS socket")?;
        udp.set_nonblocking(true)?;
        tcp.set_nonblocking(true)?;
        let (u, t) = (udp.local_addr()?.port(), tcp.local_addr()?.port());
        // The command is spawned from this thread, so it runs in the namespace.
        firewall::nft(&format!(
            "table ip kanguro_dns {{}}\ndelete table ip kanguro_dns\ntable ip kanguro_dns {{\n chain output {{\n  type nat hook output priority -100;\n  ip daddr {ADDR} udp dport 53 dnat to {ADDR}:{u}\n  ip daddr {ADDR} tcp dport 53 dnat to {ADDR}:{t}\n }}\n}}\n"
        ))
        .ctx("container DNS redirect")?;
        Ok(Sockets { udp, tcp })
    })
}

pub async fn serve(s: Sockets, r: Arc<dyn Resolve>, upstreams: Vec<IpAddr>) -> std::io::Result<()> {
    let udp = Arc::new(UdpSocket::from_std(s.udp)?);
    let tcp = TcpListener::from_std(s.tcp)?;
    let up = Arc::new(upstreams);
    let limit = Arc::new(tokio::sync::Semaphore::new(256));
    let (r2, up2, l2) = (r.clone(), up.clone(), limit.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = tcp.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let (r, up) = (r2.clone(), up2.clone());
            let Ok(p) = l2.clone().try_acquire_owned() else { continue };
            tokio::spawn(async move {
                let _p = p;
                let _ = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let n = c.read_u16().await? as usize;
                        let mut q = vec![0; n];
                        c.read_exact(&mut q).await?;
                        let a = handle(&q, r.as_ref(), &up, true).await;
                        c.write_u16(a.len() as u16).await?;
                        c.write_all(&a).await?;
                    }
                    #[allow(unreachable_code)]
                    std::io::Result::Ok(())
                })
                .await;
            });
        }
    });
    let mut buf = vec![0u8; 4096];
    loop {
        let Ok((n, from)) = udp.recv_from(&mut buf).await else { continue };
        let q = buf[..n].to_vec();
        let (r, up, udp) = (r.clone(), up.clone(), udp.clone());
        let Ok(p) = limit.clone().try_acquire_owned() else { continue };
        tokio::spawn(async move {
            let _p = p;
            let a = handle(&q, r.as_ref(), &up, false).await;
            let _ = udp.send_to(&a, from).await;
        });
    }
}

struct Question {
    name: String,
    qtype: u16,
    end: usize,
}
/// Parse the single question of a query. Compression is not valid there.
fn parse(q: &[u8]) -> Option<Question> {
    if q.len() < 17 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) != 1 {
        return None;
    }
    let (mut i, mut name) = (12, String::new());
    loop {
        let l = *q.get(i)? as usize;
        i += 1;
        if l == 0 {
            break;
        }
        if l > 63 || name.len() + l > 253 {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.extend(q.get(i..i + l)?.iter().map(|b| b.to_ascii_lowercase() as char));
        i += l;
    }
    let qtype = u16::from_be_bytes([*q.get(i)?, *q.get(i + 1)?]);
    q.get(i + 3)?;
    Some(Question { name, qtype, end: i + 4 })
}

fn reply(q: &[u8], end: usize, rcode: u8, records: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut a = q[..end.min(q.len())].to_vec();
    a.resize(a.len().max(12), 0);
    a[2] = 0x80 | (q.get(2).copied().unwrap_or(0) & 0x01) | 0x04; // response, keep RD, authoritative
    a[3] = 0x80 | rcode;
    a[6..8].copy_from_slice(&(records.len() as u16).to_be_bytes());
    a[8..12].fill(0);
    for (t, d) in records {
        a.extend_from_slice(&[0xc0, 0x0c]);
        a.extend_from_slice(&t.to_be_bytes());
        a.extend_from_slice(&[0, 1, 0, 0, 0, 5]); // class IN, TTL 5: addresses change on restart
        a.extend_from_slice(&(d.len() as u16).to_be_bytes());
        a.extend_from_slice(d);
    }
    a
}

fn ptr_addr(name: &str) -> Option<IpAddr> {
    if let Some(p) = name.strip_suffix(".in-addr.arpa") {
        let o: Vec<u8> = p.split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
        return Some(Ipv4Addr::new(*o.get(3)?, o[2], o[1], o[0]).into());
    }
    let p = name.strip_suffix(".ip6.arpa")?;
    let n: Vec<u8> = p.split('.').rev().map(|x| u8::from_str_radix(x, 16).ok()).collect::<Option<_>>()?;
    let b: [u8; 16] = n.chunks(2).map(|c| c[0] << 4 | c.get(1).copied().unwrap_or(0)).collect::<Vec<_>>().try_into().ok()?;
    Some(b.into())
}

async fn handle(q: &[u8], r: &dyn Resolve, up: &[IpAddr], tcp: bool) -> Vec<u8> {
    let Some(p) = parse(q) else { return reply(q, 12, 1, &[]) };
    let ans = match p.qtype {
        12 => ptr_addr(&p.name).map_or(Answer::Forward, |ip| r.reverse(ip)),
        _ => r.name(&p.name),
    };
    match ans {
        Answer::Local(ips) => {
            let recs: Vec<_> = ips
                .iter()
                .filter_map(|ip| match (ip, p.qtype) {
                    (IpAddr::V4(a), 1 | 255) => Some((1, a.octets().to_vec())),
                    (IpAddr::V6(a), 28 | 255) => Some((28, a.octets().to_vec())),
                    _ => None,
                })
                .collect();
            reply(q, p.end, 0, &recs)
        }
        Answer::Name(n) => {
            let mut d = Vec::new();
            for l in n.split('.').filter(|l| !l.is_empty() && l.len() < 64) {
                d.push(l.len() as u8);
                d.extend_from_slice(l.as_bytes());
            }
            d.push(0);
            reply(q, p.end, 0, &[(12, d)])
        }
        Answer::Forward => {
            for _ in 0..2 {
                for ip in up {
                    if let Ok(a) = forward(q, SocketAddr::new(*ip, 53), tcp).await {
                        return a;
                    }
                }
            }
            reply(q, p.end, 2, &[]) // SERVFAIL
        }
    }
}

async fn forward(q: &[u8], to: SocketAddr, tcp: bool) -> Result<Vec<u8>> {
    let t = Duration::from_millis(2500);
    let f = async {
        if tcp {
            let mut c = TcpStream::connect(to).await?;
            c.write_u16(q.len() as u16).await?;
            c.write_all(q).await?;
            let n = c.read_u16().await? as usize;
            let mut b = vec![0; n];
            c.read_exact(&mut b).await?;
            return Ok(b);
        }
        let any: SocketAddr = if to.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { "[::]:0".parse().expect("constant") };
        let s = UdpSocket::bind(any).await?;
        s.connect(to).await?;
        s.send(q).await?;
        let mut b = vec![0; 4096];
        loop {
            let n = s.recv(&mut b).await?;
            if n >= 12 && b[..2] == q[..2] {
                b.truncate(n);
                return Ok(b);
            }
        }
    };
    tokio::time::timeout(t, f).await.map_err(|_| Error::Other("timeout".into()))?
}

/// Nameservers, search domains and options from a resolv.conf text.
pub fn parse_resolv(text: &str) -> (Vec<IpAddr>, Vec<String>, Vec<String>) {
    let (mut ns, mut search, mut opts) = (vec![], vec![], vec![]);
    for l in text.lines() {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("nameserver") => ns.extend(w.next().and_then(|a| a.split('%').next()).and_then(|a| a.parse::<IpAddr>().ok())),
            Some("search" | "domain") => search = w.map(str::to_string).filter(|s| s != ".").collect(),
            Some("options") => opts.extend(w.map(str::to_string)),
            _ => {}
        }
    }
    (ns, search, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct R;
    impl Resolve for R {
        fn name(&self, n: &str) -> Answer {
            if n == "db" { Answer::Local(vec!["10.0.0.5".parse().unwrap()]) } else { Answer::Forward }
        }
        fn reverse(&self, ip: IpAddr) -> Answer {
            if ip.to_string() == "10.0.0.5" { Answer::Name("db.net".into()) } else { Answer::Forward }
        }
    }
    fn query(name: &str, t: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.extend_from_slice(&[0, (t >> 8) as u8, t as u8, 0, 1]);
        q
    }
    #[tokio::test]
    async fn answers_local_names() {
        let a = handle(&query("DB", 1), &R, &[], false).await;
        assert_eq!((&a[..2], a[3] & 15, a[7]), (&[0xab, 0xcd][..], 0, 1));
        assert!(a.ends_with(&[10, 0, 0, 5]));
        // Known name without IPv6: empty success, not NXDOMAIN.
        let a = handle(&query("db", 28), &R, &[], false).await;
        assert_eq!((a[3] & 15, a[7]), (0, 0));
        let a = handle(&query("5.0.0.10.in-addr.arpa", 12), &R, &[], false).await;
        assert!(a.ends_with(b"\x02db\x03net\x00"));
        assert_eq!(handle(&query("nope", 1), &R, &[], false).await[3] & 15, 2);
    }
    #[tokio::test]
    async fn garbage_never_panics() {
        for i in 0..64 {
            handle(&vec![0xff; i], &R, &[], false).await;
            handle(&vec![0; i], &R, &[], false).await;
            let q = query("a.very.long.name", 1);
            handle(&q[..i.min(q.len())], &R, &[], false).await;
        }
    }
    #[test]
    fn resolv_conf() {
        let (n, s, o) = parse_resolv("# x\nnameserver 127.0.0.53\nnameserver fe80::1%eth0\nsearch lan home\noptions edns0 trust-ad\n");
        assert_eq!((n.len(), s.len(), o.len()), (2, 2, 2));
    }
}
