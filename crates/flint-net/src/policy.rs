//! Per-VM egress policy.
//!
//! A policy is one of three modes:
//!
//! * `full` — everything is allowed except the host's LAN, link-local, loopback
//!   (other than the gateway's own virtual subnet) and metadata ranges, which
//!   need `allow_lan` (or, in `allow` mode, an explicit CIDR);
//! * `none` — no egress at all (DNS is answered REFUSED, TCP gets RST, UDP gets
//!   ICMP unreachable). Host port forwards into the guest keep working;
//! * `allow` — only listed domains (resolved through the gateway's DNS filter,
//!   whose answer IPs become allowed for a TTL), explicit CIDRs, and optionally
//!   a port set.
//!
//! Any mode can also carry `host_ports` (`dev,host:11435`): TCP to the gateway
//! (`10.0.2.2`, the host's loopback) on exactly those ports, on top of the mode.
//! `host:none` closes the gateway in `full` mode too (it is open there by
//! default): the internet, but nothing on the host beyond its `host_ports`
//! (a plugin's `full` egress grant is `full,host:none[,host:PORT…]`). DNS
//! through the gateway's resolver alias keeps working.
//!
//! The allowed set is evaluated per connection (and re-evaluated when the policy
//! changes: `PolicyHandle::generation` bumps and the stack drops what is no
//! longer allowed).

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::audit::AuditLog;

pub const PRESETS_EMBEDDED: &str = include_str!("../presets.json");
pub const DEFAULT_MAX_TTL_S: u32 = 300;

// ------------------------------------------------------------------------- CIDR

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cidr {
    pub net: u32,
    pub prefix: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => {
                let p: u8 = p
                    .parse()
                    .map_err(|_| format!("bad CIDR {s:?}: prefix must be 0..=32"))?;
                (a, p)
            }
            None => (s, 32),
        };
        if prefix > 32 {
            return Err(format!("bad CIDR {s:?}: prefix must be 0..=32"));
        }
        let ip: Ipv4Addr = addr
            .parse()
            .map_err(|_| format!("bad CIDR {s:?}: {addr:?} is not an IPv4 address"))?;
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix as u32)
        };
        Ok(Self {
            net: u32::from(ip) & mask,
            prefix,
        })
    }

    pub fn from_ip(ip: Ipv4Addr, prefix: u8) -> Self {
        let mask = if prefix == 0 {
            0
        } else if prefix >= 32 {
            u32::MAX
        } else {
            u32::MAX << (32 - prefix as u32)
        };
        Self {
            net: u32::from(ip) & mask,
            prefix,
        }
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = if self.prefix == 0 {
            0
        } else {
            u32::MAX << (32 - self.prefix as u32)
        };
        (u32::from(ip) & mask) == self.net
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.net), self.prefix)
    }
}

// ------------------------------------------------------------------- host names

/// Normalize a DNS name: lowercase, no trailing dot.
pub fn normalize_host(h: &str) -> String {
    let mut s = h.trim().to_ascii_lowercase();
    while s.ends_with('.') {
        s.pop();
    }
    s
}

/// Does `pattern` match `host`?
///
/// * `example.com` matches `example.com` and any subdomain (`api.example.com`);
/// * `*.example.com` matches subdomains only;
/// * matching is case-insensitive and ignores a trailing dot.
pub fn domain_matches(pattern: &str, host: &str) -> bool {
    let pat = normalize_host(pattern);
    let h = normalize_host(host);
    if pat.is_empty() || h.is_empty() {
        return false;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        if suffix.is_empty() || h.len() <= suffix.len() + 1 {
            return false;
        }
        return h.ends_with(suffix) && h.as_bytes()[h.len() - suffix.len() - 1] == b'.';
    }
    if h == pat {
        return true;
    }
    h.len() > pat.len() && h.ends_with(&pat) && h.as_bytes()[h.len() - pat.len() - 1] == b'.'
}

fn valid_domain(d: &str) -> bool {
    if d.is_empty() || d.len() > 253 {
        return false;
    }
    let body = d.strip_prefix("*.").unwrap_or(d);
    if body.is_empty() || body.starts_with('.') || body.ends_with('.') || body.contains("..") {
        return false;
    }
    body.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'_'
    })
}

// ---------------------------------------------------------------------- presets

/// Preset table from disk: `$FLINTVM_NET_PRESETS`, `$FLINTVM_ASSETS/presets.json`,
/// `<exe>/../share/flintvm/presets.json` (release layout), `~/.flintvm/assets/`.
fn disk_presets() -> Option<Value> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(p) = flint_api::env::var_os("NET_PRESETS") {
        candidates.push(std::path::PathBuf::from(p));
    }
    candidates.extend(
        flint_api::asset_dirs()
            .into_iter()
            .map(|dir| dir.join("presets.json")),
    );
    candidates
        .into_iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// The preset table: `$FLINTVM_NET_PRESETS`, the installed `presets.json`, or the
