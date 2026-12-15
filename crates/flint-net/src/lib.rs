//! Userspace guest networking for flint: outbound TCP/UDP/DNS and host port
//! forwarding with no root and no helper daemons.
//!
//! ```text
//!   guest virtio-net  <-- raw ethernet frames -->  NetStack (this crate)  -->  host sockets
//!                     TX: UserNetBackend::write_frame      ARP / DHCP / DNS / ICMP
//!                     RX: mpsc channel -> inject_rx        TCP terminated by smoltcp
//! ```
//!
//! The stack is a NAT gateway, not a bridge: it answers ARP and DHCP for the
//! guest's virtual subnet, terminates TCP with smoltcp (so the guest sees a real,
//! correct TCP peer) and relays the byte stream to a host socket, NATs UDP flows,
//! forwards DNS to the host resolver, and answers pings.
//!
//! Nothing here needs elevated privileges: only ordinary host sockets and a
//! loopback `TcpListener` per port forward.
//!
//! ```no_run
//! use flint_net::{NetConfig, start};
//!
//! # fn main() -> std::io::Result<()> {
//! let cfg = NetConfig::new(
//!     [0x02, 0, 0, 0, 0, 1], // guest MAC (shown in virtio config space)
//!     [0x02, 0, 0, 0, 0, 2], // gateway MAC
//! );
//! // cfg.forwards.push(flint_net::PortForward::parse("8080:80").unwrap());
//! let (_net, _backend, _rx) = start(cfg)?;
//! # Ok(())
//! # }
//! ```

pub mod audit;
pub mod dhcp;
pub mod dns;
pub mod overlay;
pub mod policy;
pub mod resolver;
mod runner;
mod stack;
pub mod wire;

pub use audit::{AuditEntry, AuditLog};
pub use overlay::{
    NetConfigFile, NetMember, OverlayConfig, PeerDirectory, PeerDirectoryHandle, PeerTcpHello,
    UdpHeader,
};
pub use policy::{Cidr, Decision, Mode, Policy, PolicyHandle};
pub use runner::{UserNet, UserNetBackend, start};
pub use stack::{NetConfig, NetStack, NetStats, PortForward, StatsSnapshot};

/// A random locally-administered unicast MAC (`02:..`).
pub fn generate_mac() -> std::io::Result<[u8; 6]> {
    use std::io::Read;
    let mut b = [0u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[0] = (b[0] & 0xFE) | 0x02;
    Ok(b)
}
