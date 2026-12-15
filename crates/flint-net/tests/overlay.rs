//! Two real smoltcp guest stacks talking through two flint-net stacks joined
//! to one named network over real host unix sockets (TCP, UDP and DNS).

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant as StdInstant};

use flint_net::dns;
use flint_net::overlay::{self, NetMember, OverlayConfig, PeerDirectory};
use flint_net::{NetConfig, NetStack, NetStats};
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::storage::PacketMetadata;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};

const GUEST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x15];
const HOST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

fn smol(ip: Ipv4Addr) -> Ipv4Address {
    Ipv4Address::from_octets(ip.octets())
}

fn t0() -> StdInstant {
    static T0: std::sync::OnceLock<StdInstant> = std::sync::OnceLock::new();
    *T0.get_or_init(StdInstant::now)
}

fn now() -> Instant {
    Instant::from_micros(t0().elapsed().as_micros() as i64)
}

struct GuestDev {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}
struct GRx(Vec<u8>);
impl RxToken for GRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
struct GTx<'a>(&'a mut VecDeque<Vec<u8>>);
impl TxToken for GTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push_back(b);
        r
    }
}
impl Device for GuestDev {
    type RxToken<'a> = GRx;
    type TxToken<'a> = GTx<'a>;
    fn receive(&mut self, _t: Instant) -> Option<(GRx, GTx<'_>)> {
        let f = self.rx.pop_front()?;
        Some((GRx(f), GTx(&mut self.tx)))
    }
    fn transmit(&mut self, _t: Instant) -> Option<GTx<'_>> {
        Some(GTx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

struct Guest {
    iface: Interface,
    dev: GuestDev,
    sockets: SocketSet<'static>,
}

impl Guest {
    fn new() -> Self {
        let mut dev = GuestDev {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
        };
        let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(GUEST_MAC)));
        cfg.random_seed = 0x1234_5678;
        let mut iface = Interface::new(cfg, &mut dev, now());
        iface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(smol(GUEST_IP)), 24))
                .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(smol(GATEWAY_IP))
            .unwrap();
        Guest {
            iface,
            dev,
            sockets: SocketSet::new(Vec::new()),
        }
    }

    fn add_tcp(&mut self) -> smoltcp::iface::SocketHandle {
        self.sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
        ))
    }

    fn add_udp(&mut self, port: u16) -> smoltcp::iface::SocketHandle {
        let h = self.sockets.add(smoltcp::socket::udp::Socket::new(
            smoltcp::socket::udp::PacketBuffer::new(
                vec![PacketMetadata::EMPTY; 8],
                vec![0u8; 4096],
            ),
            smoltcp::socket::udp::PacketBuffer::new(
                vec![PacketMetadata::EMPTY; 8],
                vec![0u8; 4096],
            ),
        ));
        self.sockets
            .get_mut::<smoltcp::socket::udp::Socket>(h)
            .bind(port)
            .unwrap();
        h
    }

    fn step(&mut self, net: &mut NetStack) {
        for _ in 0..2 {
            while let Some(f) = self.dev.tx.pop_front() {
                net.on_guest_frame(&f);
            }
            for f in net.drive() {
                self.dev.rx.push_back(f);
            }
            let t = now();
            self.iface.poll(t, &mut self.dev, &mut self.sockets);
        }
    }
}

fn step_both(a: &mut Guest, an: &mut NetStack, b: &mut Guest, bn: &mut NetStack) {
    a.step(an);
    b.step(bn);
}

fn spin(mut f: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = StdInstant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    f()
}

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("flint-net-overlay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Vm {
    stack: NetStack,
    guest: Guest,
    ip: Ipv4Addr,
}

