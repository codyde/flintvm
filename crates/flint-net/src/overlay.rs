//! Named-network overlay: per-network overlay IPs (10.89.N.x) and the peer
//! directory shared between flintvmd and each VM's userspace stack.
//!
//! Each VM keeps its private slirp-compatible guest address (10.0.2.15/24). Its
//! membership in a named network is a gateway-side mapping: DNS answers for
//! peers return 10.89.N.x, and flint-net maps that overlay destination onto a
//! direct unix-socket connection to the peer VMM's stack. Nothing is bridged at
//! L2 and no guest interface address changes, so restored forks need no guest
//! reconfiguration.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// First two octets of every named-network overlay address (10.89.N.x).
pub const OVERLAY_FIRST: u8 = 10;
pub const OVERLAY_SECOND: u8 = 89;
/// Prefix length of each network's overlay subnet.
pub const OVERLAY_PREFIX: u8 = 24;

/// True for any address in the 10.89.0.0/16 overlay space, whether or not this
/// VM's network owns it. Used to keep different networks (and network-less VMs)
/// from probing each other by raw IP.
pub fn is_overlay_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == OVERLAY_FIRST && o[1] == OVERLAY_SECOND
}

/// The subnet octet N in 10.89.N.0/24 for an overlay address.
pub fn subnet_octet(ip: Ipv4Addr) -> Option<u8> {
    let o = ip.octets();
    (o[0] == OVERLAY_FIRST && o[1] == OVERLAY_SECOND).then_some(o[2])
}

pub fn network_subnet(octet: u8) -> String {
    format!("{OVERLAY_FIRST}.{OVERLAY_SECOND}.{octet}.0/{OVERLAY_PREFIX}")
}

pub fn overlay_ip(octet: u8, host: u8) -> Ipv4Addr {
    Ipv4Addr::new(OVERLAY_FIRST, OVERLAY_SECOND, octet, host)
}

/// One running member of a named network, as published to peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetMember {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub ip: String,
    /// Unix socket the member's VMM listens on for peer TCP connections.
    pub peer_sock: String,
    /// Unix datagram socket the member's VMM uses for peer UDP datagrams.
    pub udp_sock: String,
}

impl NetMember {
    pub fn ip_addr(&self) -> Option<Ipv4Addr> {
        self.ip.parse().ok()
    }
}

/// The JSON file flintvmd writes to `vm_dir/net.json` and passes to flintvm-vmm via
/// `--net-config`. flintvmd later pushes directory updates over the control
/// socket as peers start and stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetConfigFile {
    pub network: String,
    /// This VM's own name (the network directory key).
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub ip: String,
    #[serde(default = "default_prefix")]
    pub prefix_len: u8,
    pub peer_sock: String,
    pub udp_sock: String,
    /// Other running members at start time (the self entry is ignored).
    #[serde(default)]
    pub members: Vec<NetMember>,
}

fn default_prefix() -> u8 {
    OVERLAY_PREFIX
}

/// Peer lookup table, updated live from flintvmd control pushes.
#[derive(Debug, Clone)]
pub struct PeerDirectory {
    self_ip: Ipv4Addr,
    by_name: HashMap<String, Ipv4Addr>,
    by_ip: HashMap<Ipv4Addr, NetMember>,
}

impl Default for PeerDirectory {
    fn default() -> Self {
        Self {
            self_ip: Ipv4Addr::UNSPECIFIED,
            by_name: HashMap::new(),
            by_ip: HashMap::new(),
        }
    }
}

impl PeerDirectory {
    pub fn from_members(members: &[NetMember], self_ip: Ipv4Addr) -> Self {
        let mut d = Self {
            self_ip,
            ..Default::default()
        };
        d.replace(members);
        d
    }

