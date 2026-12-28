//! End-to-end tests with a real smoltcp stack playing the guest, talking over
//! in-memory Ethernet wires to `NetStack`, which relays to real host sockets on
//! 127.0.0.1. Covers ARP, TCP NAT, UDP NAT, port forwarding and DHCP.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant};

use flint_net::wire;
use flint_net::{NetConfig, NetStack, NetStats, PortForward};
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::storage::PacketMetadata;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Address};

const GUEST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x15];
const HOST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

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

/// The guest's virtio-net device: frames out to `tx`, frames in from `rx`.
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

fn net() -> NetStack {
    let cfg = NetConfig::new(GUEST_MAC, HOST_MAC);
    NetStack::new(cfg, Arc::new(NetStats::default())).expect("stack")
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

#[test]
fn tcp_nat_reaches_host_loopback() {
    // A host echo server; the guest will "connect to the internet" through the
    // gateway, which maps 10.0.2.2:<port> to host 127.0.0.1:<port>.
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = srv.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        s.write_all(&buf[..n]).unwrap();
        s.write_all(b"!").unwrap();
    });

    let mut net = net();
    let mut guest = Guest::new();
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), port), 40_001)
            .unwrap();
    }

    let mut sent = false;
    let mut got = Vec::new();
    let ok = spin(
        || {
            guest.step(&mut net);
            {
                let s = guest.sockets.get_mut::<tcp::Socket>(h);
                if s.may_send() && s.can_send() && !sent {
                    s.send_slice(b"hello").unwrap();
                    sent = true;
                }
                if s.can_recv() {
                    let mut b = [0u8; 128];
                    if let Ok(n) = s.recv_slice(&mut b) {
                        got.extend_from_slice(&b[..n]);
                    }
                }
            }
            got == b"hello!"
        },
        Duration::from_secs(5),
    );
    assert!(ok, "guest never got the echo; got {got:?}");
    let snap = net.snapshot();
    assert!(snap.tcp_conns_total >= 1, "a TCP connection was terminated");
    assert!(snap.tcp_rx_bytes >= 5 && snap.tcp_tx_bytes >= 6);
}

#[test]
fn udp_nat_roundtrips() {
    let srv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut b = [0u8; 256];
        let (n, from) = srv.recv_from(&mut b).unwrap();
        srv.send_to(&b[..n], from).unwrap();
    });

    let mut net = net();
    let mut guest = Guest::new();
    let udp = guest.sockets.add(smoltcp::socket::udp::Socket::new(
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
    ));
    {
        let s = guest.sockets.get_mut::<smoltcp::socket::udp::Socket>(udp);
        s.bind(40002).unwrap();
        s.send_slice(b"dgram", (smol(GATEWAY_IP), port)).unwrap();
    }

    let mut got: Vec<u8> = Vec::new();
    let ok = spin(
        || {
            guest.step(&mut net);
            let s = guest.sockets.get_mut::<smoltcp::socket::udp::Socket>(udp);
            if let Ok((b, _)) = s.recv() {
                got.extend_from_slice(b);
            }
            got == b"dgram"
        },
        Duration::from_secs(5),
    );
    assert!(ok, "no UDP echo; got {got:?}");
    assert!(net.snapshot().udp_flows_total >= 1);
}

