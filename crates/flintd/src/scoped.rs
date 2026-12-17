//! The restricted listener: the only daemon surface a plugin sees
//! (PROTOCOL.md §7, docs/design/plugins.md "The flintvmd boundary").
//!
//! * The flintvm launcher (trusted core, on the main socket) mints a session
//!   for one plugin installation with the grants from its verified manifest
//!   (`POST /v1/plugins/sessions`), connects to the restricted socket,
//!   presents the token in a one-line handshake (`FLINTVM-CAP <token>\n` →
//!   `OK <secs>\n`) and hands the connected descriptor to the plugin with
//!   `SCM_RIGHTS`. The plugin never sees a token. Each connection is bound to
//!   its session: revocation (plugin removal, logout, upgrade, daemon
//!   restart) closes it at once, streams included; at expiry streams end and
//!   a connection finishes what it was opened for, then closes.
//! * Every route is an explicit, typed handler for one manifest operation;
//!   everything else is "no such endpoint". Keys resolve only among objects
//!   the installation owns (the daemon-set `flint.owner` label), so foreign
//!   and missing objects produce the same not-found answer.
//! * Requests are checked against the grants before the shared
//!   implementation runs: registered images only (by alias → digest), egress
//!   presets, loopback forwards of declared guest ports, no host paths,
//!   mounts or named networks, no `flint.*` labels, and the VM/CPU/memory
//!   quotas, admitted under a per-installation lock.
//! * Names live in a namespace: a plugin's `web` is stored as
//!   `plugin.<tag>.web`, so it can never collide with (and so reveal) a local
//!   or foreign `web`. Responses show `web` and drop the owner label.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use flint_api::*;
use futures_util::Stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::api::ApiJson;
use crate::error::{DResult, DaemonError};
use crate::manager::Daemon;
use crate::store::VmRow;

pub const DEFAULT_TTL_SECS: u64 = 600;
pub const MAX_TTL_SECS: u64 = 3600;
/// Handshake must arrive within this long after connecting.
/// The capability line must arrive this soon after accept (generous: under
/// heavy load a launcher can be descheduled between connect and write).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection may still run after its session expired.
const EXPIRY_GRACE: Duration = Duration::from_secs(300);

/// Operations a session can be granted (the manifest's `[flintvmd].operations`).
pub const OPERATIONS: &[&str] = &[
    "health",
    "vm.list",
    "vm.inspect",
    "vm.create",
    "vm.start",
    "vm.stop",
    "vm.remove",
    "vm.logs",
    "vm.exec",
    "vm.files.read",
    "vm.files.write",
    "snapshot.list",
    "snapshot.create",
    "snapshot.remove",
    "vm.fork",
    "guest.connect",
    "guest.tcp",
    "events.read",
];

pub const EVENTS: &[&str] = &[
    "vm.created",
    "vm.ready",
    "vm.stopped",
    "vm.removed",
    "vm.error",
];

/// Egress presets a plugin may be granted. `full` (the whole internet; never
/// the LAN or the host beyond declared host ports) covers the others.
const PRESETS: &[&str] = &["none", "dev", "llm", "full"];

/// Set on boxes a plugin creates with `full` egress (snapshots and forks
/// inherit it): they don't start again once the grant is gone. Reserved
/// (`flint.*`), so a plugin can neither set nor remove it; boxes the owner
/// adopted don't carry it and run as they did.
const EGRESS_LABEL: &str = "flint.plugin_egress";

pub struct Session {
    pub installation: String,
    pub plugin: String,
    pub service: String,
    pub release: u64,
    pub grants: PluginGrants,
    pub tag: String,
    pub expires_at: Instant,
    cancel: watch::Sender<bool>,
    open: std::sync::atomic::AtomicU64,
    total: std::sync::atomic::AtomicU64,
}

/// Counts one capability connection while it lives.
struct Open(Arc<Session>);

impl Open {
    /// A new capability connection.
    fn new(s: &Arc<Session>) -> Self {
        s.total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self::stream(s)
    }

