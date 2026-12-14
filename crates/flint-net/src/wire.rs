//! Ethernet/IPv4 frame construction for the gateway's own packets: UDP and ICMP
//! replies, and the gratuitous ARP announcements sent after startup. ARP
//! resolution for smoltcp's own traffic is handled by smoltcp.

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    Icmpv4DstUnreachable, Icmpv4Packet, Icmpv4Repr, IpAddress, IpProtocol, Ipv4Address, Ipv4Packet,
    Ipv4Repr, UdpPacket, UdpRepr,
};

/// Ethernet header length.
pub const ETH_HDR_LEN: usize = 14;

/// A parsed Ethernet frame (borrowing the caller's buffer).
pub struct EthFrame<'a> {
    pub dst: [u8; 6],
    pub src: [u8; 6],
    pub ethertype: EthernetProtocol,
    pub payload: &'a [u8],
}

/// Parse an Ethernet II frame. Returns None for runt frames or malformed headers.
pub fn parse_ethernet(frame: &[u8]) -> Option<EthFrame<'_>> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    Some(EthFrame {
        dst: eth.dst_addr().0,
        src: eth.src_addr().0,
        ethertype: eth.ethertype(),
        payload: eth.payload(),
    })
}

/// Parse an IPv4 packet and return its representation plus the L4 payload.
pub fn parse_ipv4(payload: &[u8]) -> Option<(Ipv4Repr, &[u8])> {
    let pkt = Ipv4Packet::new_checked(payload).ok()?;
    let repr = Ipv4Repr::parse(&pkt, &ChecksumCapabilities::default()).ok()?;
    Some((repr, pkt.payload()))
}

/// Build a complete Ethernet + IPv4 frame around an already-checksummed L4 payload.
pub fn ipv4_frame(
    eth_src: [u8; 6],
    eth_dst: [u8; 6],
    src: Ipv4Address,
    dst: Ipv4Address,
    proto: IpProtocol,
    l4: &[u8],
) -> Vec<u8> {
    let repr = Ipv4Repr {
        src_addr: src,
        dst_addr: dst,
        next_header: proto,
        payload_len: l4.len(),
        hop_limit: 64,
    };
    let mut buf = vec![0u8; ETH_HDR_LEN + repr.buffer_len() + l4.len()];
    {
        let mut frame = EthernetFrame::new_unchecked(&mut buf);
        frame.set_src_addr(EthernetAddress(eth_src));
        frame.set_dst_addr(EthernetAddress(eth_dst));
        frame.set_ethertype(EthernetProtocol::Ipv4);
        let mut ip = Ipv4Packet::new_unchecked(frame.payload_mut());
        repr.emit(&mut ip, &ChecksumCapabilities::default());
        ip.payload_mut().copy_from_slice(l4);
    }
    buf
}

/// Build a UDP datagram (header inside, checksum filled) for the given addresses.
pub fn udp_datagram(
    src_port: u16,
    dst_port: u16,
    src: Ipv4Address,
    dst: Ipv4Address,
    payload: &[u8],
) -> Vec<u8> {
    let repr = UdpRepr { src_port, dst_port };
    let mut buf = vec![0u8; repr.header_len() + payload.len()];
    {
        let mut pkt = UdpPacket::new_unchecked(&mut buf);
        repr.emit(
            &mut pkt,
            &IpAddress::Ipv4(src),
            &IpAddress::Ipv4(dst),
            payload.len(),
            |b| b.copy_from_slice(payload),
            &ChecksumCapabilities::default(),
        );
    }
    buf
}

/// Build a full Ethernet frame carrying one UDP datagram.
pub fn udp_frame(
    eth_src: [u8; 6],
    eth_dst: [u8; 6],
    src_ip: Ipv4Address,
    src_port: u16,
    dst_ip: Ipv4Address,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let l4 = udp_datagram(src_port, dst_port, src_ip, dst_ip, payload);
    ipv4_frame(eth_src, eth_dst, src_ip, dst_ip, IpProtocol::Udp, &l4)
}

/// If `payload` is an ICMPv4 echo request, return a full Ethernet frame with the
/// echo reply (same payload, swapped addresses). The gateway answers pings for
/// every address, which is what slirp/qemu user networking does.
pub fn icmp_echo_reply_frame(
    eth_src: [u8; 6],
    eth_dst: [u8; 6],
    src_ip: Ipv4Address,
    dst_ip: Ipv4Address,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let pkt = Icmpv4Packet::new_checked(payload).ok()?;
    let repr = Icmpv4Repr::parse(&pkt, &ChecksumCapabilities::default()).ok()?;
    let (ident, seq_no, data) = match repr {
        Icmpv4Repr::EchoRequest {
            ident,
            seq_no,
            data,
        } => (ident, seq_no, data),
        _ => return None,
    };
    let reply = Icmpv4Repr::EchoReply {
        ident,
        seq_no,
        data,
    };
    let mut l4 = vec![0u8; reply.buffer_len()];
    {
        let mut pkt = Icmpv4Packet::new_unchecked(&mut l4);
        reply.emit(&mut pkt, &ChecksumCapabilities::default());
    }
    // Reply: source is the pinged address, destination the requester.
    Some(ipv4_frame(
        eth_src,
        eth_dst,
        dst_ip,
        src_ip,
        IpProtocol::Icmp,
        &l4,
    ))
}

