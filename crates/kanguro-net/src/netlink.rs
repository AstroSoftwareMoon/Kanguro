//! Minimal synchronous rtnetlink client: only the operations containers need.

use kanguro_image::{Error, Result};
use netlink_packet_core::{NLM_F_ACK, NLM_F_CREATE, NLM_F_EXCL, NLM_F_REPLACE, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload};
use netlink_packet_route::address::{AddressAttribute, AddressHeaderFlags, AddressMessage};
use netlink_packet_route::link::{
    InfoBridgePort, InfoData, InfoKind, InfoPortData, InfoPortKind, InfoVeth, LinkAttribute, LinkFlags, LinkInfo, LinkMessage,
};
use netlink_packet_route::route::{RouteAddress, RouteAttribute, RouteHeader, RouteMessage, RouteProtocol, RouteScope, RouteType};
use netlink_packet_route::{AddressFamily, RouteNetlinkMessage};
use netlink_sys::{Socket, protocols::NETLINK_ROUTE};
use std::net::IpAddr;
use std::os::fd::RawFd;

pub struct Netlink {
    sock: Socket,
    seq: u32,
}

/// A netlink error keeps its errno so callers can treat EEXIST and friends.
#[derive(Debug)]
pub struct NlError(pub i32);
impl NlError {
    fn wrap(self, what: &str) -> Error {
        Error::Other(format!("{what}: {}", std::io::Error::from_raw_os_error(self.0)))
    }
}

impl Netlink {
    pub fn new() -> Result<Self> {
        let mut sock = Socket::new(NETLINK_ROUTE)?;
        sock.bind_auto()?;
        Ok(Self { sock, seq: 0 })
    }

    fn call(&mut self, msg: RouteNetlinkMessage, flags: u16) -> std::result::Result<Option<RouteNetlinkMessage>, NlError> {
        let io = |e: std::io::Error| NlError(e.raw_os_error().unwrap_or(libc::EIO));
        self.seq += 1;
        let mut req = NetlinkMessage::from(msg);
        req.header.flags = NLM_F_REQUEST | NLM_F_ACK | flags;
        req.header.sequence_number = self.seq;
        req.finalize();
        let mut buf = vec![0; req.buffer_len()];
        req.serialize(&mut buf);
        self.sock.send(&buf, 0).map_err(io)?;
        let mut answer = None;
        loop {
            let (data, _) = self.sock.recv_from_full().map_err(io)?;
            let mut off = 0;
            while off < data.len() {
                let m = NetlinkMessage::<RouteNetlinkMessage>::deserialize(&data[off..]).map_err(|_| NlError(libc::EPROTO))?;
                let len = m.header.length as usize;
                if m.header.sequence_number == self.seq {
                    match m.payload {
                        NetlinkPayload::Error(e) => {
                            return match e.code {
                                None => Ok(answer),
                                Some(c) => Err(NlError(-c.get())),
                            };
                        }
                        NetlinkPayload::Done(_) => return Ok(answer),
                        NetlinkPayload::InnerMessage(i) => answer = Some(i),
                        _ => {}
                    }
                }
                if len == 0 {
                    break;
                }
                off += len.next_multiple_of(4);
            }
        }
    }

    pub fn link_index(&mut self, name: &str) -> Result<Option<u32>> {
        let mut m = LinkMessage::default();
        m.attributes.push(LinkAttribute::IfName(name.into()));
        match self.call(RouteNetlinkMessage::GetLink(m), 0) {
            Ok(Some(RouteNetlinkMessage::NewLink(l))) => Ok(Some(l.header.index)),
            Ok(_) | Err(NlError(libc::ENODEV)) => Ok(None),
            Err(e) => Err(e.wrap(&format!("looking up interface {name}"))),
        }
    }
    fn need(&mut self, name: &str) -> Result<u32> {
        self.link_index(name)?.ok_or_else(|| Error::NotFound(format!("network interface {name} not found")))
    }

    /// Create the bridge if needed. Returns true when it was created.
    pub fn ensure_bridge(&mut self, name: &str, mtu: Option<u32>) -> Result<bool> {
        let mut m = LinkMessage::default();
        m.attributes.push(LinkAttribute::IfName(name.into()));
        m.attributes.push(LinkAttribute::LinkInfo(vec![LinkInfo::Kind(InfoKind::Bridge)]));
        if let Some(mtu) = mtu {
            m.attributes.push(LinkAttribute::Mtu(mtu));
        }
        match self.call(RouteNetlinkMessage::NewLink(m), NLM_F_CREATE | NLM_F_EXCL) {
            Ok(_) => Ok(true),
            Err(NlError(libc::EEXIST)) => Ok(false),
            Err(e) => Err(e.wrap(&format!("creating bridge {name}"))),
        }
    }

