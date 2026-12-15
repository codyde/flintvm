//! Parse `--publish [ADDR:]HOST:GUEST` specs (and the fork `HOST+:GUEST`
//! per-clone increment syntax), printing the one-line non-loopback warning.

use std::net::Ipv4Addr;

use flint_api::PortMapping;

use crate::error::CliError;

fn parse_parts(spec: &str, allow_plus: bool) -> Result<(PortMapping, String), CliError> {
    let parts: Vec<&str> = spec.split(':').collect();
    let (bind, host_part, guest_part) = match parts.as_slice() {
        [h, g] => (None, *h, *g),
        [b, h, g] => {
            let ip: Ipv4Addr = b.parse().map_err(|e| {
                CliError::new(format!("bad publish address {b:?}: {e}"))
                    .hint("use [ADDR:]HOST:GUEST, e.g. 8080:80 or 127.0.0.1:8080:80")
            })?;
            (Some(ip), *h, *g)
        }
        _ => {
            return Err(CliError::new(format!("bad --publish {spec:?}"))
                .hint("use [ADDR:]HOST:GUEST, e.g. 8080:80 or 0.0.0.0:8080:80"));
        }
    };
    let (host_str, stride) = match host_part.strip_suffix('+') {
        Some(base) if allow_plus => (base, Some(1u16)),
        Some(_) => {
            return Err(CliError::new(format!(
                "the HOST+ form in {spec:?} is only valid for fork/workspace fork"
            ))
            .hint("use HOST:GUEST, e.g. 8080:80"));
        }
        None => (host_part, None),
    };
    let host: u16 = host_str
        .parse()
        .map_err(|_| CliError::new(format!("bad host port {host_str:?} (want 1-65535)")))?;
    let guest: u16 = guest_part
        .parse()
        .map_err(|_| CliError::new(format!("bad guest port {guest_part:?} (want 1-65535)")))?;
    let mapping = PortMapping {
        host,
        guest,
        protocol: None,
        bind: bind.map(|ip| ip.to_string()),
        stride,
    };
    mapping.validate().map_err(|e| {
        CliError::new(format!("bad --publish {spec:?}: {e}"))
            .hint("use [ADDR:]HOST:GUEST, e.g. 8080:80 or 0.0.0.0:8080:80")
    })?;
    let addr = mapping.bind.clone().unwrap_or_else(|| "127.0.0.1".into());
    Ok((mapping, addr))
}

fn warn_if_public(mapping: &PortMapping, addr: &str) {
    if mapping.is_non_loopback() {
        eprintln!(
            "warning: publishing {} on {} (non-loopback) exposes the guest beyond this Mac",
            mapping.guest, addr
        );
    }
}

/// Parse one `--publish`/`-p` mapping for `run`, workspace create or `port add`.
pub fn parse_one(spec: &str) -> Result<PortMapping, CliError> {
    let (mapping, addr) = parse_parts(spec, false)?;
    warn_if_public(&mapping, &addr);
    Ok(mapping)
}

/// Parse repeatable `--publish` mappings.
pub fn parse_many(specs: &[String]) -> Result<Vec<PortMapping>, CliError> {
    specs.iter().map(|s| parse_one(s)).collect()
}

/// Parse fork `--publish` mappings, allowing `HOST+:GUEST` per-clone ports.
pub fn parse_for_fork(specs: &[String], count: u32) -> Result<Vec<PortMapping>, CliError> {
    let count = count.max(1);
    let mut out = Vec::new();
    for spec in specs {
        let (mapping, addr) = parse_parts(spec, true)?;
        if let Some(stride) = mapping.stride {
            let last = mapping.host as u32 + stride as u32 * (count - 1);
            if last > u16::MAX as u32 {
                return Err(CliError::new(format!(
                    "publishing {} for {count} clones overflows host port 65535",
                    mapping.spec()
                ))
                .hint("use a lower base host port or fewer clones"));
            }
        }
        warn_if_public(&mapping, &addr);
        out.push(mapping);
    }
    Ok(out)
}
