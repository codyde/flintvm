//! The launcher's side of the restricted flintvmd listener: answer a
//! service's `{"op":"daemon"}` with a fresh, pre-authenticated connection
//! (PROTOCOL.md §6; hatchway CONTRACT.md §5).
//!
//! The launcher mints a session on the main socket with the grants from the
//! verified manifest, keeps the token in memory, and for every request
//! connects to the restricted socket, presents `FLINTVM-CAP <token>`, and
//! passes the connected socket to the service with `SCM_RIGHTS` alongside
//!
//! ```text
//! {"op":"daemon_ok","api":1,"images":{"runner":"sha256:<digest>"}}
//! ```
//!
//! Errors: `{"op":"error","code":"denied"|"daemon_unavailable",…}`. Sessions
//! are renewed before they expire; revocation (removal, logout, upgrade)
//! closes everything opened under them.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use flint_api::{PluginGrants, PluginSession, PluginSessionRequest};
use serde_json::{Value, json};

use crate::plan::PlanVms;

/// Renew a cached session when less than this is left, so a connection
/// handed out always has minutes to run (flintvmd also finishes a request
/// that is in flight when a session expires).
const RENEW_BEFORE: Duration = Duration::from_secs(300);

pub fn grants_from_plan(v: &PlanVms) -> PluginGrants {
    PluginGrants {
        operations: v.operations.clone(),
        events: v.events.clone(),
        guest_vsock_ports: v.guest_vsock_ports.clone(),
        guest_tcp_ports: v.guest_tcp_ports.clone(),
        forward: v.forward.clone(),
        max_vms: v.max_vms.clamp(0, u32::MAX as i64) as u32,
        max_cpus_per_vm: v.max_cpus_per_vm,
        max_total_mem_mib: v.max_total_mem_mib as u64,
        max_disk_gib: v.max_disk_gib,
        default_disk_gib: v.default_disk_gib,
        host_ports: v.host_ports.clone(),
        images: v
            .images
            .iter()
            .map(|i| (i.id.clone(), i.sha256.clone()))
            .collect(),
        egress: v.egress.clone(),
        default_image: v.default_image.clone(),
        default_egress: v.default_egress.clone(),
        default_env: v.default_env.clone(),
    }
}

/// The main daemon socket (`$FLINTVM_SOCKET`, else `~/.flintvm/flintvmd.sock`).
pub fn main_socket() -> PathBuf {
    flint_client::default_socket_path()
}

pub struct DaemonLink {
    main: PathBuf,
    req: PluginSessionRequest,
    cached: Mutex<Option<(PluginSession, Instant)>>,
}

pub struct LinkError {
    pub code: &'static str,
    pub message: String,
}

impl DaemonLink {
    pub fn new(main: PathBuf, req: PluginSessionRequest) -> Self {
        Self {
            main,
            req,
            cached: Mutex::new(None),
        }
    }

    fn session(&self, fresh: bool) -> Result<PluginSession, LinkError> {
        let mut cached = self.cached.lock().unwrap();
        if !fresh
            && let Some((s, until)) = cached.as_ref()
            && until.saturating_duration_since(Instant::now()) > RENEW_BEFORE
        {
            return Ok(s.clone());
        }
        let client = flint_client::Client::new(&self.main);
        let s = client.plugin_session(&self.req).map_err(|e| LinkError {
            code: if e.status().is_some() {
                "denied"
            } else {
                "daemon_unavailable"
            },
            message: match e.status() {
                Some(_) => format!("flintvmd refused the session: {e}"),
                None => "flintvmd is not running".to_string(),
            },
        })?;
        *cached = Some((
            s.clone(),
            Instant::now() + Duration::from_secs(s.expires_in),
        ));
        Ok(s)
    }

    fn handshake(s: &PluginSession) -> std::io::Result<UnixStream> {
        let mut c = UnixStream::connect(&s.socket)?;
        // Generous: under heavy load flintvmd can be slow to answer.
        c.set_read_timeout(Some(Duration::from_secs(30)))?;
        c.write_all(format!("FLINTVM-CAP {}\n", s.token).as_bytes())?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while c.read(&mut byte)? == 1 && byte[0] != b'\n' && line.len() < 64 {
            line.push(byte[0]);
        }
        c.set_read_timeout(None)?;
        if line.starts_with(b"OK") {
            Ok(c)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "capability refused",
            ))
        }
    }

    /// A fresh connected socket to the restricted listener.
    pub fn connect(&self) -> Result<UnixStream, LinkError> {
        let s = self.session(false)?;
        match Self::handshake(&s) {
            Ok(c) => Ok(c),
            // Revoked or expired early (daemon restart): mint once more.
            Err(_) => Self::handshake(&self.session(true)?).map_err(|e| LinkError {
                code: "daemon_unavailable",
                message: format!("the restricted flintvmd listener refused the connection: {e}"),
            }),
        }
    }

    /// When the cached session expires (ms since the epoch), if there is one.
    pub fn session_expires_ms(&self) -> Option<u64> {
        let cached = self.cached.lock().unwrap();
        let (_, until) = cached.as_ref()?;
        let left = until.saturating_duration_since(Instant::now());
        Some(crate::launcher::now_ms() + left.as_millis() as u64)
    }

    /// The `daemon_ok` frame for this installation.
    pub fn ok_frame(&self) -> Value {
        let images: serde_json::Map<String, Value> = self
            .req
            .grants
            .images
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(format!("sha256:{v}"))))
            .collect();
        json!({"op": "daemon_ok", "api": 1, "images": images})
    }
}