    /// veth pair: `host` stays here, `peer` is born inside `netns`.
    pub fn create_veth(&mut self, host: &str, peer: &str, netns: RawFd, mtu: Option<u32>, mac: Option<[u8; 6]>) -> Result<()> {
        let mut p = LinkMessage::default();
        p.attributes.push(LinkAttribute::IfName(peer.into()));
        p.attributes.push(LinkAttribute::NetNsFd(netns));
        if let Some(mac) = mac {
            p.attributes.push(LinkAttribute::Address(mac.to_vec()));
        }
        let mut m = LinkMessage::default();
        m.attributes.push(LinkAttribute::IfName(host.into()));
        if let Some(mtu) = mtu {
            p.attributes.push(LinkAttribute::Mtu(mtu));
            m.attributes.push(LinkAttribute::Mtu(mtu));
        }
        m.attributes.push(LinkAttribute::LinkInfo(vec![LinkInfo::Kind(InfoKind::Veth), LinkInfo::Data(InfoData::Veth(InfoVeth::Peer(p)))]));
        self.call(RouteNetlinkMessage::NewLink(m), NLM_F_CREATE | NLM_F_EXCL).map(|_| ()).map_err(|e| e.wrap("creating veth pair"))
    }

    /// Put `port` on `bridge`. Isolated ports cannot talk to each other.
    pub fn enslave(&mut self, port: &str, bridge: &str, isolated: bool) -> Result<()> {
        let br = self.need(bridge)?;
        let mut m = LinkMessage::default();
        m.header.index = self.need(port)?;
        m.attributes.push(LinkAttribute::Controller(br));
        self.call(RouteNetlinkMessage::SetLink(m), 0).map_err(|e| e.wrap(&format!("adding {port} to {bridge}")))?;
        if isolated {
            let mut m = LinkMessage::default();
            m.header.index = self.need(port)?;
            m.attributes.push(LinkAttribute::LinkInfo(vec![
                LinkInfo::PortKind(InfoPortKind::Bridge),
                LinkInfo::PortData(InfoPortData::BridgePort(vec![InfoBridgePort::Isolated(true)])),
            ]));
            self.call(RouteNetlinkMessage::NewLink(m), 0).map_err(|e| e.wrap("isolating bridge port"))?;
        }
        Ok(())
    }

    pub fn set_up(&mut self, name: &str) -> Result<()> {
        let mut m = LinkMessage::default();
        m.header.index = self.need(name)?;
        m.header.flags = LinkFlags::Up;
        m.header.change_mask = LinkFlags::Up;
        self.call(RouteNetlinkMessage::SetLink(m), 0).map(|_| ()).map_err(|e| e.wrap(&format!("bringing up {name}")))
    }

    pub fn delete(&mut self, name: &str) -> Result<()> {
        let mut m = LinkMessage::default();
        match self.link_index(name)? {
            Some(i) => m.header.index = i,
            None => return Ok(()),
        }
        match self.call(RouteNetlinkMessage::DelLink(m), 0) {
            Ok(_) | Err(NlError(libc::ENODEV)) => Ok(()),
            Err(e) => Err(e.wrap(&format!("deleting {name}"))),
        }
    }

    pub fn add_addr(&mut self, name: &str, ip: IpAddr, prefix: u8) -> Result<()> {
        let mut m = AddressMessage::default();
        m.header.index = self.need(name)?;
        m.header.prefix_len = prefix;
        m.header.family = if ip.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
        m.attributes.push(AddressAttribute::Local(ip));
        m.attributes.push(AddressAttribute::Address(ip));
        match ip {
            IpAddr::V4(v4) if prefix < 31 => {
                let bc = u32::from(v4) | (u32::MAX >> prefix);
                m.attributes.push(AddressAttribute::Broadcast(bc.into()));
            }
            // Addresses are ours alone: skip duplicate detection so they work at once.
            IpAddr::V6(_) => m.header.flags = AddressHeaderFlags::Nodad,
            _ => {}
        }
        match self.call(RouteNetlinkMessage::NewAddress(m), NLM_F_CREATE | NLM_F_EXCL) {
            Ok(_) | Err(NlError(libc::EEXIST)) => Ok(()),
            Err(e) => Err(e.wrap(&format!("adding address {ip}/{prefix} to {name}"))),
        }
    }

    pub fn add_default_route(&mut self, via: IpAddr, dev: &str) -> Result<()> {
        let mut m = RouteMessage::default();
        m.header = RouteHeader {
            address_family: if via.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 },
            table: RouteHeader::RT_TABLE_MAIN,
            protocol: RouteProtocol::Static,
            scope: RouteScope::Universe,
            kind: RouteType::Unicast,
            ..Default::default()
        };
        m.attributes.push(RouteAttribute::Gateway(match via {
            IpAddr::V4(a) => RouteAddress::Inet(a),
            IpAddr::V6(a) => RouteAddress::Inet6(a),
        }));
        m.attributes.push(RouteAttribute::Oif(self.need(dev)?));
        self.call(RouteNetlinkMessage::NewRoute(m), NLM_F_CREATE | NLM_F_REPLACE)
            .map(|_| ())
            .map_err(|e| e.wrap(&format!("adding default route via {via}")))
    }
}