    pub fn replace(&mut self, members: &[NetMember]) {
        self.by_name.clear();
        self.by_ip.clear();
        for m in members {
            let Some(ip) = m.ip_addr() else { continue };
            if ip == self.self_ip || !is_overlay_ip(ip) {
                continue;
            }
            self.by_ip.entry(ip).or_insert_with(|| m.clone());
            let name = m.name.to_ascii_lowercase();
            if !name.is_empty() {
                self.by_name.insert(name, ip);
            }
            for alias in &m.aliases {
                let a = alias.to_ascii_lowercase();
                if !a.is_empty() {
                    self.by_name.insert(a, ip);
                }
            }
        }
    }

    /// Resolve a single-label name or alias to its overlay address.
    pub fn lookup_name(&self, name: &str) -> Option<Ipv4Addr> {
        let key = name.trim_end_matches('.').to_ascii_lowercase();
        self.by_name
            .get(&key)
            .copied()
            .filter(|ip| *ip != self.self_ip)
    }

    pub fn lookup_ip(&self, ip: Ipv4Addr) -> Option<&NetMember> {
        self.by_ip.get(&ip)
    }

    pub fn is_peer_ip(&self, ip: Ipv4Addr) -> bool {
        self.by_ip.contains_key(&ip)
    }

    pub fn len(&self) -> usize {
        self.by_ip.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_ip.is_empty()
    }
}

pub type PeerDirectoryHandle = Arc<Mutex<PeerDirectory>>;

/// Runtime overlay configuration attached to a [`crate::NetConfig`].
#[derive(Clone)]
pub struct OverlayConfig {
    pub network: String,
    pub self_ip: Ipv4Addr,
    pub prefix_len: u8,
    /// Lowercased own VM name plus aliases. A VM resolving its own name gets
    /// 127.0.0.1 so it talks to itself directly.
    pub self_names: Vec<String>,
    pub peer_sock: PathBuf,
    pub udp_sock: PathBuf,
    pub directory: PeerDirectoryHandle,
}

impl std::fmt::Debug for OverlayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayConfig")
            .field("network", &self.network)
            .field("self_ip", &self.self_ip)
            .field("peer_sock", &self.peer_sock)
            .field("udp_sock", &self.udp_sock)
            .finish()
    }
}

impl OverlayConfig {
    pub fn from_file(cfg: &NetConfigFile) -> Result<Self, String> {
        let self_ip: Ipv4Addr = cfg
            .ip
            .parse()
            .map_err(|e| format!("net-config: bad ip {:?}: {e}", cfg.ip))?;
        if !is_overlay_ip(self_ip) {
            return Err(format!(
                "net-config: overlay ip {self_ip} is outside 10.89.0.0/16"
            ));
        }
        let prefix_len = if cfg.prefix_len == 0 {
            OVERLAY_PREFIX
        } else {
            cfg.prefix_len
        };
        let directory = Arc::new(Mutex::new(PeerDirectory::from_members(
            &cfg.members,
            self_ip,
        )));
        let mut self_names: Vec<String> = std::iter::once(&cfg.name)
            .chain(cfg.aliases.iter())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        self_names.sort();
        self_names.dedup();
        Ok(Self {
            network: cfg.network.clone(),
            self_ip,
            prefix_len,
            self_names,
            peer_sock: PathBuf::from(&cfg.peer_sock),
            udp_sock: PathBuf::from(&cfg.udp_sock),
            directory,
        })
    }

    pub fn is_self_name(&self, name: &str) -> bool {
        let key = name.trim_end_matches('.').to_ascii_lowercase();
        self.self_names.iter().any(|n| n == &key)
    }
}

// ---------------------------------------------------------------------------
// Peer wire formats
// ---------------------------------------------------------------------------

/// UDP datagram header: magic "FLNU" + src ip + dst ip + src port + dst port,
/// all big-endian. The payload follows immediately.
pub const UDP_MAGIC: [u8; 4] = *b"FLNU";
pub const UDP_HEADER_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpHeader {
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
}

