//! Userland port forwarder. It owns the host sockets (so a port conflict is
//! reported at start, like Docker), serves loopback traffic in root mode and all
//! traffic in rootless mode. External traffic in root mode goes through DNAT,
//! which keeps the client's address.

use crate::model::{PortMapping, Proto};
use kanguro_image::{Error, Result};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Mutex;

pub enum HostSocket {
    Tcp(std::net::TcpListener),
    Udp(std::net::UdpSocket),
}

/// Bind with SO_REUSEADDR (TCP) and, for IPv6, V6ONLY so `0.0.0.0` can coexist.
pub fn bind_socket(addr: SocketAddr, proto: Proto) -> std::io::Result<OwnedFd> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, SockaddrStorage, bind, listen, setsockopt, socket, sockopt};
    let fam = if addr.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
    let ty = match proto {
        Proto::Tcp => SockType::Stream,
        Proto::Udp => SockType::Datagram,
        Proto::Sctp => return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "SCTP ports are only supported through DNAT")),
    };
    let fd = socket(fam, ty, SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK, None)?;
    if addr.is_ipv6() {
        setsockopt(&fd, sockopt::Ipv6V6Only, &true)?;
    }
    if proto == Proto::Tcp {
        setsockopt(&fd, sockopt::ReuseAddr, &true)?;
    }
    bind(fd.as_raw_fd(), &SockaddrStorage::from(addr))?;
    if proto == Proto::Tcp {
        listen(&fd, nix::sys::socket::Backlog::new(1024).unwrap_or(nix::sys::socket::Backlog::MAXCONN))?;
    }
    Ok(fd)
}
pub fn from_fd(fd: OwnedFd, proto: Proto) -> HostSocket {
    match proto {
        Proto::Udp => HostSocket::Udp(fd.into()),
        _ => HostSocket::Tcp(fd.into()),
    }
}
fn local_port(fd: &OwnedFd) -> u16 {
    use nix::sys::socket::{SockaddrStorage, getsockname};
    getsockname::<SockaddrStorage>(fd.as_raw_fd())
        .ok()
        .and_then(|a| a.as_sockaddr_in().map(|s| s.port()).or_else(|| a.as_sockaddr_in6().map(|s| s.port())))
        .unwrap_or(0)
}

/// Function that binds a host socket. Rootless mode asks a helper that stayed in
/// the host network namespace.
pub type Binder = dyn Fn(SocketAddr, Proto) -> std::io::Result<OwnedFd> + Send + Sync;

/// Bind every address of a mapping, resolving port 0. Returns the final mapping.
pub fn bind_mapping(m: &PortMapping, binder: &Binder) -> Result<(PortMapping, Vec<HostSocket>)> {
    let mut m = m.clone();
    if m.proto == Proto::Sctp {
        if m.host_port == 0 {
            return Err(Error::Invalid("SCTP ports need an explicit host port".into()));
        }
        return Ok((m, vec![]));
    }
    let addrs: Vec<IpAddr> = match m.host_ip {
        Some(ip) => vec![ip],
        None => vec![Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()],
    };
    let fixed = m.host_port != 0;
    'again: for attempt in 0..20 {
        let mut out = Vec::new();
        let mut port = if fixed { m.host_port } else { 0 };
        for (i, ip) in addrs.iter().enumerate() {
            match binder(SocketAddr::new(*ip, port), m.proto) {
                Ok(fd) => {
                    if port == 0 {
                        port = local_port(&fd);
                    }
                    out.push(from_fd(fd, m.proto));
                }
                // Hosts without IPv6 still get the IPv4 half.
                Err(e) if i > 0 && matches!(e.raw_os_error(), Some(libc::EAFNOSUPPORT | libc::EADDRNOTAVAIL)) => {}
                Err(_) if !fixed && i > 0 && attempt < 19 => continue 'again,
                Err(e) => {
                    let at = format!("{}:{}", if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() }, m.host_port);
                    return Err(match e.raw_os_error() {
                        Some(libc::EADDRINUSE) => Error::Other(format!(
                            "Bind for {at} failed: port is already allocated. Find who uses it with `ss -lpn 'sport = :{}'`",
                            m.host_port
                        )),
                        Some(libc::EADDRNOTAVAIL) => {
                            Error::Other(format!("Bind for {at} failed: this machine does not have the address {ip}"))
                        }
                        Some(libc::EACCES) => Error::Other(format!(
                            "Bind for {at} failed: ports below {} need root. Use a higher port or lower net.ipv4.ip_unprivileged_port_start",
                            std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start").unwrap_or("1024".into()).trim()
                        )),
                        _ => Error::Other(format!("Bind for {at} failed: {e}")),
                    });
                }
            }
        }
        m.host_port = port;
        return Ok((m, out));
    }
    Err(Error::Other("no free host port found".into()))
}

/// Forward until cancelled (drop the task to stop).
pub async fn serve(s: HostSocket, target: SocketAddr) {
    let r = match s {
        HostSocket::Tcp(l) => tcp(l, target).await,
        HostSocket::Udp(u) => udp(u, target).await,
    };
    if let Err(e) = r {
        tracing::warn!("port forwarder to {target} stopped: {e}");
    }
}