fn vm(
    dir: &PathBuf,
    tag: &str,
    ip: Ipv4Addr,
    name: &str,
    aliases: &[&str],
    peers: Vec<NetMember>,
) -> Vm {
    let d = dir.join(tag);
    std::fs::create_dir_all(&d).unwrap();
    let peer_sock = d.join("peer.sock");
    let udp_sock = d.join("udp.sock");
    let members = peers
        .into_iter()
        .chain([NetMember {
            name: name.into(),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            ip: ip.to_string(),
            peer_sock: peer_sock.display().to_string(),
            udp_sock: udp_sock.display().to_string(),
        }])
        .collect::<Vec<_>>();
    let mut cfg = NetConfig::new(GUEST_MAC, HOST_MAC);
    cfg.overlay = Some(OverlayConfig {
        network: "app".into(),
        self_ip: ip,
        prefix_len: 24,
        self_names: std::iter::once(name)
            .chain(aliases.iter().copied())
            .map(str::to_string)
            .collect(),
        peer_sock: peer_sock.clone(),
        udp_sock: udp_sock.clone(),
        directory: Arc::new(Mutex::new(PeerDirectory::from_members(&members, ip))),
    });
    let stack = NetStack::new(cfg, Arc::new(NetStats::default())).expect("stack");
    Vm {
        stack,
        guest: Guest::new(),
        ip,
    }
}

fn network(dir: &PathBuf) -> (Vm, Vm) {
    let a_ip = Ipv4Addr::new(10, 89, 1, 2);
    let b_ip = Ipv4Addr::new(10, 89, 1, 3);
    let a_member = NetMember {
        name: "db".into(),
        aliases: vec!["database".into()],
        ip: a_ip.to_string(),
        peer_sock: dir.join("a/peer.sock").display().to_string(),
        udp_sock: dir.join("a/udp.sock").display().to_string(),
    };
    let b_member = NetMember {
        name: "client".into(),
        aliases: vec![],
        ip: b_ip.to_string(),
        peer_sock: dir.join("b/peer.sock").display().to_string(),
        udp_sock: dir.join("b/udp.sock").display().to_string(),
    };
    let a = vm(dir, "a", a_ip, "db", &["database"], vec![b_member]);
    let b = vm(dir, "b", b_ip, "client", &[], vec![a_member]);
    (a, b)
}

