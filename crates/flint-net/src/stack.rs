//! The userspace gateway: an Ethernet endpoint for the guest that terminates its
//! TCP connections (smoltcp) and NATs its UDP datagrams onto real host sockets.
//!
//! Design (the slirp / gvisor-tap-vsock model):
//!
//! * The guest is statically configured (or DHCPs) as `10.0.2.15/24`, gateway
//!   `10.0.2.2`, DNS `10.0.2.3`.
//! * smoltcp runs in AnyIP mode: a route to `0.0.0.0/0` via `10.0.2.2` (ourselves)
//!   makes it accept *any* unicast destination, so a listening socket bound to an
//!   unspecified address accepts TCP connections to any real server on that port.
//!   The socket's 4-tuple then carries the real destination, and replies are
//!   emitted with that address as the source - no packet rewriting, so no
//!   checksum fixups and no per-destination address bookkeeping.
//! * For each accepted connection a host `TcpStream` is opened to the real
//!   destination (`10.0.2.2` maps to host loopback, `10.0.2.3:53` to the host
//!   resolver) and bytes are relayed both ways.
//! * UDP is NATed per `(guest port, destination)` flow with a host `UdpSocket`;
//!   DNS is a flow to the host resolver with retries across resolvers.
//! * Port forwards (`-p 8080:80`) are host listeners that open a connection from
//!   the gateway address to the guest.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config as IfaceConfig, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as NetInstant;
use smoltcp::wire::{
    EthernetAddress, EthernetProtocol, HardwareAddress, IpAddress, IpCidr, IpEndpoint,
    IpListenEndpoint, IpProtocol, Ipv4Address, Ipv4Repr, TcpPacket, UdpPacket, UdpRepr,
};

use crate::dns;
use crate::policy::{Mode, Policy, PolicyHandle};
use crate::{dhcp, wire};

/// Per-direction TCP buffer per connection (window is capped at 64 KiB by TCP).
const TCP_BUF: usize = 64 * 1024;
/// Stop pulling from a guest socket when this much is waiting for the host.
const MAX_BACKLOG: usize = 512 * 1024;
/// Concurrent guest TCP connections (SYNs beyond this are dropped).
pub const MAX_CONNS: usize = 256;
/// Concurrent UDP flows.
const MAX_FLOWS: usize = 256;
/// Idle TCP connection lifetime before we abort it.
const IDLE_CONN: Duration = Duration::from_secs(600);
/// Idle UDP flow lifetime.
const IDLE_FLOW: Duration = Duration::from_secs(120);
/// Unused listener sockets are recycled after this long.
const IDLE_LISTENER: Duration = Duration::from_secs(120);
/// Spare listeners per destination port, so a burst of SYNs (a browser opening
/// six connections at once) is not serialized by the guest's SYN retransmit timer.
const LISTENERS_PER_PORT: usize = 4;
/// Cap on total listener sockets (each costs 128 KiB of buffers).
const MAX_LISTENER_SOCKETS: usize = 64;
/// Host connect timeout for a guest TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// DNS retry interval per resolver.
const DNS_RETRY: Duration = Duration::from_millis(700);
/// Cap on frames we queue toward the guest; TCP retransmits and ARP recover.
const TX_QUEUE_MAX: usize = 4096;

fn v4(a: Ipv4Addr) -> Ipv4Address {
    Ipv4Address::from_octets(a.octets())
}

fn std4(a: Ipv4Address) -> Ipv4Addr {
    Ipv4Addr::from(a.octets())
}

/// One host port forward: `host_port` on `bind` -> `guest_port` in the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub bind: Ipv4Addr,
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForward {
    /// Parse `8080:80` or `127.0.0.1:8080:80`. Host ports bind to loopback by default.
    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split(':').collect();
        let (bind, host, guest) = match parts.as_slice() {
            [h, g] => (Ipv4Addr::LOCALHOST, *h, *g),
            [b, h, g] => (
                b.parse::<Ipv4Addr>()
                    .map_err(|e| format!("port forward {s:?}: bad bind address: {e}"))?,
                *h,
                *g,
            ),
            _ => {
                return Err(format!(
                    "port forward {s:?}: expected HOST:GUEST or ADDR:HOST:GUEST"
                ));
            }
        };
        let host_port = parse_port(host, s)?;
        let guest_port = parse_port(guest, s)?;
        Ok(Self {
            bind,
            host_port,
            guest_port,
        })
    }
}

fn parse_port(s: &str, spec: &str) -> Result<u16, String> {
    s.parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("port forward {spec:?}: bad port {s:?}"))
}

/// Everything the gateway needs. IPs are the guest-visible ones.
#[derive(Clone, Debug)]
pub struct NetConfig {
    pub guest_mac: [u8; 6],
    pub host_mac: [u8; 6],
    pub guest_ip: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway_ip: Ipv4Addr,
    pub dns_ip: Ipv4Addr,
    /// Real resolver as seen from the host (default: discovered at startup, port 53).
    pub dns_server: Option<SocketAddrV4>,
    pub forwards: Vec<PortForward>,
    /// Answer DHCP DISCOVER/REQUEST (stock images that do not read the cmdline).
    pub dhcp: bool,
    /// Egress policy. Defaults to `full`, which is the pre-policy behaviour plus
    /// the default LAN/metadata block (see `policy.rs`).
    pub policy: Policy,
    /// Emit one JSON `{"event":"net.denied",...}` line to stderr per denial, so
    /// flintd can forward it on its event stream.
    pub emit_denial_events: bool,
}

impl NetConfig {
    /// slirp-compatible defaults: guest 10.0.2.15/24, gateway 10.0.2.2, DNS 10.0.2.3.
    pub fn new(guest_mac: [u8; 6], host_mac: [u8; 6]) -> Self {
        Self {
            guest_mac,
            host_mac,
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            prefix_len: 24,
            gateway_ip: Ipv4Addr::new(10, 0, 2, 2),
            dns_ip: Ipv4Addr::new(10, 0, 2, 3),
            dns_server: None,
            forwards: Vec::new(),
            dhcp: true,
            policy: Policy::full(),
            emit_denial_events: false,
        }
    }
}

/// Counters, readable from another thread.
#[derive(Default, Debug)]
pub struct NetStats {
    pub rx_frames: AtomicU64,
    pub tx_frames: AtomicU64,
    pub tcp_rx_bytes: AtomicU64,
    pub tcp_tx_bytes: AtomicU64,
    pub udp_rx_bytes: AtomicU64,
    pub udp_tx_bytes: AtomicU64,
    pub tcp_conns_total: AtomicU64,
    pub udp_flows_total: AtomicU64,
    pub dns_queries: AtomicU64,
    pub dropped_frames: AtomicU64,
    pub host_connect_errors: AtomicU64,
    pub open_conns: AtomicU64,
    pub open_flows: AtomicU64,
    pub tcp_denied: AtomicU64,
    pub udp_denied: AtomicU64,
    pub dns_denied: AtomicU64,
    pub icmp_denied: AtomicU64,
}

