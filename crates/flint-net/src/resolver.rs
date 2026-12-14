//! Host resolver discovery.
//!
//! macOS does not necessarily keep `/etc/resolv.conf` in sync with the system
//! resolver, so prefer `scutil --dns` and fall back to the file. Only IPv4
//! resolvers are usable from our NAT (the guest has no IPv6 configured).
//!
//! This runs at VM startup, before the VMM applies its Seatbelt profile (which
//! denies `process-exec`), so spawning `scutil` is fine.

use std::net::Ipv4Addr;
use std::process::Command;

/// Up to three IPv4 resolvers, in preference order. Falls back to public
/// resolvers if the host exposes none (with a warning) so guests still get DNS.
pub fn host_resolvers() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for ip in scutil_dns().into_iter().chain(resolv_conf()) {
        if !out.contains(&ip) {
            out.push(ip);
        }
        if out.len() == 3 {
            return out;
        }
    }
    if out.is_empty() {
        log::warn!(
            "flint-net: no IPv4 host resolver found (scutil/resolv.conf); \
             falling back to 1.1.1.1 and 8.8.8.8 for guest DNS"
        );
        out = vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];
    }
    out
}

fn scutil_dns() -> Vec<Ipv4Addr> {
    let Ok(out) = Command::new("/usr/sbin/scutil").arg("--dns").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_scutil(&String::from_utf8_lossy(&out.stdout))
}

/// Pull `nameserver[n] : <ip>` lines, keeping IPv4 only, in file order.
fn parse_scutil(text: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("nameserver[") {
            continue;
        }
        let Some((_, val)) = line.split_once(':') else {
            continue;
        };
        if let Ok(ip) = val.trim().parse::<Ipv4Addr>()
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

fn resolv_conf() -> Vec<Ipv4Addr> {
    let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("nameserver") else {
            continue;
        };
        if let Ok(ip) = rest.trim().parse::<Ipv4Addr>()
            && !ip.is_loopback()
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scutil_output_is_parsed_in_order_and_v4_only() {
        let text = "\
resolver #1
  search domain[0] : lan
  nameserver[0] : 192.168.1.1
  nameserver[1] : fd7a:115c:a1e0::53
  if_index : 14 (en0)
resolver #2
  nameserver[0] : 8.8.8.8
";
        assert_eq!(
            parse_scutil(text),
            vec![Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(8, 8, 8, 8)]
        );
    }

    #[test]
    fn scutil_garbage_is_ignored() {
        assert!(parse_scutil("nameserver[0] : not-an-ip\nhello").is_empty());
        assert!(parse_scutil("").is_empty());
    }

    #[test]
    fn discovery_returns_something() {
        // On both macOS and Linux CI this must produce a usable list.
        assert!(!host_resolvers().is_empty());
    }
}