    /// An upgraded stream that outlives its HTTP connection.
    fn stream(s: &Arc<Session>) -> Self {
        s.open.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(Arc::clone(s))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0
            .open
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Session {
    pub fn prefix(&self) -> String {
        format!("{PLUGIN_NAME_PREFIX}{}.", self.tag)
    }

    fn alive(&self) -> bool {
        !*self.cancel.borrow() && Instant::now() < self.expires_at
    }

    fn cancelled(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }
}

#[derive(Default)]
pub struct Sessions {
    by_token: Mutex<HashMap<String, Arc<Session>>>,
    admission: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

fn random_token() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn forbidden(msg: impl Into<String>) -> DaemonError {
    DaemonError::new(StatusCode::FORBIDDEN, msg, "forbidden")
}

fn quota(msg: impl Into<String>) -> DaemonError {
    DaemonError::new(StatusCode::CONFLICT, msg, "quota_exceeded")
        .with_hint("the plugin's manifest sets these limits ([flintvmd] max_vms, max_cpus_per_vm, max_total_mem_mib)")
}

/// Check grants a launcher asks for: the daemon re-validates what the
/// manifest validator already refused, so a buggy client can't widen them.
pub fn validate_grants(g: &PluginGrants) -> DResult<()> {
    for op in &g.operations {
        if !OPERATIONS.contains(&op.as_str()) {
            return Err(DaemonError::bad_request(format!(
                "unknown operation {op:?}"
            )));
        }
    }
    for ev in &g.events {
        if !EVENTS.contains(&ev.as_str()) {
            return Err(DaemonError::bad_request(format!("unknown event {ev:?}")));
        }
    }
    if g.guest_vsock_ports.contains(&flint_proto::AGENT_PORT) || g.guest_vsock_ports.contains(&0) {
        return Err(DaemonError::bad_request(
            "guest vsock port 5252 (flint-agent) is never grantable",
        ));
    }
    for e in g.egress.iter().chain(g.default_egress.iter()) {
        if !PRESETS.contains(&e.as_str()) {
            return Err(DaemonError::bad_request(format!(
                "egress {e:?} is not grantable; use none, dev, llm or full"
            )));
        }
    }
    for f in &g.forward {
        parse_forward(f).map_err(DaemonError::bad_request)?;
    }
    if g.host_ports.len() > 16 || g.host_ports.contains(&0) {
        return Err(DaemonError::bad_request(
            "host_ports must be 1-65535 (at most 16)",
        ));
    }
    let max_disk = crate::manager::MAX_DISK_GIB;
    if g.max_disk_gib.is_some_and(|d| d == 0 || d > max_disk)
        || g.default_disk_gib.is_some_and(|d| d == 0 || d > max_disk)
        || matches!((g.default_disk_gib, g.max_disk_gib), (Some(d), Some(m)) if d > m)
    {
        return Err(DaemonError::bad_request(format!(
            "disk grants must be 1-{max_disk} GiB, the default no larger than the maximum"
        )));
    }
    if g.max_vms == 0 || g.max_vms > 64 || g.max_cpus_per_vm == 0 || g.max_total_mem_mib == 0 {
        return Err(DaemonError::bad_request(
            "quotas must be positive (max_vms at most 64)",
        ));
    }
    for (alias, sha) in &g.images {
        if !valid_alias(alias) || !valid_sha(sha) {
            return Err(DaemonError::bad_request(format!(
                "bad image grant {alias:?}"
            )));
        }
    }
    Ok(())
}

fn valid_alias(a: &str) -> bool {
    !a.is_empty()
        && a.len() <= 32
        && a.as_bytes()[0].is_ascii_lowercase()
        && a.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn valid_sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPort {
    Auto,
    Port(u16),
}

fn parse_forward(f: &str) -> Result<(HostPort, u16), String> {
    let parts: Vec<&str> = f.split(':').collect();
    let [bind, host, guest] = parts.as_slice() else {
        return Err(format!("forward {f:?} is not 127.0.0.1:HOST|auto:GUEST"));
    };
    if *bind != "127.0.0.1" {
        return Err(format!("forward {f:?} must bind 127.0.0.1"));
    }
    let host = if *host == "auto" {
        HostPort::Auto
    } else {
        HostPort::Port(
            host.parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("bad host port")?,
        )
    };
    let guest: u16 = guest
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or("bad guest port")?;
    Ok((host, guest))
}

impl Sessions {
    pub fn mint(
        &self,
        req: PluginSessionRequest,
        socket: &std::path::Path,
    ) -> DResult<PluginSession> {
        if !is_installation_id(&req.installation) {
            return Err(DaemonError::bad_request(format!(
                "{:?} is not an installation ID",
                req.installation
            )));
        }
        validate_grants(&req.grants)?;
        let ttl = req
            .ttl_secs
            .unwrap_or(DEFAULT_TTL_SECS)
            .clamp(1, MAX_TTL_SECS);
        let token = random_token();
        let (cancel, _) = watch::channel(false);
        let s = Arc::new(Session {
            tag: plugin_tag(&req.installation),
            installation: req.installation,
            plugin: req.plugin,
            service: req.service,
            release: req.release,
            grants: req.grants,
            expires_at: Instant::now() + Duration::from_secs(ttl),
            cancel,
            open: Default::default(),
            total: Default::default(),
        });
        let mut map = self.by_token.lock().unwrap();
        map.retain(|_, s| s.alive());
        map.insert(token.clone(), s);
        Ok(PluginSession {
            token,
            socket: socket.display().to_string(),
            expires_in: ttl,
        })
    }

    fn redeem(&self, token: &str) -> Option<Arc<Session>> {
        let map = self.by_token.lock().unwrap();
        map.get(token).filter(|s| s.alive()).cloned()
    }

    /// Live sessions (all, or one installation's), soonest expiry last.
    pub fn list(&self, installation: Option<&str>) -> Vec<flint_api::PluginSessionInfo> {
        use std::sync::atomic::Ordering;
        let map = self.by_token.lock().unwrap();
        let mut out: Vec<_> = map
            .values()
            .filter(|s| s.alive() && installation.is_none_or(|i| s.installation == i))
            .map(|s| flint_api::PluginSessionInfo {
                installation: s.installation.clone(),
                plugin: s.plugin.clone(),
                service: s.service.clone(),
                release: s.release,
                expires_in: s
                    .expires_at
                    .saturating_duration_since(Instant::now())
                    .as_secs(),
                connections_open: s.open.load(Ordering::Relaxed),
                connections_total: s.total.load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.installation, &a.service, std::cmp::Reverse(a.expires_in)).cmp(&(
                &b.installation,
                &b.service,
                std::cmp::Reverse(b.expires_in),
            ))
        });
        out
    }

    /// End every session of an installation, closing its connections and
    /// streams. Returns how many were live.
    pub fn revoke(&self, installation: &str) -> usize {
        let mut map = self.by_token.lock().unwrap();
        let mut n = 0;
        map.retain(|_, s| {
            if s.installation == installation {
                if s.alive() {
                    n += 1;
                }
                let _ = s.cancel.send(true);
                false
            } else {
                true
            }
        });
        n
    }

    fn admission(&self, installation: &str) -> Arc<AsyncMutex<()>> {
        self.admission
            .lock()
            .unwrap()
            .entry(installation.to_string())
            .or_default()
            .clone()
    }
}

// ---------------------------------------------------------------------------
// The listener
// ---------------------------------------------------------------------------

/// The restricted socket path: beside the main socket.
pub fn socket_path(main: &std::path::Path) -> std::path::PathBuf {
    main.with_file_name("flintvmd-plugins.sock")
}

/// Accept restricted connections until shutdown.
pub async fn serve(d: Arc<Daemon>, path: std::path::PathBuf) -> std::io::Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(&path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let mut shutdown = d.shutdown_rx();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((stream, _)) => {
                    let d = Arc::clone(&d);
                    tokio::spawn(async move { connection(d, stream).await });
                }
                Err(e) => {
                    tracing::warn!("accept on the restricted socket failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = shutdown.changed() => break,
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn read_line(stream: &mut tokio::net::UnixStream) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < 256 {
        if stream.read(&mut byte).await? == 0 {
            break;
        }
        if byte[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(byte[0]);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "bad handshake",
    ))
}

/// Every way flintvmd ends a restricted connection without an answer is
/// logged with why: a plugin only sees the connection close.
async fn connection(d: Arc<Daemon>, mut stream: tokio::net::UnixStream) {
    let accepted = Instant::now();
    let line = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_line(&mut stream)).await {
        Ok(Ok(l)) => l,
        Ok(Err(e)) => {
            tracing::warn!("restricted connection closed: the capability handshake failed: {e}");
            return;
        }
        Err(_) => {
            tracing::warn!(
                "restricted connection closed: no capability line within {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            );
            return;
        }
    };
    let Some(token) = line.strip_prefix("FLINTVM-CAP ") else {
        tracing::warn!("restricted connection closed: not a capability handshake");
        return;
    };
    let Some(session) = d.plugins.redeem(token.trim()) else {
        tracing::info!("restricted connection refused: unknown, expired or revoked capability");
        let _ = stream.write_all(b"DENIED\n").await;
        return;
    };
    let who = format!("{}/{}", session.plugin, session.service);
    let _open = Open::new(&session);
    let left = session.expires_at.saturating_duration_since(Instant::now());
    if let Err(e) = stream
        .write_all(format!("OK {}\n", left.as_secs()).as_bytes())
        .await
    {
        tracing::warn!(
            plugin = %who,
            "restricted connection closed: answering the handshake failed after {}ms: {e}",
            accepted.elapsed().as_millis()
        );
        return;
    }
    let scope = Scope {
        d: Arc::clone(&d),
        s: Arc::clone(&session),
    };
    // Whether a request has started on this connection (see expiry below).
    let started = Arc::new(tokio::sync::Notify::new());
    let served = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let app = router().with_state(scope).layer(axum::middleware::from_fn({
        let (started, served) = (Arc::clone(&started), Arc::clone(&served));
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            served.store(true, std::sync::atomic::Ordering::SeqCst);
            started.notify_one();
            next.run(req)
        }
    }));
    let svc = hyper_util::service::TowerToHyperService::new(app);
    let conn = hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
        .with_upgrades();
    tokio::pin!(conn);
    let mut cancel = session.cancelled();
    let mut shutdown = d.shutdown_rx();
    tokio::select! {
        r = conn.as_mut() => {
            if let Err(e) = r {
                tracing::warn!(
                    plugin = %who,
                    "restricted connection ended with an error after {}ms: {e}",
                    accepted.elapsed().as_millis()
                );
            }
            return;
        }
        // Revocation (removal, logout, upgrade) ends access at once.
        _ = cancel.wait_for(|c| *c) => {
            tracing::info!(plugin = %who, "closing a plugin connection: its session was revoked");
            return;
        }
        _ = shutdown.wait_for(|s| *s) => return,
        _ = tokio::time::sleep_until(session.expires_at.into()) => {}
    }
    // Expired. This connection was authenticated while the session was
    // valid, so what it was opened for is still answered: a request in
    // flight (creating a VM takes a while), or its first request if that
    // hasn't arrived yet (under heavy load a plugin can take a long time to
    // send it). Then it closes: no further requests, and an idle keep-alive
    // connection closes at once. New handshakes need a live session.
    if !served.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::select! {
            r = conn.as_mut() => {
                if let Err(e) = r {
                    tracing::warn!(plugin = %who, "restricted connection ended with an error: {e}");
                }
                return;
            }
            _ = started.notified() => {}
            _ = cancel.wait_for(|c| *c) => {
                tracing::info!(plugin = %who, "closing a plugin connection: its session was revoked");
                return;
            }
            _ = shutdown.wait_for(|s| *s) => return,
            _ = tokio::time::sleep(EXPIRY_GRACE) => {
                tracing::warn!(
                    plugin = %who,
                    "closing a plugin connection: no request {}s after its session expired",
                    EXPIRY_GRACE.as_secs()
                );
                return;
            }
        }
    }
    conn.as_mut().graceful_shutdown();
    tokio::select! {
        r = tokio::time::timeout(EXPIRY_GRACE, conn.as_mut()) => {
            if r.is_err() {
                tracing::warn!(
                    plugin = %who,
                    "closing a plugin connection still busy {}s after its session expired",
                    EXPIRY_GRACE.as_secs()
                );
            }
        }
        _ = cancel.wait_for(|c| *c) => {
            tracing::info!(plugin = %who, "closing a plugin connection: its session was revoked");
        }
        _ = shutdown.wait_for(|s| *s) => {}
    }
}

// ---------------------------------------------------------------------------
// Scope: resolution, validation, scrubbing
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Scope {
    pub d: Arc<Daemon>,
    pub s: Arc<Session>,
}

fn not_found_vm(key: &str) -> DaemonError {
    DaemonError::not_found(
        format!("no VM matching {key:?}"),
        "list your VMs with GET /v1/vms",
    )
}

fn not_found_snapshot(key: &str) -> DaemonError {
    DaemonError::not_found(
        format!("no snapshot matching {key:?}"),
        "list your snapshots with GET /v1/snapshots",
    )
}

impl Scope {
    /// The disk a create gets: what it asked for, else the manifest's
    /// default; never above `max_disk_gib` (else the default) per VM.
    fn disk(&self, asked: Option<u64>) -> DResult<Option<u64>> {
        let g = &self.s.grants;
        let cap = g.max_disk_gib.or(g.default_disk_gib);
        match (asked.or(g.default_disk_gib), cap) {
            (None, _) => Ok(None),
            (Some(d), Some(c)) if d <= c => Ok(Some(d)),
            (Some(d), Some(c)) => Err(quota(format!(
                "a {d} GiB disk is over this plugin's limit of {c} GiB per VM"
            ))),
            (Some(_), None) => Err(forbidden(
                "this plugin is not granted larger disks ([flintvmd] max_disk_gib)",
            )),
        }
    }

    fn require(&self, op: &str) -> DResult<()> {
        // Expiry is enforced at the handshake: a connection made while the
        // session was valid finishes what it was opened for. Revocation
        // (removal, logout, upgrade) ends access at once.
        if *self.s.cancel.borrow() {
            return Err(DaemonError::new(
                StatusCode::UNAUTHORIZED,
                "capability revoked",
                "capability_revoked",
            )
            .with_hint("ask your launcher for a new daemon connection"));
        }
        if self.s.grants.operations.iter().any(|o| o == op) {
            Ok(())
        } else {
            Err(forbidden(format!("this plugin is not granted {op}")))
        }
    }

    fn owns(&self, labels: &BTreeMap<String, String>) -> bool {
        labels.get(OWNER_LABEL).map(String::as_str) == Some(self.s.installation.as_str())
    }

    fn display(&self, name: &str) -> String {
        name.strip_prefix(&self.s.prefix())
            .unwrap_or(name)
            .to_string()
    }

    fn internal(&self, name: &str) -> DResult<String> {
        let full = format!("{}{name}", self.s.prefix());
        if name.is_empty()
            || name.starts_with(PLUGIN_NAME_PREFIX)
            || !crate::names::valid_name(&full)
        {
            return Err(DaemonError::bad_request(format!(
                "invalid name {name:?}: use lowercase letters, digits, '.', '_' or '-' (at most {} characters)",
                63 - self.s.prefix().len()
            )));
        }
        Ok(full)
    }

    fn scrub_vm(&self, mut v: VmInfo) -> VmInfo {
        v.name = self.display(&v.name);
        v.labels.remove(OWNER_LABEL);
        v
    }

    fn scrub_snapshot(&self, mut s: SnapshotInfo) -> SnapshotInfo {
        s.vm_name = self.display(&s.vm_name);
        s.labels.remove(OWNER_LABEL);
        s
    }

    /// Errors from the shared implementation may name internal names.
    fn scrub_err(&self, mut e: DaemonError) -> DaemonError {
        let p = self.s.prefix();
        e.body.error = e.body.error.replace(&p, "");
        e.body.hint = e.body.hint.map(|h| h.replace(&p, ""));
        e
    }

    fn owned_vms(&self) -> DResult<Vec<VmRow>> {
        Ok(self
            .d
            .store
            .list_vms()?
            .into_iter()
            .filter(|r| self.owns(&r.info.labels))
            .collect())
    }

    fn owned_snapshots(&self) -> DResult<Vec<SnapshotInfo>> {
        Ok(self
            .d
            .store
            .list_snapshots(None)?
            .into_iter()
            .filter(|s| self.owns(&s.labels))
            .collect())
    }

    /// Exact id, exact name, then a unique id/name prefix: among owned VMs only.
    fn resolve_vm(&self, key: &str) -> DResult<VmRow> {
        let vms = self.owned_vms()?;
        if let Some(r) = vms.iter().find(|r| r.info.id == key) {
            return Ok(r.clone());
        }
        if let Some(r) = vms.iter().find(|r| self.display(&r.info.name) == key) {
            return Ok(r.clone());
        }
        let matches: Vec<&VmRow> = vms
            .iter()
            .filter(|r| r.info.id.starts_with(key) || self.display(&r.info.name).starts_with(key))
            .collect();
        match matches.as_slice() {
            [r] if !key.is_empty() => Ok((*r).clone()),
            [] | [_] => Err(not_found_vm(key)),
            _ => Err(DaemonError::conflict(format!(
                "{key:?} matches {} of your VMs; be more specific",
                matches.len()
            ))),
        }
    }

    fn resolve_snapshot(&self, key: &str) -> DResult<SnapshotInfo> {
        let snaps = self.owned_snapshots()?;
        if let Some(s) = snaps.iter().find(|s| s.id == key) {
            return Ok(s.clone());
        }
        if let Some((vm, name)) = key.split_once('/')
            && let Some(s) = snaps
                .iter()
                .find(|s| self.display(&s.vm_name) == vm && s.name == name)
        {
            return Ok(s.clone());
        }
        let matches: Vec<&SnapshotInfo> = snaps
            .iter()
            .filter(|s| s.name == key || (!key.is_empty() && s.id.starts_with(key)))
            .collect();
        match matches.as_slice() {
            [s] => Ok((*s).clone()),
            [] => Err(not_found_snapshot(key)),
            _ => Err(DaemonError::conflict(format!(
                "{key:?} matches {} of your snapshots; use VM/SNAPSHOT",
                matches.len()
            ))),
        }
    }

    fn check_labels(&self, labels: &BTreeMap<String, String>) -> DResult<()> {
        if let Some(k) = labels.keys().find(|k| k.starts_with("flint.")) {
            return Err(forbidden(format!("label {k:?} is reserved for flintvm")));
        }
        Ok(())
    }

    fn ports(&self, ports: Vec<PortMapping>) -> DResult<Vec<PortMapping>> {
        let rules: Vec<(HostPort, u16)> = self
            .s
            .grants
            .forward
            .iter()
            .filter_map(|f| parse_forward(f).ok())
            .collect();
        let mut out = Vec::new();
        for mut p in ports {
            if p.bind.as_deref().is_some_and(|b| b != "127.0.0.1") {
                return Err(forbidden("plugins may only forward to 127.0.0.1"));
            }
            if p.stride.is_some() {
                return Err(forbidden(
                    "per-clone port strides are not available to plugins",
                ));
            }
            if p.protocol.as_deref().is_some_and(|x| x != "tcp") {
                return Err(forbidden("plugins may only forward TCP"));
            }
            let Some((host, _)) = rules.iter().find(|(_, g)| *g == p.guest) else {
                return Err(forbidden(format!(
                    "guest port {} is not a declared forward",
                    p.guest
                )));
            };
            p.host = match host {
                HostPort::Port(h) if p.host == 0 || p.host == *h => *h,
                HostPort::Port(h) => {
                    return Err(forbidden(format!("this forward's host port is {h}")));
                }
                HostPort::Auto if p.host >= 1024 => p.host,
                HostPort::Auto => std::net::TcpListener::bind("127.0.0.1:0")
                    .and_then(|l| l.local_addr())
                    .map(|a| a.port())
                    .map_err(|e| DaemonError::internal(format!("no free loopback port: {e}")))?,
            };
            p.bind = Some("127.0.0.1".into());
            out.push(p);
        }
        Ok(out)
    }

    /// The image reference for a granted alias, registered for this installation.
    async fn image(&self, alias: &str) -> DResult<String> {
        let Some(sha) = self.s.grants.images.get(alias) else {
            return Err(DaemonError::not_found(
                format!("no image {alias:?} for this plugin"),
                "use an image alias from the plugin's manifest",
            ));
        };
        let images = self.d.images.list().await?;
        images
            .into_iter()
            .find(|i| {
                self.owns(&i.labels)
                    && i.labels.get("flint.plugin_image").map(String::as_str) == Some(alias)
                    && i.labels.get("flint.digest") == Some(sha)
            })
            .map(|i| i.reference)
            .ok_or_else(|| {
                DaemonError::not_found(
                    format!("image {alias:?} is not registered for this installation"),
                    "reinstall the plugin so flintvm registers its image",
                )
            })
    }

    fn running_mem(&self) -> DResult<u64> {
        Ok(self
            .owned_vms()?
            .iter()
            .filter(|r| {
                matches!(
                    r.info.state,
                    VmState::Creating | VmState::Starting | VmState::Running | VmState::Paused
                )
            })
            .map(|r| r.info.mem_mib)
            .sum())
    }

    /// Admission: `new_vms` more VMs, of which `starting` will hold memory.
    fn admit(&self, new_vms: u32, starting: u32, cpus: u32, mem_each: u64) -> DResult<()> {
        let g = &self.s.grants;
        if cpus > g.max_cpus_per_vm {
            return Err(quota(format!(
                "{cpus} CPUs is over this plugin's {} per VM",
                g.max_cpus_per_vm
            )));
        }
        let have = self.owned_vms()?.len() as u32;
        if have + new_vms > g.max_vms {
            return Err(quota(format!(
                "this plugin may have {} VMs and has {have}",
                g.max_vms
            )));
        }
        if starting > 0 {
            let used = self.running_mem()?;
            let want = mem_each * starting as u64;
            if used + want > g.max_total_mem_mib {
                return Err(quota(format!(
                    "{want} MiB more would exceed this plugin's {} MiB ({used} MiB in use)",
                    g.max_total_mem_mib
                )));
            }
        }
        Ok(())
    }

    /// The VM's policy spec: the granted egress plus the declared host ports
    /// (`dev,host:11435`). The gateway enforces both.
    fn net(&self, asked: Option<String>) -> DResult<String> {
        let mut net = self.egress(asked)?;
        if net == "full" {
            // The internet, but the gateway (this Mac's loopback) stays
            // closed beyond the declared host ports.
            net.push_str(",host:none");
        }
        for p in &self.s.grants.host_ports {
            net.push_str(&format!(",host:{p}"));
        }
        Ok(net)
    }

    /// A box or snapshot this plugin made with full egress it is no longer
    /// granted (an upgrade dropped it): refuse to run it.
    fn check_full_egress(&self, labels: &BTreeMap<String, String>, what: &str) -> DResult<()> {
        if labels.get(EGRESS_LABEL).map(String::as_str) == Some("full") && !self.full_egress() {
            return Err(forbidden(format!(
                "{what} can reach the whole internet, which this plugin is no longer granted; create a new one"
            )));
        }
        Ok(())
    }

    /// A box or snapshot from before an upgrade may carry host ports the
    /// plugin no longer declares: refuse to run it rather than keep them open.
    fn check_host_ports(&self, net: Option<&str>, what: &str) -> DResult<()> {
        let stale: Vec<String> = host_ports_of(net.unwrap_or(""))
            .into_iter()
            .filter(|p| !self.s.grants.host_ports.contains(p))
            .map(|p| p.to_string())
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        Err(forbidden(format!(
            "{what} can reach host port {}, which this plugin no longer declares; create a new one",
            stale.join(",")
        )))
    }

    fn full_egress(&self) -> bool {
        self.s.grants.egress.iter().any(|e| e == "full")
    }

    fn egress(&self, net: Option<String>) -> DResult<String> {
        let net = net
            .or_else(|| self.s.grants.default_egress.clone())
            .or_else(|| self.s.grants.egress.first().cloned())
            .unwrap_or_else(|| "none".into());
        // `user` is flintvmd's other name for `full`.
        let net = if net == "user" {
            "full".to_string()
        } else {
            net
        };
        if !self.s.grants.egress.contains(&net)
            && !(net == "none" && self.s.grants.egress.is_empty())
            && !(self.full_egress() && PRESETS.contains(&net.as_str()))
        {
            return Err(forbidden(format!(
                "egress {net:?} is not granted to this plugin (granted: {})",
                self.s.grants.egress.join(", ")
            )));
        }
        Ok(net)
    }
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn router() -> Router<Scope> {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/vms", get(list_vms).post(create_vm))
        .route("/v1/vms/{key}", get(get_vm).delete(delete_vm))
        .route("/v1/vms/{key}/start", post(start_vm))
        .route("/v1/vms/{key}/stop", post(stop_vm))
        .route("/v1/vms/{key}/logs", get(logs_vm))
        .route("/v1/vms/{key}/exec", post(exec_vm))
        .route("/v1/vms/{key}/files", get(read_file).put(write_file))
        .route("/v1/vms/{key}/connect", post(connect_vm))
        .route("/v1/vms/{key}/tcp", post(tcp_vm))
        .route("/v1/vms/{key}/snapshots", post(snapshot_vm))
        .route("/v1/vms/{key}/fork", post(fork_vm))
        .route("/v1/snapshots", get(list_snapshots))
        .route(
            "/v1/snapshots/{key}",
            get(get_snapshot).delete(delete_snapshot),
        )
        .route("/v1/events", get(events))
        .fallback(no_endpoint)
}

async fn no_endpoint() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorBody::new("no such endpoint", "not_found")),
    )
        .into_response()
}

async fn health(State(sc): State<Scope>) -> DResult<Json<serde_json::Value>> {
    sc.require("health")?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": sc.s.plugin,
        "service": sc.s.service,
        "expires_in": sc.s.expires_at.saturating_duration_since(Instant::now()).as_secs(),
    })))
}