/// ICMP "communication administratively prohibited" for a refused datagram:
/// quotes the original IP header and the first 8 bytes of its payload, which is
/// what makes a guest's UDP socket fail immediately instead of timing out.
pub fn icmp_prohibited_frame(
    eth_src: [u8; 6],
    eth_dst: [u8; 6],
    reported_src: Ipv4Address,
    guest_ip: Ipv4Address,
    original_ip: &Ipv4Repr,
    original_l4: &[u8],
) -> Vec<u8> {
    let quoted = &original_l4[..original_l4.len().min(8)];
    // The quoted IP header's total length must match what we actually quote:
    // smoltcp's parser (and a strict guest stack) rejects an ICMP error whose
    // embedded header claims more payload than is present.
    let mut header = *original_ip;
    header.payload_len = quoted.len();
    let repr = Icmpv4Repr::DstUnreachable {
        reason: Icmpv4DstUnreachable::CommProhibited,
        header,
        data: quoted,
    };
    let mut l4 = vec![0u8; repr.buffer_len()];
    {
        let mut pkt = Icmpv4Packet::new_unchecked(&mut l4);
        repr.emit(&mut pkt, &ChecksumCapabilities::default());
    }
    ipv4_frame(
        eth_src,
        eth_dst,
        reported_src,
        guest_ip,
        IpProtocol::Icmp,
        &l4,
    )
}