impl UdpHeader {
    pub fn encode(&self) -> [u8; UDP_HEADER_LEN] {
        let mut out = [0u8; UDP_HEADER_LEN];
        out[0..4].copy_from_slice(&UDP_MAGIC);
        out[4..8].copy_from_slice(&self.src_ip.octets());
        out[8..12].copy_from_slice(&self.dst_ip.octets());
        out[12..14].copy_from_slice(&self.src_port.to_be_bytes());
        out[14..16].copy_from_slice(&self.dst_port.to_be_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < UDP_HEADER_LEN || buf[0..4] != UDP_MAGIC {
            return None;
        }
        let src_ip = Ipv4Addr::new(buf[4], buf[5], buf[6], buf[7]);
        let dst_ip = Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]);
        let src_port = u16::from_be_bytes([buf[12], buf[13]]);
        let dst_port = u16::from_be_bytes([buf[14], buf[15]]);
        Some(Self {
            src_ip,
            dst_ip,
            src_port,
            dst_port,
        })
    }
}

/// TCP peer handshake, sent as one JSON line from the source VMM to the target
/// VMM's `peer.sock`, answered with `{"ok":true}\n`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerTcpHello {
    pub src_ip: String,
    pub src_port: u16,
    pub dst_ip: String,
    pub dst_port: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, aliases: &[&str], host: u8) -> NetMember {
        NetMember {
            name: name.into(),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            ip: overlay_ip(7, host).to_string(),
            peer_sock: format!("/tmp/{name}.peer"),
            udp_sock: format!("/tmp/{name}.udp"),
        }
    }

    #[test]
    fn overlay_addresses_are_scoped_to_10_89() {
        assert!(is_overlay_ip("10.89.2.3".parse().unwrap()));
        assert!(!is_overlay_ip("10.0.2.15".parse().unwrap()));
        assert_eq!(subnet_octet("10.89.2.3".parse().unwrap()), Some(2));
        assert_eq!(network_subnet(2), "10.89.2.0/24");
    }

    #[test]
    fn directory_resolves_names_and_aliases_but_not_self() {
        let members = vec![
            member("db", &["postgres", "database"], 2),
            member("client", &[], 3),
        ];
        let dir = PeerDirectory::from_members(&members, overlay_ip(7, 3));
        assert_eq!(dir.lookup_name("db"), Some(overlay_ip(7, 2)));
        assert_eq!(dir.lookup_name("POSTGRES."), Some(overlay_ip(7, 2)));
        assert_eq!(dir.lookup_name("client"), None, "self is not a peer");
        assert!(dir.is_peer_ip(overlay_ip(7, 2)));
        assert!(!dir.is_peer_ip(overlay_ip(7, 3)));
        assert_eq!(dir.len(), 1);
    }

    #[test]
    fn config_file_builds_overlay_and_self_names() {
        let cfg = NetConfigFile {
            network: "app".into(),
            name: "db".into(),
            aliases: vec!["database".into()],
            ip: "10.89.1.2".into(),
            prefix_len: 24,
            peer_sock: "/tmp/db.peer".into(),
            udp_sock: "/tmp/db.udp".into(),
            members: vec![member("web", &[], 3)],
        };
        let ov = OverlayConfig::from_file(&cfg).unwrap();
        assert!(ov.is_self_name("db"));
        assert!(ov.is_self_name("Database"));
        assert!(!ov.is_self_name("web"));
        assert!(ov.directory.lock().unwrap().is_peer_ip(overlay_ip(7, 3)));
        let bad = NetConfigFile {
            ip: "10.89.256.1".into(),
            ..cfg
        };
        assert!(OverlayConfig::from_file(&bad).is_err());
    }

    #[test]
    fn udp_header_round_trips() {
        let h = UdpHeader {
            src_ip: overlay_ip(1, 2),
            dst_ip: overlay_ip(1, 3),
            src_port: 5353,
            dst_port: 53,
        };
        let enc = h.encode();
        assert_eq!(UdpHeader::decode(&enc), Some(h));
        assert!(UdpHeader::decode(&enc[..15]).is_none());
        let mut bad = enc;
        bad[0] = b'X';
        assert!(UdpHeader::decode(&bad).is_none());
    }
}