/// compiled-in copy.
pub fn preset_items(name: &str) -> Option<Vec<String>> {
    let value: Value = disk_presets()
        .unwrap_or_else(|| serde_json::from_str(PRESETS_EMBEDDED).expect("embedded presets"));
    let obj = value.as_object()?;
    let get = |k: &str| -> Vec<String> {
        obj.get(k)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    match name {
        "dev" => Some(get("dev")),
        "llm" => {
            let mut v = get("dev");
            v.extend(get("llm"));
            Some(v)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------- policy

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Full,
    None,
    Allow,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Full => "full",
            Mode::None => "none",
            Mode::Allow => "allow",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub mode: Mode,
    pub domains: Vec<String>,
    pub cidrs: Vec<Cidr>,
    /// Destination ports allowed for domain/CIDR entries; empty = any port.
    pub ports: Vec<u16>,
    /// Lift the default LAN/metadata block in `full` mode (and allow LAN IPs a
    /// DNS grant resolves to in `allow` mode). In `allow` mode it never grants
    /// an IP by itself: an explicit CIDR or a DNS grant is still required.
    pub allow_lan: bool,
    /// Upper bound on how long a DNS answer keeps its IPs allowed.
    pub max_ttl_s: u32,
    /// Host-loopback TCP ports reachable at the gateway in any mode (a plugin's
    /// declared `host_ports`). Nothing else on the host is opened by them.
    pub host_ports: Vec<u16>,
    /// `host:none`: the gateway (the host's loopback) is closed except for
    /// `host_ports`, whatever the mode or the CIDRs say.
    pub close_host: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self::full()
    }
}

impl Policy {
    pub fn full() -> Self {
        Self {
            mode: Mode::Full,
            domains: Vec::new(),
            cidrs: Vec::new(),
            ports: Vec::new(),
            allow_lan: false,
            max_ttl_s: DEFAULT_MAX_TTL_S,
            host_ports: Vec::new(),
            close_host: false,
        }
    }

    pub fn none() -> Self {
        Self {
            mode: Mode::None,
            ..Self::full()
        }
    }

    fn allow_empty() -> Self {
        Self {
            mode: Mode::Allow,
            ..Self::full()
        }
    }

    /// Parse `full`, `none`, `dev`, `llm` or `allow:<item>,<item>...` where an
    /// item is a domain (`github.com`, `*.github.com`), a preset name, a CIDR
    /// (`10.0.2.2/32`, `1.2.3.4`), `cidr:...`, `port:443`, or `host:11435` (a
    /// host-loopback TCP port). A mode may be followed by host ports only:
    /// `dev,host:11435`, `none,host:11435`.
    pub fn from_spec(spec: &str) -> Result<Self, String> {
        let s = spec.trim().to_ascii_lowercase();
        if !s.starts_with("allow:")
            && let Some((mode, rest)) = s.split_once(',')
        {
            let mut p = Self::from_spec(mode)?;
            for item in rest.split(',').map(str::trim) {
                if !item.starts_with("host:") {
                    return Err(format!(
                        "bad network policy {s:?}: after a mode only host:PORT items may follow"
                    ));
                }
                p.apply_item(item)?;
            }
            return Ok(p.finish());
        }
        match s.as_str() {
            "" | "full" | "user" => Ok(Self::full()),
            "none" => Ok(Self::none()),
            "allow" => Ok(Self::allow_empty()),
            "dev" | "llm" => {
                let mut p = Self::allow_empty();
                p.apply_item(&s)?;
                Ok(p.finish())
            }
            other if other.starts_with("allow:") => {
                let mut p = Self::allow_empty();
                for item in other["allow:".len()..].split(',').map(str::trim) {
                    if !item.is_empty() {
                        p.apply_item(item)?;
                    }
                }
                Ok(p.finish())
            }
            other => Err(format!(
                "unknown network policy {other:?}: use full, none, dev, llm, or allow:<domains|cidrs|port:N>"
            )),
        }
    }

    /// Accept a JSON object, a JSON string (a spec), `@file`, a path to a JSON
    /// file, or a spec string.
    pub fn parse_arg(arg: &str) -> Result<Self, String> {
        let t = arg.trim();
        if let Some(path) = t.strip_prefix('@') {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("net policy file {path:?}: {e}"))?;
            return Self::parse_json_str(&text);
        }
        if t.starts_with('{') || t.starts_with('"') {
            return Self::parse_json_str(t);
        }
        if !t.is_empty() && !t.contains(char::is_whitespace) && std::path::Path::new(t).is_file() {
            let text =
                std::fs::read_to_string(t).map_err(|e| format!("net policy file {t:?}: {e}"))?;
            return Self::parse_json_str(&text);
        }
        Self::from_spec(t)
    }

    pub fn parse_json_str(text: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("net policy JSON: {e}"))?;
        Self::from_json(&v)
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        if let Some(s) = v.as_str() {
            return Self::from_spec(s);
        }
        let obj = v
            .as_object()
            .ok_or_else(|| "net policy must be a JSON object or a mode string".to_string())?;
        let mode_s = obj.get("mode").and_then(|m| m.as_str()).unwrap_or("allow");
        let mut p = match mode_s.trim().to_ascii_lowercase().as_str() {
            "full" | "user" => Self::full(),
            "none" => Self::none(),
            "allow" | "" => Self::allow_empty(),
            other => Self::from_spec(other)?,
        };
        if let Some(b) = obj.get("allow_lan").and_then(|b| b.as_bool()) {
            p.allow_lan = b;
        }
        if let Some(b) = obj.get("close_host").and_then(|b| b.as_bool()) {
            p.close_host = b;
        }
        if let Some(t) = obj.get("max_ttl_s").and_then(|t| t.as_u64()) {
            p.max_ttl_s = t.clamp(1, 86_400) as u32;
        }
        let nested = obj.get("allow").and_then(|a| a.as_object());
        for src in [Some(obj), nested].into_iter().flatten() {
            if let Some(arr) = src.get("domains").and_then(|a| a.as_array()) {
                for d in arr {
                    let s = d
                        .as_str()
                        .ok_or_else(|| "domains must be strings".to_string())?;
                    p.apply_domain(s)?;
                }
            }
            if let Some(arr) = src.get("cidrs").and_then(|a| a.as_array()) {
                for c in arr {
                    let s = c
                        .as_str()
                        .ok_or_else(|| "cidrs must be strings".to_string())?;
                    p.cidrs.push(Cidr::parse(s)?);
                }
            }
            for (key, out) in [("ports", &mut p.ports), ("host_ports", &mut p.host_ports)] {
                if let Some(arr) = src.get(key).and_then(|a| a.as_array()) {
                    for n in arr {
                        let n = n
                            .as_u64()
                            .filter(|n| (1..=65_535).contains(n))
                            .ok_or_else(|| format!("{key} must be integers 1..=65535"))?;
                        out.push(n as u16);
                    }
                }
            }
        }
        Ok(p.finish())
    }

    /// Canonical JSON form (the schema documented in docs/NETWORKING.md).
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "mode": self.mode.as_str(),
            "allow": {
                "domains": self.domains,
                "cidrs": self.cidrs.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
                "ports": self.ports,
            },
            "allow_lan": self.allow_lan,
            "max_ttl_s": self.max_ttl_s,
        });
        if !self.host_ports.is_empty() {
            v["host_ports"] = json!(self.host_ports);
        }
        if self.close_host {
            v["close_host"] = json!(true);
        }
        v
    }

    fn apply_item(&mut self, item: &str) -> Result<(), String> {
        let item = item.trim().to_ascii_lowercase();
        if item.is_empty() {
            return Ok(());
        }
        if let Some(port) = item.strip_prefix("port:") {
            let p: u16 = port
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("bad port in network policy: {item:?}"))?;
            self.ports.push(p);
            return Ok(());
        }
        if item == "host:none" {
            self.close_host = true;
            return Ok(());
        }
        if let Some(port) = item.strip_prefix("host:") {
            let p: u16 = port
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("bad host port in network policy: {item:?}"))?;
            self.host_ports.push(p);
            return Ok(());
        }
        if let Some(c) = item.strip_prefix("cidr:") {
            self.cidrs.push(Cidr::parse(c)?);
            return Ok(());
        }
        if item == "dev" || item == "llm" {
            let items = preset_items(&item).ok_or_else(|| format!("missing preset {item:?}"))?;
            for sub in items {
                self.apply_item(&sub)?;
            }
            return Ok(());
        }
        if item.contains('/') || item.parse::<Ipv4Addr>().is_ok() {
            self.cidrs.push(Cidr::parse(&item)?);
            return Ok(());
        }
        self.apply_domain(&item)
    }

    fn apply_domain(&mut self, d: &str) -> Result<(), String> {
        let d = normalize_host(d);
        if !valid_domain(&d) {
            return Err(format!("bad domain in network policy: {d:?}"));
        }
        self.domains.push(d);
        Ok(())
    }

    fn finish(mut self) -> Self {
        self.domains.sort();
        self.domains.dedup();
        self.ports.sort_unstable();
        self.ports.dedup();
        self.host_ports.sort_unstable();
        self.host_ports.dedup();
        self.cidrs.sort_by_key(|c| (c.net, c.prefix));
        self.cidrs.dedup();
        self.max_ttl_s = self.max_ttl_s.clamp(1, 86_400);
        self
    }

    /// One-line description for banners and `flintvm ls`-style output.
    pub fn summary(&self) -> String {
        let base = self.mode_summary();
        if self.host_ports.is_empty() {
            return base;
        }
        let ports: Vec<String> = self.host_ports.iter().map(u16::to_string).collect();
        format!("{base} + host port {}", ports.join(","))
    }

    fn mode_summary(&self) -> String {
        match self.mode {
            Mode::Full => match (self.allow_lan, self.close_host) {
                (true, _) => "full (LAN allowed)".to_string(),
                (false, true) => "full (host closed)".to_string(),
                (false, false) => "full".to_string(),
            },
            Mode::None => "none".to_string(),
            Mode::Allow => {
                let mut parts = Vec::new();
                if !self.domains.is_empty() {
                    parts.push(format!("{} domains", self.domains.len()));
                }
                if !self.cidrs.is_empty() {
                    parts.push(format!("{} cidrs", self.cidrs.len()));
                }
                if !self.ports.is_empty() {
                    parts.push(format!(
                        "ports {}",
                        self.ports
                            .iter()
                            .map(u16::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    ));
                }
                if parts.is_empty() {
                    "allow (nothing)".to_string()
                } else {
                    format!("allow ({})", parts.join(", "))
                }
            }
        }
    }
}

