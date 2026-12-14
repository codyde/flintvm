//! DHCPv4 server: makes stock images (busybox udhcpc, dhcpcd, systemd-networkd)
//! work with zero configuration. We hand out the one address this stack NATs from.
//!
//! Minimal BOOTP/DHCP: parse DISCOVER/REQUEST, reply OFFER/ACK. Broadcast only,
//! no leases file, no relay agents, no INFORM.

use std::net::Ipv4Addr;

pub const SERVER_PORT: u16 = 67;
pub const CLIENT_PORT: u16 = 68;

const MAGIC: [u8; 4] = [99, 130, 83, 99];
const DHCPDISCOVER: u8 = 1;
const DHCPOFFER: u8 = 2;
const DHCPREQUEST: u8 = 3;
const DHCPACK: u8 = 5;

/// What to hand a client.
#[derive(Clone, Copy, Debug)]
pub struct Lease {
    pub client_ip: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub lease_secs: u32,
}

/// Build the reply for a DHCP request payload, or None if it is not a message we
/// answer (not a DISCOVER/REQUEST, wrong op, truncated).
pub fn reply(request: &[u8], lease: Lease) -> Option<Vec<u8>> {
    if request.len() < 240 || request[0] != 1 || request[1] != 1 || request[2] != 6 {
        return None; // BOOTREQUEST over Ethernet/6-byte addresses only
    }
    if request[236..240] != MAGIC {
        return None;
    }
    let msg_type = options(request).find_map(|(code, val)| {
        if code == 53 && !val.is_empty() {
            Some(val[0])
        } else {
            None
        }
    })?;
    let reply_type = match msg_type {
        DHCPDISCOVER => DHCPOFFER,
        DHCPREQUEST => DHCPACK,
        _ => return None,
    };

    let mut out = vec![0u8; 240];
    out[0] = 2; // BOOTREPLY
    out[1] = 1; // htype Ethernet
    out[2] = 6; // hlen
    out[3] = 0;
    // xid (4..8) copied from the request; secs/flags stay zero (broadcast).
    out[4..8].copy_from_slice(&request[4..8]);
    // ciaddr stays zero; yiaddr = the address we hand out.
    out[16..20].copy_from_slice(&lease.client_ip.octets());
    out[20..24].copy_from_slice(&lease.gateway.octets()); // siaddr: next server
    // chaddr: same client hardware address (16 bytes at offset 28).
    out[28..44].copy_from_slice(&request[28..44]);
    out[236..240].copy_from_slice(&MAGIC);

    let mask: Ipv4Addr = prefix_to_mask(lease.prefix_len);
    push_opt(&mut out, 53, &[reply_type]);
    // 54 server identifier must come before 51/58/59 per RFC 2131 ordering advice.
    push_opt(&mut out, 54, &lease.gateway.octets());
    push_opt(&mut out, 51, &lease.lease_secs.to_be_bytes());
    push_opt(&mut out, 58, &(lease.lease_secs / 2).to_be_bytes());
    push_opt(&mut out, 59, &(lease.lease_secs / 8 * 7).to_be_bytes());
    push_opt(&mut out, 1, &mask.octets());
    push_opt(&mut out, 3, &lease.gateway.octets());
    push_opt(&mut out, 6, &lease.dns.octets());
    out.push(255); // end
    if out.len() < 300 {
        out.resize(300, 0); // BOOTP minimum reply size
    }
    Some(out)
}

fn push_opt(out: &mut Vec<u8>, code: u8, val: &[u8]) {
    out.push(code);
    out.push(val.len() as u8);
    out.extend_from_slice(val);
}

fn options(pkt: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut off = 240;
    std::iter::from_fn(move || {
        if off >= pkt.len() {
            return None;
        }
        let code = pkt[off];
        if code == 255 {
            return None;
        }
        if code == 0 {
            off += 1; // pad
            return Some((0, &[][..]));
        }
        if off + 1 >= pkt.len() {
            return None;
        }
        let len = pkt[off + 1] as usize;
        let start = off + 2;
        if start + len > pkt.len() {
            return None;
        }
        off = start + len;
        Some((code, &pkt[start..start + len]))
    })
}

pub fn prefix_to_mask(prefix: u8) -> Ipv4Addr {
    let bits = match prefix {
        0 => 0,
        p if p >= 32 => u32::MAX,
        p => u32::MAX << (32 - p as u32),
    };
    Ipv4Addr::from(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease() -> Lease {
        Lease {
            client_ip: Ipv4Addr::new(10, 0, 2, 15),
            prefix_len: 24,
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            lease_secs: 86_400,
        }
    }

    fn request(msg_type: u8) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        p[0] = 1;
        p[1] = 1;
        p[2] = 6;
        p[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        p[28..34].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x42]);
        p[236..240].copy_from_slice(&MAGIC);
        push_opt(&mut p, 53, &[msg_type]);
        push_opt(&mut p, 55, &[1, 3, 6]);
        p.push(255);
        p
    }

    #[test]
    fn discover_gets_offer_with_lease_and_options() {
        let r = reply(&request(DHCPDISCOVER), lease()).expect("offer");
        assert_eq!(r[0], 2);
        assert_eq!(&r[4..8], &0x1234_5678u32.to_be_bytes());
        assert_eq!(&r[16..20], &[10, 0, 2, 15]);
        assert_eq!(&r[28..34], &[0x02, 0, 0, 0, 0, 0x42]);
        let mut seen = Vec::new();
        for (code, val) in options(&r) {
            seen.push((code, val.to_vec()));
        }
        let has = |c: u8, v: &[u8]| seen.iter().any(|(cc, vv)| *cc == c && vv == v);
        assert!(has(53, &[DHCPOFFER]));
        assert!(has(54, &[10, 0, 2, 2]));
        assert!(has(51, &86_400u32.to_be_bytes()));
        assert!(has(1, &[255, 255, 255, 0]));
        assert!(has(3, &[10, 0, 2, 2]));
        assert!(has(6, &[10, 0, 2, 3]));
        assert!(r.len() >= 300);
    }

    #[test]
    fn request_gets_ack() {
        let r = reply(&request(DHCPREQUEST), lease()).expect("ack");
        assert!(options(&r).any(|(c, v)| c == 53 && v == [DHCPACK]));
    }

    #[test]
    fn other_messages_and_truncated_input_are_ignored() {
        assert!(reply(&request(4), lease()).is_none()); // DHCPDECLINE
        assert!(reply(&[0u8; 10], lease()).is_none());
        let mut bad = request(DHCPDISCOVER);
        bad[236] = 0;
        assert!(reply(&bad, lease()).is_none());
    }

    #[test]
    fn masks() {
        assert_eq!(prefix_to_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(prefix_to_mask(8), Ipv4Addr::new(255, 0, 0, 0));
        assert_eq!(prefix_to_mask(32), Ipv4Addr::new(255, 255, 255, 255));
        assert_eq!(prefix_to_mask(0), Ipv4Addr::new(0, 0, 0, 0));
    }
}
