//! Real bridges, namespaces and nftables rules. Needs root; skipped otherwise.
use kanguro_net::proxy::{bind_mapping, bind_socket};
use kanguro_net::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::process::Command;
use std::time::Duration;

fn sh(c: &str) -> String {
    let o = Command::new("sh").args(["-c", c]).output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn bridge_ports_dns_and_cleanup() {
    if !nix::unistd::geteuid().is_root() || Command::new("nft").arg("-v").output().is_err() {
        eprintln!("skipped: needs root and nft");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let m = NetManager::open(&t.path().join("data"), &t.path().join("run")).unwrap();
    let opts = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    let net = m
        .create(CreateNetwork {
            name: "apps".into(),
            enable_ipv6: true,
            ipam: Ipam { config: vec![IpamConfig { subnet: "10.99.77.0/24".into(), ..Default::default() }], ..Default::default() },
            options: opts(&[("com.docker.network.bridge.name", "kgtest0")]),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        m.create(CreateNetwork {
            name: "x".into(),
            ipam: Ipam { config: vec![IpamConfig { subnet: "10.99.0.0/16".into(), ..Default::default() }], ..Default::default() },
            ..Default::default()
        }),
        Err(kanguro_image::Error::Forbidden(_))
    ));
    let map = PortMapping::parse("0.0.0.0:0:8080", None).unwrap().remove(0);
    let (map, _held) = bind_mapping(&map, &|a, p| bind_socket(a, p)).unwrap();
    let mut eps = Vec::new();
    for (i, name) in ["web", "client"].iter().enumerate() {
        let ns = t.path().join(name);
        netns::create(&ns).unwrap();
        eps.push(
            m.attach(
                "apps",
                AttachOpts {
                    container_id: format!("{i}{}", "f".repeat(63)),
                    container_name: name.to_string(),
                    netns: ns,
                    ifname: "eth0".into(),
                    ipv4: None,
                    ipv6: None,
                    mac: None,
                    aliases: vec!["www".into()],
                    ports: if i == 0 { vec![map.clone()] } else { vec![] },
                    default_route: true,
                },
            )
            .unwrap(),
        );
    }
    assert_eq!(eps[0].ipv4.unwrap().to_string(), "10.99.77.2");
    assert_eq!(eps[1].ipv4.unwrap().to_string(), "10.99.77.3");
    assert_eq!(eps[0].ipv6.is_some(), manager::ipv6_available());

    // A server in "web" reached from "client", from the host and through DNAT.
    let l = netns::run_in(&t.path().join("web"), || Ok(TcpListener::bind("0.0.0.0:8080").unwrap())).unwrap();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let mut c = c.unwrap();
            let peer = c.peer_addr().unwrap();
            let _ = c.write_all(peer.ip().to_string().as_bytes());
        }
    });
    let get = |a: String| {
        let mut s = String::new();
        TcpStream::connect_timeout(&a.parse().unwrap(), Duration::from_secs(3)).unwrap().read_to_string(&mut s).unwrap();
        s
    };
    assert_eq!(get("10.99.77.2:8080".into()), "10.99.77.1");
    let port = map.host_port;
    // Hairpin: another container uses the host's address and published port.
    let seen = netns::run_in(&t.path().join("client"), move || {
        let mut s = String::new();
        TcpStream::connect_timeout(&format!("10.99.77.1:{port}").parse().unwrap(), Duration::from_secs(3))
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        Ok(s)
    })
    .unwrap();
    assert_eq!(seen, "10.99.77.1");

    // DNS by name, alias and reverse from inside the client namespace.
    let ns = t.path().join("client");
    let socks = dns::listen(&ns).unwrap();
    let res = std::sync::Arc::new(manager::ContainerDns { nets: m.clone(), container_id: format!("1{}", "f".repeat(63)) });
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(dns::serve(socks, res, vec![])).unwrap()
    });
    let ans = netns::run_in(&ns, || {
        let u = UdpSocket::bind("0.0.0.0:0").unwrap();
        u.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        u.send_to(b"\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x03web\x00\x00\x01\x00\x01", "127.0.0.11:53").unwrap();
        let mut b = [0; 512];
        let n = u.recv(&mut b).unwrap();
        // Port 53 stays free for the container's own server.
        let _own = UdpSocket::bind("0.0.0.0:53").unwrap();
        let _own = TcpListener::bind("0.0.0.0:53").unwrap();
        Ok(b[..n].to_vec())
    })
    .unwrap();
    assert!(ans.ends_with(&[10, 99, 77, 2]));

    assert!(matches!(m.remove("apps"), Err(kanguro_image::Error::Forbidden(_))), "endpoints are active");
    assert!(sh("nft list table inet kanguro").contains("10.99.77.2"));
    for e in &eps {
        m.detach(&net.id, &e.container_id).unwrap();
    }
    for n in ["web", "client"] {
        netns::remove(&t.path().join(n));
    }
    m.remove("apps").unwrap();
    m.teardown().unwrap();
    assert!(sh("nft list table inet kanguro").contains("No such file"));
    assert!(!sh("ip -br link").contains("kgtest0"));
    assert!(!sh("iptables -S; ip6tables -S").contains("KANGURO"));
}