// ------------------------------------------------------------ default blocks

fn blocked_ranges() -> &'static [Cidr] {
    static RANGES: std::sync::OnceLock<Vec<Cidr>> = std::sync::OnceLock::new();
    RANGES.get_or_init(|| {
        [
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "169.254.0.0/16",
            "100.64.0.0/10",
            "127.0.0.0/8",
            "0.0.0.0/8",
            "192.0.0.0/24",
            "198.18.0.0/15",
            "224.0.0.0/4",
            "240.0.0.0/4",
        ]
        .iter()
        .map(|s| Cidr::parse(s).expect("static CIDR"))
        .collect()
    })
}

/// Well-known public DNS / DoH / DoT resolvers. In `allow` mode a DNS-derived
/// grant never covers these; only an explicit CIDR entry does.
fn known_resolvers() -> &'static HashSet<Ipv4Addr> {
    static SET: std::sync::OnceLock<HashSet<Ipv4Addr>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        [
            "1.1.1.1",
            "1.0.0.1",
            "8.8.8.8",
            "8.8.4.4",
            "8.26.56.26",
            "8.20.247.20",
            "9.9.9.9",
            "149.112.112.112",
            "208.67.222.222",
            "208.67.220.220",
            "4.2.2.1",
            "4.2.2.2",
            "4.2.2.3",
            "4.2.2.4",
            "4.2.2.5",
            "4.2.2.6",
            "64.6.64.6",
            "64.6.65.6",
            "77.88.8.8",
            "77.88.8.1",
            "76.76.2.0",
            "76.76.10.0",
            "94.140.14.14",
            "94.140.15.15",
            "185.222.222.222",
            "45.90.28.0",
            "45.90.30.0",
            "156.154.70.1",
            "156.154.71.1",
            "84.200.69.80",
            "84.200.70.40",
            "195.46.39.39",
            "195.46.39.40",
            "216.146.35.35",
            "216.146.36.36",
            "198.101.242.72",
            "23.253.163.53",
            "194.242.2.2",
            "194.242.2.3",
            "194.242.2.4",
        ]
        .iter()
        .map(|s| s.parse().expect("static IP"))
        .collect()
    })
}

/// A LAN, link-local, loopback, CGNAT, multicast or metadata destination. The
/// gateway's own virtual subnet (10.0.2.0/24 by default) is not "LAN": it is the
/// guest's gateway and DNS alias.
pub fn is_blocked_lan(ip: Ipv4Addr, virtual_net: Cidr) -> bool {
    if virtual_net.contains(ip) {
        return false;
    }
    blocked_ranges().iter().any(|c| c.contains(ip))
}

/// An address that means "this host" when the host connects to it.
fn is_loopback(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.octets()[0] == 0
}

pub fn is_known_resolver(ip: Ipv4Addr) -> bool {
    known_resolvers().contains(&ip)
}

// ---------------------------------------------------------------- decisions

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub allow: bool,
    pub reason: &'static str,
}