#[test]
fn port_forward_host_to_guest() {
    // The guest listens on 10.0.2.15:8080; the host connects to 127.0.0.1:<port>.
    // Bind to an ephemeral port, free it, then hand it to the stack; retry if
    // another process took it in between (tests run in parallel).
    let (mut net, host_port) = {
        let mut last = None;
        let mut got = None;
        for _ in 0..50 {
            let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            let fwd = PortForward {
                bind: Ipv4Addr::LOCALHOST,
                host_port: port,
                guest_port: 8080,
            };
            match NetStack::new(
                {
                    let mut c = NetConfig::new(GUEST_MAC, HOST_MAC);
                    c.forwards = vec![fwd];
                    c
                },
                Arc::new(NetStats::default()),
            ) {
                Ok(n) => {
                    got = Some((n, port));
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        got.unwrap_or_else(|| panic!("could not bind a forward port: {last:?}"))
    };
    let mut guest = Guest::new();
    let h = guest.add_tcp();
    {
        let s = guest.sockets.get_mut::<tcp::Socket>(h);
        s.listen(smoltcp::wire::IpListenEndpoint {
            addr: Some(IpAddress::Ipv4(smol(GUEST_IP))),
            port: 8080,
        })
        .unwrap();
    }

    // Drive the guest: echo whatever arrives back to the host.
    let mut seen = Vec::new();
    let mut wrote = false;
    let pump = |net: &mut NetStack, guest: &mut Guest, seen: &mut Vec<u8>, wrote: &mut bool| {
        guest.step(net);
        let s = guest.sockets.get_mut::<tcp::Socket>(h);
        if s.can_recv() {
            let mut b = [0u8; 64];
            if let Ok(n) = s.recv_slice(&mut b) {
                seen.extend_from_slice(&b[..n]);
                if !*wrote {
                    s.send_slice(b"pong").unwrap();
                    *wrote = true;
                }
            }
        }
    };

    // Nothing arrives before the host connects.
    for _ in 0..50 {
        pump(&mut net, &mut guest, &mut seen, &mut wrote);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        seen.is_empty(),
        "no data before the host connected: {seen:?}"
    );

    let mut host = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, host_port)).unwrap();
    host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    host.write_all(b"ping").unwrap();
    let reader = std::thread::spawn(move || {
        let mut r = [0u8; 4];
        host.read_exact(&mut r).map(|_| r)
    });
    let ok = spin(
        || {
            pump(&mut net, &mut guest, &mut seen, &mut wrote);
            reader.is_finished()
        },
        Duration::from_secs(5),
    );
    assert!(ok, "forwarded connection stalled (seen={seen:?})");
    assert_eq!(&reader.join().unwrap().unwrap(), b"pong");
    assert_eq!(&seen, b"ping");
}

#[test]
fn dhcp_discover_gets_an_offer() {
    let mut net = net();
    // Build a DHCP DISCOVER the way a guest client would: broadcast from :68.
    let mut bootp = vec![0u8; 240];
    bootp[0] = 1; // BOOTREQUEST
    bootp[1] = 1;
    bootp[2] = 6;
    bootp[4..8].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
    bootp[28..34].copy_from_slice(&GUEST_MAC);
    bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
    bootp.extend_from_slice(&[53, 1, 1]); // DHCPDISCOVER
    bootp.push(255);
    let frame = wire::udp_frame(
        GUEST_MAC,
        [0xff; 6],
        Ipv4Addr::UNSPECIFIED,
        68,
        Ipv4Addr::BROADCAST,
        67,
        &bootp,
    );
    net.on_guest_frame(&frame);
    let out = net.drive();
    let reply = out
        .iter()
        .find_map(|f| {
            let eth = wire::parse_ethernet(f)?;
            let (ip, l4) = wire::parse_ipv4(eth.payload)?;
            if ip.next_header != IpProtocol::Udp {
                return None;
            }
            let udp = smoltcp::wire::UdpPacket::new_checked(l4).ok()?;
            if udp.dst_port() != 68 {
                return None;
            }
            Some(udp.payload().to_vec())
        })
        .expect("a DHCP reply");
    assert_eq!(reply[0], 2, "BOOTREPLY");
    assert_eq!(&reply[16..20], &[10, 0, 2, 15], "yiaddr");
    let mut off = 240;
    let mut offer = false;
    while off + 1 < reply.len() {
        let code = reply[off];
        if code == 255 {
            break;
        }
        if code == 0 {
            off += 1;
            continue;
        }
        let len = reply[off + 1] as usize;
        if code == 53 && reply[off + 2] == 2 {
            offer = true;
        }
        off += 2 + len;
    }
    assert!(offer, "DHCPOFFER option present");
}

#[test]
fn ping_is_answered_for_any_address() {
    let mut net = net();
    // ICMP echo request to 8.8.8.8 from the guest, built by smoltcp itself.
    let payload = b"abcdefgh";
    let req = smoltcp::wire::Icmpv4Repr::EchoRequest {
        ident: 1,
        seq_no: 1,
        data: payload,
    };
    let mut icmp = vec![0u8; req.buffer_len()];
    {
        let mut pkt = smoltcp::wire::Icmpv4Packet::new_unchecked(&mut icmp);
        req.emit(&mut pkt, &smoltcp::phy::ChecksumCapabilities::default());
    }
    let frame = wire::ipv4_frame(
        GUEST_MAC,
        HOST_MAC,
        smol(GUEST_IP),
        smol(Ipv4Addr::new(8, 8, 8, 8)),
        IpProtocol::Icmp,
        &icmp,
    );
    net.on_guest_frame(&frame);
    let out = net.drive();
    let reply = out
        .iter()
        .find_map(|f| {
            let eth = wire::parse_ethernet(f)?;
            let (ip, l4) = wire::parse_ipv4(eth.payload)?;
            (ip.next_header == IpProtocol::Icmp).then(|| (ip, l4.to_vec()))
        })
        .expect("ping reply");
    assert_eq!(reply.0.src_addr, smol(Ipv4Addr::new(8, 8, 8, 8)));
    assert_eq!(reply.0.dst_addr, smol(GUEST_IP));
    assert_eq!(reply.1[0], 0, "ICMP echo reply");
    assert_eq!(&reply.1[8..], payload);
}

#[test]
fn bulk_tcp_transfer_is_intact() {
    // 2 MiB down and echoed back through the NAT: flow control and ordering.
    use std::sync::atomic::{AtomicUsize, Ordering};
    const N: usize = 2 * 1024 * 1024;
    let pattern: Vec<u8> = (0..N)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
        .collect();
    let expect = pattern.clone();
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = srv.local_addr().unwrap().port();
    let received = Arc::new(AtomicUsize::new(0));
    let received_srv = received.clone();
    let server = std::thread::spawn(move || {
        let (mut s, _) = srv.accept().unwrap();
        s.write_all(&pattern).unwrap();
        let mut buf = vec![0u8; 65536];
        loop {
            let n = s.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            if received_srv.fetch_add(n, Ordering::Relaxed) + n >= N {
                break;
            }
        }
    });

    let mut net = net();
    let mut guest = Guest::new();
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), port), 40_050)
            .unwrap();
    }

    let mut down = Vec::with_capacity(N);
    let mut up_sent = 0usize;
    let started = StdInstant::now();
    let mut deadline = started + Duration::from_secs(30);
    let mut buf = vec![0u8; 65536];
    loop {
        guest.step(&mut net);
        {
            let s = guest.sockets.get_mut::<tcp::Socket>(h);
            while s.can_recv() {
                match s.recv_slice(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => down.extend_from_slice(&buf[..n]),
                }
            }
            if down.len() == N && up_sent < N && s.can_send() {
                while up_sent < N {
                    match s.send_slice(&expect[up_sent..]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => up_sent += n,
                    }
                    if !s.can_send() {
                        break;
                    }
                }
            }
        }
        if down.len() == N && received.load(Ordering::Relaxed) >= N {
            break;
        }
        if StdInstant::now() > deadline {
            deadline += Duration::from_secs(30); // fail with a useful message
            panic!(
                "bulk transfer stalled: down {} of {N}, server got {}",
                down.len(),
                received.load(Ordering::Relaxed)
            );
        }
    }
    let elapsed = started.elapsed();
    assert!(down == expect, "download corrupted");
    server.join().unwrap();
    eprintln!(
        "bulk: {N} B down + {N} B up in {:?} ({:.1} MiB/s each way)",
        elapsed,
        (N as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64()
    );
}

