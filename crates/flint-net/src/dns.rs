//! Minimal DNS message helpers for the egress policy: read the QNAME of an
//! outgoing query, build a REFUSED reply for a denied query, and pull the A
//! records (address + TTL) out of a response.

use std::net::Ipv4Addr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryInfo {
    /// The first question's name, lowercased, no trailing dot.
    pub name: String,
    pub qtype: u16,
    /// Offset just past the first question (name + type + class).
    pub question_end: usize,
}

fn read_name(pkt: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *pkt.get(off)?;
        if len == 0 {
            off += 1;
            if end.is_none() {
                end = Some(off);
            }
            break;
        }
        if len & 0xC0 == 0xC0 {
            let lo = *pkt.get(off + 1)?;
            let target = (((len & 0x3F) as usize) << 8) | lo as usize;
            if end.is_none() {
                end = Some(off + 2);
            }
            jumps += 1;
            if jumps > 16 || target >= pkt.len() {
                return None;
            }
            off = target;
            continue;
        }
        if len & 0xC0 != 0 {
            return None;
        }
        let len = len as usize;
        let label = pkt.get(off + 1..off + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        off += 1 + len;
        if labels.len() > 127 {
            return None;
        }
    }
    Some((labels.join("."), end?))
}

/// Parse the first question of a DNS query. None if the packet is truncated,
/// not a query (QR bit set) or has no question.
pub fn parse_query(pkt: &[u8]) -> Option<QueryInfo> {
    if pkt.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if flags & 0x8000 != 0 {
        return None; // a response, not a query
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    if qdcount == 0 {
        return None;
    }
    let (name, after_name) = read_name(pkt, 12)?;
    if name.is_empty() {
        return None;
    }
    let qtype = u16::from_be_bytes([*pkt.get(after_name)?, *pkt.get(after_name + 1)?]);
    if after_name + 4 > pkt.len() {
        return None;
    }
    Some(QueryInfo {
        name,
        qtype,
        question_end: after_name + 4,
    })
}

/// Build a REFUSED reply to `query`: same ID and RD flag, QR=1, RCODE=5, one
/// question echoed back, no answers.
pub fn refusal_response(query: &[u8], info: &QueryInfo) -> Option<Vec<u8>> {
    if query.len() < 12 || info.question_end > query.len() {
        return None;
    }
    let qflags = u16::from_be_bytes([query[2], query[3]]);
    let rd = qflags & 0x0100;
    let opcode = qflags & 0x7800;
    let flags = 0x8000 | opcode | rd | 0x0080 /* RA */ | 0x0005 /* REFUSED */;
    let mut out = Vec::with_capacity(info.question_end);
    out.extend_from_slice(&query[..2]); // ID
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(&query[12..info.question_end]);
    Some(out)
}

/// Build a local authoritative-style response for a named-network peer. An A
/// question gets the overlay address (or 127.0.0.1 for the VM's own name); any
/// other query type gets NOERROR with no answers, so clients that probe AAAA
/// alongside A do not fall through to the host resolver.
pub fn peer_response(query: &[u8], info: &QueryInfo, ip: Ipv4Addr, ttl: u32) -> Option<Vec<u8>> {
    if query.len() < 12 || info.question_end > query.len() {
        return None;
    }
    let qflags = u16::from_be_bytes([query[2], query[3]]);
    let rd = qflags & 0x0100;
    let opcode = qflags & 0x7800;
    let answer = info.qtype == 1;
    let flags = 0x8000 | opcode | rd | 0x0400 /* AA */ | 0x0080 /* RA */;
    let mut out = Vec::with_capacity(info.question_end + if answer { 16 } else { 0 });
    out.extend_from_slice(&query[..2]);
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&(if answer { 1u16 } else { 0 }).to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(&query[12..info.question_end]);
    if answer {
        // Name pointer to the question at offset 12.
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&1u16.to_be_bytes()); // type A
        out.extend_from_slice(&1u16.to_be_bytes()); // class IN
        out.extend_from_slice(&ttl.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip.octets());
    }
    Some(out)
}