async fn list_vms(
    State(sc): State<Scope>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<VmList>> {
    sc.require("vm.list")?;
    let filters = crate::api::label_filters(&q);
    let vms = sc
        .owned_vms()?
        .into_iter()
        .map(|r| sc.scrub_vm(r.info))
        .filter(|v| filters.iter().all(|(k, val)| v.labels.get(k) == Some(val)))
        .collect();
    Ok(Json(VmList { vms }))
}

async fn create_vm(
    State(sc): State<Scope>,
    ApiJson(mut req): ApiJson<CreateVmRequest>,
) -> DResult<Response> {
    sc.require("vm.create")?;
    if req.kernel.is_some() || req.rootfs.is_some() {
        return Err(forbidden(
            "host kernel and rootfs paths are not available to plugins",
        ));
    }
    if !req.volumes.is_empty() {
        return Err(forbidden("host mounts are not available to plugins"));
    }
    if req.network.is_some() || !req.aliases.is_empty() {
        return Err(forbidden("named networks are not available to plugins"));
    }
    sc.check_labels(&req.labels)?;
    let mut mem = req.mem_mib.unwrap_or(512);
    let mut cpus = req.cpus.unwrap_or(2.min(sc.s.grants.max_cpus_per_vm));
    if let Some(parent) = req.parent.take() {
        let snap = sc.resolve_snapshot(&parent)?;
        mem = snap.mem_mib;
        cpus = snap.cpus;
        req.parent = Some(snap.id);
    } else {
        req.disk_gib = sc.disk(req.disk_gib)?;
        let alias = req
            .image
            .clone()
            .or_else(|| sc.s.grants.default_image.clone())
            .ok_or_else(|| DaemonError::bad_request("create needs an image alias"))?;
        req.image = Some(sc.image(&alias).await?);
    }
    req.cpus = Some(cpus);
    req.mem_mib = Some(mem);
    req.net = Some(sc.net(req.net.take())?);
    if req.net.as_deref().is_some_and(|n| n.starts_with("full,")) {
        req.labels.insert(EGRESS_LABEL.into(), "full".into());
    }
    for (k, v) in &sc.s.grants.default_env {
        req.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    req.ports = sc.ports(std::mem::take(&mut req.ports))?;
    req.name = Some(match req.name.take() {
        Some(n) => sc.internal(&n)?,
        None => sc.internal(&crate::names::generate())?,
    });
    req.labels
        .insert(OWNER_LABEL.into(), sc.s.installation.clone());
    let starting = req.start.unwrap_or(true);
    let lock = sc.d.plugins.admission(&sc.s.installation);
    let _held = lock.lock().await;
    sc.admit(1, u32::from(starting), cpus, mem)?;
    let info = sc.d.create_vm(req).await.map_err(|e| sc.scrub_err(e))?;
    Ok((StatusCode::CREATED, Json(sc.scrub_vm(info))).into_response())
}

async fn get_vm(State(sc): State<Scope>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    sc.require("vm.inspect")?;
    let row = sc.resolve_vm(&key)?;
    let info =
        sc.d.inspect_vm(&row.info.id)
            .await
            .map_err(|e| sc.scrub_err(e))?;
    Ok(Json(sc.scrub_vm(info)))
}

async fn delete_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::DeleteQuery>,
) -> DResult<StatusCode> {
    sc.require("vm.remove")?;
    let row = sc.resolve_vm(&key)?;
    let force = matches!(q.force.as_deref(), Some("1" | "true" | "yes"));
    sc.d.remove_vm(&row.info.id, force)
        .await
        .map_err(|e| sc.scrub_err(e))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn start_vm(State(sc): State<Scope>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    sc.require("vm.start")?;
    let row = sc.resolve_vm(&key)?;
    sc.check_host_ports(row.info.net.as_deref(), "this box")?;
    sc.check_full_egress(&row.info.labels, "this box")?;
    let lock = sc.d.plugins.admission(&sc.s.installation);
    let _held = lock.lock().await;
    // Starting anything that doesn't hold memory now must fit the budget.
    if !matches!(
        row.info.state,
        VmState::Creating | VmState::Starting | VmState::Running | VmState::Paused
    ) {
        sc.admit(0, 1, row.info.cpus, row.info.mem_mib)?;
    }
    let info =
        sc.d.start_vm(&row.info.id)
            .await
            .map_err(|e| sc.scrub_err(e))?;
    Ok(Json(sc.scrub_vm(info)))
}

async fn stop_vm(State(sc): State<Scope>, Path(key): Path<String>) -> DResult<Json<VmInfo>> {
    sc.require("vm.stop")?;
    let row = sc.resolve_vm(&key)?;
    let info =
        sc.d.stop_vm(&row.info.id)
            .await
            .map_err(|e| sc.scrub_err(e))?;
    Ok(Json(sc.scrub_vm(info)))
}

async fn logs_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::LogQuery>,
) -> DResult<Response> {
    sc.require("vm.logs")?;
    if q.source.as_deref().is_some_and(|s| s != "console") {
        return Err(forbidden("plugins may read the guest console only"));
    }
    let row = sc.resolve_vm(&key)?;
    crate::api::logs_vm(State(Arc::clone(&sc.d)), Path(row.info.id), Query(q)).await
}

async fn exec_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::ExecQuery>,
    request: axum::extract::Request,
) -> DResult<Response> {
    sc.require("vm.exec")?;
    let row = sc.resolve_vm(&key)?;
    crate::api::exec_vm(
        State(Arc::clone(&sc.d)),
        Path(row.info.id),
        Query(q),
        request,
    )
    .await
    .map_err(|e| sc.scrub_err(e))
}