#[test]
fn refused_connection_resets_the_guest() {
    // A port nobody listens on: the gateway's host connect fails and the guest
    // must see a reset instead of a black hole.
    let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dead_port = probe.local_addr().unwrap().port();
    drop(probe);

    let mut net = net();
    let mut guest = Guest::new();
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), dead_port), 40_060)
            .unwrap();
    }
    let ok = spin(
        || {
            guest.step(&mut net);
            let s = guest.sockets.get_mut::<tcp::Socket>(h);
            s.state() == tcp::State::Closed
        },
        Duration::from_secs(5),
    );
    assert!(ok, "guest connection was never reset");
    assert!(net.snapshot().host_connect_errors >= 1);
}

#[test]
fn two_concurrent_connections_to_one_port() {
    // Both SYNs target the same destination port; the parallel listeners must
    // accept them and the relay must keep the two streams apart.
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut handles = Vec::new();
        for _ in 0..2 {
            let (mut s, _) = srv.accept().unwrap();
            handles.push(std::thread::spawn(move || {
                let mut b = [0u8; 16];
                let n = s.read(&mut b).unwrap();
                s.write_all(&b[..n]).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    });

    let mut net = net();
    let mut guest = Guest::new();
    let a = guest.add_tcp();
    let b = guest.add_tcp();
    for (h, port_no) in [(a, 40_070u16), (b, 40_072u16)] {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), port), port_no)
            .unwrap();
    }
    let mut sent = [false, false];
    let mut got = [Vec::new(), Vec::new()];
    let ok = spin(
        || {
            guest.step(&mut net);
            for (i, h) in [a, b].into_iter().enumerate() {
                let s = guest.sockets.get_mut::<tcp::Socket>(h);
                if s.may_send() && s.can_send() && !sent[i] {
                    s.send_slice(if i == 0 { b"aaaa" } else { b"bbbb" })
                        .unwrap();
                    sent[i] = true;
                }
                if s.can_recv() {
                    let mut buf = [0u8; 16];
                    if let Ok(n) = s.recv_slice(&mut buf) {
                        got[i].extend_from_slice(&buf[..n]);
                    }
                }
            }
            got[0] == b"aaaa" && got[1] == b"bbbb"
        },
        Duration::from_secs(5),
    );
    assert!(ok, "concurrent connections stalled: {got:?}");
}

