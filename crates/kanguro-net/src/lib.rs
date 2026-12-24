//! Networking for Kanguro: bridges and veth pairs over netlink, address
//! management, an nftables table of our own, port forwarding and the embedded
//! DNS server. All state lives in files, so the CLI works without a daemon.

pub mod dns;
pub mod firewall;
pub mod manager;
pub mod model;
pub mod netlink;
pub mod netns;
pub mod proxy;

pub use manager::{AttachOpts, CreateNetwork, NetManager};
pub use model::{Endpoint, Ipam, IpamConfig, Network, PortMapping, Proto};
