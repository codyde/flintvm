//! The Keychain broker side of the plugin channel (hatchway's
//! `packaging/flintvm-plugin/CONTRACT.md` §3, which flintvm implements):
//!
//! ```text
//! → {"op":"get","credential":C}             ← {"op":"value","credential":C,"value":V}
//! → {"op":"put","credential":C,"value":V}   ← {"op":"put_ok","credential":C}
//! → {"op":"delete","credential":C}          ← {"op":"delete_ok","credential":C,"existed":B}
//!                                           ← or {"op":"error","code":E,"message":M}
//! ```
//!
//! Authorization is the manifest's credential table: readers may `get`; the
//! writer may `put`, `delete` and `get` back what it writes (to roll back).
//! Codes: `not_found`, `denied`, `keychain_locked`, `keychain_failed`,
//! `protocol`. `daemon` is answered by the launcher for the manifest's
//! flintvmd service (crate::daemon); anyone else asking gets `denied`.
//!
//! Every value that crosses the broker is remembered for log redaction.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::error::code;
use crate::keychain::{self, SecretStore};
use crate::manifest::Manifest;

/// Largest value a program may store.
pub const MAX_SECRET: usize = 32 * 1024;

/// Values seen by the broker, shared with the log redactors.
pub type Secrets = Arc<Mutex<Vec<Vec<u8>>>>;

pub struct Broker<'a> {
    pub plugin: &'a str,
    pub installation: &'a str,
    pub keychain: &'a dyn SecretStore,
    /// Credentials this program may `get`.
    pub reads: Vec<String>,
    /// Credentials this program may `put`, `delete` and `get`.
    pub writes: Vec<String>,
    pub secrets: Secrets,
}

fn error(code: &str, message: &str) -> Value {
    json!({"op": "error", "code": code, "message": message})
}

impl<'a> Broker<'a> {
    /// The broker for one program: `who` is a service ID or `"auth"`.
    pub fn for_program(
        m: &Manifest,
        who: &str,
        installation: &'a str,
        plugin: &'a str,
        keychain: &'a dyn SecretStore,
        secrets: Secrets,
    ) -> Self {
        Self {
            plugin,
            installation,
            keychain,
            reads: m
                .credentials
                .iter()
                .filter(|c| c.readers.iter().any(|r| r == who))
                .map(|c| c.id.clone())
                .collect(),
            writes: m
                .credentials
                .iter()
                .filter(|c| c.writer == who)
                .map(|c| c.id.clone())
                .collect(),
            secrets,
        }
    }

    fn remember(&self, v: &[u8]) {
        if let Ok(mut s) = self.secrets.lock()
            && !s.iter().any(|x| x == v)
        {
            s.push(v.to_vec());
        }
    }

    fn store_error(e: &crate::Error) -> Value {
        if e.code == code::KEYCHAIN_NEEDS_APPROVAL {
            error(
                "needs_approval",
                "flintvm needs approval to read this credential (`flintvm plugin approve`)",
            )
        } else if e.code == code::KEYCHAIN_UNAVAILABLE {
            error(
                "keychain_locked",
                "the login Keychain is locked or access was denied",
            )
        } else {
            error("keychain_failed", "the Keychain operation failed")
        }
    }