// ---------------------------------------------------------------- egress policy

fn dns_query(name: &str, id: u16) -> Vec<u8> {
    let mut p = vec![
        (id >> 8) as u8,
        id as u8,
        0x01,
        0x00,
        0,
        1,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    for label in name.split('.') {
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&[0, 1, 0, 1]); // A, IN
    p
}

fn dns_reply(query: &[u8], ip: [u8; 4], ttl: u32) -> Vec<u8> {
    let info = flint_net::dns::parse_query(query).expect("query");
    let mut p = query[..info.question_end].to_vec();
    p[2] = 0x81;
    p[3] = 0x80;
    p[6] = 0;
    p[7] = 1; // one answer
    p.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1]);
    p.extend_from_slice(&ttl.to_be_bytes());
    p.extend_from_slice(&[0, 4]);
    p.extend_from_slice(&ip);
    p
}

fn policy_net(policy: &str, dns: Option<std::net::SocketAddrV4>) -> NetStack {
    let mut cfg = NetConfig::new(GUEST_MAC, HOST_MAC);
    cfg.policy = flint_net::Policy::from_spec(policy).unwrap();
    cfg.dns_server = dns;
    NetStack::new(cfg, Arc::new(NetStats::default())).expect("stack")
}

#[test]
fn policy_none_resets_tcp_and_refuses_dns_in_band() {
    // A host echo listener would accept this connection if policy allowed it.
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    srv.set_nonblocking(true).unwrap();
    let port = srv.local_addr().unwrap().port();
    let mut net = policy_net("none", None);
    let mut guest = Guest::new();
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), port), 40_100)
            .unwrap();
    }
    let ok = spin(
        || {
            guest.step(&mut net);
            guest.sockets.get_mut::<tcp::Socket>(h).state() == tcp::State::Closed
        },
        Duration::from_secs(3),
    );
    assert!(ok, "guest TCP connection must be reset, not left hanging");
    assert!(
        srv.accept().is_err(),
        "the host socket must never be dialed"
    );
    let snap = net.snapshot();
    assert_eq!(snap.tcp_denied, 1);
    assert_eq!(snap.tcp_conns_total, 0);
    let log = net.policy().log_json(None, 20);
    let e = &log["entries"][0];
    assert_eq!(e["action"], "deny");
    assert_eq!(e["proto"], "tcp");
    assert_eq!(e["port"], port);
    assert_eq!(e["reason"], "egress disabled (mode=none)");

    // DNS in `none` mode gets an in-band REFUSED reply, not a timeout.
    let udp = guest.sockets.add(smoltcp::socket::udp::Socket::new(
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
    ));
    {
        let s = guest.sockets.get_mut::<smoltcp::socket::udp::Socket>(udp);
        s.bind(40000).unwrap();
        s.send_slice(&dns_query("example.com", 0x4242), (smol(GUEST_IP), 0))
            .ok();
    }
    let q = dns_query("example.com", 0x4242);
    guest
        .sockets
        .get_mut::<smoltcp::socket::udp::Socket>(udp)
        .send_slice(&q, (smol(std::net::Ipv4Addr::new(10, 0, 2, 3)), 53))
        .unwrap();
    let mut reply = Vec::new();
    let ok = spin(
        || {
            guest.step(&mut net);
            let s = guest.sockets.get_mut::<smoltcp::socket::udp::Socket>(udp);
            if let Ok((b, _)) = s.recv() {
                reply.extend_from_slice(b);
            }
            !reply.is_empty()
        },
        Duration::from_secs(3),
    );
    assert!(ok, "guest must get a REFUSED DNS reply");
    assert_eq!(&reply[0..2], &[0x42, 0x42]);
    assert_eq!(reply[3] & 0x0F, 5, "RCODE=REFUSED");
    assert_eq!(net.snapshot().dns_denied, 1);
    let log = net.policy().log_json(None, 20);
    let reasons: Vec<String> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{}:{}",
                e["proto"].as_str().unwrap_or("?"),
                e["reason"].as_str().unwrap_or("?")
            )
        })
        .collect();
    assert!(
        reasons.iter().any(|r| r == "dns:dns disabled (mode=none)"),
        "{reasons:?}"
    );
}