/// A frozen copy for logging / `--json`.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub rx_frames: u64,
    pub tx_frames: u64,
    pub tcp_rx_bytes: u64,
    pub tcp_tx_bytes: u64,
    pub udp_rx_bytes: u64,
    pub udp_tx_bytes: u64,
    pub tcp_conns_total: u64,
    pub udp_flows_total: u64,
    pub dns_queries: u64,
    pub dropped_frames: u64,
    pub host_connect_errors: u64,
    pub open_conns: usize,
    pub open_flows: usize,
    pub tcp_denied: u64,
    pub udp_denied: u64,
    pub dns_denied: u64,
    pub icmp_denied: u64,
}

impl NetStats {
    pub fn snapshot(&self) -> StatsSnapshot {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        StatsSnapshot {
            rx_frames: g(&self.rx_frames),
            tx_frames: g(&self.tx_frames),
            tcp_rx_bytes: g(&self.tcp_rx_bytes),
            tcp_tx_bytes: g(&self.tcp_tx_bytes),
            udp_rx_bytes: g(&self.udp_rx_bytes),
            udp_tx_bytes: g(&self.udp_tx_bytes),
            tcp_conns_total: g(&self.tcp_conns_total),
            udp_flows_total: g(&self.udp_flows_total),
            dns_queries: g(&self.dns_queries),
            dropped_frames: g(&self.dropped_frames),
            host_connect_errors: g(&self.host_connect_errors),
            open_conns: g(&self.open_conns) as usize,
            open_flows: g(&self.open_flows) as usize,
            tcp_denied: g(&self.tcp_denied),
            udp_denied: g(&self.udp_denied),
            dns_denied: g(&self.dns_denied),
            icmp_denied: g(&self.icmp_denied),
        }
    }
}

/// Frame device: the guest's frames in, the gateway's frames out.
struct FrameDev {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

impl Device for FrameDev {
    type RxToken<'a> = RxTok;
    type TxToken<'a> = TxTok<'a>;

    fn receive(&mut self, _ts: NetInstant) -> Option<(RxTok, TxTok<'_>)> {
        let frame = self.rx.pop_front()?;
        Some((RxTok(frame), TxTok(&mut self.tx)))
    }