async fn read_file(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::FileQuery>,
) -> DResult<Response> {
    sc.require("vm.files.read")?;
    let row = sc.resolve_vm(&key)?;
    crate::api::download_file(State(Arc::clone(&sc.d)), Path(row.info.id), Query(q))
        .await
        .map_err(|e| sc.scrub_err(e))
}

async fn write_file(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::FileQuery>,
    request: axum::extract::Request,
) -> DResult<StatusCode> {
    sc.require("vm.files.write")?;
    let row = sc.resolve_vm(&key)?;
    crate::api::upload_file(
        State(Arc::clone(&sc.d)),
        Path(row.info.id),
        Query(q),
        request,
    )
    .await
    .map_err(|e| sc.scrub_err(e))
}

#[derive(Debug, serde::Deserialize)]
struct PortQuery {
    port: u32,
}

fn on_upgrade(req: axum::extract::Request) -> DResult<hyper::upgrade::OnUpgrade> {
    let (parts, _) = req.into_parts();
    parts
        .extensions
        .get::<hyper::upgrade::OnUpgrade>()
        .cloned()
        .ok_or_else(|| DaemonError::bad_request("this endpoint requires an HTTP upgrade"))
}

fn switching(protocol: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, protocol)
        .body(Body::empty())
        .unwrap()
}