#[test]
fn policy_allow_filters_dns_and_an_answer_never_opens_the_host() {
    // Fake resolver on loopback: answers every A query with 10.0.2.2 (the
    // gateway alias that reaches the host echo server) and TTL 60.
    let resolver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let rport = resolver.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut b = [0u8; 512];
        while let Ok((n, from)) = resolver.recv_from(&mut b) {
            let reply = dns_reply(&b[..n], [10, 0, 2, 2], 60);
            let _ = resolver.send_to(&reply, from);
        }
    });
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sport = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = srv.accept() {
            let mut buf = [0u8; 32];
            let n = s.read(&mut buf).unwrap_or(0);
            let _ = s.write_all(&buf[..n]);
        }
    });

    let dns_addr = std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, rport);
    let mut net = policy_net("allow:allowed.example", Some(dns_addr));
    let mut guest = Guest::new();

    let udp = guest.sockets.add(smoltcp::socket::udp::Socket::new(
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
        smoltcp::socket::udp::PacketBuffer::new(vec![PacketMetadata::EMPTY], vec![0u8; 4096]),
    ));
    guest
        .sockets
        .get_mut::<smoltcp::socket::udp::Socket>(udp)
        .bind(40001)
        .unwrap();
    let dns_ip = std::net::Ipv4Addr::new(10, 0, 2, 3);
    let mut replies: Vec<Vec<u8>> = Vec::new();
    let mut ask = |guest: &mut Guest, net: &mut NetStack, name: &str, id: u16| {
        let q = dns_query(name, id);
        guest
            .sockets
            .get_mut::<smoltcp::socket::udp::Socket>(udp)
            .send_slice(&q, (smol(dns_ip), 53))
            .unwrap();
        let ok = spin(
            || {
                guest.step(net);
                let s = guest.sockets.get_mut::<smoltcp::socket::udp::Socket>(udp);
                while let Ok((b, _)) = s.recv() {
                    replies.push(b.to_vec());
                }
                replies
                    .iter()
                    .any(|r| r.len() >= 2 && r[0] == (id >> 8) as u8 && r[1] == id as u8)
            },
            Duration::from_secs(3),
        );
        assert!(ok, "no DNS reply for {name}");
        replies
            .iter()
            .find(|r| r[0] == (id >> 8) as u8 && r[1] as u16 == id & 0xFF)
            .unwrap()
            .clone()
    };

    // Disallowed name: REFUSED, no answers, logged.
    let refused = ask(&mut guest, &mut net, "blocked.example", 0x1111);
    assert_eq!(refused[3] & 0x0F, 5, "blocked.example must be REFUSED");
    assert!(flint_net::dns::parse_a_answers(&refused).is_empty());

    // Before any allowed name resolves, the gateway alias is not in the allowlist.
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), sport), 40_102)
            .unwrap();
    }
    let ok = spin(
        || {
            guest.step(&mut net);
            guest.sockets.get_mut::<tcp::Socket>(h).state() == tcp::State::Closed
        },
        Duration::from_secs(3),
    );
    assert!(ok, "connection without an allowlist entry must be reset");
    let log = net.policy().log_json(None, 50);
    assert!(
        log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["proto"] == "dns"
                && e["action"] == "deny"
                && e["domain"] == "blocked.example")
    );

    // Allowed name: answer forwarded, A record (10.0.2.2, TTL 60) granted.
    let answered = ask(&mut guest, &mut net, "api.allowed.example", 0x2222);
    assert_eq!(answered[3] & 0x0F, 0, "allowed name resolves");
    assert_eq!(
        flint_net::dns::parse_a_answers(&answered),
        vec![(std::net::Ipv4Addr::new(10, 0, 2, 2), 60)]
    );
    // Whoever controls the name's DNS must not reach the host's loopback with it.
    let h1 = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h1)
            .connect(cx, (smol(GATEWAY_IP), sport), 40_103)
            .unwrap();
    }
    let ok = spin(
        || {
            guest.step(&mut net);
            guest.sockets.get_mut::<tcp::Socket>(h1).state() == tcp::State::Closed
        },
        Duration::from_secs(3),
    );
    assert!(
        ok,
        "a DNS answer with the gateway's address must not open it"
    );

    // A declared host port does open it, and the audit log has the byte counters.
    let spec = format!("allow:allowed.example,host:{sport}");
    net.policy()
        .set_policy(flint_net::Policy::from_spec(&spec).unwrap());
    let h2 = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h2)
            .connect(cx, (smol(GATEWAY_IP), sport), 40_104)
            .unwrap();
    }
    let mut sent = false;
    let mut got = Vec::new();
    let ok = spin(
        || {
            guest.step(&mut net);
            let s = guest.sockets.get_mut::<tcp::Socket>(h2);
            if s.may_send() && s.can_send() && !sent {
                s.send_slice(b"ping").unwrap();
                sent = true;
            }
            if s.can_recv() {
                let mut b = [0u8; 16];
                if let Ok(n) = s.recv_slice(&mut b) {
                    got.extend_from_slice(&b[..n]);
                }
            }
            got == b"ping"
        },
        Duration::from_secs(3),
    );
    assert!(ok, "declared host port must be reachable; got {got:?}");
    let log = net.policy().log_json(None, 50);
    let entries = log["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["proto"] == "dns"
        && e["action"] == "allow"
        && e["domain"] == "api.allowed.example"));
    let tcp = entries
        .iter()
        .find(|e| e["proto"] == "tcp" && e["action"] == "allow" && e["port"] == sport)
        .expect("allowed tcp entry");
    assert_eq!(tcp["reason"], "host port");
    assert_eq!(tcp["bytes_tx"], 4);
    assert_eq!(tcp["bytes_rx"], 4);
}

