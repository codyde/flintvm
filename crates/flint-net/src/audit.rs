//! Per-VM network audit log: a bounded ring buffer of allow/deny decisions
//! (TCP, UDP, DNS, ICMP) with byte counters for connections that were allowed.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Entries kept per VM. Older entries fall off the front; `dropped` counts them.
pub const AUDIT_CAPACITY: usize = 512;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub seq: u64,
    /// Wall-clock milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// `"allow"` or `"deny"`.
    pub action: String,
    /// `"tcp"`, `"udp"`, `"dns"` or `"icmp"`.
    pub proto: String,
    /// Destination address as the guest addressed it (empty for DNS denials of
    /// names that never resolved).
    pub ip: String,
    pub port: u16,
    /// The DNS name a grant came from (or was refused for).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Why the decision was made, e.g. `"allowlist"`, `"cidr"`, `"dns"`,
    /// `"not in allowlist"`, `"lan blocked"`, `"dns refused"`.
    pub reason: String,
    /// Guest -> host payload bytes.
    #[serde(default)]
    pub bytes_tx: u64,
    /// Host -> guest payload bytes.
    #[serde(default)]
    pub bytes_rx: u64,
}

#[derive(Debug)]
pub struct AuditLog {
    entries: VecDeque<AuditEntry>,
    capacity: usize,
    next_seq: u64,
    dropped: u64,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new(AUDIT_CAPACITY)
    }
}

pub fn now_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AuditLog {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity.min(AUDIT_CAPACITY)),
            capacity: capacity.max(1),
            next_seq: 1,
            dropped: 0,
        }
    }

    /// Append a decision; returns its sequence number (used to update bytes).
    pub fn push(
        &mut self,
        action: &str,
        proto: &str,
        ip: &str,
        port: u16,
        domain: Option<&str>,
        reason: &str,
    ) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(AuditEntry {
            seq,
            at_ms: now_wall_ms(),
            action: action.to_string(),
            proto: proto.to_string(),
            ip: ip.to_string(),
            port,
            domain: domain.map(str::to_string),
            reason: reason.to_string(),
            bytes_tx: 0,
            bytes_rx: 0,
        });
        seq
    }

    /// Update the byte counters of an entry still in the ring (O(1)).
    pub fn update_bytes(&mut self, seq: u64, bytes_tx: u64, bytes_rx: u64) {
        if self.entries.is_empty() {
            return;
        }
        let first = self.entries.front().unwrap().seq;
        if seq < first {
            return; // evicted
        }
        let idx = (seq - first) as usize;
        if let Some(e) = self.entries.get_mut(idx)
            && e.seq == seq
        {
            e.bytes_tx = bytes_tx;
            e.bytes_rx = bytes_rx;
        }
    }

    /// Entries with `seq > since` (all when `since` is None), at most `limit`
    /// (newest kept if there are more).
    pub fn since(&self, since: Option<u64>, limit: usize) -> Vec<AuditEntry> {
        let mut out: Vec<AuditEntry> = self
            .entries
            .iter()
            .filter(|e| since.is_none_or(|s| e.seq > s))
            .cloned()
            .collect();
        let limit = limit.max(1);
        if out.len() > limit {
            out.drain(..out.len() - limit);
        }
        out
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_is_bounded_and_counts_dropped() {
        let mut log = AuditLog::new(3);
        for i in 0..5 {
            log.push("deny", "tcp", "1.2.3.4", 4000 + i, None, "not in allowlist");
        }
        assert_eq!(log.len(), 3);
        assert_eq!(log.dropped(), 2);
        let all = log.since(None, 100);
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(all[0].port, 4002);
    }

    #[test]
    fn since_and_limit_return_the_newest_window() {
        let mut log = AuditLog::new(10);
        for i in 0..6 {
            log.push("allow", "tcp", "1.2.3.4", 100 + i, None, "full");
        }
        let after = log.since(Some(3), 100);
        assert_eq!(
            after.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        let limited = log.since(None, 2);
        assert_eq!(
            limited.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![5, 6]
        );
        assert!(log.since(Some(6), 10).is_empty());
    }

    #[test]
    fn bytes_update_tracks_live_and_survives_eviction() {
        let mut log = AuditLog::new(2);
        let a = log.push(
            "allow",
            "tcp",
            "93.184.216.34",
            443,
            Some("example.com"),
            "dns",
        );
        let b = log.push(
            "allow",
            "tcp",
            "93.184.216.34",
            443,
            Some("example.com"),
            "dns",
        );
        log.update_bytes(a, 10, 20);
        assert_eq!(log.since(None, 10)[0].bytes_tx, 10);
        assert_eq!(log.since(None, 10)[0].bytes_rx, 20);
        let c = log.push("deny", "udp", "1.1.1.1", 443, None, "not in allowlist");
        // `a` (seq 1) was evicted when `c` was pushed; updating it is a no-op.
        log.update_bytes(a, 999, 999);
        log.update_bytes(b, 1, 2);
        let all = log.since(None, 10);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, b);
        assert_eq!((all[0].bytes_tx, all[0].bytes_rx), (1, 2));
        assert_eq!(all[1].seq, c);
        assert_eq!(all[1].domain, None);
    }
}