/// Splice an upgraded connection to a guest stream until either side
/// closes or the session ends.
fn splice<G>(
    sc: Scope,
    upgrade: hyper::upgrade::OnUpgrade,
    mut guest: G,
    prefix: Vec<u8>,
    vm_id: String,
) where
    G: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    sc.d.vm_activity_begin(&vm_id);
    let open = Open::stream(&sc.s);
    tokio::spawn(async move {
        let _open = open;
        let mut cancel = sc.s.cancelled();
        if let Ok(upgraded) = upgrade.await {
            let mut io = hyper_util::rt::TokioIo::new(upgraded);
            let ok = prefix.is_empty() || io.write_all(&prefix).await.is_ok();
            if ok {
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut io, &mut guest) => {}
                    _ = cancel.wait_for(|c| *c) => {}
                    _ = tokio::time::sleep_until(sc.s.expires_at.into()) => {}
                }
            }
        }
        sc.d.vm_activity_end(&vm_id);
    });
}

async fn connect_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<PortQuery>,
    req: axum::extract::Request,
) -> DResult<Response> {
    sc.require("guest.connect")?;
    if q.port == flint_proto::AGENT_PORT || !sc.s.grants.guest_vsock_ports.contains(&q.port) {
        return Err(forbidden(format!(
            "guest vsock port {} is not granted",
            q.port
        )));
    }
    let row = sc.resolve_vm(&key)?;
    sc.d.ensure_awake_for_use(&row.info.id).await?;
    let row = sc.d.resolve_vm(&row.info.id)?;
    sc.d.require_running(&row).map_err(|e| sc.scrub_err(e))?;
    let upgrade = on_upgrade(req)?;
    let spec = sc.d.spec_for(&row)?;
    let guest =
        sc.d.backend
            .connect_guest(&spec, q.port)
            .await
            .map_err(|e| {
                DaemonError::unavailable(
                    format!("cannot connect to guest port {}: {e}", q.port),
                    "is the guest service listening?",
                )
            })?;
    splice(sc, upgrade, guest, Vec::new(), row.info.id.clone());
    Ok(switching("flint-connect"))
}