#[test]
fn live_policy_update_takes_effect_and_revokes_open_connections() {
    let srv = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut s, _)) = srv.accept() {
                let mut b = [0u8; 16];
                if let Ok(n) = s.read(&mut b)
                    && n > 0
                {
                    let _ = s.write_all(&b[..n]);
                }
            }
        }
    });

    let handle = flint_net::Policy::from_spec("none").unwrap();
    let mut cfg = NetConfig::new(GUEST_MAC, HOST_MAC);
    cfg.policy = handle;
    let mut net = NetStack::new(cfg, Arc::new(NetStats::default())).unwrap();
    let mut guest = Guest::new();

    // Denied under `none`.
    let h = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (smol(GATEWAY_IP), port), 40_110)
            .unwrap();
    }
    assert!(spin(
        || {
            guest.step(&mut net);
            guest.sockets.get_mut::<tcp::Socket>(h).state() == tcp::State::Closed
        },
        Duration::from_secs(3)
    ));

    // Live update: allow the gateway alias; a new connection succeeds.
    net.policy()
        .set_policy(flint_net::Policy::from_spec("allow:10.0.2.2/32").unwrap());
    let h2 = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(h2)
            .connect(cx, (smol(GATEWAY_IP), port), 40_112)
            .unwrap();
    }
    let mut sent = false;
    assert!(spin(
        || {
            guest.step(&mut net);
            let s = guest.sockets.get_mut::<tcp::Socket>(h2);
            if s.may_send() && s.can_send() && !sent {
                s.send_slice(b"x").unwrap();
                sent = true;
            }
            s.can_recv()
        },
        Duration::from_secs(3)
    ));

    // Live update back to `none`: the established connection is revoked (RST).
    net.policy().set_policy(flint_net::Policy::none());
    assert!(
        spin(
            || {
                guest.step(&mut net);
                guest.sockets.get_mut::<tcp::Socket>(h2).state() == tcp::State::Closed
            },
            Duration::from_secs(3)
        ),
        "open connection must be reset when the policy revokes it"
    );
    let log = net.policy().log_json(None, 100);
    let entries = log["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["action"] == "deny" && e["reason"] == "policy updated: revoked")
    );
    assert!(
        entries
            .iter()
            .any(|e| e["action"] == "allow" && e["reason"] == "cidr")
    );
}