/// All IPv4 A records in a response as (address, TTL seconds).
pub fn parse_a_answers(pkt: &[u8]) -> Vec<(Ipv4Addr, u32)> {
    let mut out = Vec::new();
    if pkt.len() < 12 {
        return out;
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let mut off = 12;
    for _ in 0..qdcount {
        let Some((_, next)) = read_name(pkt, off) else {
            return out;
        };
        off = next + 4;
        if off > pkt.len() {
            return out;
        }
    }
    for _ in 0..ancount {
        let Some((_, next)) = read_name(pkt, off) else {
            return out;
        };
        off = next;
        if off + 10 > pkt.len() {
            return out;
        }
        let rtype = u16::from_be_bytes([pkt[off], pkt[off + 1]]);
        let class = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]);
        let ttl = u32::from_be_bytes([pkt[off + 4], pkt[off + 5], pkt[off + 6], pkt[off + 7]]);
        let rdlen = u16::from_be_bytes([pkt[off + 8], pkt[off + 9]]) as usize;
        let rdata = off + 10;
        if rdata + rdlen > pkt.len() {
            return out;
        }
        if rtype == 1 && class == 1 && rdlen == 4 {
            out.push((
                Ipv4Addr::new(pkt[rdata], pkt[rdata + 1], pkt[rdata + 2], pkt[rdata + 3]),
                ttl,
            ));
        }
        off = rdata + rdlen;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, id: u16) -> Vec<u8> {
        let mut p = vec![
            (id >> 8) as u8,
            id as u8,
            0x01,
            0x00,
            0x00,
            0x01,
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

    #[test]
    fn parses_question_name_and_type() {
        let q = query("Example.COM", 0x1234);
        let info = parse_query(&q).unwrap();
        assert_eq!(info.name, "example.com");
        assert_eq!(info.qtype, 1);
        assert_eq!(info.question_end, q.len());
        assert!(parse_query(&[0u8; 5]).is_none());
        assert!(parse_query(&[]).is_none());
        // A response is not a query.
        let mut r = q.clone();
        r[2] |= 0x80;
        assert!(parse_query(&r).is_none());
    }

    #[test]
    fn refusal_echoes_question_with_rcode_5() {
        let q = query("evil.example", 0xABCD);
        let info = parse_query(&q).unwrap();
        let r = refusal_response(&q, &info).unwrap();
        assert_eq!(&r[0..2], &[0xAB, 0xCD]);
        assert_eq!(r[2] & 0x80, 0x80, "QR=1");
        assert_eq!(r[3] & 0x0F, 5, "RCODE=REFUSED");
        assert_eq!(r[2] & 0x01, 1, "RD copied");
        assert_eq!(u16::from_be_bytes([r[4], r[5]]), 1);
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 0);
        assert_eq!(&r[12..], &q[12..], "question echoed verbatim");
    }

    #[test]
    fn peer_response_answers_a_and_noerrors_other_types() {
        let q = query("db", 0x4242);
        let info = parse_query(&q).unwrap();
        let r = peer_response(&q, &info, Ipv4Addr::new(10, 89, 1, 2), 5).unwrap();
        assert_eq!(&r[0..2], &[0x42, 0x42]);
        assert_eq!(r[3] & 0x0F, 0, "NOERROR");
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
        let answers = parse_a_answers(&r);
        assert_eq!(answers, vec![(Ipv4Addr::new(10, 89, 1, 2), 5)]);
        // AAAA gets NOERROR with zero answers instead of being forwarded.
        let mut q6 = q.clone();
        q6[q.len() - 3] = 28;
        let info6 = parse_query(&q6).unwrap();
        let r6 = peer_response(&q6, &info6, Ipv4Addr::new(10, 89, 1, 2), 5).unwrap();
        assert_eq!(u16::from_be_bytes([r6[6], r6[7]]), 0);
        assert!(parse_a_answers(&r6).is_empty());
    }

    #[test]
    fn extracts_a_records_with_compressed_names_and_ttls() {
        // Header: response to example.com, 2 answers (A + AAAA), 1 question.
        let q = query("example.com", 7);
        let mut p = q.clone();
        p[2] = 0x81;
        p[3] = 0x80;
        p[6] = 0;
        p[7] = 2;
        // Answer 1: name pointer to 0x0c, type A, class IN, TTL 120, rdlen 4, 93.184.216.34
        p.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 93, 184, 216, 34]);
        // Answer 2: AAAA, skipped; TTL 300.
        p.extend_from_slice(&[0xC0, 0x0C, 0, 28, 0, 1, 0, 0, 1, 44, 0, 16]);
        p.extend_from_slice(&[0x26, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        // Third: another A with TTL 60.
        p.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 1, 2, 3, 4]);
        p[7] = 3;
        let a = parse_a_answers(&p);
        assert_eq!(
            a,
            vec![
                (Ipv4Addr::new(93, 184, 216, 34), 120),
                (Ipv4Addr::new(1, 2, 3, 4), 60)
            ]
        );
        // Truncated input never panics.
        for cut in 0..p.len() {
            let _ = parse_a_answers(&p[..cut]);
        }
    }
}