/// `guest.tcp`: the daemon asks the guest agent to connect to 127.0.0.1:PORT
/// inside the VM and splices the bytes. The plugin never talks to the agent.
async fn tcp_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<PortQuery>,
    req: axum::extract::Request,
) -> DResult<Response> {
    sc.require("guest.tcp")?;
    let port = u16::try_from(q.port).unwrap_or(0);
    if !sc.s.grants.guest_tcp_ports.contains(&port) {
        return Err(forbidden(format!(
            "guest TCP port {} is not granted",
            q.port
        )));
    }
    let row = sc.resolve_vm(&key)?;
    sc.d.ensure_awake_for_use(&row.info.id).await?;
    let row = sc.d.resolve_vm(&row.info.id)?;
    sc.d.require_running(&row).map_err(|e| sc.scrub_err(e))?;
    if !row.info.agent {
        return Err(crate::api::no_agent_error(&sc.scrub_vm(row.info.clone())));
    }
    let upgrade = on_upgrade(req)?;
    let d = Arc::clone(&sc.d);
    let row2 = row.clone();
    let pipe = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let mut client = d
            .connect_agent(&row2)
            .map_err(|e| std::io::Error::other(e.body.error))?;
        client.connect_tcp(port)?;
        Ok(client.into_pipe())
    })
    .await
    .map_err(|e| DaemonError::internal(format!("guest tcp task: {e}")))?
    .map_err(|e| {
        DaemonError::unavailable(
            format!("cannot connect to guest TCP port {port}: {e}"),
            "is the guest service listening on 127.0.0.1?",
        )
    })?;
    pipe.stream
        .set_nonblocking(true)
        .map_err(|e| DaemonError::internal(e.to_string()))?;
    let stream = tokio::net::UnixStream::from_std(pipe.stream)
        .map_err(|e| DaemonError::internal(e.to_string()))?;
    splice(sc, upgrade, stream, pipe.pending, row.info.id.clone());
    Ok(switching("flint-tcp"))
}