impl Decision {
    fn allow(reason: &'static str) -> Self {
        Self {
            allow: true,
            reason,
        }
    }
    fn deny(reason: &'static str) -> Self {
        Self {
            allow: false,
            reason,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DnsGrant {
    pub expires_ms: u64,
    pub domain: String,
}

/// Mutable policy state shared between the net thread and the VMM control
/// socket (live policy updates, audit log).
pub struct PolicyState {
    pub policy: Policy,
    pub dns: HashMap<Ipv4Addr, DnsGrant>,
    pub generation: u64,
    pub audit: AuditLog,
}

#[derive(Clone)]
pub struct PolicyHandle {
    inner: Arc<Mutex<PolicyState>>,
    virtual_net: Cidr,
    gateway: Ipv4Addr,
}

impl PolicyHandle {
    pub fn new(policy: Policy, gateway_ip: Ipv4Addr, prefix_len: u8) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PolicyState {
                policy,
                dns: HashMap::new(),
                generation: 1,
                audit: AuditLog::default(),
            })),
            virtual_net: Cidr::from_ip(gateway_ip, prefix_len),
            gateway: gateway_ip,
        }
    }

    pub fn virtual_net(&self) -> Cidr {
        self.virtual_net
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().unwrap().generation
    }

    pub fn policy(&self) -> Policy {
        self.inner.lock().unwrap().policy.clone()
    }

    pub fn is_allow(&self) -> bool {
        self.inner.lock().unwrap().policy.mode == Mode::Allow
    }

    /// Install a new policy. DNS grants derived from domains that are no longer
    /// allowed are dropped; `generation` bumps so the stack revokes established
    /// connections that are no longer permitted.
    pub fn set_policy(&self, policy: Policy) -> Policy {
        let mut st = self.inner.lock().unwrap();
        let keep = |d: &str| match policy.mode {
            Mode::Allow => policy.domains.iter().any(|p| domain_matches(p, d)),
            _ => false,
        };
        st.dns.retain(|_, g| keep(&g.domain));
        st.policy = policy.clone();
        st.generation += 1;
        policy
    }

    /// Install from a spec string or JSON (`full`, `allow:...`, {...}).
    pub fn set_spec(&self, spec: &str) -> Result<Policy, String> {
        let p = Policy::from_spec(spec)?;
        Ok(self.set_policy(p))
    }

    pub fn policy_json(&self) -> Value {
        let st = self.inner.lock().unwrap();
        let mut v = st.policy.to_json();
        if let Some(o) = v.as_object_mut() {
            o.insert("generation".into(), json!(st.generation));
            o.insert("dns_grants".into(), json!(st.dns.len()));
            o.insert("summary".into(), json!(st.policy.summary()));
        }
        v
    }

    /// Check a UDP/ICMP destination (port 0 = any-port probe, e.g. ICMP).
    pub fn check_ip_port(&self, ip: Ipv4Addr, port: u16, now_ms: u64) -> Decision {
        let st = self.inner.lock().unwrap();
        st.check(&self.virtual_net, self.gateway, ip, port, now_ms)
    }

    /// Check a TCP destination: like `check_ip_port`, plus the policy's
    /// `host_ports` at the gateway (host loopback), whatever the mode.
    pub fn check_tcp(&self, ip: Ipv4Addr, port: u16, now_ms: u64) -> Decision {
        let st = self.inner.lock().unwrap();
        if ip == self.gateway && port != 0 && st.policy.host_ports.contains(&port) {
            return Decision::allow("host port");
        }
        st.check(&self.virtual_net, self.gateway, ip, port, now_ms)
    }

    /// Check a DNS name (the query's QNAME).
    pub fn check_dns(&self, host: &str) -> Decision {
        let st = self.inner.lock().unwrap();
        st.check_dns(host)
    }

    /// Record DNS answer IPs for an allowed name, each for its TTL (capped by
    /// `max_ttl_s`). Only meaningful in `allow` mode.
    pub fn grant_dns(&self, ips: &[(Ipv4Addr, u32)], domain: &str, now_ms: u64) {
        let mut st = self.inner.lock().unwrap();
        if st.policy.mode != Mode::Allow {
            return;
        }
        let cap = st.policy.max_ttl_s;
        for (ip, ttl) in ips {
            let ttl = (*ttl).clamp(1, cap);
            if st.dns.len() >= 4096 {
                let now = now_ms;
                st.dns.retain(|_, g| now < g.expires_ms);
                if st.dns.len() >= 4096 {
                    continue;
                }
            }
            st.dns.insert(
                *ip,
                DnsGrant {
                    expires_ms: now_ms + u64::from(ttl) * 1000,
                    domain: domain.to_string(),
                },
            );
        }
    }

    /// The domain a currently valid DNS grant for `ip` came from.
    pub fn grant_for(&self, ip: Ipv4Addr, now_ms: u64) -> Option<String> {
        let st = self.inner.lock().unwrap();
        st.dns
            .get(&ip)
            .filter(|g| now_ms < g.expires_ms)
            .map(|g| g.domain.clone())
    }

    // -- audit -------------------------------------------------------------

    pub fn audit_push(
        &self,
        action: &str,
        proto: &str,
        ip: &str,
        port: u16,
        domain: Option<&str>,
        reason: &str,
    ) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .audit
            .push(action, proto, ip, port, domain, reason)
    }

    pub fn audit_update(&self, seq: u64, bytes_tx: u64, bytes_rx: u64) {
        self.inner
            .lock()
            .unwrap()
            .audit
            .update_bytes(seq, bytes_tx, bytes_rx);
    }

    pub fn log_json(&self, since: Option<u64>, limit: usize) -> Value {
        let st = self.inner.lock().unwrap();
        let entries = st.audit.since(since, limit);
        let next = entries.last().map(|e| e.seq).or(since);
        json!({
            "ok": true,
            "entries": entries,
            "next": next,
            "dropped": st.audit.dropped(),
            "stored": st.audit.len(),
        })
    }

    pub fn audit_len(&self) -> usize {
        self.inner.lock().unwrap().audit.len()
    }
}