/// Broadcast ARP announcement: "who has `target_ip`? tell `sender_ip`".
///
/// Linux's ARP input path refreshes the cache entry for the *sender* of any
/// received ARP packet, so announcing our gateway/DNS addresses this way repairs
/// a guest that still has an old gateway MAC after a snapshot restore.
pub fn arp_announce(eth_src: [u8; 6], sender_ip: Ipv4Address, target_ip: Ipv4Address) -> Vec<u8> {
    let repr = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: EthernetAddress(eth_src),
        source_protocol_addr: sender_ip,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: target_ip,
    };
    let mut buf = vec![0xAAu8; ETH_HDR_LEN + repr.buffer_len()];
    {
        let mut frame = EthernetFrame::new_unchecked(&mut buf);
        frame.set_src_addr(EthernetAddress(eth_src));
        frame.set_dst_addr(EthernetAddress::BROADCAST);
        frame.set_ethertype(EthernetProtocol::Arp);
        let mut arp = ArpPacket::new_unchecked(frame.payload_mut());
        repr.emit(&mut arp);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
    const GUEST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Address {
        Ipv4Address::new(a, b, c, d)
    }

    #[test]
    fn udp_frame_roundtrips() {
        let src = ip(10, 0, 2, 3);
        let dst = ip(10, 0, 2, 15);
        let frame = udp_frame(HOST_MAC, GUEST_MAC, src, 53, dst, 5555, b"dns!");
        let eth = parse_ethernet(&frame).expect("ethernet");
        assert_eq!(eth.dst, GUEST_MAC);
        assert_eq!(eth.src, HOST_MAC);
        assert_eq!(eth.ethertype, EthernetProtocol::Ipv4);
        let (ipr, l4) = parse_ipv4(eth.payload).expect("ipv4");
        assert_eq!(ipr.src_addr, src);
        assert_eq!(ipr.dst_addr, dst);
        assert_eq!(ipr.next_header, IpProtocol::Udp);
        let udp = UdpPacket::new_checked(l4).unwrap();
        assert_eq!(udp.src_port(), 53);
        assert_eq!(udp.dst_port(), 5555);
        assert_eq!(udp.payload(), b"dns!");
        assert!(udp.verify_checksum(&IpAddress::Ipv4(src), &IpAddress::Ipv4(dst)));
    }

    #[test]
    fn icmp_echo_becomes_reply_with_swapped_addresses() {
        // Build an echo request from the guest to 1.2.3.4.
        let req = Icmpv4Repr::EchoRequest {
            ident: 7,
            seq_no: 3,
            data: b"ping-payload",
        };
        let mut l4 = vec![0u8; req.buffer_len()];
        {
            let mut pkt = Icmpv4Packet::new_unchecked(&mut l4);
            req.emit(&mut pkt, &ChecksumCapabilities::default());
        }
        let frame = ipv4_frame(
            GUEST_MAC,
            HOST_MAC,
            ip(10, 0, 2, 15),
            ip(1, 2, 3, 4),
            IpProtocol::Icmp,
            &l4,
        );
        let eth = parse_ethernet(&frame).unwrap();
        let (ipr, payload) = parse_ipv4(eth.payload).unwrap();
        let reply = icmp_echo_reply_frame(HOST_MAC, GUEST_MAC, ipr.src_addr, ipr.dst_addr, payload)
            .expect("reply built");
        let eth2 = parse_ethernet(&reply).unwrap();
        assert_eq!(eth2.dst, GUEST_MAC);
        let (ipr2, l4b) = parse_ipv4(eth2.payload).unwrap();
        assert_eq!(ipr2.src_addr, ip(1, 2, 3, 4));
        assert_eq!(ipr2.dst_addr, ip(10, 0, 2, 15));
        let rep = Icmpv4Repr::parse(
            &Icmpv4Packet::new_checked(l4b).unwrap(),
            &ChecksumCapabilities::default(),
        )
        .unwrap();
        match rep {
            Icmpv4Repr::EchoReply {
                ident,
                seq_no,
                data,
            } => {
                assert_eq!((ident, seq_no, data), (7, 3, &b"ping-payload"[..]));
            }
            _ => panic!("not an echo reply"),
        }
    }

    #[test]
    fn arp_announcement_parses_back() {
        let f = arp_announce(HOST_MAC, ip(10, 0, 2, 3), ip(10, 0, 2, 15));
        let eth = parse_ethernet(&f).expect("ethernet");
        assert_eq!(eth.dst, [0xff; 6]);
        assert_eq!(eth.src, HOST_MAC);
        assert_eq!(eth.ethertype, EthernetProtocol::Arp);
        match ArpRepr::parse(&ArpPacket::new_checked(eth.payload).unwrap()).unwrap() {
            ArpRepr::EthernetIpv4 {
                operation,
                source_hardware_addr,
                source_protocol_addr,
                target_protocol_addr,
                ..
            } => {
                assert_eq!(operation, ArpOperation::Request);
                assert_eq!(source_hardware_addr, EthernetAddress(HOST_MAC));
                assert_eq!(source_protocol_addr, ip(10, 0, 2, 3));
                assert_eq!(target_protocol_addr, ip(10, 0, 2, 15));
            }
            _ => panic!("unexpected ARP variant"),
        }
    }

    #[test]
    fn icmp_prohibited_quotes_the_original_datagram() {
        let udp = udp_datagram(5000, 443, ip(10, 0, 2, 15), ip(93, 184, 216, 34), b"hello");
        let orig = ipv4_frame(
            GUEST_MAC,
            HOST_MAC,
            ip(10, 0, 2, 15),
            ip(93, 184, 216, 34),
            IpProtocol::Udp,
            &udp,
        );
        let (orig_ip, orig_l4) = parse_ipv4(&orig[ETH_HDR_LEN..]).unwrap();
        let orig_l4 = orig_l4.to_vec();
        let frame = icmp_prohibited_frame(
            HOST_MAC,
            GUEST_MAC,
            ip(93, 184, 216, 34),
            ip(10, 0, 2, 15),
            &orig_ip,
            &orig_l4,
        );
        let eth = parse_ethernet(&frame).unwrap();
        let (ipr, l4) = parse_ipv4(eth.payload).unwrap();
        assert_eq!(ipr.src_addr, ip(93, 184, 216, 34));
        assert_eq!(ipr.dst_addr, ip(10, 0, 2, 15));
        assert_eq!(ipr.next_header, IpProtocol::Icmp);
        let rep = Icmpv4Repr::parse(
            &Icmpv4Packet::new_checked(l4).unwrap(),
            &ChecksumCapabilities::default(),
        )
        .unwrap();
        match rep {
            Icmpv4Repr::DstUnreachable {
                reason,
                header,
                data,
            } => {
                assert_eq!(reason, Icmpv4DstUnreachable::CommProhibited);
                assert_eq!(header.dst_addr, ip(93, 184, 216, 34));
                assert_eq!(header.next_header, IpProtocol::Udp);
                assert_eq!(data.len(), 8);
                assert_eq!(&data[..2], &5000u16.to_be_bytes()); // source port of the quoted UDP header
            }
            _ => panic!("not a destination-unreachable"),
        }
    }

    #[test]
    fn runt_frames_are_rejected() {
        assert!(parse_ethernet(&[0u8; 8]).is_none());
        assert!(parse_ethernet(&[0u8; 14]).is_some());
        assert!(parse_ipv4(&[0u8; 10]).is_none());
    }
}