    /// Answer a broker request. `None` if `v` is not one (the caller handles
    /// reports and protocol frames).
    pub fn handle(&self, v: &Value) -> Option<Value> {
        let op = crate::frame::op(v);
        if op == "daemon" {
            return Some(error(
                "denied",
                "only the plugin's [flintvmd] service may open daemon connections",
            ));
        }
        if !matches!(op, "get" | "put" | "delete") {
            return None;
        }
        let Some(id) = v.get("credential").and_then(Value::as_str) else {
            return Some(error("protocol", "no credential"));
        };
        let writer = self.writes.iter().any(|w| w == id);
        let reader = self.reads.iter().any(|r| r == id);
        let account = keychain::account(self.plugin, self.installation, id);
        Some(match op {
            "get" if writer || reader => match self.keychain.get(&account) {
                Ok(Some(bytes)) => {
                    self.remember(&bytes);
                    match String::from_utf8(bytes) {
                        Ok(value) => json!({"op": "value", "credential": id, "value": value}),
                        Err(_) => error("protocol", "the stored value is not UTF-8"),
                    }
                }
                Ok(None) => error("not_found", "no such credential"),
                Err(e) => Self::store_error(&e),
            },
            "put" if writer => {
                let Some(value) = v.get("value").and_then(Value::as_str) else {
                    return Some(error("protocol", "put has no string value"));
                };
                if value.is_empty() || value.len() > MAX_SECRET {
                    return Some(error("protocol", "value must be 1-32768 bytes"));
                }
                self.remember(value.as_bytes());
                match self.keychain.put(&account, value.as_bytes()) {
                    Ok(()) => json!({"op": "put_ok", "credential": id}),
                    Err(e) => Self::store_error(&e),
                }
            }
            "delete" if writer => {
                // Attributes only: no secret read just to report it existed.
                let existed = self
                    .keychain
                    .presence(&account)
                    .is_ok_and(|p| p != crate::keychain::Presence::Missing);
                match self.keychain.delete(&account) {
                    Ok(()) => json!({"op": "delete_ok", "credential": id, "existed": existed}),
                    Err(e) => Self::store_error(&e),
                }
            }
            _ => error("denied", "this program may not use that credential"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Mem(Mutex<BTreeMap<String, Vec<u8>>>);

    impl SecretStore for Mem {
        fn put(&self, a: &str, v: &[u8]) -> crate::Result<()> {
            self.0.lock().unwrap().insert(a.into(), v.into());
            Ok(())
        }
        fn get(&self, a: &str) -> crate::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().get(a).cloned())
        }
        fn delete(&self, a: &str) -> crate::Result<()> {
            self.0.lock().unwrap().remove(a);
            Ok(())
        }
        fn presence(&self, a: &str) -> crate::Result<crate::keychain::Presence> {
            Ok(if self.0.lock().unwrap().contains_key(a) {
                crate::keychain::Presence::Stored
            } else {
                crate::keychain::Presence::Missing
            })
        }
        fn approve(&self, a: &str) -> crate::Result<crate::keychain::Approved> {
            Ok(if self.0.lock().unwrap().contains_key(a) {
                crate::keychain::Approved::AlreadyReadable
            } else {
                crate::keychain::Approved::Missing
            })
        }
        fn accounts(&self) -> crate::Result<Vec<String>> {
            Ok(self.0.lock().unwrap().keys().cloned().collect())
        }
        fn describe(&self) -> &'static str {
            "memory"
        }
    }

    #[test]
    fn follows_the_credential_table() {
        let kc = Mem::default();
        let b = Broker {
            plugin: "p",
            installation: "i_1",
            keychain: &kc,
            reads: vec!["identity".into()],
            writes: vec!["model-keys".into()],
            secrets: Default::default(),
        };
        let r = |v: Value| b.handle(&v).unwrap();
        assert_eq!(
            r(json!({"op":"get","credential":"identity"}))["code"],
            "not_found"
        );
        assert_eq!(
            r(json!({"op":"put","credential":"identity","value":"x"}))["code"],
            "denied",
            "readers can't write"
        );
        assert_eq!(
            r(json!({"op":"get","credential":"other"}))["code"],
            "denied"
        );
        assert_eq!(
            r(json!({"op":"put","credential":"model-keys","value":"k1"}))["op"],
            "put_ok"
        );
        assert_eq!(
            r(json!({"op":"get","credential":"model-keys"}))["value"],
            "k1",
            "writers read back"
        );
        assert_eq!(
            r(json!({"op":"delete","credential":"model-keys"}))["existed"],
            true
        );
        assert_eq!(
            r(json!({"op":"delete","credential":"model-keys"}))["existed"],
            false
        );
        assert_eq!(r(json!({"op":"daemon"}))["code"], "denied");
        assert!(b.handle(&json!({"op":"report","status":"ready"})).is_none());
        assert_eq!(b.secrets.lock().unwrap().as_slice(), [b"k1".to_vec()]);
    }
}