#[test]
fn policy_denies_udp_with_icmp_unreachable_and_logs_it() {
    let mut net = policy_net("none", None);
    let dst = std::net::Ipv4Addr::new(93, 184, 216, 34);
    let frame = wire::udp_frame(
        GUEST_MAC,
        HOST_MAC,
        smol(GUEST_IP),
        40009,
        smol(dst),
        4000,
        b"dgram",
    );
    net.on_guest_frame(&frame);
    let out = net.drive();
    // ARP announcements may share the batch; pick the IPv4/ICMP frame.
    let icmp_frames: Vec<&Vec<u8>> = out
        .iter()
        .filter(|f| f.len() > 34 && f[12] == 0x08 && f[13] == 0x00 && f[23] == 1)
        .collect();
    assert_eq!(icmp_frames.len(), 1, "exactly one ICMP error expected");
    let f = icmp_frames[0];
    let ihl = ((f[14] & 0x0F) as usize) * 4;
    let icmp = 14 + ihl;
    assert_eq!(f[14 + 9], 1, "IPv4 protocol must be ICMP");
    assert_eq!(f[icmp], 3, "ICMP type 3 (destination unreachable)");
    assert_eq!(
        f[icmp + 1],
        13,
        "ICMP code 13 (administratively prohibited)"
    );
    // The error quotes the original datagram's addresses.
    let q = &f[icmp + 8..];
    assert_eq!(&q[16..20], &dst.octets());
    assert_eq!(net.snapshot().udp_denied, 1);
    let log = net.policy().log_json(None, 10);
    let e = &log["entries"][0];
    assert_eq!(e["action"], "deny");
    assert_eq!(e["proto"], "udp");
    assert_eq!(e["ip"], "93.184.216.34");
    assert_eq!(e["port"], 4000);
    assert_eq!(e["reason"], "egress disabled (mode=none)");
}

#[test]
fn declared_host_ports_are_reachable_and_nothing_else_on_the_host() {
    // `dev` blocks the gateway; `host:N` opens exactly N (host loopback).
    let open = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    open.set_nonblocking(true).unwrap();
    closed.set_nonblocking(true).unwrap();
    let (op, cp) = (
        open.local_addr().unwrap().port(),
        closed.local_addr().unwrap().port(),
    );
    let mut net = policy_net(&format!("dev,host:{op}"), None);
    let mut guest = Guest::new();
    let a = guest.add_tcp();
    let b = guest.add_tcp();
    {
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(a)
            .connect(cx, (smol(GATEWAY_IP), op), 40_200)
            .unwrap();
        let cx = guest.iface.context();
        guest
            .sockets
            .get_mut::<tcp::Socket>(b)
            .connect(cx, (smol(GATEWAY_IP), cp), 40_201)
            .unwrap();
    }
    let mut accepted = None;
    let ok = spin(
        || {
            guest.step(&mut net);
            if accepted.is_none() {
                accepted = open.accept().ok();
            }
            accepted.is_some()
                && guest.sockets.get_mut::<tcp::Socket>(a).state() == tcp::State::Established
                && guest.sockets.get_mut::<tcp::Socket>(b).state() == tcp::State::Closed
        },
        Duration::from_secs(3),
    );
    assert!(ok, "the declared port connects; the other is reset");
    assert!(
        closed.accept().is_err(),
        "the undeclared port is never dialed"
    );
    let log = net.policy().log_json(None, 20);
    let entries: Vec<(String, u64, String)> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["action"].as_str().unwrap().to_string(),
                e["port"].as_u64().unwrap(),
                e["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(
        entries.contains(&("allow".into(), op as u64, "host port".into())),
        "{entries:?}"
    );
    assert!(
        entries.contains(&("deny".into(), cp as u64, "not in allowlist".into())),
        "{entries:?}"
    );
}