impl PolicyState {
    fn check(
        &self,
        vnet: &Cidr,
        gateway: Ipv4Addr,
        ip: Ipv4Addr,
        port: u16,
        now_ms: u64,
    ) -> Decision {
        // The gateway is the host's loopback. Connecting to a loopback address would reach
        // the same services past the rules for the gateway, and no guest needs to.
        if is_loopback(ip) {
            return Decision::deny("lan/metadata range blocked");
        }
        if self.policy.close_host && ip == gateway {
            return Decision::deny("host closed (declared host ports only)");
        }
        match self.policy.mode {
            Mode::Full => {
                if is_blocked_lan(ip, *vnet) && !self.policy.allow_lan {
                    Decision::deny("lan/metadata range blocked")
                } else {
                    Decision::allow("full")
                }
            }
            Mode::None => Decision::deny("egress disabled (mode=none)"),
            Mode::Allow => {
                if !self.policy.ports.is_empty() && port != 0 && !self.policy.ports.contains(&port)
                {
                    return Decision::deny("port not allowed");
                }
                // A range opens addresses on the network, not the host that happens to be
                // in it: that takes the gateway's exact address.
                let covers = |c: &Cidr| c.contains(ip) && (ip != gateway || c.prefix == 32);
                if self.policy.cidrs.iter().any(covers) {
                    return Decision::allow("cidr");
                }
                if is_known_resolver(ip) {
                    return Decision::deny("known DNS/DoH resolver blocked by IP");
                }
                if is_blocked_lan(ip, *vnet) && !self.policy.allow_lan {
                    return Decision::deny("lan/metadata range blocked");
                }
                if let Some(g) = self.dns.get(&ip)
                    && now_ms < g.expires_ms
                {
                    // An allowed name may resolve to any address its owner likes, so an
                    // answer never opens the host itself, whatever `allow_lan` says.
                    if vnet.contains(ip) {
                        return Decision::deny("host address not opened by dns");
                    }
                    return Decision::allow("dns");
                }
                Decision::deny("not in allowlist")
            }
        }
    }

    fn check_dns(&self, host: &str) -> Decision {
        match self.policy.mode {
            Mode::Full => Decision::allow("full"),
            Mode::None => Decision::deny("dns disabled (mode=none)"),
            Mode::Allow => {
                if self.policy.domains.iter().any(|p| domain_matches(p, host)) {
                    Decision::allow("allowlist")
                } else {
                    Decision::deny("domain not in allowlist")
                }
            }
        }
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn domain_matching_rules() {
        // Exact entry matches itself and subdomains, not look-alike suffixes.
        assert!(domain_matches("github.com", "github.com"));
        assert!(domain_matches("github.com", "api.github.com"));
        assert!(domain_matches("github.com", "a.b.github.com"));
        assert!(domain_matches("GitHub.COM", "API.github.com."));
        assert!(!domain_matches("github.com", "notgithub.com"));
        assert!(!domain_matches("github.com", "github.com.evil.net"));
        // Wildcard matches subdomains only.
        assert!(domain_matches("*.github.com", "api.github.com"));
        assert!(domain_matches("*.github.com", "x.y.github.com"));
        assert!(!domain_matches("*.github.com", "github.com"));
        assert!(!domain_matches("*.github.com", "notgithub.com"));
        assert!(!domain_matches("", "github.com"));
        assert!(!domain_matches("github.com", ""));
    }

    #[test]
    fn cidr_parsing_and_matching() {
        let c = Cidr::parse("192.168.1.0/24").unwrap();
        assert!(c.contains(v4("192.168.1.1")));
        assert!(c.contains(v4("192.168.1.255")));
        assert!(!c.contains(v4("192.168.2.1")));
        let host = Cidr::parse("10.0.2.2").unwrap();
        assert_eq!(host.prefix, 32);
        assert!(host.contains(v4("10.0.2.2")));
        assert!(!host.contains(v4("10.0.2.3")));
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains(v4("8.8.8.8")));
        for bad in ["10.0.0.0/33", "10.0.0/8", "not-an-ip", "10.0.0.0/-1"] {
            assert!(Cidr::parse(bad).is_err(), "{bad} should fail");
        }
        // Non-canonical network bits are masked.
        let m = Cidr::parse("10.1.3.3/8").unwrap();
        assert_eq!(m.to_string(), "10.0.0.0/8");
    }

    #[test]
    /// What a plugin's `full` egress grant opens (flintvmd builds
    /// `full,host:none,host:PORT`): the internet and any DNS name, the host only on its
    /// declared ports, never the LAN, metadata, link-local or loopback.
    fn full_with_host_ports_never_opens_the_lan() {
        let gw = v4("10.0.2.2");
        // Plain full: the gateway (the host's loopback) is open, as for your
        // own VMs.
        let h = PolicyHandle::new(Policy::from_spec("full").unwrap(), gw, 24);
        assert!(h.check_tcp(gw, 22, 0).allow);
        let p = Policy::from_spec("full,host:none,host:11435").unwrap();
        assert_eq!(
            (p.mode, p.allow_lan, p.close_host, p.host_ports.clone()),
            (Mode::Full, false, true, vec![11435])
        );
        assert_eq!(p.summary(), "full (host closed) + host port 11435");
        let back = Policy::from_json(&p.to_json()).unwrap();
        assert!(back.close_host, "survives the JSON form");
        let h = PolicyHandle::new(p, gw, 24);
        assert!(h.check_dns("example.com").allow);
        assert!(
            h.check_tcp(v4("93.184.216.34"), 443, 0).allow,
            "the internet"
        );
        assert!(h.check_tcp(gw, 11435, 0).allow, "declared host port");
        assert!(h.check_ip_port(v4("10.0.2.3"), 53, 0).allow, "dns alias");
        for (ip, port, what) in [
            ("10.0.2.2", 22, "host ssh"),
            ("10.0.2.2", 11436, "undeclared host port"),
            ("192.168.1.10", 445, "lan"),
            ("10.1.2.3", 80, "private range"),
            ("169.254.169.254", 80, "metadata"),
            ("127.0.0.1", 80, "loopback"),
        ] {
            assert!(!h.check_tcp(v4(ip), port, 0).allow, "{what}");
        }
    }