#[test]
fn dns_resolves_peer_names_aliases_and_self() {
    let dir = tmpdir("dns");
    let (mut a, mut b) = network(&dir);
    let q_udp = b.guest.add_udp(43000);

    fn query(name: &str) -> Vec<u8> {
        let mut p = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            p.push(label.len() as u8);
            p.extend_from_slice(label.as_bytes());
        }
        p.push(0);
        p.extend_from_slice(&[0, 1, 0, 1]);
        p
    }

    for (name, want) in [
        ("db", Ipv4Addr::new(10, 89, 1, 2)),
        ("DATABASE", Ipv4Addr::new(10, 89, 1, 2)),
        ("client", Ipv4Addr::LOCALHOST),
    ] {
        // Query from B's UDP socket bound to 43000; read the reply into a fresh socket
        // each iteration by swapping between two ports would be awkward, so just
        // resend and drain.
        {
            let s = b
                .guest
                .sockets
                .get_mut::<smoltcp::socket::udp::Socket>(q_udp);
            let _ = s.send_slice(&query(name), (smol(DNS_IP), 53)).unwrap();
        }
        let mut got: Option<Ipv4Addr> = None;
        let ok = spin(
            || {
                step_both(&mut a.guest, &mut a.stack, &mut b.guest, &mut b.stack);
                let s = b
                    .guest
                    .sockets
                    .get_mut::<smoltcp::socket::udp::Socket>(q_udp);
                if let Ok((payload, _)) = s.recv() {
                    let answers = dns::parse_a_answers(payload);
                    if let Some((ip, _)) = answers.first() {
                        got = Some(*ip);
                    }
                }
                got.is_some()
            },
            Duration::from_secs(2),
        );
        assert!(ok, "no DNS answer for {name}");
        assert_eq!(got, Some(want), "DNS answer for {name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tcp_and_udp_reach_peer_stack() {
    let dir = tmpdir("tcpudp");
    let (mut a, mut b) = network(&dir);

    // Guest A listens on 8080; guest B connects to A's overlay IP 10.89.1.2:8080.
    let server = a.guest.add_tcp();
    {
        let s = a.guest.sockets.get_mut::<tcp::Socket>(server);
        s.listen(8080).unwrap();
    }
    let client = b.guest.add_tcp();
    {
        let cx = b.guest.iface.context();
        b.guest
            .sockets
            .get_mut::<tcp::Socket>(client)
            .connect(cx, (smol(Ipv4Addr::new(10, 89, 1, 2)), 8080), 40001)
            .unwrap();
    }

    let mut sent = false;
    let mut got = Vec::new();
    let ok = spin(
        || {
            step_both(&mut a.guest, &mut a.stack, &mut b.guest, &mut b.stack);
            {
                let cs = b.guest.sockets.get_mut::<tcp::Socket>(client);
                if cs.may_send() && cs.can_send() && !sent {
                    cs.send_slice(b"ping-overlay").unwrap();
                    sent = true;
                }
            }
            {
                let ss = a.guest.sockets.get_mut::<tcp::Socket>(server);
                if ss.can_recv() {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = ss.recv_slice(&mut buf) {
                        got.extend_from_slice(&buf[..n]);
                    }
                    if !got.is_empty() && ss.can_send() {
                        ss.send_slice(&got).unwrap();
                    }
                }
            }
            let cs = b.guest.sockets.get_mut::<tcp::Socket>(client);
            if cs.can_recv() {
                let mut buf = [0u8; 64];
                let _ = cs.recv_slice(&mut buf);
            }
            // Peer replies come from overlay IP 10.89.1.2 to guest 10.0.2.15.
            a.stack.snapshot().tcp_tx_bytes >= 10
        },
        Duration::from_secs(5),
    );
    assert!(ok, "guest A never received peer TCP data; got {:?}", got);
    assert_eq!(got, b"ping-overlay");
    assert!(b.stack.snapshot().tcp_conns_total >= 1);
    assert!(a.stack.snapshot().tcp_conns_total >= 1);

    // UDP: B sends to A:9999, A replies; B receives the reply.
    let a_udp = a.guest.add_udp(9999);
    let b_udp = b.guest.add_udp(40002);
    {
        let s = b
            .guest
            .sockets
            .get_mut::<smoltcp::socket::udp::Socket>(b_udp);
        s.send_slice(b"dgram-peer", (smol(Ipv4Addr::new(10, 89, 1, 2)), 9999))
            .unwrap();
    }
    let mut seen: Vec<u8> = Vec::new();
    let mut replied = false;
    let ok = spin(
        || {
            step_both(&mut a.guest, &mut a.stack, &mut b.guest, &mut b.stack);
            {
                let s = a
                    .guest
                    .sockets
                    .get_mut::<smoltcp::socket::udp::Socket>(a_udp);
                if let Ok((payload, meta)) = s.recv() {
                    seen.extend_from_slice(payload);
                    if !replied {
                        s.send_slice(b"pong-peer", meta.endpoint).unwrap();
                        replied = true;
                    }
                }
            }
            let s = b
                .guest
                .sockets
                .get_mut::<smoltcp::socket::udp::Socket>(b_udp);
            if let Ok((payload, _)) = s.recv() {
                seen.extend_from_slice(payload);
            }
            seen.len() >= b"dgram-peer".len() + b"pong-peer".len()
        },
        Duration::from_secs(5),
    );
    assert!(
        ok,
        "UDP peer roundtrip incomplete; seen {:?}",
        String::from_utf8_lossy(&seen)
    );
    assert!(seen.starts_with(b"dgram-peer"));
    assert!(seen.ends_with(b"pong-peer"));

    // Peer addresses stay outside the private guest subnet.
    assert!(overlay::is_overlay_ip(a.ip));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_overlay_address_is_isolated() {
    let dir = tmpdir("isolated");
    let (mut a, mut b) = network(&dir);
    // B has no peer at 10.89.2.2 (another network's subnet).
    let client = b.guest.add_tcp();
    {
        let cx = b.guest.iface.context();
        b.guest
            .sockets
            .get_mut::<tcp::Socket>(client)
            .connect(cx, (smol(Ipv4Addr::new(10, 89, 2, 2)), 80), 40003)
            .unwrap();
    }
    let mut established = false;
    let _ = spin(
        || {
            step_both(&mut a.guest, &mut a.stack, &mut b.guest, &mut b.stack);
            let s = b.guest.sockets.get_mut::<tcp::Socket>(client);
            if s.may_send() {
                established = true;
            }
            b.stack.snapshot().tcp_denied > 0
        },
        Duration::from_secs(1),
    );
    assert!(
        !established,
        "connection to another network's overlay IP succeeded"
    );
    assert!(b.stack.snapshot().tcp_denied >= 1);
    let _ = std::fs::remove_dir_all(&dir);
}