async fn tcp(l: std::net::TcpListener, target: SocketAddr) -> std::io::Result<()> {
    let l = TcpListener::from_std(l)?;
    loop {
        let (mut c, _) = match l.accept().await {
            Ok(x) => x,
            Err(e) => {
                // Out of descriptors, aborted connection...: never give up.
                tracing::debug!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        tokio::spawn(async move {
            let Ok(mut u) = TcpStream::connect(target).await else {
                // Reset instead of a clean close, so clients see "refused".
                let _ = c.set_zero_linger();
                return;
            };
            let _ = (c.set_nodelay(true), u.set_nodelay(true));
            let _ = tokio::io::copy_bidirectional_with_sizes(&mut c, &mut u, 32 << 10, 32 << 10).await;
            let _ = c.shutdown().await;
        });
    }
}

const UDP_IDLE: Duration = Duration::from_secs(120);
const UDP_CLIENTS: usize = 4096;

type Peers = HashMap<SocketAddr, (Arc<UdpSocket>, Instant)>;

async fn udp(s: std::net::UdpSocket, target: SocketAddr) -> std::io::Result<()> {
    let s = Arc::new(UdpSocket::from_std(s)?);
    let peers: Arc<Mutex<Peers>> = Default::default();
    let mut buf = vec![0u8; 65_535];
    loop {
        let (n, from) = match s.recv_from(&mut buf).await {
            Ok(x) => x,
            Err(_) => continue, // ICMP errors from previous sends
        };
        let mut map = peers.lock().await;
        let up = match map.get_mut(&from) {
            Some((u, t)) => {
                *t = Instant::now();
                u.clone()
            }
            None => {
                if map.len() >= UDP_CLIENTS {
                    map.retain(|_, (_, t)| t.elapsed() < UDP_IDLE / 4);
                    if map.len() >= UDP_CLIENTS {
                        continue;
                    }
                }
                let any: SocketAddr = if target.is_ipv4() {
                    (Ipv4Addr::UNSPECIFIED, 0).into()
                } else {
                    SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0).into()
                };
                let u = Arc::new(UdpSocket::bind(any).await?);
                u.connect(target).await?;
                map.insert(from, (u.clone(), Instant::now()));
                let (s, u2, peers) = (s.clone(), u.clone(), peers.clone());
                tokio::spawn(async move {
                    let mut b = vec![0u8; 65_535];
                    loop {
                        match tokio::time::timeout(UDP_IDLE, u2.recv(&mut b)).await {
                            Ok(Ok(n)) => {
                                let _ = s.send_to(&b[..n], from).await;
                                if let Some(e) = peers.lock().await.get_mut(&from) {
                                    e.1 = Instant::now();
                                }
                            }
                            Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
                            Err(_) => {
                                let mut m = peers.lock().await;
                                if m.get(&from).is_none_or(|(_, t)| t.elapsed() >= UDP_IDLE) {
                                    m.remove(&from);
                                    return;
                                }
                            }
                        }
                    }
                });
                u
            }
        };
        drop(map);
        let _ = up.send(&buf[..n]).await;
    }
}

/// Wrap a raw descriptor received over a socket.
///
/// # Safety
/// `fd` must be open and owned by the caller.
pub unsafe fn adopt(fd: i32) -> OwnedFd {
    // SAFETY: guaranteed by the caller.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn forwards_tcp_and_udp_and_reports_conflicts() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = echo.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = echo.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        let m = PortMapping { host_ip: Some("127.0.0.1".parse().unwrap()), host_port: 0, container_port: 1, proto: Proto::Tcp };
        let (m, socks) = bind_mapping(&m, &|a, p| bind_socket(a, p)).unwrap();
        assert_ne!(m.host_port, 0);
        let err = bind_mapping(&m, &|a, p| bind_socket(a, p)).err().unwrap().to_string();
        assert!(err.contains("port is already allocated"), "{err}");
        for s in socks {
            tokio::spawn(serve(s, target));
        }
        let mut c = TcpStream::connect(("127.0.0.1", m.host_port)).await.unwrap();
        c.write_all(b"hop").await.unwrap();
        c.shutdown().await.unwrap();
        let mut got = String::new();
        c.read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "hop");

        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = [0; 100];
            loop {
                let (n, a) = echo.recv_from(&mut b).await.unwrap();
                echo.send_to(&b[..n], a).await.unwrap();
            }
        });
        let m = PortMapping { host_ip: Some("127.0.0.1".parse().unwrap()), host_port: 0, container_port: 1, proto: Proto::Udp };
        let (m, socks) = bind_mapping(&m, &|a, p| bind_socket(a, p)).unwrap();
        for s in socks {
            tokio::spawn(serve(s, target));
        }
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.send_to(b"jump", ("127.0.0.1", m.host_port)).await.unwrap();
        let mut b = [0; 10];
        let n = tokio::time::timeout(Duration::from_secs(2), c.recv(&mut b)).await.unwrap().unwrap();
        assert_eq!(&b[..n], b"jump");
    }
}