async fn snapshot_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    ApiJson(req): ApiJson<CreateSnapshotRequest>,
) -> DResult<Response> {
    sc.require("snapshot.create")?;
    sc.check_labels(&req.labels)?;
    let row = sc.resolve_vm(&key)?;
    let snap =
        sc.d.snapshot_vm_with_fork_options(
            &row.info.id,
            req.name,
            req.labels,
            req.allow_secrets_in_snapshot,
            req.on_fork,
            req.env,
        )
        .await
        .map_err(|e| sc.scrub_err(e))?;
    Ok((StatusCode::CREATED, Json(sc.scrub_snapshot(snap))).into_response())
}

async fn fork_vm(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    ApiJson(mut req): ApiJson<ForkRequest>,
) -> DResult<Json<ForkResponse>> {
    sc.require("vm.fork")?;
    if req.network.is_some() || !req.aliases.is_empty() {
        return Err(forbidden("named networks are not available to plugins"));
    }
    sc.check_labels(&req.labels)?;
    let snap = match sc.resolve_snapshot(&key) {
        Ok(s) => s,
        Err(e) if e.status == StatusCode::NOT_FOUND => {
            let row = sc.resolve_vm(&key)?;
            sc.owned_snapshots()?
                .into_iter()
                .filter(|s| s.vm_id == row.info.id)
                .max_by_key(|s| s.created_at_ms)
                .ok_or_else(|| {
                    DaemonError::conflict(format!("VM {key} has no snapshots to fork from"))
                })?
        }
        Err(e) => return Err(e),
    };
    sc.check_host_ports(snap.net.as_deref(), "this snapshot")?;
    sc.check_full_egress(&snap.labels, "this snapshot")?;
    let count = req.count.unwrap_or(1).clamp(1, 32);
    if count > 1 && !req.ports.is_empty() {
        return Err(DaemonError::bad_request(
            "fork clones with forwards one at a time",
        ));
    }
    req.ports = sc.ports(std::mem::take(&mut req.ports))?;
    if let Some(n) = req.name.take() {
        req.name = Some(sc.internal(&n)?);
    }
    req.name_prefix = Some(match req.name_prefix.take() {
        Some(p) => sc.internal(&p)?,
        None => sc.s.prefix(),
    });
    if req.name.is_some() {
        req.name_prefix = None;
    }
    req.labels
        .insert(OWNER_LABEL.into(), sc.s.installation.clone());
    let lock = sc.d.plugins.admission(&sc.s.installation);
    let _held = lock.lock().await;
    let starting = if req.start.unwrap_or(true) { count } else { 0 };
    sc.admit(count, starting, snap.cpus, snap.mem_mib)?;
    let mut resp =
        sc.d.fork_snapshot(&snap.id, req)
            .await
            .map_err(|e| sc.scrub_err(e))?;
    resp.vms = resp.vms.into_iter().map(|v| sc.scrub_vm(v)).collect();
    Ok(Json(resp))
}

async fn list_snapshots(
    State(sc): State<Scope>,
    Query(q): Query<Vec<(String, String)>>,
) -> DResult<Json<SnapshotList>> {
    sc.require("snapshot.list")?;
    let vm = match q.iter().find(|(k, _)| k == "vm") {
        Some((_, v)) => Some(sc.resolve_vm(v)?.info.id),
        None => None,
    };
    let filters = crate::api::label_filters(&q);
    let snapshots = sc
        .owned_snapshots()?
        .into_iter()
        .filter(|s| vm.as_ref().is_none_or(|id| &s.vm_id == id))
        .map(|s| sc.scrub_snapshot(s))
        .filter(|s| filters.iter().all(|(k, v)| s.labels.get(k) == Some(v)))
        .collect();
    Ok(Json(SnapshotList { snapshots }))
}

async fn get_snapshot(
    State(sc): State<Scope>,
    Path(key): Path<String>,
) -> DResult<Json<SnapshotInfo>> {
    sc.require("snapshot.list")?;
    Ok(Json(sc.scrub_snapshot(sc.resolve_snapshot(&key)?)))
}

