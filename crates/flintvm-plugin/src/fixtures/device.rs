//! A mock device-login server for the fake `hello.example` publisher, mounted
//! on the fixture HTTPS server:
//!
//! | route | does |
//! |---|---|
//! | `POST /device/start {installation,title}` | new device code; `verification_uri` on the origin |
//! | `POST /device/poll {device_code}` | `pending` once, then `approved` with a one-use grant (one browser approval) |
//! | `POST /device/enrol {grant,installation,title,token_sha256}` | one remote record per installation; re-enrolling the same installation returns the same label |
//! | `POST /device/revoke {label,token}` | deletes the record if the token matches |
//! | `GET /device/state` | counters and records (no secrets) |
//!
//! Counters let tests assert "one browser approval" and "one remote record".

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{FixtureServer, Reply};

#[derive(Debug, Clone, Default)]
pub struct Record {
    pub installation: String,
    pub label: String,
    pub token_sha256: String,
}

#[derive(Debug, Default)]
pub struct State {
    pub starts: u32,
    /// Device codes approved (each is one browser approval).
    pub approvals: u32,
    /// Enrol calls, including idempotent repeats.
    pub enrol_calls: u32,
    pub records: BTreeMap<String, Record>,
    pub revocations: u32,
    devices: BTreeMap<String, (u32, Option<String>, String)>,
    grants: BTreeMap<String, bool>,
    next: u32,
    /// Deny the next device approval (tests of a refused login).
    pub deny_next: bool,
    /// Answer revocations with 503 (a hub that is down).
    pub offline: bool,
}

#[derive(Clone, Default)]
pub struct Device(pub Arc<Mutex<State>>);

fn body(b: &[u8]) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

fn ok(v: Value) -> (u16, Vec<u8>) {
    (200, v.to_string().into_bytes())
}

impl Device {
    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Mount the routes; `origin` is where `verification_uri` points.
    pub fn mount(&self, server: &FixtureServer, origin: &str) {
        let me = self.clone();
        let origin = origin.to_string();
        server.reply(
            "/device/start",
            Reply::Handler(Arc::new(move |_, b| {
                let v = body(b);
                let mut s = me.state();
                s.starts += 1;
                s.next += 1;
                let device_code = format!("dc_{}", s.next);
                let title = v["title"].as_str().unwrap_or("mac").to_string();
                s.devices.insert(device_code.clone(), (0, None, title));
                ok(json!({
                    "device_code": device_code,
                    "user_code": format!("HELO-{:04}", s.next),
                    "verification_uri": format!("{origin}/activate"),
                    "expires_in": 600,
                }))
            })),
        );
        let me = self.clone();
        server.reply(
            "/device/poll",
            Reply::Handler(Arc::new(move |_, b| {
                let v = body(b);
                let mut s = me.state();
                let code = v["device_code"].as_str().unwrap_or("").to_string();
                let deny = s.deny_next;
                let next = s.next;
                let Some(entry) = s.devices.get_mut(&code) else {
                    return (400, br#"{"status":"expired"}"#.to_vec());
                };
                entry.0 += 1;
                if entry.0 < 2 {
                    return ok(json!({"status": "pending"}));
                }
                if deny {
                    s.deny_next = false;
                    return ok(json!({"status": "denied"}));
                }
                let first = entry.1.is_none();
                let grant = entry
                    .1
                    .get_or_insert_with(|| format!("g_{next}_{code}"))
                    .clone();
                if first {
                    s.approvals += 1;
                    s.grants.insert(grant.clone(), false);
                }
                ok(json!({"status": "approved", "grant": grant}))
            })),
        );
        let me = self.clone();
        server.reply(
            "/device/enrol",
            Reply::Handler(Arc::new(move |_, b| {
                let v = body(b);
                let mut s = me.state();
                s.enrol_calls += 1;
                let grant = v["grant"].as_str().unwrap_or("");
                match s.grants.get_mut(grant) {
                    Some(used) if !*used => *used = true,
                    _ => {
                        return (
                            403,
                            br#"{"error":"grant invalid or already used"}"#.to_vec(),
                        );
                    }
                }
                let inst = v["installation"].as_str().unwrap_or("").to_string();
                let title = v["title"].as_str().unwrap_or("mac").to_string();
                let token = v["token_sha256"].as_str().unwrap_or("").to_string();
                if let Some(r) = s.records.get_mut(&inst) {
                    r.token_sha256 = token;
                    let label = r.label.clone();
                    return ok(json!({"label": label, "existing": true}));
                }
                let label = format!("{title}-{}", s.records.len() + 1);
                s.records.insert(
                    inst.clone(),
                    Record {
                        installation: inst,
                        label: label.clone(),
                        token_sha256: token,
                    },
                );
                ok(json!({"label": label, "existing": false}))
            })),
        );
        let me = self.clone();
        server.reply(
            "/device/state",
            Reply::Handler(Arc::new(move |_, _| {
                let s = me.state();
                ok(json!({
                    "starts": s.starts,
                    "approvals": s.approvals,
                    "enrol_calls": s.enrol_calls,
                    "revocations": s.revocations,
                    "records": s.records.values().map(|r| json!({"installation": r.installation, "label": r.label})).collect::<Vec<_>>(),
                }))
            })),
        );
        let me = self.clone();
        server.reply(
            "/device/revoke",
            Reply::Handler(Arc::new(move |_, b| {
                let v = body(b);
                let mut s = me.state();
                if s.offline {
                    return (503, br#"{"error":"hub offline"}"#.to_vec());
                }
                let label = v["label"].as_str().unwrap_or("");
                let token = crate::trust::sha256_hex(v["token"].as_str().unwrap_or("").as_bytes());
                let found = s
                    .records
                    .iter()
                    .find(|(_, r)| r.label == label)
                    .map(|(k, r)| (k.clone(), r.token_sha256 == token));
                match found {
                    Some((k, true)) => {
                        s.records.remove(&k);
                        s.revocations += 1;
                        ok(json!({"revoked": true}))
                    }
                    Some((_, false)) => (403, br#"{"error":"token mismatch"}"#.to_vec()),
                    None => ok(json!({"already": true})),
                }
            })),
        );
    }
}