    fn transmit(&mut self, _ts: NetInstant) -> Option<TxTok<'_>> {
        Some(TxTok(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        // Ethernet frame size excluding FCS; IP MTU below is 1500.
        caps.max_transmission_unit = 1514;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

struct RxTok(Vec<u8>);
impl RxToken for RxTok {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct TxTok<'a>(&'a mut Vec<Vec<u8>>);
impl TxToken for TxTok<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
        let out = f(&mut buf);
        if self.0.len() < TX_QUEUE_MAX {
            self.0.push(buf);
        }
        out
    }
}

struct ListenerSlot {
    handle: SocketHandle,
    created: Instant,
}

struct Forward {
    listener: TcpListener,
    spec: PortForward,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the host connect helper.
    Connecting,
    /// Both sides are live.
    Open,
}

struct Conn {
    id: u64,
    handle: SocketHandle,
    /// Guest side of the connection (its IP and source port).
    guest: SocketAddrV4,
    /// What the guest believes it is talking to.
    virt: SocketAddrV4,
    /// Where we actually connect on the host.
    real: SocketAddrV4,
    phase: Phase,
    host: Option<TcpStream>,
    /// Guest bytes not yet accepted by the host socket.
    out: Vec<u8>,
    /// Host bytes read but not yet queued in the guest socket.
    back: Vec<u8>,
    host_write_shutdown: bool,
    guest_fin_sent: bool,
    last: Instant,
    /// Audit-log entry for this connection (updated with byte counters).
    audit_seq: Option<u64>,
    bytes_tx: u64,
    bytes_rx: u64,
}

struct DnsRetry {
    query: Vec<u8>,
    next: usize,
    deadline: Instant,
}

struct UdpFlow {
    host: UdpSocket,
    guest: SocketAddrV4,
    virt: SocketAddrV4,
    real: SocketAddrV4,
    last: Instant,
    dns: Option<DnsRetry>,
    /// The queried name for a DNS flow (used to grant the answer IPs).
    dns_name: Option<String>,
    audit_seq: Option<u64>,
    bytes_tx: u64,
    bytes_rx: u64,
}

type ConnectDone = (u64, io::Result<TcpStream>);

/// The stack. One instance per VM; driven by [`crate::runner`] (or directly in tests).
pub struct NetStack {
    cfg: NetConfig,
    iface: Interface,
    dev: FrameDev,
    sockets: SocketSet<'static>,
    conns: Vec<Conn>,
    flows: Vec<UdpFlow>,
    listeners: HashMap<u16, Vec<ListenerSlot>>,
    forwards: Vec<Forward>,
    resolvers: Vec<SocketAddrV4>,
    rxq: Arc<Mutex<VecDeque<Vec<u8>>>>,
    wake_rd: RawFd,
    wake_wr: RawFd,
    connect_tx: Sender<ConnectDone>,
    connect_rx: Receiver<ConnectDone>,
    stats: Arc<NetStats>,
    next_conn_id: u64,
    next_sport: u16,
    t0: Instant,
    policy: PolicyHandle,
    policy_gen: u64,
    /// Aborted listener sockets waiting to be removed once smoltcp has emitted
    /// their RST (denied connections); removed in `reap`.
    retired: Vec<SocketHandle>,
    last_report: Option<Instant>,
    /// The guest's MAC as last seen on the wire. Normally the configured one, but
    /// after a snapshot restore the device state (and MAC) resume while this stack
    /// is new, so replies must follow the frames rather than the config.
    learned_guest_mac: Option<[u8; 6]>,
    /// When to (re)broadcast gratuitous ARP for our addresses. A restored guest
    /// may hold a stale gateway MAC from before the snapshot; a few announcements
    /// after startup (spanning the link bounce) repair it.
    announce_at: Vec<Instant>,
}

impl NetStack {
    pub fn new(cfg: NetConfig, stats: Arc<NetStats>) -> io::Result<Self> {
        let rxq = Arc::new(Mutex::new(VecDeque::new()));
        let (wake_rd, wake_wr) = pipe()?;

        let mut device = FrameDev {
            rx: VecDeque::new(),
            tx: Vec::new(),
        };
        let mut iface_cfg =
            IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(cfg.host_mac)));
        iface_cfg.random_seed = random_seed();
        let mut iface = Interface::new(iface_cfg, &mut device, NetInstant::from_micros(0));

        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(
                    IpAddress::Ipv4(v4(cfg.gateway_ip)),
                    cfg.prefix_len,
                ))
                .expect("gateway address fits");
            addrs
                .push(IpCidr::new(IpAddress::Ipv4(v4(cfg.dns_ip)), 32))
                .expect("dns address fits");
        });
        // AnyIP: accept every unicast destination that routes via one of our own
        // addresses. The default route points at ourselves, i.e. the whole IPv4
        // internet is "on-link" to this interface.
        iface
            .routes_mut()
            .add_default_ipv4_route(v4(cfg.gateway_ip))
            .map_err(|e| io::Error::other(format!("route table: {e}")))?;
        iface.set_any_ip(true);

        let mut forwards = Vec::new();
        for spec in &cfg.forwards {
            let addr = SocketAddrV4::new(spec.bind, spec.host_port);
            let listener = TcpListener::bind(SocketAddr::V4(addr))
                .map_err(|e| io::Error::other(format!("port forward {}: {e}", spec.host_port)))?;
            listener.set_nonblocking(true)?;
            forwards.push(Forward {
                listener,
                spec: spec.clone(),
            });
        }

        // Resolver: explicit, or discovered from the host (port 53).
        let resolvers = match cfg.dns_server {
            Some(r) => vec![r],
            None => crate::resolver::host_resolvers()
                .into_iter()
                .map(|ip| SocketAddrV4::new(ip, 53))
                .collect(),
        };

        let (connect_tx, connect_rx) = mpsc::channel();
        let policy = PolicyHandle::new(cfg.policy.clone(), cfg.gateway_ip, cfg.prefix_len);
        let policy_gen = policy.generation();
        Ok(Self {
            cfg,
            iface,
            dev: device,
            sockets: SocketSet::new(Vec::new()),
            conns: Vec::new(),
            flows: Vec::new(),
            listeners: HashMap::new(),
            forwards,
            resolvers,
            rxq,
            wake_rd,
            wake_wr,
            connect_tx,
            connect_rx,
            stats,
            next_conn_id: 1,
            next_sport: 40_000,
            t0: Instant::now(),
            policy,
            policy_gen,
            retired: Vec::new(),
            last_report: None,
            learned_guest_mac: None,
            announce_at: [0u64, 300, 1000, 2000, 3500]
                .into_iter()
                .map(|ms| Instant::now() + Duration::from_millis(ms))
                .collect(),
        })
    }

    pub fn cfg(&self) -> &NetConfig {
        &self.cfg
    }

    /// Shared egress policy + audit log (clone into the VMM control handler).
    pub fn policy(&self) -> PolicyHandle {
        self.policy.clone()
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Append an audit entry; emit a `net.denied` event for denials when the
    /// config asks for it (flintd forwards those to its event stream).
    fn audit(
        &mut self,
        action: &str,
        proto: &str,
        ip: Ipv4Addr,
        port: u16,
        domain: Option<&str>,
        reason: &str,
    ) -> u64 {
        let seq = self
            .policy
            .audit_push(action, proto, &ip.to_string(), port, domain, reason);
        if action == "deny" && self.cfg.emit_denial_events {
            let dom = match domain {
                Some(d) => format!("\"{d}\""),
                None => "null".to_string(),
            };
            eprintln!(
                "{{\"event\":\"net.denied\",\"proto\":\"{proto}\",\"ip\":\"{ip}\",\"port\":{port},\"domain\":{dom},\"reason\":\"{reason}\"}}"
            );
        }
        seq
    }

    fn deny(
        &mut self,
        proto: &str,
        ip: Ipv4Address,
        port: u16,
        domain: Option<&str>,
        reason: &str,
    ) -> u64 {
        self.audit("deny", proto, std4(ip), port, domain, reason)
    }

    /// The resolvers DNS is forwarded to (empty if none were found).
    pub fn resolvers(&self) -> &[SocketAddrV4] {
        &self.resolvers
    }

    /// Shared queue the virtio-net TX path pushes guest frames into.
    pub fn rx_queue(&self) -> Arc<Mutex<VecDeque<Vec<u8>>>> {
        self.rxq.clone()
    }

    /// Write end of the wakeup pipe (shared with connect helpers / the backend).
    pub fn wake_fd(&self) -> RawFd {
        self.wake_wr
    }

    pub fn stats(&self) -> &Arc<NetStats> {
        &self.stats
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    fn now(&self) -> NetInstant {
        NetInstant::from_micros(self.t0.elapsed().as_micros() as i64)
    }

    /// One guest frame arrives (called from the virtio-net TX path).
    pub fn on_guest_frame(&mut self, frame: &[u8]) {
        let Some(eth) = wire::parse_ethernet(frame) else {
            self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.stats.rx_frames.fetch_add(1, Ordering::Relaxed);
        // The guest only ever talks to us; ignore anything else.
        if eth.dst != self.cfg.host_mac && eth.dst != [0xff; 6] {
            return;
        }
        match eth.ethertype {
            EthernetProtocol::Arp => {
                // smoltcp answers ARP for every address we own.
                self.dev.rx.push_back(frame.to_vec());
            }
            EthernetProtocol::Ipv4 => self.on_ipv4(frame, eth.payload, eth.src),
            _ => {}
        }
    }

    fn on_ipv4(&mut self, frame: &[u8], payload: &[u8], guest_mac: [u8; 6]) {
        self.learned_guest_mac = Some(guest_mac);
        let Some((ip, l4)) = wire::parse_ipv4(payload) else {
            self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match ip.next_header {
            IpProtocol::Tcp => {
                // A SYN to a port we have no listener for needs one before smoltcp
                // sees the packet; anything else is handled by existing sockets.
                if let Ok(pkt) = TcpPacket::new_checked(l4)
                    && pkt.syn()
                    && !pkt.ack()
                {
                    self.ensure_listeners(pkt.dst_port());
                }
                self.dev.rx.push_back(frame.to_vec());
            }
            IpProtocol::Udp => self.on_udp(&ip, l4, guest_mac),
            IpProtocol::Icmp => {
                let now = self.now_ms();
                if !self.policy.check_ip_port(std4(ip.dst_addr), 0, now).allow {
                    self.stats.icmp_denied.fetch_add(1, Ordering::Relaxed);
                    let reason = self.policy.check_ip_port(std4(ip.dst_addr), 0, now).reason;
                    self.deny("icmp", ip.dst_addr, 0, None, reason);
                    return;
                }
                if let Some(reply) = wire::icmp_echo_reply_frame(
                    self.cfg.host_mac,
                    guest_mac,
                    ip.src_addr,
                    ip.dst_addr,
                    l4,
                ) {
                    self.tx_frame(reply);
                }
            }
            _ => {}
        }
    }

    fn on_udp(&mut self, ip: &Ipv4Repr, l4: &[u8], guest_mac: [u8; 6]) {
        let Ok(pkt) = UdpPacket::new_checked(l4) else {
            return;
        };
        let parsed = UdpRepr::parse(
            &pkt,
            &IpAddress::Ipv4(ip.src_addr),
            &IpAddress::Ipv4(ip.dst_addr),
            &ChecksumCapabilities::default(),
        );
        if parsed.is_err() {
            log::debug!("udp: bad checksum from {}", ip.src_addr);
            self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let src_port = pkt.src_port();
        let dst_port = pkt.dst_port();
        let body = pkt.payload().to_vec();

        // DHCP: answer broadcast DISCOVER/REQUEST ourselves, never NAT it.
        if dst_port == dhcp::SERVER_PORT && self.cfg.dhcp {
            if let Some(reply) = dhcp::reply(
                &body,
                dhcp::Lease {
                    client_ip: self.cfg.guest_ip,
                    prefix_len: self.cfg.prefix_len,
                    gateway: self.cfg.gateway_ip,
                    dns: self.cfg.dns_ip,
                    lease_secs: 86_400,
                },
            ) {
                let frame = wire::udp_frame(
                    self.cfg.host_mac,
                    guest_mac,
                    self.cfg.gateway_ip,
                    dhcp::SERVER_PORT,
                    std4(ip.src_addr),
                    dhcp::CLIENT_PORT,
                    &reply,
                );
                self.tx_frame(frame);
            }
            return;
        }

        let guest = SocketAddrV4::new(std4(ip.src_addr), src_port);
        let virt = SocketAddrV4::new(std4(ip.dst_addr), dst_port);

        // DNS to the gateway's DNS alias is filtered by name, not by IP.
        if virt.ip() == &self.cfg.dns_ip && virt.port() == 53 {
            self.on_dns_query(&body, ip, src_port, guest_mac);
            return;
        }

        let now = self.now_ms();
        let decision = self.policy.check_ip_port(*virt.ip(), virt.port(), now);
        let existing = self
            .flows
            .iter()
            .position(|f| f.guest == guest && f.virt == virt);
        if !decision.allow {
            self.stats.udp_denied.fetch_add(1, Ordering::Relaxed);
            if existing.is_none() {
                let domain = self.policy.grant_for(*virt.ip(), now);
                self.deny(
                    "udp",
                    ip.dst_addr,
                    dst_port,
                    domain.as_deref(),
                    decision.reason,
                );
            }
            // Tell the guest immediately instead of letting it time out.
            let frame = wire::icmp_prohibited_frame(
                self.cfg.host_mac,
                guest_mac,
                ip.dst_addr,
                std4(ip.src_addr),
                ip,
                l4,
            );
            self.tx_frame(frame);
            if let Some(i) = existing {
                self.flows.remove(i);
            }
            return;
        }

        let real = self.map_virt(virt);
        let idx = match existing {
            Some(i) => i,
            None => {
                if self.flows.len() >= MAX_FLOWS {
                    self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
                    return;
                };
                if sock.set_nonblocking(true).is_err() {
                    return;
                }
                self.stats.udp_flows_total.fetch_add(1, Ordering::Relaxed);
                let domain = self.policy.grant_for(*virt.ip(), now);
                let seq = self.audit(
                    "allow",
                    "udp",
                    *virt.ip(),
                    virt.port(),
                    domain.as_deref(),
                    decision.reason,
                );
                self.flows.push(UdpFlow {
                    host: sock,
                    guest,
                    virt,
                    real,
                    last: Instant::now(),
                    dns: None,
                    dns_name: None,
                    audit_seq: Some(seq),
                    bytes_tx: 0,
                    bytes_rx: 0,
                });
                self.flows.len() - 1
            }
        };

        {
            let flow = &mut self.flows[idx];
            flow.last = Instant::now();
            flow.real = real;
            match flow.host.send_to(&body, SocketAddr::V4(real)) {
                Ok(n) => {
                    flow.bytes_tx += n as u64;
                    self.stats
                        .udp_rx_bytes
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => log::debug!("udp send to {real} failed: {e}"),
            }
        }
    }

    /// A DNS query to the gateway's DNS alias: allow/deny by QNAME, forward
    /// allowed queries, and refuse denied ones with an in-band REFUSED reply.
    fn on_dns_query(&mut self, body: &[u8], ip: &Ipv4Repr, src_port: u16, guest_mac: [u8; 6]) {
        let parsed = dns::parse_query(body);
        let name = parsed.as_ref().map(|q| q.name.clone()).unwrap_or_default();
        let decision = match &parsed {
            Some(q) => self.policy.check_dns(&q.name),
            None => crate::policy::Decision {
                allow: false,
                reason: "malformed DNS query",
            },
        };
        if !decision.allow {
            self.stats.dns_denied.fetch_add(1, Ordering::Relaxed);
            self.deny(
                "dns",
                self.cfg.dns_ip,
                53,
                if name.is_empty() { None } else { Some(&name) },
                decision.reason,
            );
            if let Some(q) = &parsed
                && let Some(resp) = dns::refusal_response(body, q)
            {
                let frame = wire::udp_frame(
                    self.cfg.host_mac,
                    guest_mac,
                    self.cfg.dns_ip,
                    53,
                    std4(ip.src_addr),
                    src_port,
                    &resp,
                );
                self.tx_frame(frame);
            }
            return;
        }

        let guest = SocketAddrV4::new(std4(ip.src_addr), src_port);
        let virt = SocketAddrV4::new(self.cfg.dns_ip, 53);
        let real = self.map_virt(virt);
        self.stats.dns_queries.fetch_add(1, Ordering::Relaxed);
        let idx = match self
            .flows
            .iter()
            .position(|f| f.guest == guest && f.virt == virt)
        {
            Some(i) => i,
            None => {
                if self.flows.len() >= MAX_FLOWS {
                    self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
                    return;
                };
                if sock.set_nonblocking(true).is_err() {
                    return;
                }
                self.stats.udp_flows_total.fetch_add(1, Ordering::Relaxed);
                self.flows.push(UdpFlow {
                    host: sock,
                    guest,
                    virt,
                    real,
                    last: Instant::now(),
                    dns: Some(DnsRetry {
                        query: body.to_vec(),
                        next: 1,
                        deadline: Instant::now() + DNS_RETRY,
                    }),
                    dns_name: None,
                    audit_seq: None,
                    bytes_tx: 0,
                    bytes_rx: 0,
                });
                self.flows.len() - 1
            }
        };
        {
            let flow = &mut self.flows[idx];
            flow.last = Instant::now();
            flow.real = real;
            flow.dns_name = Some(name.clone());
            if let Some(dns) = flow.dns.as_mut() {
                dns.query.clear();
                dns.query.extend_from_slice(body);
                dns.next = 1;
                dns.deadline = Instant::now() + DNS_RETRY;
            }
            match flow.host.send_to(body, SocketAddr::V4(real)) {
                Ok(n) => {
                    flow.bytes_tx += n as u64;
                    self.stats
                        .udp_rx_bytes
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => log::debug!("dns send to {real} failed: {e}"),
            }
        }
        let seq = self.audit(
            "allow",
            "dns",
            self.cfg.dns_ip,
            53,
            Some(&name),
            decision.reason,
        );
        self.policy.audit_update(seq, body.len() as u64, 0);
    }

    /// The guest's MAC to address replies to.
    fn guest_mac(&self) -> [u8; 6] {
        self.learned_guest_mac.unwrap_or(self.cfg.guest_mac)
    }

    /// Where a guest-visible destination maps on the host.
    fn map_virt(&self, virt: SocketAddrV4) -> SocketAddrV4 {
        if virt.ip() == &self.cfg.gateway_ip {
            return SocketAddrV4::new(Ipv4Addr::LOCALHOST, virt.port());
        }
        if virt.ip() == &self.cfg.dns_ip {
            return self
                .cfg
                .dns_server
                .or_else(|| self.resolvers.first().copied())
                .unwrap_or_else(|| SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53));
        }
        virt
    }

    /// Make sure spare listening sockets exist for `port` so the next SYN is accepted.
    fn ensure_listeners(&mut self, port: u16) {
        if port == 0 || self.conns.len() >= MAX_CONNS {
            return;
        }
        let have = self.listeners.get(&port).map(|v| v.len()).unwrap_or(0);
        for _ in have..LISTENERS_PER_PORT {
            if self.total_listeners() >= MAX_LISTENER_SOCKETS {
                self.prune_one_listener();
                if self.total_listeners() >= MAX_LISTENER_SOCKETS {
                    return;
                }
            }
            let handle = self.add_socket();
            let sock = self.sockets.get_mut::<tcp::Socket>(handle);
            sock.set_nagle_enabled(false);
            sock.set_timeout(Some(Duration::from_secs(300).into()));
            if let Err(e) = sock.listen(IpListenEndpoint { addr: None, port }) {
                log::debug!("listen on port {port} failed: {e}");
                self.sockets.remove(handle);
                continue;
            }
            self.listeners.entry(port).or_default().push(ListenerSlot {
                handle,
                created: Instant::now(),
            });
        }
    }

    fn total_listeners(&self) -> usize {
        self.listeners.values().map(|v| v.len()).sum()
    }

    /// Remove the oldest listener that is still waiting for a SYN.
    fn prune_one_listener(&mut self) {
        let mut oldest: Option<(u16, usize, Instant)> = None;
        for (port, slots) in &self.listeners {
            for (i, s) in slots.iter().enumerate() {
                if self.sockets.get::<tcp::Socket>(s.handle).is_listening()
                    && oldest.is_none_or(|(_, _, t)| s.created < t)
                {
                    oldest = Some((*port, i, s.created));
                }
            }
        }
        if let Some((port, i, _)) = oldest {
            let slot = self.listeners.get_mut(&port).unwrap().remove(i);
            self.sockets.remove(slot.handle);
            if self.listeners.get(&port).is_some_and(|v| v.is_empty()) {
                self.listeners.remove(&port);
            }
        }
    }

    fn add_socket(&mut self) -> SocketHandle {
        self.sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; TCP_BUF]),
            tcp::SocketBuffer::new(vec![0u8; TCP_BUF]),
        ))
    }

    fn tx_frame(&mut self, frame: Vec<u8>) {
        if self.dev.tx.len() >= TX_QUEUE_MAX {
            self.stats.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.dev.tx.push(frame);
    }

    // ---- driving ---------------------------------------------------------

    /// Run one iteration. Returns frames destined for the guest.
    pub fn drive(&mut self) -> Vec<Vec<u8>> {
        self.drain_wake();
        self.drain_rx_queue();
        self.apply_policy_if_changed();
        self.apply_connect_results();
        self.accept_forwards();
        self.poll_iface();
        self.promote_listeners();
        self.pump_conns();
        self.pump_udp();
        self.poll_iface();
        self.tick();
        self.reap();
        self.stats
            .open_conns
            .store(self.conns.len() as u64, Ordering::Relaxed);
        self.stats
            .open_flows
            .store(self.flows.len() as u64, Ordering::Relaxed);
        let out = std::mem::take(&mut self.dev.tx);
        self.stats
            .tx_frames
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        out
    }

    /// A live policy update revoked what established connections/flows are
    /// allowed to reach: reset those sockets (the guest sees RST) and drop UDP
    /// flows, so the change takes effect immediately rather than at the next
    /// connection.
    fn apply_policy_if_changed(&mut self) {
        let generation = self.policy.generation();
        if generation == self.policy_gen {
            return;
        }
        self.policy_gen = generation;
        let now = self.now_ms();
        let pol = self.policy.clone();
        let mut revoke: Vec<(usize, Ipv4Addr, u16, Option<String>)> = Vec::new();
        for (i, c) in self.conns.iter().enumerate() {
            if !pol.check_ip_port(*c.virt.ip(), c.virt.port(), now).allow {
                let domain = pol.grant_for(*c.virt.ip(), now);
                revoke.push((i, *c.virt.ip(), c.virt.port(), domain));
            }
        }
        let revoked = revoke.len();
        for (i, ip, port, domain) in revoke.into_iter().rev() {
            let handle = self.conns[i].handle;
            self.audit(
                "deny",
                "tcp",
                ip,
                port,
                domain.as_deref(),
                "policy updated: revoked",
            );
            self.sockets.get_mut::<tcp::Socket>(handle).abort();
        }
        let pol2 = self.policy.clone();
        let mut removed = 0usize;
        self.flows.retain(|f| {
            let keep =
                f.dns.is_some() || pol2.check_ip_port(*f.virt.ip(), f.virt.port(), now).allow;
            if !keep {
                removed += 1;
            }
            keep
        });
        if removed > 0 {
            self.stats
                .dropped_frames
                .fetch_add(removed as u64, Ordering::Relaxed);
        }
        log::info!(
            "net policy updated (generation {generation}, {revoked} connections revoked, {removed} udp flows dropped)"
        );
    }

    fn drain_wake(&mut self) {
        let mut buf = [0u8; 256];
        loop {
            let n = unsafe {
                libc::read(
                    self.wake_rd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    fn drain_rx_queue(&mut self) {
        let frames: Vec<Vec<u8>> = {
            let mut q = self.rxq.lock().unwrap();
            q.drain(..).collect()
        };
        for f in frames {
            self.on_guest_frame(&f);
        }
    }

    fn poll_iface(&mut self) {
        // smoltcp emits at most one packet per socket per poll_egress; loop so a
        // full tx buffer drains in one pass instead of one segment per wakeup.
        for _ in 0..64 {
            let now = self.now();
            match self.iface.poll(now, &mut self.dev, &mut self.sockets) {
                PollResult::None => break,
                PollResult::SocketStateChanged => {}
            }
        }
    }

    fn apply_connect_results(&mut self) {
        while let Ok((id, result)) = self.connect_rx.try_recv() {
            let Some(i) = self.conns.iter().position(|c| c.id == id) else {
                continue;
            };
            match result {
                Ok(stream) => {
                    self.conns[i].host = Some(stream);
                    self.conns[i].phase = Phase::Open;
                    self.conns[i].last = Instant::now();
                }
                Err(e) => {
                    self.stats
                        .host_connect_errors
                        .fetch_add(1, Ordering::Relaxed);
                    log::debug!(
                        "connect {} for guest {}:{} failed: {e}",
                        self.conns[i].real,
                        self.conns[i].guest.ip(),
                        self.conns[i].guest.port()
                    );
                    // Reset the guest connection promptly; it would hang otherwise.
                    let handle = self.conns[i].handle;
                    self.sockets.get_mut::<tcp::Socket>(handle).abort();
                    self.conns[i].host = None;
                }
            }
        }
    }

    fn accept_forwards(&mut self) {
        for i in 0..self.forwards.len() {
            loop {
                match self.forwards[i].listener.accept() {
                    Ok((stream, peer)) => {
                        let guest_port = self.forwards[i].spec.guest_port;
                        log::debug!(
                            "port forward {} -> guest {guest_port} (from {peer})",
                            self.forwards[i].spec.host_port
                        );
                        self.start_forward(stream, guest_port);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        log::debug!("forward accept failed: {e}");
                        break;
                    }
                }
            }
        }
    }

    fn start_forward(&mut self, stream: TcpStream, guest_port: u16) {
        if self.conns.len() >= MAX_CONNS {
            return;
        }
        let sport = self.alloc_sport();
        let handle = self.add_socket();
        let sock = self.sockets.get_mut::<tcp::Socket>(handle);
        sock.set_nagle_enabled(false);
        sock.set_timeout(Some(Duration::from_secs(300).into()));
        let remote = IpEndpoint::new(IpAddress::Ipv4(v4(self.cfg.guest_ip)), guest_port);
        let local = IpEndpoint::new(IpAddress::Ipv4(v4(self.cfg.gateway_ip)), sport);
        if let Err(e) = sock.connect(self.iface.context(), remote, local) {
            log::debug!("forward connect to guest failed: {e}");
            self.sockets.remove(handle);
            return;
        }
        if stream.set_nonblocking(true).is_err() || stream.set_nodelay(true).is_err() {
            self.sockets.remove(handle);
            return;
        }
        let virt = SocketAddrV4::new(self.cfg.gateway_ip, sport);
        let guest = SocketAddrV4::new(self.cfg.guest_ip, guest_port);
        self.conns.push(Conn {
            id: self.next_conn_id,
            handle,
            guest,
            virt,
            real: guest,
            phase: Phase::Open,
            host: Some(stream),
            out: Vec::new(),
            back: Vec::new(),
            host_write_shutdown: false,
            guest_fin_sent: false,
            last: Instant::now(),
            audit_seq: None,
            bytes_tx: 0,
            bytes_rx: 0,
        });
        self.next_conn_id += 1;
        self.stats.tcp_conns_total.fetch_add(1, Ordering::Relaxed);
    }

    fn alloc_sport(&mut self) -> u16 {
        for _ in 0..4096 {
            let p = self.next_sport;
            self.next_sport = if self.next_sport >= 65_000 {
                40_000
            } else {
                self.next_sport + 1
            };
            let used = self
                .conns
                .iter()
                .any(|c| c.virt.ip() == &self.cfg.gateway_ip && c.virt.port() == p);
            if !used {
                return p;
            }
        }
        40_000
    }

    /// Listening sockets that completed a handshake become connections; fresh
    /// listeners keep the port open for the next guest connection.
    fn promote_listeners(&mut self) {
        let mut ports: Vec<u16> = self.listeners.keys().copied().collect();
        for port in ports.drain(..) {
            let handled = if let Some(slots) = self.listeners.get_mut(&port) {
                let mut promoted = None;
                let mut i = 0;
                while i < slots.len() {
                    let s = self.sockets.get::<tcp::Socket>(slots[i].handle);
                    let active = s.is_active() && !s.is_listening();
                    let closed = s.state() == tcp::State::Closed;
                    if closed {
                        let slot = slots.remove(i);
                        self.sockets.remove(slot.handle);
                        continue;
                    }
                    if active {
                        let slot = slots.remove(i);
                        promoted = Some(slot);
                        break;
                    }
                    i += 1;
                }
                if slots.is_empty() {
                    self.listeners.remove(&port);
                }
                promoted
            } else {
                None
            };

            if let Some(slot) = handled {
                self.finish_promotion(slot);
                // Refill spare listeners for the next connection to this port.
                self.ensure_listeners(port);
            }
        }
    }

    fn finish_promotion(&mut self, slot: ListenerSlot) {
        let (local, remote) = {
            let s = self.sockets.get::<tcp::Socket>(slot.handle);
            (s.local_endpoint(), s.remote_endpoint())
        };
        let (Some(local), Some(remote)) = (local, remote) else {
            self.sockets.remove(slot.handle);
            return;
        };
        let (IpAddress::Ipv4(lip), IpAddress::Ipv4(rip)) = (local.addr, remote.addr);
        let virt = SocketAddrV4::new(std4(lip), local.port);
        let guest = SocketAddrV4::new(std4(rip), remote.port);

        // DNS over TCP would bypass name filtering; only `full` may use it.
        if virt.port() == 53
            && *virt.ip() == self.cfg.dns_ip
            && self.policy.policy().mode != Mode::Full
        {
            self.stats.tcp_denied.fetch_add(1, Ordering::Relaxed);
            self.deny(
                "tcp",
                lip,
                53,
                None,
                "DNS over TCP blocked by policy (UDP DNS is filtered)",
            );
            self.sockets.get_mut::<tcp::Socket>(slot.handle).abort();
            self.retired.push(slot.handle);
            return;
        }

        let now = self.now_ms();
        let decision = self.policy.check_ip_port(*virt.ip(), virt.port(), now);
        if !decision.allow {
            self.stats.tcp_denied.fetch_add(1, Ordering::Relaxed);
            let domain = self.policy.grant_for(*virt.ip(), now);
            self.deny("tcp", lip, virt.port(), domain.as_deref(), decision.reason);
            self.sockets.get_mut::<tcp::Socket>(slot.handle).abort();
            self.retired.push(slot.handle);
            return;
        }
        let domain = self.policy.grant_for(*virt.ip(), now);
        let seq = self.audit(
            "allow",
            "tcp",
            *virt.ip(),
            virt.port(),
            domain.as_deref(),
            decision.reason,
        );
        let real = self.map_virt(virt);
        let id = self.next_conn_id;
        self.next_conn_id += 1;
        self.conns.push(Conn {
            id,
            handle: slot.handle,
            guest,
            virt,
            real,
            phase: Phase::Connecting,
            host: None,
            out: Vec::new(),
            back: Vec::new(),
            host_write_shutdown: false,
            guest_fin_sent: false,
            last: Instant::now(),
            audit_seq: Some(seq),
            bytes_tx: 0,
            bytes_rx: 0,
        });
        self.stats.tcp_conns_total.fetch_add(1, Ordering::Relaxed);
        log::debug!("tcp {guest} -> {virt} (host {real})");
        self.spawn_connect(id, real);
    }

    fn spawn_connect(&self, id: u64, real: SocketAddrV4) {
        let tx = self.connect_tx.clone();
        let wake = self.wake_wr;
        std::thread::spawn(move || {
            let result = TcpStream::connect_timeout(&SocketAddr::V4(real), CONNECT_TIMEOUT)
                .and_then(|s| {
                    s.set_nonblocking(true)?;
                    s.set_nodelay(true)?;
                    Ok(s)
                });
            let _ = tx.send((id, result));
            write_wake(wake);
        });
    }

    fn pump_conns(&mut self) {
        for i in 0..self.conns.len() {
            if self.conns[i].host.is_none() {
                continue;
            }
            self.pump_conn(i);
        }
    }

    fn pump_conn(&mut self, i: usize) {
        self.pump_conn_inner(i);
        if let Some(seq) = self.conns.get(i).and_then(|c| c.audit_seq) {
            let (tx, rx) = (self.conns[i].bytes_tx, self.conns[i].bytes_rx);
            self.policy.audit_update(seq, tx, rx);
        }
    }

    fn pump_conn_inner(&mut self, i: usize) {
        let handle = self.conns[i].handle;

        // 1. guest -> out buffer
        {
            let sock = self.sockets.get_mut::<tcp::Socket>(handle);
            let c = &mut self.conns[i];
            if sock.can_recv() {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match sock.recv_slice(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            c.out.extend_from_slice(&buf[..n]);
                            c.bytes_tx += n as u64;
                            self.stats
                                .tcp_rx_bytes
                                .fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    if !sock.can_recv() || c.out.len() >= MAX_BACKLOG {
                        break;
                    }
                }
                if !c.out.is_empty() {
                    c.last = Instant::now();
                }
            }
            // The guest closed its side (FIN seen): half-close the host once
            // everything is out. Note: may_recv() is also false in SYN states, so
            // gate on the state machine instead.
            let guest_closed = matches!(
                sock.state(),
                tcp::State::CloseWait
                    | tcp::State::LastAck
                    | tcp::State::Closing
                    | tcp::State::TimeWait
                    | tcp::State::Closed
            );
            if guest_closed && c.out.is_empty() && !c.host_write_shutdown {
                if let Some(h) = &c.host {
                    let _ = h.shutdown(Shutdown::Write);
                }
                c.host_write_shutdown = true;
            }
        }

        // 2. out buffer -> host
        let mut host_dead = false;
        {
            let c = &mut self.conns[i];
            let h = c.host.as_ref().expect("host present");
            let mut written = 0usize;
            while written < c.out.len() {
                match (&*h).write(&c.out[written..]) {
                    Ok(0) => {
                        host_dead = true;
                        break;
                    }
                    Ok(n) => written += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        host_dead = true;
                        break;
                    }
                }
            }
            if written > 0 {
                c.out.drain(..written);
                c.last = Instant::now();
            }
        }
        if host_dead {
            let handle = self.conns[i].handle;
            self.sockets.get_mut::<tcp::Socket>(handle).abort();
            self.conns[i].host = None;
            return;
        }

        // 3. host -> guest socket
        {
            let sock = self.sockets.get_mut::<tcp::Socket>(handle);
            let c = &mut self.conns[i];
            if !c.back.is_empty() {
                let n = sock.send_slice(&c.back).unwrap_or(0);
                if n > 0 {
                    c.back.drain(..n);
                    c.bytes_rx += n as u64;
                    self.stats
                        .tcp_tx_bytes
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            if !c.back.is_empty() || !sock.can_send() {
                return;
            }
            let room = sock.send_capacity().min(64 * 1024);
            if room == 0 {
                return;
            }
            let mut buf = vec![0u8; room];
            let mut h = c.host.as_ref().expect("host present");
            match h.read(&mut buf) {
                Ok(0) => {
                    // Host closed: FIN the guest after queued data.
                    if !c.guest_fin_sent {
                        sock.close();
                        c.guest_fin_sent = true;
                    }
                }
                Ok(n) => {
                    let mut off = 0;
                    while off < n {
                        match sock.send_slice(&buf[off..n]) {
                            Ok(0) => break,
                            Ok(k) => off += k,
                            Err(_) => break,
                        }
                    }
                    if off < n {
                        c.back.extend_from_slice(&buf[off..n]);
                    }
                    c.bytes_rx += off as u64;
                    self.stats
                        .tcp_tx_bytes
                        .fetch_add(off as u64, Ordering::Relaxed);
                    c.last = Instant::now();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    sock.abort();
                    c.host = None;
                }
            }
        }
    }

    fn pump_udp(&mut self) {
        let mut buf = vec![0u8; 65_535];
        let mut out: Vec<Vec<u8>> = Vec::new();
        let resolvers = self.resolvers.clone();
        let guest_mac = self.guest_mac();
        let now = self.now_ms();
        let is_allow = self.policy.policy().mode == Mode::Allow;
        for i in 0..self.flows.len() {
            loop {
                let (n, from) = match self.flows[i].host.recv_from(&mut buf) {
                    Ok(v) => v,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        log::debug!("udp recv failed: {e}");
                        break;
                    }
                };
                // Only accept datagrams back from the target we chose (plus any
                // configured resolver for a DNS flow).
                let expected = SocketAddr::V4(self.flows[i].real);
                let is_dns = self.flows[i].dns.is_some();
                let is_dns_reply = is_dns && resolvers.iter().any(|r| SocketAddr::V4(*r) == from);
                if from != expected && !is_dns_reply {
                    log::debug!("udp flow: dropping datagram from unexpected {from}");
                    continue;
                }
                self.flows[i].last = Instant::now();
                self.flows[i].bytes_rx += n as u64;
                if is_dns && is_allow {
                    // A response for an allowed name: its A records become
                    // allowed destination IPs for their TTL.
                    if let Some(name) = self.flows[i].dns_name.clone() {
                        let grants = dns::parse_a_answers(&buf[..n]);
                        self.policy.grant_dns(&grants, &name, now);
                    }
                }
                out.push(wire::udp_frame(
                    self.cfg.host_mac,
                    guest_mac,
                    *self.flows[i].virt.ip(),
                    self.flows[i].virt.port(),
                    *self.flows[i].guest.ip(),
                    self.flows[i].guest.port(),
                    &buf[..n],
                ));
                self.stats
                    .udp_tx_bytes
                    .fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        for frame in out {
            self.tx_frame(frame);
        }
        for f in &self.flows {
            if let Some(seq) = f.audit_seq {
                self.policy.audit_update(seq, f.bytes_tx, f.bytes_rx);
            }
        }
    }

    /// Timers: ARP announcements, DNS retries and housekeeping.
    fn tick(&mut self) {
        let wall = Instant::now();
        let mut due = false;
        while self.announce_at.first().is_some_and(|t| *t <= wall) {
            self.announce_at.remove(0);
            due = true;
        }
        if due {
            let (host_mac, guest_ip, gateway, dns) = (
                self.cfg.host_mac,
                self.cfg.guest_ip,
                self.cfg.gateway_ip,
                self.cfg.dns_ip,
            );
            let gw = wire::arp_announce(host_mac, v4(gateway), v4(guest_ip));
            let dn = wire::arp_announce(host_mac, v4(dns), v4(guest_ip));
            self.tx_frame(gw);
            self.tx_frame(dn);
        }
        let now = Instant::now();
        // Slow debug heartbeat: connection states are the fastest way to see a
        // failed host connect or a guest that never answers a forward.
        if log::log_enabled!(log::Level::Debug) {
            let last = self.last_report.get_or_insert(now);
            if now.duration_since(*last) >= Duration::from_secs(1) {
                *last = now;
                for c in &self.conns {
                    let st = self.sockets.get::<tcp::Socket>(c.handle).state();
                    // Forwarded connections (host-initiated) and stuck connects are
                    // the interesting ones; NAT conns are already covered by the
                    // "tcp ..." line at accept time.
                    let interesting = c.phase == Phase::Connecting
                        || (c.virt.ip() == &self.cfg.gateway_ip && c.virt.port() == c.real.port());
                    if interesting {
                        log::debug!(
                            "conn {} guest {} -> {} (host {}) {:?} state {:?}",
                            c.id,
                            c.guest,
                            c.virt,
                            c.real,
                            if c.phase == Phase::Open {
                                "open"
                            } else {
                                "connecting"
                            },
                            st
                        );
                    }
                }
            }
        }
        let resolvers = self.resolvers.clone();
        for flow in &mut self.flows {
            let Some(dns) = flow.dns.as_mut() else {
                continue;
            };
            if now < dns.deadline {
                continue;
            }
            if dns.next >= resolvers.len().min(3) {
                dns.deadline = now + Duration::from_secs(3600);
                continue;
            }
            let target = resolvers[dns.next];
            dns.next += 1;
            dns.deadline = now + DNS_RETRY;
            if let Ok(n) = flow.host.send_to(&dns.query, SocketAddr::V4(target)) {
                log::debug!("dns: retrying via {target}");
                flow.bytes_tx += n as u64;
            }
        }
    }

    fn reap(&mut self) {
        let now = Instant::now();
        // Denied connections: their RST has been emitted by the poll above;
        // recycle the socket now so a refusal costs no persistent memory.
        let mut still = Vec::new();
        for h in self.retired.drain(..) {
            if self.sockets.get::<tcp::Socket>(h).state() == tcp::State::Closed {
                self.sockets.remove(h);
            } else {
                still.push(h);
            }
        }
        self.retired = still;
        let mut i = 0;
        while i < self.conns.len() {
            let handle = self.conns[i].handle;
            let (closed, idle) = {
                let sock = self.sockets.get::<tcp::Socket>(handle);
                (
                    // The guest has seen our FIN and its own close; TIME-WAIT on the
                    // proxy side protects nothing (the guest's stack owns the 4-tuple
                    // lifetime), so recycle immediately instead of holding 128 KiB
                    // for a minute.
                    matches!(sock.state(), tcp::State::Closed | tcp::State::TimeWait),
                    now.duration_since(self.conns[i].last) > IDLE_CONN,
                )
            };
            if closed || idle {
                if idle && !closed {
                    self.sockets.get_mut::<tcp::Socket>(handle).abort();
                }
                self.conns.remove(i);
                self.sockets.remove(handle);
                continue;
            }
            i += 1;
        }
        self.flows
            .retain(|f| now.duration_since(f.last) <= IDLE_FLOW);

        let mut stale: Vec<(u16, usize)> = Vec::new();
        for (port, slots) in &self.listeners {
            for (i, s) in slots.iter().enumerate() {
                if now.duration_since(s.created) > IDLE_LISTENER
                    && self.sockets.get::<tcp::Socket>(s.handle).is_listening()
                {
                    stale.push((*port, i));
                }
            }
        }
        // Remove highest indexes first so earlier ones stay valid.
        stale.sort_by(|a, b| b.cmp(a));
        for (port, i) in stale {
            if let Some(slots) = self.listeners.get_mut(&port)
                && i < slots.len()
            {
                let slot = slots.remove(i);
                self.sockets.remove(slot.handle);
                if slots.is_empty() {
                    self.listeners.remove(&port);
                }
            }
        }
    }

    /// poll(2) set for the runner: wake pipe, host sockets, forward listeners.
    pub fn poll_fds(&self) -> Vec<libc::pollfd> {
        let mut fds = vec![libc::pollfd {
            fd: self.wake_rd,
            events: libc::POLLIN,
            revents: 0,
        }];
        for f in &self.forwards {
            fds.push(libc::pollfd {
                fd: f.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        for c in &self.conns {
            let Some(h) = &c.host else { continue };
            let mut events = 0;
            if c.back.is_empty() && self.sockets.get::<tcp::Socket>(c.handle).can_send() {
                events |= libc::POLLIN;
            }
            if !c.out.is_empty() {
                events |= libc::POLLOUT;
            }
            fds.push(libc::pollfd {
                fd: h.as_raw_fd(),
                events,
                revents: 0,
            });
        }
        for f in &self.flows {
            fds.push(libc::pollfd {
                fd: f.host.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        fds
    }

    /// Blocking timeout for the runner: smoltcp timers, DNS retries, idle sweeps.
    pub fn poll_timeout(&mut self) -> Duration {
        for c in &self.conns {
            if !c.out.is_empty() || !c.back.is_empty() {
                return Duration::ZERO;
            }
        }
        let now = Instant::now();
        let mut timeout = Duration::from_millis(200);
        let net_now = self.now();
        if let Some(d) = self.iface.poll_delay(net_now, &self.sockets) {
            let micros = d.total_micros();
            timeout = timeout.min(Duration::from_micros(micros));
        }
        for flow in &self.flows {
            if let Some(dns) = &flow.dns {
                timeout = timeout.min(dns.deadline.saturating_duration_since(now));
            }
        }
        timeout
    }
}

fn pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
    }
    Ok((fds[0], fds[1]))
}

pub(crate) fn write_wake(fd: RawFd) {
    let b = 1u8;
    unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
}

fn random_seed() -> u64 {
    use std::io::Read as _;
    let mut b = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    u64::from_le_bytes(b) | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_forward_parsing() {
        assert_eq!(
            PortForward::parse("8080:80").unwrap(),
            PortForward {
                bind: Ipv4Addr::LOCALHOST,
                host_port: 8080,
                guest_port: 80
            }
        );
        assert_eq!(
            PortForward::parse("0.0.0.0:2222:22").unwrap(),
            PortForward {
                bind: Ipv4Addr::UNSPECIFIED,
                host_port: 2222,
                guest_port: 22
            }
        );
        for bad in ["8080", "8080:", ":80", "0:80", "8080:0", "x:80", "a:b:c:d"] {
            assert!(PortForward::parse(bad).is_err(), "{bad} should not parse");
        }
    }

    #[test]
    fn replies_follow_the_senders_mac() {
        // After a snapshot restore the guest keeps its saved MAC while this stack
        // is new; replies must use the MAC on the wire, not NetConfig.
        let cfg = NetConfig::new([0x02, 0, 0, 0, 0, 1], [0x02, 0, 0, 0, 0, 2]);
        let mut stack = NetStack::new(cfg, Arc::new(NetStats::default())).unwrap();
        let real_guest_mac = [0x02, 0, 0, 0, 0, 0x99];
        // A DHCP DISCOVER from that MAC (broadcast, port 68 -> 67).
        let mut bootp = vec![0u8; 240];
        bootp[0] = 1;
        bootp[1] = 1;
        bootp[2] = 6;
        bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
        bootp.extend_from_slice(&[53, 1, 1, 255]);
        let frame = wire::udp_frame(
            real_guest_mac,
            [0xff; 6],
            Ipv4Addr::UNSPECIFIED,
            68,
            Ipv4Addr::BROADCAST,
            67,
            &bootp,
        );
        stack.on_guest_frame(&frame);
        let out = stack.drive();
        let reply = out
            .iter()
            .find_map(|f| wire::parse_ethernet(f).filter(|e| e.ethertype == EthernetProtocol::Ipv4))
            .expect("DHCP reply");
        assert_eq!(reply.dst, real_guest_mac);
        assert_eq!(stack.guest_mac(), real_guest_mac);
    }

    #[test]
    fn virt_mapping() {
        let cfg = NetConfig::new([0x02, 0, 0, 0, 0, 1], [0x02, 0, 0, 0, 0, 2]);
        let stack = NetStack::new(cfg, Arc::new(NetStats::default())).unwrap();
        // Gateway maps to host loopback.
        assert_eq!(
            stack.map_virt(SocketAddrV4::new(stack.cfg.gateway_ip, 8080)),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080)
        );
        // Anything else is passed through.
        let far = SocketAddrV4::new(Ipv4Addr::new(93, 184, 216, 34), 443);
        assert_eq!(stack.map_virt(far), far);
    }
}