async fn delete_snapshot(
    State(sc): State<Scope>,
    Path(key): Path<String>,
    Query(q): Query<crate::api::DeleteQuery>,
) -> DResult<StatusCode> {
    sc.require("snapshot.remove")?;
    let snap = sc.resolve_snapshot(&key)?;
    let force = matches!(q.force.as_deref(), Some("1" | "true" | "yes"));
    sc.d.delete_snapshot(&snap.id, force)
        .await
        .map_err(|e| sc.scrub_err(e))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn events(
    State(sc): State<Scope>,
) -> DResult<Sse<impl Stream<Item = Result<SseEvent, std::convert::Infallible>>>> {
    sc.require("events.read")?;
    let rx = sc.d.subscribe();
    let cancel = sc.s.cancelled();
    let shutdown = sc.d.shutdown_rx();
    let state = (rx, cancel, shutdown, sc, 0u64);
    let stream = futures_util::stream::unfold(
        state,
        |(mut rx, mut cancel, mut shutdown, sc, mut seq)| async move {
            loop {
                if *cancel.borrow() || *shutdown.borrow() || !sc.s.alive() {
                    return None;
                }
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            if !sc.owns(&ev.labels) || !sc.s.grants.events.contains(&ev.kind) {
                                continue;
                            }
                            let Some(vm_id) = ev.vm_id.clone() else { continue };
                            seq += 1;
                            let out = ScopedEvent {
                                seq,
                                at_ms: ev.at_ms,
                                kind: ev.kind.clone(),
                                vm_id,
                                vm_name: ev.vm_name.as_deref().map(|n| sc.display(n)),
                                state: ev.state,
                            };
                            let data = serde_json::to_string(&out).unwrap_or_default();
                            return Some((Ok(SseEvent::default().data(data)), (rx, cancel, shutdown, sc, seq)));
                        }
                        // A slow consumer loses events, not the stream: reconcile
                        // with GET /v1/vms after reconnecting.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = cancel.changed() => return None,
                    _ = shutdown.changed() => return None,
                    _ = tokio::time::sleep_until(sc.s.expires_at.into()) => return None,
                }
            }
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

// ---------------------------------------------------------------------------
// Main-socket administration (the flintvm manager and launcher)
// ---------------------------------------------------------------------------

/// Register a verified guest disk as an installation's image alias.
pub async fn register_image(d: &Arc<Daemon>, req: PluginImageRequest) -> DResult<ImageInfo> {
    if !is_installation_id(&req.installation) || !valid_alias(&req.alias) || !valid_sha(&req.sha256)
    {
        return Err(DaemonError::bad_request(
            "bad installation, alias or sha256",
        ));
    }
    let path = std::path::PathBuf::from(&req.path);
    let tag = plugin_tag(&req.installation);
    let reference = format!(
        "{PLUGIN_NAME_PREFIX}{tag}.{}.{}",
        req.alias,
        &req.sha256[..12]
    );
    if let Some(existing) = d
        .images
        .list()
        .await?
        .into_iter()
        .find(|i| i.reference == reference && i.labels.get("flint.digest") == Some(&req.sha256))
    {
        return Ok(existing);
    }
    let digest = {
        let p = path.clone();
        tokio::task::spawn_blocking(move || crate::images::sha256_file(&p))
            .await
            .map_err(|e| DaemonError::internal(e.to_string()))?
            .map_err(|e| DaemonError::bad_request(format!("cannot read {}: {e}", req.path)))?
    };
    if digest != req.sha256 {
        return Err(DaemonError::bad_request(format!(
            "{} has sha256 {digest}, not {}",
            req.path, req.sha256
        )));
    }
    let mut labels = BTreeMap::new();
    labels.insert(OWNER_LABEL.to_string(), req.installation.clone());
    labels.insert("flint.plugin_image".to_string(), req.alias.clone());
    labels.insert("flint.digest".to_string(), req.sha256.clone());
    d.images.import(&reference, &path, labels).await
}

/// Explicitly move unowned VMs (and their snapshots) into an installation.
pub fn adopt(
    d: &Arc<Daemon>,
    installation: &str,
    req: PluginAdoptRequest,
) -> DResult<PluginAdoptResponse> {
    if !is_installation_id(installation) {
        return Err(DaemonError::bad_request("bad installation ID"));
    }
    let mut rows = Vec::new();
    for key in &req.vms {
        let row = d.resolve_vm(key)?;
        if let Some(owner) = row.info.labels.get(OWNER_LABEL) {
            return Err(DaemonError::conflict(format!(
                "VM {} already belongs to plugin installation {owner}",
                row.info.name
            )));
        }
        if row.info.labels.contains_key("flint.workspace") {
            return Err(DaemonError::conflict(format!(
                "VM {} is a workspace; workspaces stay local",
                row.info.name
            )));
        }
        rows.push(row);
    }
    let mut adopted = Vec::new();
    let mut snapshots = 0;
    for mut row in rows {
        row.info
            .labels
            .insert(OWNER_LABEL.into(), installation.to_string());
        d.store.update_vm(&row)?;
        for mut s in d.store.list_snapshots(Some(&row.info.id))? {
            s.labels
                .insert(OWNER_LABEL.into(), installation.to_string());
            d.store.set_snapshot_labels(&s.id, &s.labels)?;
            snapshots += 1;
        }
        adopted.push(row.info.name.clone());
    }
    Ok(PluginAdoptResponse { adopted, snapshots })
}

/// The `host:PORT` items of a policy spec (`dev,host:11435`).
fn host_ports_of(net: &str) -> Vec<u16> {
    net.split(',')
        .filter_map(|i| i.trim().strip_prefix("host:")?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_parse() {
        assert_eq!(parse_forward("127.0.0.1:auto:22"), Ok((HostPort::Auto, 22)));
        assert_eq!(
            parse_forward("127.0.0.1:2222:22"),
            Ok((HostPort::Port(2222), 22))
        );
        assert!(parse_forward("0.0.0.0:auto:22").is_err());
        assert!(parse_forward("127.0.0.1:auto").is_err());
    }

    #[test]
    fn grants_refuse_the_agent_port_and_full_egress() {
        let g = PluginGrants {
            operations: vec!["health".into()],
            max_vms: 1,
            max_cpus_per_vm: 1,
            max_total_mem_mib: 512,
            ..Default::default()
        };
        assert!(validate_grants(&g).is_ok());
        let mut bad = g.clone();
        bad.guest_vsock_ports = vec![5252];
        assert!(validate_grants(&bad).is_err());
        let mut full = g.clone();
        full.egress = vec!["full".into()];
        assert!(validate_grants(&full).is_ok(), "full egress is grantable");
        let mut bad = g.clone();
        bad.egress = vec!["allow:example.com".into()];
        assert!(validate_grants(&bad).is_err());
        let mut bad = g;
        bad.operations.push("daemon.shutdown".into());
        assert!(validate_grants(&bad).is_err());
    }
}