    #[test]
    fn host_ports_open_only_declared_tcp_ports_at_the_gateway() {
        let gw = v4("10.0.2.2");
        for spec in [
            "dev,host:11435",
            "llm, host:11435",
            "none,host:11435",
            "allow:host:11435",
        ] {
            let p = Policy::from_spec(spec).unwrap();
            assert_eq!(p.host_ports, vec![11435], "{spec}");
            let h = PolicyHandle::new(p, gw, 24);
            assert!(h.check_tcp(gw, 11435, 0).allow, "{spec}: declared port");
            assert_eq!(h.check_tcp(gw, 11435, 0).reason, "host port");
            assert!(!h.check_tcp(gw, 11436, 0).allow, "{spec}: undeclared port");
            assert!(!h.check_tcp(gw, 22, 0).allow, "{spec}: host ssh");
            // TCP only: not UDP, not ICMP.
            assert!(!h.check_ip_port(gw, 11435, 0).allow, "{spec}: udp");
            assert!(!h.check_ip_port(gw, 0, 0).allow, "{spec}: icmp");
            // Only the gateway: not the LAN or the DNS alias on that port.
            assert!(
                !h.check_tcp(v4("192.168.1.10"), 11435, 0).allow,
                "{spec}: lan"
            );
            assert!(
                !h.check_tcp(v4("10.0.2.3"), 11435, 0).allow,
                "{spec}: dns alias"
            );
        }
        // Without host ports, dev keeps the host closed.
        let h = PolicyHandle::new(Policy::from_spec("dev").unwrap(), gw, 24);
        assert!(!h.check_tcp(gw, 11435, 0).allow);
        // A port: filter elsewhere doesn't hide a declared host port.
        let h = PolicyHandle::new(
            Policy::from_spec("allow:github.com,port:443,host:11435").unwrap(),
            gw,
            24,
        );
        assert!(h.check_tcp(gw, 11435, 0).allow);
        assert!(
            !h.check_tcp(gw, 443, 0).allow,
            "port:443 is not a host grant"
        );
        // Spec, JSON and summary forms.
        let p = Policy::from_spec("dev,host:8080,host:11435,host:8080").unwrap();
        assert_eq!(p.host_ports, vec![8080, 11435]);
        assert!(
            p.summary().ends_with("+ host port 8080,11435"),
            "{}",
            p.summary()
        );
        let back = Policy::from_json(&p.to_json()).unwrap();
        assert_eq!(
            (back.mode, back.host_ports),
            (Mode::Allow, vec![8080, 11435])
        );
        assert!(
            Policy::from_json(&json!({"mode": "none", "host_ports": [11435]}))
                .unwrap()
                .host_ports
                == [11435]
        );
        assert!(
            Policy::to_json(&Policy::from_spec("dev").unwrap())
                .get("host_ports")
                .is_none()
        );
        for bad in [
            "dev,github.com",
            "dev,host:0",
            "dev,host:x",
            "none,port:22",
            "bogus,host:1",
        ] {
            assert!(Policy::from_spec(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn spec_parsing() {
        assert_eq!(Policy::from_spec("full").unwrap().mode, Mode::Full);
        assert_eq!(Policy::from_spec("none").unwrap().mode, Mode::None);
        let p = Policy::from_spec("allow:github.com,*.gitlab.com,10.0.2.2/32,port:443,port:80")
            .unwrap();
        assert_eq!(p.mode, Mode::Allow);
        assert_eq!(p.domains, vec!["*.gitlab.com", "github.com"]);
        assert_eq!(p.cidrs, vec![Cidr::parse("10.0.2.2/32").unwrap()]);
        assert_eq!(p.ports, vec![80, 443]);
        let bare_ip = Policy::from_spec("allow:1.2.3.4").unwrap();
        assert_eq!(bare_ip.cidrs, vec![Cidr::parse("1.2.3.4/32").unwrap()]);
        assert!(Policy::from_spec("allow").unwrap().domains.is_empty());
        assert!(Policy::from_spec("bogus").is_err());
        assert!(Policy::from_spec("allow:bad domain!").is_err());
        assert!(Policy::from_spec("allow:port:0").is_err());
    }

    #[test]
    fn presets_expand_and_llm_is_a_superset_of_dev() {
        let dev = Policy::from_spec("dev").unwrap();
        assert!(dev.domains.iter().any(|d| d == "github.com"));
        assert!(dev.domains.iter().any(|d| d == "pypi.org"));
        assert!(dev.domains.iter().any(|d| d == "registry-1.docker.io"));
        let llm = Policy::from_spec("llm").unwrap();
        let covers = |p: &Policy, host: &str| p.domains.iter().any(|d| domain_matches(d, host));
        assert!(covers(&llm, "api.anthropic.com"));
        assert!(covers(&llm, "api.openai.com"));
        assert!(!covers(&dev, "api.anthropic.com"));
        assert!(!covers(&llm, "example.com"));
        for d in &dev.domains {
            assert!(llm.domains.contains(d), "llm must include dev domain {d}");
        }
        // Presets can be combined with extra entries.
        let mixed = Policy::from_spec("allow:dev,internal.example.com").unwrap();
        assert!(mixed.domains.contains(&"github.com".to_string()));
        assert!(mixed.domains.contains(&"internal.example.com".to_string()));
    }

    #[test]
    fn json_roundtrip_and_nested_flat_forms() {
        let p = Policy::from_spec("allow:github.com,10.0.2.2/32,port:443").unwrap();
        let j = p.to_json();
        assert_eq!(j["mode"], "allow");
        assert_eq!(j["allow"]["domains"][0], "github.com");
        assert_eq!(j["allow"]["cidrs"][0], "10.0.2.2/32");
        assert_eq!(j["allow"]["ports"][0], 443);
        let back = Policy::from_json(&j).unwrap();
        assert_eq!(back.mode, Mode::Allow);
        assert_eq!(back.domains, p.domains);
        assert_eq!(back.cidrs, p.cidrs);
        assert_eq!(back.ports, p.ports);
        // Flat form + allow_lan + max_ttl_s.
        let flat = Policy::from_json(&json!({
            "mode": "allow",
            "domains": ["Example.COM."],
            "cidrs": ["1.2.3.0/24"],
            "ports": [8443],
            "allow_lan": true,
            "max_ttl_s": 60
        }))
        .unwrap();
        assert_eq!(flat.domains, vec!["example.com"]);
        assert!(flat.allow_lan);
        assert_eq!(flat.max_ttl_s, 60);
        assert_eq!(flat.ports, vec![8443]);
        // A JSON string is a spec.
        assert_eq!(Policy::from_json(&json!("none")).unwrap().mode, Mode::None);
        assert!(Policy::from_json(&json!({"mode": "nope"})).is_err());
        assert!(Policy::from_json(&json!({"mode": "allow", "ports": [0]})).is_err());
    }

    #[test]
    fn parse_arg_accepts_files_json_and_specs() {
        let dir = std::env::temp_dir().join(format!("flint-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("policy.json");
        std::fs::write(
            &file,
            r#"{"mode":"allow","allow":{"domains":["Example.com"],"ports":[443]}}"#,
        )
        .unwrap();
        let p = Policy::parse_arg(&format!("@{}", file.display())).unwrap();
        assert_eq!(p.mode, Mode::Allow);
        assert_eq!(p.domains, vec!["example.com"]);
        assert_eq!(p.ports, vec![443]);
        // A bare path works too (no whitespace, existing file).
        let p2 = Policy::parse_arg(&file.display().to_string()).unwrap();
        assert_eq!(p2.domains, p.domains);
        // Inline JSON, a JSON string, and plain specs.
        assert_eq!(
            Policy::parse_arg(r#"{"mode":"none"}"#).unwrap().mode,
            Mode::None
        );
        assert_eq!(Policy::parse_arg(r#""dev""#).unwrap().mode, Mode::Allow);
        assert_eq!(
            Policy::parse_arg("allow:github.com").unwrap().mode,
            Mode::Allow
        );
        assert!(Policy::parse_arg(&format!("@{}", dir.join("missing").display())).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_mode_blocks_lan_metadata_and_the_gateway_subnet_is_exempt() {
        let h = PolicyHandle::new(Policy::full(), v4("10.0.2.2"), 24);
        // Normal internet: allowed.
        assert!(h.check_ip_port(v4("93.184.216.34"), 443, 0).allow);
        // Gateway's own virtual subnet (host loopback alias, DNS alias): allowed.
        assert!(h.check_ip_port(v4("10.0.2.2"), 8080, 0).allow);
        // Host LAN / link-local / metadata / loopback / CGNAT: blocked.
        for ip in [
            "192.168.1.1",
            "10.0.0.1",
            "172.16.0.1",
            "169.254.169.254",
            "127.0.0.1",
            "100.64.0.1",
            "0.0.0.0",
        ] {
            let d = h.check_ip_port(v4(ip), 80, 0);
            assert!(!d.allow, "{ip} must be blocked in full mode");
            assert_eq!(d.reason, "lan/metadata range blocked");
        }
        // allow_lan lifts it.
        let mut p = Policy::full();
        p.allow_lan = true;
        let h = PolicyHandle::new(p, v4("10.0.2.2"), 24);
        assert!(h.check_ip_port(v4("192.168.1.1"), 80, 0).allow);
    }

    #[test]
    fn none_mode_denies_everything_and_dns() {
        let h = PolicyHandle::new(Policy::none(), v4("10.0.2.2"), 24);
        assert!(!h.check_ip_port(v4("93.184.216.34"), 443, 0).allow);
        assert!(!h.check_ip_port(v4("10.0.2.2"), 8080, 0).allow);
        assert!(!h.check_dns("example.com").allow);
        assert_eq!(
            h.check_dns("example.com").reason,
            "dns disabled (mode=none)"
        );
    }

    #[test]
    fn allow_mode_enforces_domains_cidrs_ports_and_dns_ttl() {
        let h = PolicyHandle::new(
            Policy::from_spec("allow:github.com,10.0.2.2/32,port:443").unwrap(),
            v4("10.0.2.2"),
            24,
        );
        // DNS name gate.
        assert!(h.check_dns("github.com").allow);
        assert!(h.check_dns("api.github.com").allow);
        assert!(!h.check_dns("example.com").allow);
        assert_eq!(h.check_dns("example.com").reason, "domain not in allowlist");
        // CIDR: allowed, but only on the listed port.
        assert!(h.check_ip_port(v4("10.0.2.2"), 443, 0).allow);
        assert_eq!(
            h.check_ip_port(v4("10.0.2.2"), 8080, 0).reason,
            "port not allowed"
        );
        // A DNS-resolved IP is not allowed until granted.
        assert!(!h.check_ip_port(v4("140.82.121.4"), 443, 1000).allow);
        h.grant_dns(&[(v4("140.82.121.4"), 60)], "github.com", 1000);
        assert!(h.check_ip_port(v4("140.82.121.4"), 443, 1001).allow);
        assert_eq!(h.check_ip_port(v4("140.82.121.4"), 443, 1001).reason, "dns");
        assert_eq!(
            h.grant_for(v4("140.82.121.4"), 1001).as_deref(),
            Some("github.com")
        );
        // TTL: 60 s (the record) is below the 300 s cap, so it expires at +60 s.
        assert!(h.check_ip_port(v4("140.82.121.4"), 443, 60_999).allow);
        assert!(!h.check_ip_port(v4("140.82.121.4"), 443, 61_001).allow);
        // TTL is capped at max_ttl_s (300).
        h.grant_dns(&[(v4("140.82.121.5"), 86_400)], "github.com", 0);
        assert!(h.check_ip_port(v4("140.82.121.5"), 443, 299_000).allow);
        assert!(!h.check_ip_port(v4("140.82.121.5"), 443, 300_001).allow);
        // DNS grants never cover known resolvers or LAN ranges...
        h.grant_dns(
            &[(v4("1.1.1.1"), 60), (v4("192.168.1.5"), 60)],
            "github.com",
            0,
        );
        assert_eq!(
            h.check_ip_port(v4("1.1.1.1"), 443, 1).reason,
            "known DNS/DoH resolver blocked by IP"
        );
        assert_eq!(
            h.check_ip_port(v4("192.168.1.5"), 443, 1).reason,
            "lan/metadata range blocked"
        );
        // ...unless an explicit CIDR covers them.
        let h2 = PolicyHandle::new(
            Policy::from_spec("allow:1.1.1.1/32,192.168.1.0/24").unwrap(),
            v4("10.0.2.2"),
            24,
        );
        assert_eq!(h2.check_ip_port(v4("1.1.1.1"), 443, 1).reason, "cidr");
        assert_eq!(h2.check_ip_port(v4("192.168.1.5"), 443, 1).reason, "cidr");
        // Any port when the port list is empty.
        let h3 = PolicyHandle::new(
            Policy::from_spec("allow:10.0.2.2/32").unwrap(),
            v4("10.0.2.2"),
            24,
        );
        assert!(h3.check_ip_port(v4("10.0.2.2"), 8080, 0).allow);
        assert!(h3.check_ip_port(v4("10.0.2.2"), 22, 0).allow);
    }

    #[test]
    fn host_none_closes_the_host_in_every_mode() {
        let gw = v4("10.0.2.2");
        for spec in [
            "full,host:none",
            "none,host:none",
            "dev,host:none",
            "llm,host:none",
            "allow:10.0.2.2/32,host:none",
            "allow:0.0.0.0/0,host:none",
        ] {
            let h = PolicyHandle::new(Policy::from_spec(spec).unwrap(), gw, 24);
            assert!(!h.check_tcp(gw, 22, 0).allow, "{spec}: tcp");
            assert!(!h.check_ip_port(gw, 53, 0).allow, "{spec}: udp");
            assert!(!h.check_ip_port(gw, 0, 0).allow, "{spec}: icmp");
            // A declared port is still an exception to it.
            let spec = format!("{spec},host:11435");
            let h = PolicyHandle::new(Policy::from_spec(&spec).unwrap(), gw, 24);
            assert!(h.check_tcp(gw, 11435, 0).allow, "{spec}");
            assert!(!h.check_tcp(gw, 22, 0).allow, "{spec}");
        }
    }

    #[test]
    fn a_range_that_happens_to_cover_the_host_does_not_open_it() {
        let gw = v4("10.0.2.2");
        for cidr in ["0.0.0.0/0", "10.0.0.0/8", "10.0.2.0/24", "10.0.2.2/31"] {
            let h = PolicyHandle::new(Policy::from_spec(&format!("allow:{cidr}")).unwrap(), gw, 24);
            assert!(!h.check_tcp(gw, 22, 0).allow, "{cidr}");
            assert!(!h.check_ip_port(gw, 0, 0).allow, "{cidr}: icmp");
            // The rest of the range is what the user asked for.
            assert!(h.check_tcp(v4("10.0.2.3"), 80, 0).allow, "{cidr}");
        }
        let h = PolicyHandle::new(
            Policy::from_spec("allow:0.0.0.0/0,10.0.2.2").unwrap(),
            gw,
            24,
        );
        assert!(h.check_tcp(gw, 22, 0).allow, "the exact address does");

        // 127.0.0.1 would be the same services by another name.
        let mut lan = Policy::from_spec("full,host:none").unwrap();
        lan.allow_lan = true;
        for p in [
            Policy::from_spec("allow:0.0.0.0/0").unwrap(),
            Policy::from_spec("allow:127.0.0.0/8").unwrap(),
            lan,
        ] {
            let h = PolicyHandle::new(p, gw, 24);
            for ip in ["127.0.0.1", "127.1.2.3", "0.0.0.0"] {
                assert!(!h.check_tcp(v4(ip), 22, 0).allow, "{ip}");
            }
        }
    }

    #[test]
    fn a_dns_answer_never_opens_the_host_or_private_addresses() {
        let gw = v4("10.0.2.2");
        let internal = ["10.0.2.2", "10.0.2.3", "10.0.2.77", "127.0.0.1", "0.0.0.0"];
        let private = ["192.168.1.5", "10.1.2.3", "169.254.169.254", "100.64.0.1"];
        let grants: Vec<_> = internal
            .iter()
            .chain(&private)
            .map(|ip| (v4(ip), 60))
            .collect();

        for spec in ["allow:github.com", "allow:github.com,host:8080", "dev"] {
            let h = PolicyHandle::new(Policy::from_spec(spec).unwrap(), gw, 24);
            h.grant_dns(&grants, "github.com", 0);
            for (ip, _) in &grants {
                assert!(!h.check_tcp(*ip, 22, 1).allow, "{spec}: tcp {ip}");
                assert!(!h.check_ip_port(*ip, 53, 1).allow, "{spec}: udp {ip}");
                assert!(!h.check_ip_port(*ip, 0, 1).allow, "{spec}: icmp {ip}");
            }
        }

        // allow_lan extends DNS grants to the LAN, but not to the host itself.
        let mut p = Policy::from_spec("allow:github.com").unwrap();
        p.allow_lan = true;
        let h = PolicyHandle::new(p, gw, 24);
        h.grant_dns(&grants, "github.com", 0);
        assert!(h.check_tcp(v4("192.168.1.5"), 443, 1).allow);
        for ip in internal {
            assert!(!h.check_tcp(v4(ip), 22, 1).allow, "allow_lan: {ip}");
        }

        // An address the user listed stays open, whatever DNS says.
        let p = Policy::from_spec("allow:github.com,192.168.1.5,10.0.2.2/32").unwrap();
        let h = PolicyHandle::new(p, gw, 24);
        h.grant_dns(&grants, "github.com", 0);
        assert_eq!(h.check_tcp(v4("192.168.1.5"), 443, 1).reason, "cidr");
        assert_eq!(h.check_tcp(gw, 443, 1).reason, "cidr");
    }

    #[test]
    fn live_policy_update_bumps_generation_and_prunes_dns_grants() {
        let h = PolicyHandle::new(
            Policy::from_spec("allow:github.com").unwrap(),
            v4("10.0.2.2"),
            24,
        );
        h.grant_dns(&[(v4("140.82.121.4"), 300)], "github.com", 0);
        h.grant_dns(&[(v4("93.184.216.34"), 300)], "example.com", 0);
        assert_eq!(h.generation(), 1);
        assert!(h.check_ip_port(v4("140.82.121.4"), 443, 1).allow);
        let p = h.set_policy(Policy::from_spec("allow:example.com").unwrap());
        assert_eq!(p.mode, Mode::Allow);
        assert_eq!(h.generation(), 2);
        // github.com is no longer allowed: its grant was pruned, example.com's stays.
        assert!(!h.check_ip_port(v4("140.82.121.4"), 443, 1).allow);
        assert!(h.check_ip_port(v4("93.184.216.34"), 443, 1).allow);
        assert!(!h.check_dns("github.com").allow);
        // Switching to full drops all grants and allows everything public.
        h.set_policy(Policy::full());
        assert!(h.check_ip_port(v4("93.184.216.34"), 443, 1).allow);
        assert!(h.grant_for(v4("93.184.216.34"), 1).is_none());
        // set_spec parses specs and JSON alike.
        h.set_spec("none").unwrap();
        assert!(!h.check_ip_port(v4("93.184.216.34"), 443, 1).allow);
        assert!(h.set_spec("bogus").is_err());
        let v = h.policy_json();
        assert_eq!(v["mode"], "none");
        assert_eq!(v["generation"], 4);
    }

    #[test]
    fn audit_through_handle() {
        let h = PolicyHandle::new(
            Policy::from_spec("allow:github.com").unwrap(),
            v4("10.0.2.2"),
            24,
        );
        let seq = h.audit_push(
            "deny",
            "tcp",
            "1.1.1.1",
            443,
            None,
            "known DNS/DoH resolver blocked by IP",
        );
        h.audit_update(seq, 0, 0);
        let j = h.log_json(None, 10);
        assert_eq!(j["entries"].as_array().unwrap().len(), 1);
        assert_eq!(
            j["entries"][0]["reason"],
            "known DNS/DoH resolver blocked by IP"
        );
        assert_eq!(j["next"], seq);
    }
}
