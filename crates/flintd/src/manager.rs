//! The daemon core: VM lifecycle, admission control, snapshots/forks, port
//! forwarders, state reconciliation and the event bus. HTTP handlers are a thin
//! shell over this.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use flint_agent_client::{AgentClient, Forwarder};
use flint_api::*;
use flint_proto::{Event as AgentEvent, Request as AgentRequest};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, watch};

use crate::backend::{StartSpec, VmmBackend};
use crate::config::Config;
use crate::error::{DResult, DaemonError};
use crate::images::{ImageStore, LocalImageStore, OciImageStore};
use crate::store::{StateStore, VmRow, WorkspaceRow};
use crate::{fsutil, names};

/// Highest vCPU count a snapshot, fork or warm stop supports. Snapshot state
/// captures one `VcpuCheckpoint` per core and restores all GIC redistributors;
/// more cores than this is refused before the VMM is asked to snapshot.
pub const MAX_SNAPSHOT_VCPUS: u32 = 4;

/// Removes a half-created VM directory if the create fails before the row is
/// inserted (an error after insert is handled by `remove_vm`).
struct DirGuard {
    path: PathBuf,
    keep: bool,
}

/// Secret-scrub policy for one snapshot target.
struct SnapshotSecretPolicy {
    /// Map to re-inject into the live VM after snapshotting (`None` = no
    /// agent-managed secret mechanism for this VM).
    map: Option<BTreeMap<String, String>>,
    /// The VM currently has (or may have) secrets that need scrubbing.
    configured: bool,
    /// Workspace VMs/forks, whose current set may be empty but still stale.
    managed: bool,
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Releases a reserved name when the create scope ends (success or error).
/// After insert the store itself prevents duplicates, so holding the
/// reservation for the rest of the function is harmless.
struct NameGuard<'a> {
    daemon: &'a Daemon,
    name: String,
}

impl Drop for NameGuard<'_> {
    fn drop(&mut self) {
        self.daemon.release_name(&self.name);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct VmActivity {
    /// Last explicit guest use (exec/shell/console/forward/file/workspace op)
    /// or last observed CPU/network activity, in epoch ms.
    last_ms: i64,
    /// In-flight guest operations + attached consoles/forwarded connections.
    busy: usize,
    cpu_ms: Option<u64>,
    cpu_sample_ms: i64,
    net_rx: Option<u64>,
    net_tx: Option<u64>,
}

/// Guest CPU above this percentage of one core counts as activity.
const IDLE_CPU_BUSY_PERCENT: u64 = 5;

/// Interactive shells used as an image's sole CMD (`alpine` -> `/bin/sh`,
/// `ubuntu` -> `bash`) are a "no service" signal for `flintvm run -d`: boot the
/// VM idle and let `exec`/`shell` drive it, like before.
fn is_interactive_shell(argv: &[String]) -> bool {
    if argv.len() != 1 {
        return false;
    }
    let base = argv[0].rsplit('/').next().unwrap_or("");
    matches!(base, "sh" | "bash" | "ash" | "dash" | "zsh" | "fish")
}

/// Compute the effective command and, for `flintvm run -d`, the supervised
/// service configuration. Trailing args replace the image CMD (keeping
/// ENTRYPOINT); `--entrypoint` replaces ENTRYPOINT. Explicit overrides always
/// run as a service (even if they are a shell); the shell rule only skips an
/// image's own single-shell CMD.
fn resolve_command_service(
    image_entrypoint: &[String],
    image_cmd: &[String],
    req: &CreateVmRequest,
    env: &BTreeMap<String, String>,
    workdir: Option<&str>,
    user: Option<&str>,
    stop_signal: Option<&str>,
) -> (Vec<String>, Option<ServiceSpec>) {
    let entry = match &req.entrypoint {
        Some(e) => e.clone(),
        None => image_entrypoint.to_vec(),
    };
    let tail = if req.cmd.is_empty() {
        image_cmd.to_vec()
    } else {
        req.cmd.clone()
    };
    let explicit = req.entrypoint.is_some() || !req.cmd.is_empty();
    let mut argv = entry;
    argv.extend(tail);
    let service = if req.no_cmd || argv.is_empty() || (!explicit && is_interactive_shell(&argv)) {
        None
    } else {
        Some(ServiceSpec {
            argv: argv.clone(),
            env: env.clone(),
            cwd: workdir.map(str::to_string),
            user: user.map(str::to_string),
            restart: req.restart,
            stop_signal: stop_signal.map(str::to_string),
        })
    };
    (argv, service)
}

#[derive(Debug)]
enum ServiceCallError {
    Io(std::io::Error),
    Unsupported,
}

impl From<std::io::Error> for ServiceCallError {
    fn from(e: std::io::Error) -> Self {
        ServiceCallError::Io(e)
    }
}

fn map_agent_service_event(ev: AgentEvent) -> Option<ServiceStatus> {
    match ev {
        AgentEvent::ServiceStatus {
            state,
            pid,
            exit_code,
            signal,
            restarts,
            error,
        } => match state.as_str() {
            "running" => Some(ServiceStatus {
                state: ServiceState::Running,
                pid,
                exit_code,
                signal,
                restarts,
                error,
            }),
            "exited" => Some(ServiceStatus {
                state: ServiceState::Exited,
                pid,
                exit_code,
                signal,
                restarts,
                error,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// Open one fresh agent connection with a bounded timeout (one op per conn).
fn connect_agent(uds: &Path) -> Result<AgentClient, ServiceCallError> {
    let client = AgentClient::connect_timeout(uds, Duration::from_secs(5))?;
    client.set_timeout(Some(Duration::from_secs(5)))?;
    Ok(client)
}

/// Check the guest agent's feature list on its own connection.
fn check_service_feature(uds: &Path) -> Result<(), ServiceCallError> {
    let mut client = connect_agent(uds)?;
    let pong = client.ping()?;
    if !pong.features.iter().any(|f| f == "service") {
        return Err(ServiceCallError::Unsupported);
    }
    Ok(())
}

/// Blocking service ops (called from `spawn_blocking`).
fn blocking_start_service(
    uds: &Path,
    _image: &str,
    spec: &ServiceSpec,
) -> Result<ServiceStatus, ServiceCallError> {
    check_service_feature(uds)?;
    let mut client = connect_agent(uds)?;
    client.send(&AgentRequest::ServiceStart {
        argv: spec.argv.clone(),
        env: spec.env.clone(),
        cwd: spec.cwd.clone(),
        user: spec.user.clone(),
        restart: spec.restart.to_string(),
        stop_signal: spec.stop_signal.clone(),
    })?;
    let pid = match client.recv()? {
        AgentEvent::ServiceStarted { pid } => pid,
        other => {
            return Err(ServiceCallError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected service_started, got {other:?}"),
            )));
        }
    };
    drop(client);
    // Query status on a fresh connection (one operation per connection).
    match blocking_service_status(uds, _image) {
        Ok(Some(status)) => Ok(status),
        Ok(None) | Err(ServiceCallError::Io(_)) => Ok(ServiceStatus {
            state: if pid.is_some() {
                ServiceState::Running
            } else {
                ServiceState::Exited
            },
            pid,
            exit_code: None,
            signal: None,
            restarts: 0,
            error: None,
        }),
        Err(e) => Err(e),
    }
}

fn blocking_service_status(
    uds: &Path,
    _image: &str,
) -> Result<Option<ServiceStatus>, ServiceCallError> {
    let mut client = connect_agent(uds)?;
    client.send(&AgentRequest::ServiceStatus)?;
    match client.recv() {
        Ok(ev) => Ok(map_agent_service_event(ev)),
        Err(e) if e.to_string().contains("UNSUPPORTED") => Err(ServiceCallError::Unsupported),
        Err(e) => Err(ServiceCallError::Io(e)),
    }
}

/// RAII in-flight activity marker for synchronous/async daemon operations.
pub(crate) struct ActivityGuard {
    daemon: Arc<Daemon>,
    vm_id: String,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.daemon.vm_activity_end(&self.vm_id);
    }
}

/// One live host port forwarder thread.
struct PortForwarder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl PortForwarder {
    fn stop_and_join(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// Port forwards owned by one VM, keyed by host port.
struct Forwarders {
    ports: HashMap<u16, PortForwarder>,
}

pub struct Daemon {
    pub cfg: Config,
    pub store: Arc<StateStore>,
    pub backend: Arc<dyn VmmBackend>,
    pub images: Arc<dyn ImageStore>,
    pub events: broadcast::Sender<Event>,
    pub started: Instant,
    seq: AtomicU64,
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Names handed to a create but not inserted yet. Concurrent forks check
    /// and insert separately; without this two clones can pick one name.
    reserved_names: Mutex<HashSet<String>>,
    /// In-memory per-VM activity: last use (ms), in-flight operations and
    /// last CPU/network samples. Keyed by VM id; kept beside the DB so
    /// idle-pause checks never need a write lock.
    vm_activity: Mutex<HashMap<String, VmActivity>>,
    forwarders: Mutex<HashMap<String, Forwarders>>,
    shutdown: Notify,
    shutdown_tx: watch::Sender<bool>,
    /// Serialises first-use builds of the bundled `agent` image.
    pub(crate) builtin_agent_lock: tokio::sync::Mutex<()>,
    /// Serialises named-network IP allocation + insert (parallel forks).
    network_alloc: AsyncMutex<()>,
    /// Plugin capabilities and sessions on the restricted listener.
    pub plugins: crate::scoped::Sessions,
}

impl Daemon {
    pub fn new(cfg: Config) -> DResult<Arc<Self>> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        std::fs::create_dir_all(&cfg.vms_dir)?;
        std::fs::create_dir_all(&cfg.log_dir)?;
        crate::fsutil::ensure_private_dir(&cfg.run_dir)?;
        // Logs, the state database and snapshot memory are for this user only. The directory can
        // be a symlink to another disk, so follow it.
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                std::fs::set_permissions(&cfg.data_dir, std::fs::Permissions::from_mode(0o700))
            {
                tracing::warn!("cannot make {} private: {e}", cfg.data_dir.display());
            }
        }
        if let Some(dir) = cfg.socket.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let store = Arc::new(StateStore::open(&cfg.db_path)?);
        let backend: Arc<dyn VmmBackend> = match cfg.backend {
            crate::config::BackendKind::Fake => {
                Arc::new(crate::backend::fake::FakeBackend::new(cfg.fake_boot_ms))
            }
            crate::config::BackendKind::Process => {
                Arc::new(crate::backend::process::ProcessBackend::new(&cfg))
            }
        };
        let images: Arc<dyn ImageStore> = if cfg.backend == crate::config::BackendKind::Fake
            && flint_api::env::var("DEV_IMAGES").is_none_or(|v| v != "1")
        {
            Arc::new(LocalImageStore::new(&cfg))
        } else {
            Arc::new(OciImageStore::new(&cfg))
        };
        let (events, _) = broadcast::channel(512);
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Arc::new(Self {
            cfg,
            store,
            backend,
            images,
            events,
            started: Instant::now(),
            seq: AtomicU64::new(1),
            locks: Mutex::new(HashMap::new()),
            reserved_names: Mutex::new(HashSet::new()),
            vm_activity: Mutex::new(HashMap::new()),
            forwarders: Mutex::new(HashMap::new()),
            shutdown: Notify::new(),
            shutdown_tx,
            builtin_agent_lock: tokio::sync::Mutex::new(()),
            network_alloc: AsyncMutex::new(()),
            plugins: crate::scoped::Sessions::default(),
        }))
    }

    // -- events ------------------------------------------------------------

    fn emit(
        &self,
        kind: &str,
        info: Option<&VmInfo>,
        state: Option<VmState>,
        message: Option<String>,
    ) {
        self.emit_snapshot(kind, info, state, message, None);
    }

    fn emit_snapshot(
        &self,
        kind: &str,
        info: Option<&VmInfo>,
        state: Option<VmState>,
        message: Option<String>,
        snapshot: Option<&str>,
    ) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let ev = Event {
            seq,
            at_ms: now_ms(),
            kind: kind.to_string(),
            vm_id: info.map(|i| i.id.clone()),
            vm_name: info.map(|i| i.name.clone()),
            state,
            message,
            labels: info.map(|i| i.labels.clone()).unwrap_or_default(),
            snapshot: snapshot.map(str::to_string),
        };
        let _ = self.events.send(ev);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    // -- lookup ------------------------------------------------------------

    pub fn resolve_vm(&self, key: &str) -> DResult<VmRow> {
        if let Some(r) = self.store.get_vm(key)? {
            return Ok(r);
        }
        if let Some(r) = self.store.get_vm_by_name(key)? {
            return Ok(r);
        }
        let all = self.store.list_vms()?;
        let matches: Vec<VmRow> = all
            .into_iter()
            .filter(|r| r.info.id.starts_with(key) || r.info.name.starts_with(key))
            .collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            0 => Err(DaemonError::not_found(
                format!("no VM matching {key:?}"),
                "run `flintvm ls` to see VMs (`flintvm run` creates one)",
            )),
            n => Err(
                DaemonError::conflict(format!("{key:?} matches {n} VMs; be more specific"))
                    .with_hint("use the full name or id from `flintvm ls`"),
            ),
        }
    }

    pub fn resolve_snapshot(&self, key: &str) -> DResult<SnapshotInfo> {
        if let Some(s) = self.store.get_snapshot(key)? {
            return Ok(s);
        }
        if let Some((vm, name)) = key.split_once('/')
            && let Some(row) = self.store.get_vm_by_name(vm)?
            && let Some(s) = self.store.get_snapshot_by_name(&row.info.id, name)?
        {
            return Ok(s);
        }
        let all = self.store.list_snapshots(None)?;
        let matches: Vec<SnapshotInfo> = all
            .into_iter()
            .filter(|s| s.name == key || s.id.starts_with(key))
            .collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap()),
            0 => Err(DaemonError::not_found(
                format!("no snapshot matching {key:?}"),
                "run `flintvm snapshots ls` (or `flintvm snapshot NAME`) to create one",
            )),
            n => Err(DaemonError::conflict(format!(
                "{key:?} matches {n} snapshots; use VM_NAME/SNAP_NAME"
            ))),
        }
    }

    fn lock_for(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        locks
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn unique_name(&self, requested: Option<String>) -> DResult<String> {
        let mut reserved = self.reserved_names.lock().unwrap();
        if let Some(name) = requested {
            if !names::valid_name(&name) {
                return Err(DaemonError::bad_request(format!(
                    "invalid name {name:?}: use lowercase letters, digits, '.', '_' or '-' (max 63 chars)"
                ))
                .with_hint("for example `--name web-1`"));
            }
            if self.store.get_vm_by_name(&name)?.is_some() || reserved.contains(&name) {
                return Err(
                    DaemonError::conflict(format!("a VM named {name:?} already exists")).with_hint(
                        format!("choose another name or remove it: `flintvm rm {name}`"),
                    ),
                );
            }
            reserved.insert(name.clone());
            return Ok(name);
        }
        drop(reserved);
        self.unique_generated_name("")
    }

    /// Reserve `PREFIX<generated name>`, retrying until it is unused.
    fn unique_generated_name(&self, prefix: &str) -> DResult<String> {
        let mut reserved = self.reserved_names.lock().unwrap();
        for _ in 0..256 {
            let candidate = format!("{prefix}{}", names::generate());
            if !names::valid_name(&candidate) {
                return Err(DaemonError::bad_request(format!(
                    "invalid --name-prefix {prefix:?}: the generated name {candidate:?} is not a valid VM name (max 63 chars)"
                )));
            }
            if self.store.get_vm_by_name(&candidate)?.is_none() && !reserved.contains(&candidate) {
                reserved.insert(candidate.clone());
                return Ok(candidate);
            }
        }
        Err(DaemonError::internal("could not generate a unique VM name"))
    }

    fn release_name(&self, name: &str) {
        self.reserved_names.lock().unwrap().remove(name);
    }

    fn unique_id(&self) -> String {
        for _ in 0..64 {
            let id = names::new_id();
            if self.store.get_vm(&id).ok().flatten().is_none() {
                return id;
            }
        }
        names::new_id()
    }

    // -- admission ---------------------------------------------------------

    pub fn check_admission(&self, mem_mib: u64) -> DResult<()> {
        let free = self
            .cfg
            .budget_mib
            .saturating_sub(self.store.used_mem_mib()?);
        if mem_mib > free {
            return Err(DaemonError::conflict(format!(
                "not enough VM memory: this VM wants {} but only {} of the {} budget is free",
                format_mib(mem_mib),
                format_mib(free),
                format_mib(self.cfg.budget_mib)
            ))
            .with_hint(
                "stop a VM (`flintvm ls`, `flintvm stop NAME`) or raise the budget: `flintvm daemon config set vm_budget 12g`",
            ));
        }
        Ok(())
    }

    /// Validate host shares and make host paths absolute/canonical.
    fn normalize_volumes(&self, volumes: &[flint_api::Volume]) -> DResult<Vec<flint_api::Volume>> {
        let mut out = Vec::with_capacity(volumes.len());
        for (i, v) in volumes.iter().enumerate() {
            if !v.guest.starts_with('/')
                || v.guest.contains([':', ','])
                || v.guest.split('/').any(|c| c == "..")
                || v.guest.chars().any(char::is_whitespace)
            {
                return Err(DaemonError::bad_request(format!(
                    "invalid guest mount path {:?}",
                    v.guest
                ))
                .with_hint("use an absolute path without ':', ',' or whitespace, e.g. /work"));
            }
            if out.iter().any(|o: &flint_api::Volume| o.guest == v.guest) {
                return Err(DaemonError::bad_request(format!(
                    "duplicate guest mount path {:?}",
                    v.guest
                )));
            }
            let host = std::fs::canonicalize(&v.host).map_err(|e| {
                DaemonError::bad_request(format!("share {}: {}: {e}", v.guest, v.host))
                    .with_hint("the host path must be an existing directory")
            })?;
            if !host.is_dir() {
                return Err(DaemonError::bad_request(format!(
                    "share {}: {} is not a directory",
                    v.guest,
                    host.display()
                )));
            }
            let _ = i;
            out.push(flint_api::Volume {
                host: host.display().to_string(),
                guest: v.guest.clone(),
                read_only: v.read_only,
            });
        }
        Ok(out)
    }

    fn normalize_net(&self, requested: Option<String>) -> DResult<Option<String>> {
        let mode = requested
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.cfg.net.clone());
        let m = mode.trim();
        // `{...}` is a policy object (e.g. to set allow_lan); `@path` reads one.
        let json = m.starts_with('{') && serde_json::from_str::<serde_json::Value>(m).is_ok();
        // `MODE,host:PORT...`: a mode plus host-loopback TCP ports;
        // `host:none` keeps the host closed in full mode (a plugin's grant).
        let with_host_ports = m.split_once(',').is_some_and(|(mode, rest)| {
            matches!(mode, "full" | "none" | "dev" | "llm")
                && rest.split(',').all(|i| {
                    i == "host:none"
                        || i.strip_prefix("host:")
                            .and_then(|p| p.parse::<u16>().ok())
                            .is_some_and(|p| p != 0)
                })
        });
        let ok = matches!(m, "user" | "full" | "socket_vmnet" | "none" | "dev" | "llm")
            || with_host_ports
            || (m.starts_with("allow:") && m.len() > "allow:".len())
            || json
            || (m.starts_with('@') && m.len() > 1);
        if ok {
            return Ok(Some(m.to_string()));
        }
        Err(
            DaemonError::bad_request(format!("unknown network mode {m:?}")).with_hint(
                "use --net full,host:none (default), --net full, --net none, --net dev, --net llm, \
                 --net allow:<domains|cidrs|port:N> (or a JSON policy), \
                 or --net socket_vmnet",
            ),
        )
    }

    // -- named networks -----------------------------------------------------

    pub fn create_network(&self, name: &str) -> DResult<NetworkInfo> {
        if !names::valid_name(name) {
            return Err(DaemonError::bad_request(format!(
                "invalid network name {name:?}: use lowercase letters, digits, '.', '_' or '-' (max 63 chars)"
            ))
            .with_hint("for example `flintvm network create app`"));
        }
        if self.store.get_network(name)?.is_some() {
            return Err(
                DaemonError::conflict(format!("network {name:?} already exists"))
                    .with_hint("run `flintvm network ls` to see existing networks"),
            );
        }
        let Some(octet) = self.store.next_network_octet()? else {
            return Err(DaemonError::conflict(
                "no free named-network subnet left (limit 254 networks)",
            ));
        };
        let created_at_ms = now_ms();
        self.store.insert_network(name, octet, created_at_ms)?;
        self.emit_network("network.created", name, None);
        Ok(NetworkInfo {
            name: name.to_string(),
            subnet: format!("10.89.{octet}.0/24"),
            created_at_ms,
            vms: Vec::new(),
        })
    }

    pub fn list_networks(&self) -> DResult<Vec<NetworkInfo>> {
        let mut members: HashMap<String, Vec<String>> = HashMap::new();
        for row in self.store.list_vms()? {
            if let Some(net) = &row.info.network {
                members
                    .entry(net.clone())
                    .or_default()
                    .push(row.info.name.clone());
            }
        }
        let mut nets = self.store.list_networks()?;
        for n in &mut nets {
            let mut vms = members.remove(&n.name).unwrap_or_default();
            vms.sort();
            n.vms = vms;
        }
        Ok(nets)
    }

    pub async fn remove_network(&self, name: &str) -> DResult<()> {
        if self.store.get_network(name)?.is_none() {
            return Err(DaemonError::not_found(
                format!("no network named {name:?}"),
                "run `flintvm network ls` to see networks",
            ));
        }
        let vms: Vec<String> = self
            .store
            .list_vms()?
            .into_iter()
            .filter(|r| r.info.network.as_deref() == Some(name))
            .map(|r| r.info.name)
            .collect();
        if !vms.is_empty() {
            return Err(DaemonError::conflict(format!(
                "network {name:?} is still used by {} VM{} ({})",
                vms.len(),
                if vms.len() == 1 { "" } else { "s" },
                vms.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
            ))
            .with_hint("remove those VMs (or fork them onto another network) first"));
        }
        let snaps: Vec<String> = self
            .store
            .list_snapshots(None)?
            .into_iter()
            .filter(|s| s.network.as_deref() == Some(name))
            .map(|s| format!("{}/{}", s.vm_name, s.name))
            .collect();
        if !snaps.is_empty() {
            return Err(DaemonError::conflict(format!(
                "network {name:?} is still referenced by {} snapshot{} ({})",
                snaps.len(),
                if snaps.len() == 1 { "" } else { "s" },
                snaps.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
            ))
            .with_hint("remove those snapshots first (`flintvm snapshots rm`)"));
        }
        self.store.delete_network(name)?;
        self.emit_network("network.removed", name, None);
        Ok(())
    }

    fn emit_network(&self, kind: &str, name: &str, message: Option<String>) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let ev = Event {
            seq,
            at_ms: now_ms(),
            kind: kind.to_string(),
            vm_id: None,
            vm_name: None,
            state: None,
            message: message.or_else(|| Some(format!("network {name}"))),
            labels: BTreeMap::new(),
            snapshot: None,
        };
        let _ = self.events.send(ev);
    }

    /// Validate network membership + aliases, allocate the next overlay IP and
    /// return `(network, network_ip, aliases)`. Caller must hold `network_alloc`
    /// until the VM row is inserted.
    fn prepare_network_attach(
        &self,
        requested: Option<String>,
        aliases: &[String],
        vm_name: &str,
    ) -> DResult<(Option<String>, Option<String>, Vec<String>)> {
        let Some(network) = requested.filter(|n| !n.trim().is_empty()) else {
            if !aliases.is_empty() {
                return Err(DaemonError::bad_request(
                    "--alias needs a named network (--network NAME)",
                )
                .with_hint("create one with `flintvm network create app`, then pass `--network app --alias NAME`"));
            }
            return Ok((None, None, Vec::new()));
        };
        let network = network.trim().to_string();
        let Some(octet) = self.store.network_octet(&network)? else {
            return Err(
                DaemonError::bad_request(format!("no network named {network:?}")).with_hint(
                    format!(
                        "create it first: `flintvm network create {network}` (or `flintvm network ls`)"
                    ),
                ),
            );
        };
        let mut clean_aliases: Vec<String> = Vec::new();
        for raw in aliases {
            let alias = raw.trim().to_string();
            if !names::valid_name(&alias) {
                return Err(DaemonError::bad_request(format!(
                    "invalid alias {raw:?}: use lowercase letters, digits, '.', '_' or '-' (max 63 chars)"
                )));
            }
            if alias == vm_name {
                continue; // the VM's own name already resolves
            }
            if clean_aliases.contains(&alias) {
                return Err(DaemonError::bad_request(format!(
                    "duplicate alias {alias:?}"
                )));
            }
            clean_aliases.push(alias);
        }
        // Names and aliases are unique within a network (across stopped VMs too,
        // so a restart cannot collide).
        let rows = self.store.list_vms()?;
        for row in &rows {
            if row.info.network.as_deref() != Some(network.as_str()) {
                continue;
            }
            for alias in &clean_aliases {
                if alias == &row.info.name || row.info.aliases.contains(alias) {
                    return Err(DaemonError::conflict(format!(
                        "alias {alias:?} is already used on network {network:?} by {}",
                        row.info.name
                    ))
                    .with_hint("pick another --alias"));
                }
            }
        }
        let mut used: HashSet<u8> = HashSet::new();
        for row in &rows {
            if row.info.network.as_deref() != Some(network.as_str()) {
                continue;
            }
            if let Some(ip) = &row.info.network_ip
                && let Ok(addr) = ip.parse::<std::net::Ipv4Addr>()
            {
                used.insert(addr.octets()[3]);
            }
        }
        let host = (2..=254u8).find(|h| !used.contains(h)).ok_or_else(|| {
            DaemonError::conflict(format!("network {network:?} is full (253 VMs)"))
        })?;
        let ip = format!("10.89.{octet}.{host}");
        Ok((Some(network), Some(ip), clean_aliases))
    }

    /// Where a VM on a named network has its peer sockets: `run_dir/net-N/VM/`. The VMM's sandbox
    /// allows `net-N`, so a VM reaches the VMs of its own network and no others.
    fn peer_dir(&self, info: &VmInfo) -> PathBuf {
        let octet = (info.network_ip.as_deref())
            .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
            .map_or(0, |ip| ip.octets()[2]);
        self.cfg.run_dir.join(format!("net-{octet}")).join(&info.id)
    }

    /// The same for a peer. One that an older flintvmd started keeps its sockets in its own
    /// directory until it restarts.
    fn running_peer_dir(&self, info: &VmInfo) -> PathBuf {
        let dir = self.peer_dir(info);
        let old = self.cfg.run_dir.join(&info.id);
        if !dir.join("peer.sock").exists() && old.join("peer.sock").exists() {
            return old;
        }
        dir
    }

    fn network_member_json(&self, info: &VmInfo) -> Option<serde_json::Value> {
        let ip = info.network_ip.clone()?;
        let dir = self.running_peer_dir(info);
        Some(serde_json::json!({
            "name": info.name,
            "aliases": info.aliases,
            "ip": ip,
            "peer_sock": dir.join("peer.sock").display().to_string(),
            "udp_sock": dir.join("udp.sock").display().to_string(),
        }))
    }

    /// Current running members of `network` (unknown for a VM's net.json write).
    fn running_network_members(&self, network: &str) -> DResult<Vec<serde_json::Value>> {
        let mut out = Vec::new();
        for row in self.store.list_vms()? {
            if row.info.network.as_deref() == Some(network)
                && row.info.state == VmState::Running
                && let Some(m) = self.network_member_json(&row.info)
            {
                out.push(m);
            }
        }
        Ok(out)
    }

    /// Write `vm_dir/net.json` for one VM about to start/restore.
    fn write_net_config(&self, row: &VmRow) -> DResult<PathBuf> {
        let Some(network) = row.info.network.clone() else {
            return Err(DaemonError::internal("write_net_config without network"));
        };
        let Some(ip) = row.info.network_ip.clone() else {
            return Err(DaemonError::internal(format!(
                "VM {} has a network but no overlay IP",
                row.info.name
            )));
        };
        let members = self.running_network_members(&network)?;
        let sockets = self.peer_dir(&row.info);
        // Left by an older flintvmd; peers would be sent there if this start failed.
        let _ = std::fs::remove_file(self.cfg.run_dir.join(&row.info.id).join("peer.sock"));
        let cfg = serde_json::json!({
            "network": network,
            "name": row.info.name,
            "aliases": row.info.aliases,
            "ip": ip,
            "prefix_len": 24,
            "peer_sock": sockets.join("peer.sock").display().to_string(),
            "udp_sock": sockets.join("udp.sock").display().to_string(),
            "members": members,
        });
        let dir = PathBuf::from(&row.info.vm_dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("net.json");
        let json = serde_json::to_vec_pretty(&cfg)
            .map_err(|e| DaemonError::internal(format!("serialize net config: {e}")))?;
        std::io::Write::write_all(&mut fsutil::create_private(&path)?, &json)?;
        Ok(path)
    }

    /// Push the current running-member directory to every running VM on the
    /// network. Called after a VM starts or leaves; best-effort per peer.
    async fn publish_network_directory(self: &Arc<Self>, network: &str) -> DResult<()> {
        let mut members = Vec::new();
        let mut targets: Vec<StartSpec> = Vec::new();
        for row in self.store.list_vms()? {
            if row.info.network.as_deref() != Some(network) || row.info.state != VmState::Running {
                continue;
            }
            if let Some(m) = self.network_member_json(&row.info) {
                members.push(m);
            }
            if let Ok(spec) = self.spec_for(&row) {
                targets.push(spec);
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        let req = serde_json::json!({"op": "net_directory", "members": members});
        let mut tasks = Vec::new();
        for spec in targets {
            let backend = self.backend.clone();
            let req = req.clone();
            tasks.push(tokio::spawn(async move {
                let r =
                    tokio::time::timeout(Duration::from_millis(750), backend.control(&spec, &req))
                        .await;
                match r {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::debug!(
                        vm = %spec.name,
                        "network directory push failed: {}",
                        e.body.error
                    ),
                    Err(_) => tracing::debug!(vm = %spec.name, "network directory push timed out"),
                }
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
        Ok(())
    }

    // -- published ports ---------------------------------------------------

    fn validate_port_spec(port: &flint_api::PortMapping) -> DResult<()> {
        port.validate().map_err(|e| {
            DaemonError::bad_request(format!("invalid port mapping {}: {e}", port.spec()))
                .with_hint("use [ADDR:]HOST:GUEST, e.g. -p 8080:80 or -p 0.0.0.0:8080:80")
        })
    }

    /// Expand `HOST+:GUEST` (`stride = Some(1)`) into concrete per-clone port
    /// mappings; fixed mappings repeat (and are rejected later if count > 1).
    fn expand_fork_ports(
        &self,
        ports: &[flint_api::PortMapping],
        count: u32,
    ) -> DResult<Vec<Vec<flint_api::PortMapping>>> {
        let mut all = Vec::with_capacity(count as usize);
        for i in 0..count {
            let mut clone_ports = Vec::with_capacity(ports.len());
            for p in ports {
                let mut q = p.clone();
                let add = (p.stride.unwrap_or(0) as u32).saturating_mul(i);
                let host = p.host as u32 + add;
                if host > u16::MAX as u32 {
                    return Err(DaemonError::bad_request(format!(
                        "port increment for {} overflows the 1-65535 host range (clone {})",
                        p.spec(),
                        i
                    ))
                    .with_hint("use a lower base host port or fewer clones"));
                }
                q.host = host as u16;
                q.stride = None;
                Self::validate_port_spec(&q)?;
                clone_ports.push(q);
            }
            all.push(clone_ports);
        }
        Ok(all)
    }

    /// Check a fork request's concrete per-clone port lists up front: no
    /// duplicates across clones, no conflict with another active VM, and each
    /// host address/port is bindable right now.
    fn validate_ports_up_front(&self, per_clone: &[Vec<flint_api::PortMapping>]) -> DResult<()> {
        let mut seen: HashMap<u16, (usize, flint_api::PortMapping)> = HashMap::new();
        for (i, list) in per_clone.iter().enumerate() {
            for p in list {
                Self::validate_port_spec(p)?;
                if let Some((prev_i, prev)) = seen.get(&p.host) {
                    let hint = if prev.stride.is_some() {
                        format!(
                            "use an incrementing pattern such as --publish {}+:{}",
                            prev.host, prev.guest
                        )
                    } else if prev_i != &i {
                        format!(
                            "use an incrementing pattern such as --publish {}+:{} for per-clone ports",
                            p.host, p.guest
                        )
                    } else {
                        "remove the duplicate port mapping".to_string()
                    };
                    return Err(DaemonError::conflict(format!(
                        "host port {} is requested more than once (clones {}, {})",
                        p.host,
                        prev_i + 1,
                        i + 1
                    ))
                    .with_hint(hint));
                }
                seen.insert(p.host, (i, p.clone()));
            }
        }
        let others = self.store.list_vms()?;
        for host in seen.keys() {
            for other in &others {
                if !other.info.state.is_active() {
                    continue;
                }
                if other.info.ports.iter().any(|p| p.host == *host) {
                    return Err(DaemonError::conflict(format!(
                        "host port {} is already forwarded by VM {}",
                        host, other.info.name
                    ))
                    .with_hint("pick another host port, or stop that VM first"));
                }
            }
        }
        // Probe the host bindings while keeping the listeners alive until every
        // port has been checked (so a request cannot pass by probing duplicates).
        let mut probes = Vec::new();
        for p in per_clone.iter().flatten() {
            let addr = p
                .endpoint()
                .map_err(|e| DaemonError::bad_request(format!("invalid port {}: {e}", p.spec())))?;
            match std::net::TcpListener::bind(addr) {
                Ok(l) => probes.push(l),
                Err(e) => {
                    return Err(
                        DaemonError::conflict(format!("cannot listen on {addr}: {e}")).with_hint(
                            "another process is using that host port; pick a different port",
                        ),
                    );
                }
            }
        }
        drop(probes);
        Ok(())
    }

    // -- create / start / stop --------------------------------------------

    pub async fn create_vm(self: &Arc<Self>, req: CreateVmRequest) -> DResult<VmInfo> {
        if let Some(parent) = &req.parent {
            let snap = self.resolve_snapshot(parent)?;
            check_fork_disk(&snap, req.disk_gib)?;
            let per_clone = self.expand_fork_ports(&req.ports, 1)?;
            self.validate_ports_up_front(&per_clone)?;
            let ports = per_clone.into_iter().next().unwrap_or_default();
            return self
                .create_from_snapshot(
                    &snap,
                    req.name.clone(),
                    None,
                    req.labels.clone(),
                    req.cpus,
                    req.mem_mib,
                    req.start,
                    req.net.clone(),
                    false,
                    req.idle_secs,
                    Some(0),
                    None,
                    BTreeMap::new(),
                    req.network.clone(),
                    req.aliases.clone(),
                    ports,
                )
                .await
                .map(|(vm, _)| vm);
        }
        let image_start = Instant::now();
        let image_ref = req.image.clone().unwrap_or_else(|| self.cfg.image.clone());
        // `agent` is a bundled image: materialise it on first use so
        // `flintvm workspace create --image agent` works even if the caller never
        // ran `flintvm build` explicitly.
        if image_ref == "agent"
            && self.images.kind() == "oci"
            && let Err(e) = self.images.resolve(&image_ref).await
        {
            if e.status == axum::http::StatusCode::NOT_FOUND {
                Box::pin(self.ensure_builtin_agent(None)).await?;
            } else {
                return Err(e);
            }
        }
        let image = self.images.resolve(&image_ref).await?;
        let image_ms = image_start.elapsed().as_millis() as u64;
        let name = self.unique_name(req.name.clone())?;
        let _name_guard = NameGuard {
            daemon: self,
            name: name.clone(),
        };
        let cpus = req
            .cpus
            .unwrap_or(DEFAULT_CPUS)
            .clamp(1, self.cfg.host.cpus.max(1));
        let mem_mib = req.mem_mib.unwrap_or(DEFAULT_MEM_MIB);
        if mem_mib < 64 {
            return Err(DaemonError::bad_request("memory must be at least 64 MiB")
                .with_hint("try `--mem 512m` (the default is 512 MiB)"));
        }
        if mem_mib > 65_536 {
            return Err(DaemonError::bad_request("memory must be at most 64 GiB"));
        }
        if req.cpus.unwrap_or(DEFAULT_CPUS) > 8 {
            return Err(DaemonError::bad_request(
                "flintvm VMs support at most 8 vCPUs",
            ));
        }
        let net = self.normalize_net(req.net.clone())?;
        let volumes = self.normalize_volumes(&req.volumes)?;
        let net_guard = self.network_alloc.lock().await;
        let (network, network_ip, aliases) =
            self.prepare_network_attach(req.network.clone(), &req.aliases, &name)?;
        let ports: Vec<PortMapping> = req
            .ports
            .iter()
            .cloned()
            .map(|mut p| {
                p.stride = None;
                p
            })
            .collect();
        for p in &ports {
            Self::validate_port_spec(p)?;
        }

        // Docker semantics: ENTRYPOINT + CMD; trailing args replace CMD and
        // `--entrypoint` replaces ENTRYPOINT. The CLI falls back to a shell for
        // foreground runs only when the image has no command.
        let mut env = image.env.clone();
        env.extend(req.env.clone());
        let (cmd, service_spec) = resolve_command_service(
            &image.entrypoint,
            &image.cmd,
            &req,
            &env,
            image.workdir.as_deref(),
            image.user.as_deref(),
            image.stop_signal.as_deref(),
        );

        // Refuse a bad size before paying for a clone.
        if let Some(gib) = req.disk_gib {
            let have = std::fs::metadata(&image.disk)
                .map(|m| m.len())
                .map_err(|e| DaemonError::internal(format!("{}: {e}", image.disk.display())))?;
            check_disk_size(gib, have, &image.info.reference)?;
        }
        let id = self.unique_id();
        let dir = self.cfg.vm_dir(&id);
        std::fs::create_dir_all(dir.join("snapshots"))?;
        let mut dir_guard = DirGuard {
            path: dir.clone(),
            keep: false,
        };
        let console_log = dir.join("console.log");
        let vmm_log = dir.join("vmm.log");
        std::fs::File::create(&console_log)?;
        std::fs::File::create(&vmm_log)?;
        let disk_start = Instant::now();
        let disk = dir.join("disk.img");
        fsutil::clone_file(&image.disk, &disk).map_err(|e| {
            DaemonError::internal(format!(
                "could not clone the image disk {}: {e}",
                image.disk.display()
            ))
            .with_hint("check free disk space with `flintvm doctor`")
        })?;
        // Base images are 0444; APFS clones inherit that mode. The guest needs a
        // writable disk.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| DaemonError::internal(format!("chmod {}: {e}", disk.display())))?;
        }
        if let Some(gib) = req.disk_gib {
            grow_disk(&disk, gib, &image.info.reference)?;
        }
        let disk_clone_ms = disk_start.elapsed().as_millis() as u64;

        let mut cmdline_extra = format!("init={} flint.hostname={name}", self.cfg.init);
        if !volumes.is_empty() {
            let specs: Vec<String> = volumes
                .iter()
                .enumerate()
                .map(|(i, v)| v.mount_spec(&flint_api::volume_tag(i)))
                .collect();
            cmdline_extra.push_str(" flint.mounts=");
            cmdline_extra.push_str(&specs.join(","));
        }
        let info = VmInfo {
            id: id.clone(),
            name,
            image: image.info.reference.clone(),
            state: VmState::Stopped,
            cpus,
            mem_mib,
            created_at_ms: now_ms(),
            started_at_ms: None,
            stopped_at_ms: None,
            pid: None,
            exit_code: None,
            boot_ms: None,
            parent: None,
            lineage: None,
            labels: req.labels.clone(),
            env,
            ports,
            cmd,
            exposed_ports: image.exposed_ports.clone(),
            service_spec,
            service: None,
            workdir: image.workdir.clone(),
            user: image.user.clone(),
            net,
            network,
            network_ip,
            aliases,
            volumes,
            kernel: image.kernel.display().to_string(),
            rootfs: disk.display().to_string(),
            vm_dir: dir.display().to_string(),
            console_log: console_log.display().to_string(),
            vmm_log: vmm_log.display().to_string(),
            agent: false,
            last_error: None,
            idle_secs: req.idle_secs,
            paused_reason: None,
            rng_reseed: None,
            timings: None,
            disk_gib: req.disk_gib,
        };
        let row = VmRow {
            info,
            cmdline_extra,
            on_fork: None,
            fork_env: BTreeMap::new(),
            fork_index: None,
        };
        let db_start = Instant::now();
        self.store.insert_vm(&row)?;
        drop(net_guard);
        dir_guard.keep = true;
        self.emit("vm.created", Some(&row.info), Some(row.info.state), None);
        let db_insert_ms = db_start.elapsed().as_millis() as u64;

        if req.start.unwrap_or(true) {
            match self.start_vm_timed(&id).await {
                Ok((mut vm, st)) => {
                    let timings = VmTimings {
                        image_ms,
                        disk_clone_ms,
                        db_insert_ms,
                        spawn_ms: st.spawn_ms,
                        vmm_running_ms: st.vmm_running_ms,
                        agent_ready_ms: st.agent_ready_ms,
                        finalize_ms: st.finalize_ms,
                        boot_ms: st.boot_ms,
                    };
                    tracing::debug!(
                        vm = %vm.name,
                        image_ms, disk_clone_ms, db_insert_ms, spawn_ms = st.spawn_ms,
                        vmm_running_ms = st.vmm_running_ms, agent_ready_ms = st.agent_ready_ms,
                        finalize_ms = st.finalize_ms, boot_ms = st.boot_ms,
                        "run create phases"
                    );
                    vm.timings = Some(timings);
                    Ok(vm)
                }
                Err(e) => {
                    if matches!(
                        e.status,
                        axum::http::StatusCode::CONFLICT
                            | axum::http::StatusCode::NOT_FOUND
                            | axum::http::StatusCode::PRECONDITION_FAILED
                            | axum::http::StatusCode::BAD_REQUEST
                    ) {
                        let _ = self.remove_vm(&id, true).await;
                    }
                    Err(e)
                }
            }
        } else {
            Ok(row.info)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_from_snapshot(
        self: &Arc<Self>,
        snap: &SnapshotInfo,
        requested_name: Option<String>,
        name_prefix: Option<String>,
        labels: BTreeMap<String, String>,
        cpus: Option<u32>,
        mem_mib: Option<u64>,
        start: Option<bool>,
        net_override: Option<String>,
        keep_secrets: bool,
        idle_override: Option<u64>,
        fork_index: Option<u32>,
        hook_override: Option<String>,
        env_override: BTreeMap<String, String>,
        network_override: Option<String>,
        aliases: Vec<String>,
        ports: Vec<flint_api::PortMapping>,
    ) -> DResult<(VmInfo, CloneTiming)> {
        let total_start = Instant::now();
        let effective_on_fork = hook_override.or_else(|| snap.on_fork.clone());
        let mut effective_fork_env = snap.fork_env.clone();
        effective_fork_env.extend(env_override);
        let explicit_name = requested_name.is_some();
        let requested_name = match (requested_name, name_prefix) {
            (Some(name), _) => Some(name),
            (None, Some(prefix)) => {
                if !prefix.is_empty()
                    && !prefix.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
                    })
                {
                    return Err(DaemonError::bad_request(format!(
                        "invalid --name-prefix {prefix:?}: use lowercase letters, digits, '.', '_' or '-'"
                    )));
                }
                Some(prefix)
            }
            (None, None) => None,
        };
        // A prefix is not a chosen name: generate `PREFIX<name>` and retry on
        // collision instead of failing like an explicit `--name` would.
        let name = match (requested_name, explicit_name) {
            (Some(prefix), false) => self.unique_generated_name(&prefix)?,
            (requested, _) => self.unique_name(requested)?,
        };
        let _name_guard = NameGuard {
            daemon: self,
            name: name.clone(),
        };
        let cpus = cpus
            .unwrap_or(snap.cpus)
            .clamp(1, self.cfg.host.cpus.max(1));
        let mem_mib = mem_mib.unwrap_or(snap.mem_mib);
        let net = match net_override {
            Some(n) => self.normalize_net(Some(n))?,
            None => snap.net.clone(),
        };
        let id = self.unique_id();
        let dir = self.cfg.vm_dir(&id);
        std::fs::create_dir_all(dir.join("snapshots"))?;
        let mut dir_guard = DirGuard {
            path: dir.clone(),
            keep: false,
        };

        // Copy the snapshot and every ancestor into this VM's store: restore
        // resolves a chain of full + diff layers inside one store. This is a
        // blocking file operation, so clones forked together copy in parallel on
        // the blocking pool instead of serialising on the async thread.
        let mut chain: Vec<SnapshotInfo> = vec![snap.clone()];
        let mut cursor = snap.clone();
        while let Some(parent_name) = cursor.parent.clone() {
            let Some(parent) = self
                .store
                .get_snapshot_by_name(&cursor.vm_id, &parent_name)?
            else {
                return Err(DaemonError::internal(format!(
                    "snapshot chain for {:?} is incomplete: parent {parent_name:?} is missing",
                    snap.name
                ))
                .with_hint("remove the broken snapshot and take a new one"));
            };
            chain.push(parent.clone());
            cursor = parent;
        }
        let chain_start = Instant::now();
        let copy_dir = dir.clone();
        tokio::task::spawn_blocking(move || -> DResult<()> {
            for layer in chain.iter().rev() {
                let src = PathBuf::from(&layer.path);
                let dst = copy_dir.join("snapshots").join(&layer.name);
                fsutil::clone_dir(&src, &dst).map_err(|e| {
                    DaemonError::internal(format!(
                        "could not copy snapshot layer {}: {e}",
                        src.display()
                    ))
                })?;
            }
            std::fs::File::create(copy_dir.join("console.log"))?;
            std::fs::File::create(copy_dir.join("vmm.log"))?;
            Ok(())
        })
        .await
        .map_err(|e| DaemonError::internal(format!("fork copy task failed: {e}")))??;
        let chain_copy_ms = chain_start.elapsed().as_millis() as u64;
        let console_log = dir.join("console.log");
        let vmm_log = dir.join("vmm.log");

        let net_guard = self.network_alloc.lock().await;
        let requested_network = match network_override {
            Some(n) => Some(n),
            None => snap.network.clone(),
        };
        let (network, network_ip, aliases) =
            self.prepare_network_attach(requested_network, &aliases, &name)?;
        let merged_labels = {
            let mut merged = snap.labels.clone();
            // A clone belongs to whoever forks it: never inherit a plugin
            // owner (the restricted listener passes its own in `labels`).
            merged.remove(flint_api::OWNER_LABEL);
            merged.extend(labels);
            merged.insert(
                "forked-from".to_string(),
                format!("{}/{}", snap.vm_name, snap.name),
            );
            // Workspace closures: a fork is never the workspace itself.
            // Remember which workspace its secrets/repo labels came from
            // and make the secret policy explicit (default: clear).
            let wsp = merged
                .remove("flint.workspace")
                .or_else(|| merged.get("flint.workspace_src").cloned());
            if let Some(ws_name) = wsp {
                merged.insert("flint.workspace_src".to_string(), ws_name);
                merged.insert(
                    "flint.secrets".to_string(),
                    if keep_secrets { "keep" } else { "clear" }.to_string(),
                );
            }
            merged
        };
        let lineage = if let Some(ws_name) = merged_labels.get("flint.workspace_src") {
            format!("ws:{ws_name}")
        } else {
            format!("snap:{}", snap.name)
        };
        let info = VmInfo {
            id: id.clone(),
            name,
            image: snap.image.clone(),
            state: VmState::Stopped,
            cpus,
            mem_mib,
            created_at_ms: now_ms(),
            started_at_ms: None,
            stopped_at_ms: None,
            pid: None,
            exit_code: None,
            boot_ms: None,
            parent: Some(snap.id.clone()),
            lineage: Some(lineage),
            labels: merged_labels,
            env: snap.env.clone(),
            ports,
            cmd: snap.cmd.clone(),
            exposed_ports: snap.exposed_ports.clone(),
            service_spec: snap.service_spec.clone(),
            service: snap.service.clone(),
            workdir: snap.workdir.clone(),
            user: snap.user.clone(),
            net,
            network,
            network_ip,
            aliases,
            volumes: snap.volumes.clone(),
            kernel: snap.path.clone(),
            rootfs: snap.path.clone(),
            vm_dir: dir.display().to_string(),
            console_log: console_log.display().to_string(),
            vmm_log: vmm_log.display().to_string(),
            agent: snap.agent,
            last_error: None,
            idle_secs: idle_override.or(snap.idle_secs),
            paused_reason: None,
            rng_reseed: None,
            timings: None,
            disk_gib: snap.disk_gib,
        };
        // Restores take their command line from the snapshot, not from us.
        let row = VmRow {
            info,
            cmdline_extra: String::new(),
            on_fork: effective_on_fork,
            fork_env: effective_fork_env,
            fork_index,
        };
        let db_start = Instant::now();
        self.store.insert_vm(&row)?;
        drop(net_guard);
        dir_guard.keep = true;
        self.emit_snapshot(
            "vm.forked",
            Some(&row.info),
            Some(row.info.state),
            Some(format!("forked from snapshot {}", snap.name)),
            Some(&snap.name),
        );
        let db_insert_ms = db_start.elapsed().as_millis() as u64;

        let mut timing = CloneTiming {
            name: row.info.name.clone(),
            vm_id: id.clone(),
            chain_copy_ms,
            db_insert_ms,
            ..Default::default()
        };
        let vm = if start.unwrap_or(true) {
            match self.start_vm_timed(&id).await {
                Ok((vm, st)) => {
                    timing.spawn_ms = st.spawn_ms;
                    timing.vmm_running_ms = st.vmm_running_ms;
                    timing.agent_sync_ms = st.agent_ready_ms;
                    timing.finalize_ms = st.finalize_ms;
                    vm
                }
                Err(e) => {
                    // A failed restore never produced a usable VM; keep the error
                    // text (with the VMM tail) but don't litter `flintvm ls`.
                    let _ = self.remove_vm(&id, true).await;
                    return Err(e);
                }
            }
        } else {
            row.info.clone()
        };
        timing.total_ms = total_start.elapsed().as_millis() as u64;
        tracing::debug!(
            vm = %timing.name,
            total_ms = timing.total_ms,
            chain_copy_ms = timing.chain_copy_ms,
            db_insert_ms = timing.db_insert_ms,
            spawn_ms = timing.spawn_ms,
            vmm_running_ms = timing.vmm_running_ms,
            agent_sync_ms = timing.agent_sync_ms,
            finalize_ms = timing.finalize_ms,
            "fork clone phases"
        );
        Ok((vm, timing))
    }

    pub async fn update_vm(&self, key: &str, req: UpdateVmRequest) -> DResult<VmInfo> {
        let id = self.resolve_vm(key)?.info.id;
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("VM disappeared", "run `flintvm ls`"))?;
        let vm = &mut row.info;
        if vm.has_workspace_origin() || self.store.get_workspace_by_vm(&id)?.is_some() {
            return Err(DaemonError::conflict("cannot update a workspace VM"));
        }
        if vm.state != VmState::Stopped {
            return Err(DaemonError::conflict("stop the VM before updating it"));
        }
        if req.cpus.is_none() && req.mem_mib.is_none() && req.labels.is_empty() {
            return Err(DaemonError::bad_request("provide cpus, mem_mib or labels"));
        }
        if vm.parent.is_some()
            && (req.cpus.is_some_and(|n| n != vm.cpus)
                || req.mem_mib.is_some_and(|n| n != vm.mem_mib))
        {
            return Err(DaemonError::conflict("cannot resize a snapshot-backed VM"));
        }
        if let Some(n) = req.cpus {
            let max = self.cfg.host.cpus.clamp(1, 8);
            if !(1..=max).contains(&n) {
                return Err(DaemonError::bad_request(format!(
                    "cpus must be between 1 and {max}"
                )));
            }
            vm.cpus = n;
        }
        if let Some(n) = req.mem_mib {
            if !(64..=65536).contains(&n) {
                return Err(DaemonError::bad_request(
                    "memory must be between 64 MiB and 64 GiB",
                ));
            }
            vm.mem_mib = n;
        }
        for (k, v) in req.labels {
            if k.is_empty() || k.starts_with("flint.") {
                return Err(DaemonError::bad_request(
                    "empty and flint.* labels are reserved",
                ));
            }
            if let Some(v) = v {
                vm.labels.insert(k, v);
            } else {
                vm.labels.remove(&k);
            }
        }
        self.store.update_vm(&row)?;
        self.emit("vm.updated", Some(&row.info), None, None);
        Ok(row.info)
    }

    pub async fn start_vm(self: &Arc<Self>, key: &str) -> DResult<VmInfo> {
        self.start_vm_timed(key).await.map(|(info, _)| info)
    }

    /// Host shares must still exist at start/restore/cold-boot time; the VMM
    /// would otherwise fail with an opaque share error.
    fn validate_start_volumes(&self, row: &VmRow) -> DResult<()> {
        for v in &row.info.volumes {
            let path = std::path::Path::new(&v.host);
            if !path.is_dir() {
                let what = if path.exists() {
                    "is not a directory"
                } else {
                    "does not exist"
                };
                return Err(DaemonError::unavailable(
                    format!(
                        "host share {} for {} is not available: {what}",
                        v.host, v.guest
                    ),
                    "the host directory must exist before starting; recreate it, or remove/recreate the workspace with a valid --mount",
                ));
            }
        }
        Ok(())
    }

    /// After a cold boot of a VM created with `disk_gib`: its agent must have
    /// grown the root filesystem to the disk. Never a silent tiny disk.
    async fn check_disk_grown(self: &Arc<Self>, row: &VmRow, agent: bool, gib: u64) -> DResult<()> {
        let (name, image) = (row.info.name.clone(), row.info.image.clone());
        if !agent {
            return Err(DaemonError::unavailable(
                format!(
                    "{name} has a {gib} GiB disk, but image {image} has no flint agent to grow its filesystem"
                ),
                "use an image with the flint agent, or leave the disk size out",
            ));
        }
        let d = Arc::clone(self);
        let r = row.clone();
        let pong = tokio::task::spawn_blocking(move || {
            d.connect_agent(&r)?
                .ping()
                .map_err(|e| DaemonError::internal(format!("agent ping: {e}")))
        })
        .await
        .map_err(|e| DaemonError::internal(format!("disk check task: {e}")))??;
        if !pong.features.iter().any(|f| f == "grow-root") {
            return Err(DaemonError::unavailable(
                format!(
                    "the guest agent in image {image} predates disk growing; {name}'s filesystem would stay at the image's size"
                ),
                format!(
                    "rebuild the image (`flintvm pull {image} --refresh`, or re-import an updated disk), or leave the disk size out"
                ),
            ));
        }
        let want = gib << 30;
        match pong.root_bytes {
            Some(b) if b + (64 << 20) >= want => Ok(()),
            got => Err(DaemonError::internal(format!(
                "{name}'s filesystem did not grow to {gib} GiB ({}){}",
                got.map(gib_text)
                    .unwrap_or_else(|| "no size reported".into()),
                pong.root_error
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            ))
            .with_hint(format!("`flintvm logs {name}` shows the guest's console"))),
        }
    }

    fn check_agent_mount_support(features: &[String], image: &str) -> DResult<()> {
        if features.iter().any(|f| f == "virtiofs-mounts") {
            return Ok(());
        }
        Err(DaemonError::unavailable(
            format!("the guest agent in image {image} does not support virtio-fs mounts"),
            format!(
                "image built by an older flintvm; rebuild it: `flintvm pull {image} --refresh` (or re-import an updated disk)"
            ),
        ))
    }

    /// `start_vm` with a phase breakdown for `--timings` / debug logs.
    async fn start_vm_timed(self: &Arc<Self>, key: &str) -> DResult<(VmInfo, StartTimings)> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("VM disappeared", "run `flintvm ls`"))?;
        match row.info.state {
            VmState::Running => return Ok((row.info, StartTimings::default())),
            VmState::Paused => {
                return Err(
                    DaemonError::conflict(format!("VM {} is paused", row.info.name))
                        .with_hint(format!("resume it: `flintvm resume {}`", row.info.name)),
                );
            }
            VmState::Starting | VmState::Creating => {
                return Err(DaemonError::conflict(format!(
                    "VM {} is already starting",
                    row.info.name
                )));
            }
            _ => {}
        }
        self.validate_start_volumes(&row)?;
        self.check_admission(row.info.mem_mib)?;
        let mut spec = self.spec_for(&row)?;
        if row.info.network.is_some() {
            let path = self.write_net_config(&row)?;
            spec.network_config = Some(path);
        }
        if row.info.parent.is_some() && spec.restore.is_none() {
            return Err(DaemonError::conflict(format!(
                "VM {} was forked from a snapshot that no longer exists, so it cannot be started",
                row.info.name
            ))
            .with_hint("remove it (`flintvm rm -f NAME`) and fork again from a fresh snapshot"));
        }
        row.info.state = VmState::Starting;
        row.info.last_error = None;
        row.info.paused_reason = None;
        row.info.pid = None;
        row.info.exit_code = None;
        row.info.boot_ms = None;
        row.info.agent = false;
        row.info.rng_reseed = None;
        row.info.started_at_ms = Some(now_ms());
        row.info.stopped_at_ms = None;
        self.store.update_vm(&row)?;
        self.emit(
            "vm.starting",
            Some(&row.info),
            Some(VmState::Starting),
            None,
        );

        let spawn_start = Instant::now();
        let pid = match self.backend.start(&spec).await {
            Ok(pid) => pid,
            Err(e) => {
                row.info.state = VmState::Error;
                row.info.last_error = Some(e.body.error.clone());
                let _ = self.store.update_vm(&row);
                self.emit(
                    "vm.error",
                    Some(&row.info),
                    Some(VmState::Error),
                    Some(e.body.error.clone()),
                );
                return Err(e);
            }
        };
        row.info.pid = Some(pid);
        self.store.update_vm(&row)?;
        let spawn_ms = spawn_start.elapsed().as_millis() as u64;

        match self.backend.wait_ready(&spec, pid).await {
            Ok(ready) => {
                let disk_check = match row.info.disk_gib {
                    Some(gib) if spec.restore.is_none() => {
                        self.check_disk_grown(&row, ready.agent, gib).await
                    }
                    _ => Ok(()),
                };
                if let Err(e) = disk_check.and_then(|()| {
                    if row.info.volumes.is_empty() {
                        Ok(())
                    } else {
                        Self::check_agent_mount_support(&ready.features, &row.info.image)
                    }
                }) {
                    let _ = self.backend.stop(&spec, pid).await;
                    row.info.state = VmState::Error;
                    row.info.pid = None;
                    row.info.last_error = Some(e.body.error.clone());
                    let _ = self.store.update_vm(&row);
                    self.emit(
                        "vm.error",
                        Some(&row.info),
                        Some(VmState::Error),
                        Some(e.body.error.clone()),
                    );
                    return Err(e);
                }
                if ready.agent && row.info.service_spec.is_some() {
                    if spec.restore.is_none() {
                        match self.service_start_on_agent(&row, &spec).await {
                            Ok(status) => row.info.service = Some(status),
                            Err(e) => {
                                let _ = self.backend.stop(&spec, pid).await;
                                row.info.state = VmState::Error;
                                row.info.pid = None;
                                row.info.last_error = Some(e.body.error.clone());
                                let _ = self.store.update_vm(&row);
                                self.emit(
                                    "vm.error",
                                    Some(&row.info),
                                    Some(VmState::Error),
                                    Some(e.body.error.clone()),
                                );
                                return Err(e);
                            }
                        }
                    } else if let Ok(Some(status)) = self.service_status_on_agent(&row, &spec).await
                    {
                        row.info.service = Some(status);
                    }
                }
                let finalize_start = Instant::now();
                row.info.state = VmState::Running;
                row.info.paused_reason = None;
                row.info.boot_ms = Some(ready.boot_ms);
                row.info.agent = ready.agent;
                row.info.rng_reseed = ready.rng_reseed;
                if row.info.rng_reseed.as_deref() == Some("vmgenid-only") {
                    tracing::warn!(
                        vm = %row.info.name,
                        image = %row.info.image,
                        "clone RNG reseeded by kernel VMGenID only; rebuild the image (flintvm pull {} --refresh) for host-entropy reseed",
                        row.info.image
                    );
                }
                self.store.update_vm(&row)?;
                self.vm_activity_reset(&id);
                if let Err(e) = self.start_forwarders(&row, &spec) {
                    let _ = self.backend.stop(&spec, pid).await;
                    row.info.state = VmState::Error;
                    row.info.pid = None;
                    row.info.last_error = Some(e.body.error.clone());
                    let _ = self.store.update_vm(&row);
                    self.emit(
                        "vm.error",
                        Some(&row.info),
                        Some(VmState::Error),
                        Some(e.body.error.clone()),
                    );
                    return Err(e);
                }
                self.emit(
                    "vm.ready",
                    Some(&row.info),
                    Some(VmState::Running),
                    Some(format!("ready in {} ms", ready.boot_ms)),
                );
                self.spawn_net_denied_watcher(&row.info);
                self.spawn_monitor(spec, pid);
                if let Some(net) = &row.info.network
                    && let Err(e) = self.publish_network_directory(net).await
                {
                    tracing::debug!(network = %net, "publish network directory: {}", e.body.error);
                }
                let timings = StartTimings {
                    spawn_ms,
                    vmm_running_ms: ready.vmm_running_ms.unwrap_or(0),
                    agent_ready_ms: ready.agent_ready_ms.unwrap_or(0),
                    finalize_ms: finalize_start.elapsed().as_millis() as u64,
                    boot_ms: ready.boot_ms,
                };
                tracing::debug!(
                    vm = %row.info.name,
                    spawn_ms = timings.spawn_ms,
                    vmm_running_ms = timings.vmm_running_ms,
                    agent_ready_ms = timings.agent_ready_ms,
                    finalize_ms = timings.finalize_ms,
                    boot_ms = timings.boot_ms,
                    "vm started"
                );
                Ok((row.info, timings))
            }
            Err(e) => {
                let _ = self.backend.stop(&spec, pid).await;
                row.info.state = VmState::Error;
                row.info.pid = None;
                row.info.last_error = Some(match &e.body.hint {
                    Some(hint) => {
                        // The hint leads with the kernel panic / real cause.
                        let line = hint.lines().next().unwrap_or("").trim();
                        if line.is_empty() {
                            e.body.error.clone()
                        } else {
                            format!("{}: {}", e.body.error, line)
                        }
                    }
                    None => e.body.error.clone(),
                });
                self.store.update_vm(&row)?;
                self.emit(
                    "vm.error",
                    Some(&row.info),
                    Some(VmState::Error),
                    Some(e.body.error.clone()),
                );
                Err(e)
            }
        }
    }

    fn spawn_monitor(self: &Arc<Self>, spec: StartSpec, pid: u32) {
        let d = Arc::clone(self);
        let vm_id = spec.vm_id.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if !d.backend.is_alive(&spec, pid).await {
                    break;
                }
            }
            let code = d.backend.exit_code(pid).await;
            d.stop_forwarders(&vm_id).await;
            if let Ok(Some(mut row)) = d.store.get_vm(&vm_id)
                && row.info.state.is_active()
            {
                row.info.state = VmState::Stopped;
                row.info.stopped_at_ms = Some(now_ms());
                row.info.pid = None;
                row.info.exit_code = code;
                if let Some(c) = code
                    && c != 0
                {
                    row.info.last_error = Some(format!("guest exited with code {c}"));
                }
                let _ = d.store.update_vm(&row);
                d.backend.cleanup(&spec);
                let message = match code {
                    Some(c) => format!("guest exited with code {c}"),
                    None => "guest stopped".to_string(),
                };
                d.emit(
                    "vm.exited",
                    Some(&row.info),
                    Some(VmState::Stopped),
                    Some(message),
                );
                if let Some(net) = &row.info.network {
                    let _ = d.publish_network_directory(net).await;
                }
            }
        });
    }

    pub async fn stop_vm(self: &Arc<Self>, key: &str) -> DResult<VmInfo> {
        if let Ok(row) = self.resolve_vm(key)
            && self.store.get_workspace_by_vm(&row.info.id)?.is_some()
        {
            return Err(DaemonError::conflict(format!(
                "{} is a workspace; stop it with `flintvm workspace stop {}`",
                row.info.name, row.info.name
            ))
            .with_hint(format!(
                "`flintvm workspace stop {}` snapshots memory+disk for a fast resume; add `--cold` for a full stop",
                row.info.name
            )));
        }
        self.stop_vm_impl(key).await
    }

    async fn stop_vm_impl(self: &Arc<Self>, key: &str) -> DResult<VmInfo> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("VM disappeared", "run `flintvm ls`"))?;
        if !row.info.state.is_active() {
            self.stop_forwarders(&id).await;
            return Ok(row.info);
        }
        let spec = self.spec_for(&row)?;
        let pid = row.info.pid.unwrap_or(0);
        self.backend.stop(&spec, pid).await?;
        self.stop_forwarders(&id).await;
        if let Some(svc) = row.info.service.as_mut()
            && svc.state == ServiceState::Running
        {
            svc.state = ServiceState::Exited;
            svc.pid = None;
            svc.exit_code = Some(0);
        }
        row.info.state = VmState::Stopped;
        row.info.stopped_at_ms = Some(now_ms());
        row.info.paused_reason = None;
        row.info.pid = None;
        row.info.exit_code = self.backend.exit_code(pid).await;
        self.store.update_vm(&row)?;
        self.emit(
            "vm.stopped",
            Some(&row.info),
            Some(VmState::Stopped),
            Some("stopped by user".into()),
        );
        if let Some(net) = &row.info.network {
            let _ = self.publish_network_directory(net).await;
        }
        Ok(row.info)
    }

    pub async fn pause_vm(self: &Arc<Self>, key: &str) -> DResult<VmInfo> {
        self.pause_vm_with_reason(key, None).await
    }

    async fn pause_vm_with_reason(
        self: &Arc<Self>,
        key: &str,
        reason: Option<&str>,
    ) -> DResult<VmInfo> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("no VM", "flintvm ls"))?;
        match row.info.state {
            VmState::Running => {}
            VmState::Paused => return Ok(row.info),
            other => {
                return Err(DaemonError::conflict(format!("cannot pause a {other} VM"))
                    .with_hint(format!("start it first: `flintvm start {}`", row.info.name)));
            }
        }
        let spec = self.spec_for(&row)?;
        self.backend.pause(&spec, row.info.pid.unwrap_or(0)).await?;
        let idle = reason == Some("idle");
        row.info.state = VmState::Paused;
        row.info.paused_reason = reason.map(str::to_string);
        self.store.update_vm(&row)?;
        self.emit(
            "vm.state",
            Some(&row.info),
            Some(VmState::Paused),
            if idle {
                Some("paused (idle)".into())
            } else {
                None
            },
        );
        if self.store.get_workspace_by_vm(&id)?.is_some() {
            self.emit(
                "workspace.paused",
                Some(&row.info),
                Some(VmState::Paused),
                Some(if idle {
                    "paused (idle; memory preserved; next use resumes)".into()
                } else {
                    "paused (memory preserved; next use resumes)".into()
                }),
            );
        }
        Ok(row.info)
    }

    pub async fn resume_vm(self: &Arc<Self>, key: &str) -> DResult<VmInfo> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("no VM", "flintvm ls"))?;
        match row.info.state {
            VmState::Paused => {}
            VmState::Running => return Ok(row.info),
            other => {
                return Err(DaemonError::conflict(format!("cannot resume a {other} VM"))
                    .with_hint(format!("start it: `flintvm start {}`", row.info.name)));
            }
        }
        let was_idle = row.info.paused_reason.as_deref() == Some("idle");
        let spec = self.spec_for(&row)?;
        self.backend
            .resume(&spec, row.info.pid.unwrap_or(0))
            .await?;
        row.info.state = VmState::Running;
        row.info.paused_reason = None;
        self.store.update_vm(&row)?;
        self.vm_activity_reset(&id);
        let msg = if was_idle {
            "resumed (idle)"
        } else {
            "resumed"
        };
        self.emit(
            "vm.ready",
            Some(&row.info),
            Some(VmState::Running),
            Some(msg.into()),
        );
        if self.store.get_workspace_by_vm(&id)?.is_some() {
            self.emit(
                "workspace.resumed",
                Some(&row.info),
                Some(VmState::Running),
                Some(msg.into()),
            );
        }
        Ok(row.info)
    }

    pub async fn remove_vm(self: &Arc<Self>, key: &str, force: bool) -> DResult<()> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("VM disappeared", "run `flintvm ls`"))?;
        if row.info.state.is_active() {
            if !force {
                return Err(DaemonError::conflict(format!(
                    "VM {} is {}; stop it before removing",
                    row.info.name, row.info.state
                ))
                .with_hint(format!(
                    "run `flintvm stop {}` first, or force it: `flintvm rm -f {}`",
                    row.info.name, row.info.name
                )));
            }
            if let Ok(spec) = self.spec_for(&row) {
                self.backend.stop(&spec, row.info.pid.unwrap_or(0)).await?;
            }
        }
        self.stop_forwarders(&id).await;
        for snap in self.store.list_snapshots(Some(&id))? {
            self.store.delete_snapshot(&snap.id)?;
            let _ = std::fs::remove_dir_all(&snap.path);
        }
        let dir = PathBuf::from(&row.info.vm_dir);
        if let Ok(spec) = self.spec_for(&row) {
            self.backend.cleanup(&spec);
        }
        if dir.starts_with(&self.cfg.vms_dir) {
            let _ = std::fs::remove_dir_all(&dir);
        }
        if row.info.network_ip.is_some() {
            let _ = std::fs::remove_dir_all(self.peer_dir(&row.info));
        }
        self.store.delete_vm(&id)?;
        self.vm_activity.lock().unwrap().remove(&id);
        if let Some(w) = self.store.get_workspace_by_vm(&id)? {
            self.store.delete_workspace(&w.name)?;
            crate::workspace::remove_secrets(&self.cfg, &w.name);
            self.emit(
                "workspace.removed",
                Some(&row.info),
                None,
                Some(format!("workspace {} removed", w.name)),
            );
        }
        self.locks.lock().unwrap().remove(&id);
        self.emit("vm.removed", Some(&row.info), None, None);
        if let Some(net) = &row.info.network {
            let _ = self.publish_network_directory(net).await;
        }
        self.gc_orphan_fork_snapshot(row.info.parent.as_deref())?;
        Ok(())
    }

    async fn service_start_on_agent(
        &self,
        row: &VmRow,
        start: &StartSpec,
    ) -> DResult<ServiceStatus> {
        let Some(service) = row.info.service_spec.clone() else {
            return Err(DaemonError::internal("VM has no service configuration"));
        };
        let uds = start.vsock_uds.clone();
        let image = row.info.image.clone();
        let res =
            tokio::task::spawn_blocking(move || blocking_start_service(&uds, &image, &service))
                .await
                .map_err(|e| DaemonError::internal(format!("service task: {e}")))?;
        match res {
            Ok(status) => Ok(status),
            Err(ServiceCallError::Unsupported) => Err(DaemonError::unavailable(
                format!(
                    "the guest agent in image {} does not support running the image command as a service",
                    row.info.image
                ),
                format!(
                    "image built by an older flintvm; rebuild it: `flintvm pull {} --refresh`",
                    row.info.image
                ),
            )),
            Err(ServiceCallError::Io(e)) => Err(DaemonError::unavailable(
                format!(
                    "could not start the main service in VM {}: {e}",
                    row.info.name
                ),
                format!(
                    "check `flintvm logs {}`; the guest agent may be unresponsive",
                    row.info.name
                ),
            )),
        }
    }

    async fn service_status_on_agent(
        &self,
        row: &VmRow,
        start: &StartSpec,
    ) -> DResult<Option<ServiceStatus>> {
        let uds = start.vsock_uds.clone();
        let image = row.info.image.clone();
        let res = tokio::task::spawn_blocking(move || blocking_service_status(&uds, &image))
            .await
            .map_err(|e| DaemonError::internal(format!("service status task: {e}")))?;
        match res {
            Ok(status) => Ok(status),
            Err(ServiceCallError::Unsupported) => Ok(None),
            Err(ServiceCallError::Io(e)) => Err(DaemonError::unavailable(
                format!(
                    "could not query the main service in VM {}: {e}",
                    row.info.name
                ),
                format!("check `flintvm logs {}`", row.info.name),
            )),
        }
    }

    /// Refresh and cache the main service status for `flintvm inspect`. Best
    /// effort: a stopped or unreachable VM keeps its last cached status.
    pub async fn inspect_vm(&self, key: &str) -> DResult<VmInfo> {
        let mut row = self.resolve_vm(key)?;
        if row.info.state == VmState::Running
            && row.info.agent
            && row.info.service_spec.is_some()
            && let Ok(spec) = self.spec_for(&row)
            && let Ok(Some(status)) = self.service_status_on_agent(&row, &spec).await
            && row.info.service.as_ref() != Some(&status)
        {
            row.info.service = Some(status);
            let _ = self.store.update_vm(&row);
        }
        Ok(row.info)
    }

    // -- snapshots / forks -------------------------------------------------

    pub async fn snapshot_vm(
        self: &Arc<Self>,
        key: &str,
        name: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> DResult<SnapshotInfo> {
        self.snapshot_vm_with_options(key, name, labels, false)
            .await
    }

    /// Snapshot a running VM. Managed secrets are scrubbed and confirmed gone
    /// before the memory snapshot unless `allow_secrets_in_snapshot` is set.
    pub async fn snapshot_vm_with_options(
        self: &Arc<Self>,
        key: &str,
        name: Option<String>,
        labels: BTreeMap<String, String>,
        allow_secrets_in_snapshot: bool,
    ) -> DResult<SnapshotInfo> {
        self.snapshot_vm_with_fork_options(
            key,
            name,
            labels,
            allow_secrets_in_snapshot,
            None,
            BTreeMap::new(),
        )
        .await
    }

    /// Snapshot with fork defaults (`--on-fork`, `--env`) recorded on the
    /// snapshot for all later forks.
    #[allow(clippy::too_many_arguments)]
    pub async fn snapshot_vm_with_fork_options(
        self: &Arc<Self>,
        key: &str,
        name: Option<String>,
        labels: BTreeMap<String, String>,
        allow_secrets_in_snapshot: bool,
        on_fork: Option<String>,
        fork_env: BTreeMap<String, String>,
    ) -> DResult<SnapshotInfo> {
        let request_labels = labels;
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("VM disappeared", "run `flintvm ls`"))?;
        if row.info.state != VmState::Running {
            return Err(DaemonError::conflict(format!(
                "VM {} is {}; snapshots need a running VM",
                row.info.name, row.info.state
            ))
            .with_hint(format!("start it: `flintvm start {}`", row.info.name)));
        }
        if row.info.cpus > MAX_SNAPSHOT_VCPUS {
            return Err(DaemonError::conflict(format!(
                "VM {} has {} vCPUs; snapshots and forks support at most {MAX_SNAPSHOT_VCPUS}",
                row.info.name, row.info.cpus
            ))
            .with_hint(format!(
                "recreate it with `--cpus {MAX_SNAPSHOT_VCPUS}` or fewer to snapshot or fork"
            )));
        }
        // A snapshot carries the VM labels so forks inherit provenance.
        let mut labels = row.info.labels.clone();
        labels.extend(request_labels);
        let snap_name = match name {
            Some(n) => {
                if n.is_empty() || n.len() > 63 || n.contains('/') {
                    return Err(DaemonError::bad_request("invalid snapshot name")
                        .with_hint("use letters, digits, '.', '_' or '-'"));
                }
                if self.store.get_snapshot_by_name(&id, &n)?.is_some() {
                    return Err(DaemonError::conflict(format!(
                        "snapshot {n:?} already exists on this VM"
                    ))
                    .with_hint("pick another name, or omit --name for a generated one"));
                }
                n
            }
            None => {
                let mut candidate = names::generate();
                for _ in 0..64 {
                    if self.store.get_snapshot_by_name(&id, &candidate)?.is_none() {
                        break;
                    }
                    candidate = names::generate();
                }
                candidate
            }
        };
        let spec = self.spec_for(&row)?;
        // Secrets never belong in a snapshot. Ask the agent to clear its map
        // and /run/secrets, confirm both are empty with `secrets_status`, then
        // snapshot and put the map back into the live VM. Fail closed unless
        // the caller explicitly accepts secrets in the snapshot.
        let policy = self.snapshot_secret_policy(&row.info)?;
        let secret_map = policy.map;
        let mut needs_scrub = policy.configured;
        if policy.managed && !needs_scrub {
            // A workspace with no currently-stored secrets (or a clear fork)
            // can still have leftovers if an earlier live update failed.
            if let Ok(status) = self.agent_secrets_status(&row).await
                && !status.is_empty()
            {
                needs_scrub = true;
            }
        }
        let mut set_ok = false;
        if needs_scrub {
            let scrub_err: Option<String> = match self
                .set_agent_secrets(&row, BTreeMap::new())
                .await
            {
                Ok(()) => {
                    set_ok = true;
                    match self.agent_secrets_status(&row).await {
                        Ok(status) if status.is_empty() => None,
                        Ok(status) => Some(format!(
                            "agent still reports {} managed secret{} and {} /run/secrets entr{} after clearing",
                            status.count,
                            if status.count == 1 { "" } else { "s" },
                            status.files,
                            if status.files == 1 { "y" } else { "ies" }
                        )),
                        Err(e) => Some(format!(
                            "could not confirm the scrub via secrets_status: {}",
                            e.body.error
                        )),
                    }
                }
                Err(e) => Some(format!(
                    "could not clear agent-managed secrets: {}",
                    e.body.error
                )),
            };
            if let Some(reason) = scrub_err {
                if allow_secrets_in_snapshot {
                    let msg = format!(
                        "snapshot {snap_name} was taken with secrets still in the guest: {reason} (--allow-secrets-in-snapshot)"
                    );
                    tracing::warn!(vm = %row.info.name, "{msg}");
                    self.emit_snapshot(
                        "snapshot.warning",
                        Some(&row.info),
                        Some(row.info.state),
                        Some(msg),
                        Some(&snap_name),
                    );
                } else {
                    if set_ok
                        && let Some(map) = secret_map.clone()
                        && !map.is_empty()
                        && let Err(e) = self.set_agent_secrets(&row, map).await
                    {
                        tracing::warn!(vm = %row.info.name, "could not restore secrets after refused snapshot: {}", e.body.error);
                    }
                    let hint = format!(
                        "make sure the guest agent is reachable and supports secrets_status (`flintvm logs {}`); rebuild old images with `flintvm pull {} --refresh`. To snapshot anyway with secrets still in guest memory (the snapshot will contain them), pass --allow-secrets-in-snapshot",
                        row.info.name, row.info.image
                    );
                    return Err(DaemonError::new(
                        axum::http::StatusCode::PRECONDITION_FAILED,
                        format!("refusing to snapshot VM {}: {reason}", row.info.name),
                        "secrets_not_cleared",
                    )
                    .with_hint(hint));
                }
            }
        }
        let outcome = self.backend.snapshot(&spec, &snap_name).await;
        if set_ok
            && let Some(map) = secret_map
            && !map.is_empty()
            && let Err(e) = self.set_agent_secrets(&row, map).await
        {
            tracing::warn!(vm = %row.info.name, "could not restore secrets after snapshot: {}", e.body.error);
        }
        let outcome = outcome?;
        let size = fsutil::dir_size(&outcome.path);
        let snap = SnapshotInfo {
            disk_gib: row.info.disk_gib,
            id: names::new_id(),
            name: snap_name,
            vm_id: id.clone(),
            vm_name: row.info.name.clone(),
            created_at_ms: now_ms(),
            path: outcome.path.display().to_string(),
            kind: outcome.kind,
            parent: outcome.parent,
            size_bytes: size,
            mem_mib: row.info.mem_mib,
            cpus: row.info.cpus,
            image: row.info.image.clone(),
            net: row.info.net.clone(),
            network: row.info.network.clone(),
            volumes: row.info.volumes.clone(),
            agent: row.info.agent,
            labels,
            env: row.info.env.clone(),
            workdir: row.info.workdir.clone(),
            user: row.info.user.clone(),
            cmd: row.info.cmd.clone(),
            exposed_ports: row.info.exposed_ports.clone(),
            service_spec: row.info.service_spec.clone(),
            service: row.info.service.clone(),
            idle_secs: self.configured_idle_secs(&row.info),
            on_fork,
            fork_env,
        };
        self.store.insert_snapshot(&snap)?;
        self.emit(
            "snapshot.created",
            Some(&row.info),
            None,
            Some(format!("snapshot {} in {} ms", snap.name, outcome.ms)),
        );
        Ok(snap)
    }

    pub async fn fork_snapshot(
        self: &Arc<Self>,
        source: &str,
        req: ForkRequest,
    ) -> DResult<ForkResponse> {
        self.fork_snapshot_with_secrets(source, req, false).await
    }

    pub async fn fork_snapshot_with_secrets(
        self: &Arc<Self>,
        source: &str,
        req: ForkRequest,
        keep_secrets: bool,
    ) -> DResult<ForkResponse> {
        let count = req.count.unwrap_or(1).clamp(1, 32);
        if req.name.is_some() && count > 1 {
            return Err(DaemonError::bad_request(
                "--name only makes sense with a single fork",
            ));
        }
        if req.name.is_some() && req.name_prefix.is_some() {
            return Err(DaemonError::bad_request(
                "use either --name or --name-prefix, not both",
            ));
        }
        if !req.aliases.is_empty() && count > 1 {
            return Err(
                DaemonError::bad_request("--alias only makes sense with a single fork")
                    .with_hint("give each clone its own --name instead"),
            );
        }
        let snap = match self.resolve_snapshot(source) {
            Ok(s) => s,
            Err(e) if e.status == axum::http::StatusCode::NOT_FOUND => {
                let row = self.resolve_vm(source)?;
                let snaps = self.store.list_snapshots(Some(&row.info.id))?;
                match snaps.into_iter().next() {
                    Some(s) => s,
                    None => {
                        return Err(DaemonError::conflict(format!(
                            "VM {} has no snapshots to fork from",
                            row.info.name
                        ))
                        .with_hint(format!(
                            "take one first: `flintvm snapshot {}`",
                            row.info.name
                        )));
                    }
                }
            }
            Err(e) => return Err(e),
        };
        check_fork_disk(&snap, req.disk_gib)?;
        // Resources are fixed by the snapshot; accept the flags only
        // when they match so scripts can be explicit without silently differing.
        if let Some(cpus) = req.cpus
            && cpus != snap.cpus
        {
            {
                return Err(DaemonError::conflict(format!(
                    "a fork must match the snapshot: it has {} vCPU{}, you asked for {cpus}",
                    snap.cpus,
                    if snap.cpus == 1 { "" } else { "s" }
                ))
                .with_hint("fork resources are fixed by the snapshot; snapshot a VM with the size you want"));
            }
        }
        if let Some(mem) = req.mem_mib
            && mem != snap.mem_mib
        {
            {
                return Err(DaemonError::conflict(format!(
                    "a fork must match the snapshot: it has {} of memory, you asked for {}",
                    format_mib(snap.mem_mib),
                    format_mib(mem)
                ))
                .with_hint("fork resources are fixed by the snapshot; snapshot a VM with the size you want"));
            }
        }
        if snap.volumes.iter().any(|v| !v.read_only) && req.allow_shared_writes != Some(true) {
            return Err(DaemonError::conflict(format!(
                "snapshot {}/{} has writable host share{} ({}); forked clones would write the same host director{}",
                snap.vm_name,
                snap.name,
                if snap.volumes.iter().filter(|v| !v.read_only).count() == 1 { "" } else { "s" },
                snap.volumes
                    .iter()
                    .filter(|v| !v.read_only)
                    .map(|v| format!("{} -> {}", v.host, v.guest))
                    .collect::<Vec<_>>()
                    .join(", "),
                if snap.volumes.iter().filter(|v| !v.read_only).count() == 1 { "y" } else { "ies" }
            ))
            .with_hint("pass --allow-shared-writes to fork anyway, or snapshot with a read-only share"));
        }
        let per_clone_ports = self.expand_fork_ports(&req.ports, count)?;
        self.validate_ports_up_front(&per_clone_ports)?;
        // Restores in parallel: the whole point of forks is that N clones take
        // about as long as one.
        let mut futures = Vec::new();
        for i in 0..count {
            let d = Arc::clone(self);
            let snap = snap.clone();
            let name = req.name.clone();
            let prefix = req.name_prefix.clone();
            let labels = req.labels.clone();
            let start = req.start;
            let idle_secs = req.idle_secs;
            let hook_override = req.on_fork.clone();
            let env_override = req.env.clone();
            let network = req.network.clone();
            let aliases = req.aliases.clone();
            let ports = per_clone_ports.get(i as usize).cloned().unwrap_or_default();
            futures.push(async move {
                // Stagger starts by a few ms: restoring and syncing eight
                // guests at once oversubscribes a laptop and inflates every
                // clone's affinity round trip.
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(4) * i).await;
                }
                d.create_from_snapshot(
                    &snap,
                    name,
                    prefix,
                    labels,
                    None,
                    None,
                    start,
                    None,
                    keep_secrets,
                    idle_secs,
                    Some(i),
                    hook_override,
                    env_override,
                    network,
                    aliases,
                    ports,
                )
                .await
            });
        }
        let results = futures_util::future::join_all(futures).await;
        let mut out = Vec::new();
        let mut timings = Vec::new();
        let mut first_error = None;
        for r in results {
            match r {
                Ok((vm, timing)) => {
                    out.push(vm);
                    timings.push(timing);
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_error {
            // All-or-nothing: a fork that produced fewer clones than asked for
            // is surprising to script against, so undo the ones that worked.
            for vm in &out {
                let _ = self.remove_vm(&vm.id, true).await;
            }
            return Err(err);
        }
        if out.is_empty() {
            return Err(DaemonError::internal("fork failed"));
        }
        Ok(ForkResponse { vms: out, timings })
    }

    pub async fn delete_snapshot(&self, key: &str, force: bool) -> DResult<()> {
        let snap = self.resolve_snapshot(key).map_err(|e| {
            if e.status == axum::http::StatusCode::NOT_FOUND {
                e.with_hint(
                    "snapshots go with their VM: `flintvm rm VM` removes its snapshots, and `flintvm snapshots ls` lists current ones",
                )
            } else {
                e
            }
        })?;
        let forks: Vec<VmInfo> = self
            .store
            .list_vms()?
            .into_iter()
            .filter(|r| r.info.parent.as_deref() == Some(snap.id.as_str()))
            .map(|r| r.info)
            .collect();
        if !forks.is_empty() && !force {
            let names: Vec<&str> = forks.iter().take(3).map(|v| v.name.as_str()).collect();
            return Err(DaemonError::conflict(format!(
                "snapshot {}/{} is the parent of {} fork{} ({}{})",
                snap.vm_name,
                snap.name,
                forks.len(),
                if forks.len() == 1 { "" } else { "s" },
                names.join(", "),
                if forks.len() > 3 { ", …" } else { "" }
            ))
            .with_hint(format!(
                "remove those VMs first, or force it: `flintvm snapshots rm {} --force` (running forks keep running but cannot be restarted)",
                snap.id
            )));
        }
        let path = PathBuf::from(&snap.path);
        if path.starts_with(&self.cfg.vms_dir) {
            let _ = std::fs::remove_dir_all(&path);
        }
        self.store.delete_snapshot(&snap.id)?;
        self.emit_snapshot(
            "snapshot.removed",
            None,
            None,
            Some(format!("snapshot {}/{} removed", snap.vm_name, snap.name)),
            Some(&snap.name),
        );
        Ok(())
    }

    /// Remove snapshot records whose files are gone and snapshot directories
    /// with no record (e.g. after a crash or a manual delete).
    pub async fn prune_snapshots(&self, dry_run: bool) -> DResult<Vec<String>> {
        let mut pruned = Vec::new();
        let records = self.store.list_snapshots(None)?;
        for snap in &records {
            if !Path::new(&snap.path).is_dir() {
                pruned.push(format!("{}/{}", snap.vm_name, snap.name));
                if !dry_run {
                    self.store.delete_snapshot(&snap.id)?;
                }
            }
        }
        if let Ok(vms) = std::fs::read_dir(&self.cfg.vms_dir) {
            for vm in vms.flatten() {
                let snaps_dir = vm.path().join("snapshots");
                let Ok(entries) = std::fs::read_dir(&snaps_dir) else {
                    continue;
                };
                let vm_id = vm.file_name().to_string_lossy().to_string();
                // Forks keep a copy of their parent's snapshot chain in their
                // store so restores work; those directories are not orphans.
                if self
                    .store
                    .get_vm(&vm_id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.info.parent.is_some())
                {
                    continue;
                }
                for entry in entries.flatten() {
                    if !entry.path().is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let known = records.iter().any(|s| s.vm_id == vm_id && s.name == name);
                    if !known {
                        let vm_name = self
                            .store
                            .get_vm(&vm_id)
                            .ok()
                            .flatten()
                            .map(|r| r.info.name)
                            .unwrap_or_else(|| vm_id.clone());
                        pruned.push(format!("{vm_name}/{name}"));
                        if !dry_run {
                            let _ = std::fs::remove_dir_all(entry.path());
                        }
                    }
                }
            }
        }
        let (gc, _) = self.gc_ws_fork_snapshots(dry_run)?;
        for name in gc {
            if !pruned.contains(&name) {
                pruned.push(name);
            }
        }
        Ok(pruned)
    }

    // -- port forwards -----------------------------------------------------

    fn spawn_port_forwarder(
        self: &Arc<Self>,
        vm_id: &str,
        vsock_uds: &Path,
        port: &flint_api::PortMapping,
    ) -> DResult<PortForwarder> {
        Self::validate_port_spec(port)?;
        let addr = port
            .endpoint()
            .map_err(|e| DaemonError::bad_request(format!("invalid port {}: {e}", port.spec())))?;
        // Any port-forwarded connection counts as activity, keeps the VM
        // awake while the client is attached, and resumes a paused VM before
        // the forwarder talks to the guest.
        let on_open: Option<flint_agent_client::ForwardHook> = {
            let d_open = Arc::clone(self);
            let id = vm_id.to_string();
            let handle = tokio::runtime::Handle::current();
            Some(Arc::new(move || {
                let d = Arc::clone(&d_open);
                let id2 = id.clone();
                let d2 = Arc::clone(&d);
                handle.block_on(async move {
                    let _ = d2.ensure_awake_for_use(&id2).await;
                });
                d.vm_activity_begin(&id);
            }))
        };
        let on_close: Option<flint_agent_client::ForwardHook> = {
            let d_close = Arc::clone(self);
            let id = vm_id.to_string();
            Some(Arc::new(move || {
                d_close.vm_activity_end(&id);
            }))
        };
        let forwarder = Forwarder::bind_with_hooks(addr, vsock_uds, port.guest, on_open, on_close)
            .map_err(|e| {
                DaemonError::conflict(format!("cannot listen on {addr}: {e}"))
                    .with_hint("another process is using that host port; pick a different one")
            })?;
        let flag = Arc::new(AtomicBool::new(false));
        let flag_thread = Arc::clone(&flag);
        let host = port.host;
        let guest = port.guest;
        let thread = std::thread::Builder::new()
            .name(format!("fwd-{host}"))
            .spawn(move || {
                while !flag_thread.load(Ordering::Relaxed) {
                    let _ = forwarder.run_for(Duration::from_millis(250));
                }
                tracing::debug!(host, guest, "port forwarder stopped");
            })
            .map_err(|e| DaemonError::internal(format!("forwarder thread: {e}")))?;
        Ok(PortForwarder { stop: flag, thread })
    }

    fn start_forwarders(self: &Arc<Self>, row: &VmRow, spec: &StartSpec) -> DResult<()> {
        if row.info.ports.is_empty() {
            return Ok(());
        }
        // Refuse a host port another VM already forwards.
        let others = self.store.list_vms()?;
        for port in &row.info.ports {
            Self::validate_port_spec(port)?;
            for other in &others {
                if other.info.id == row.info.id || !other.info.state.is_active() {
                    continue;
                }
                if other.info.ports.iter().any(|p| p.host == port.host) {
                    return Err(DaemonError::conflict(format!(
                        "host port {} is already forwarded by VM {}",
                        port.host, other.info.name
                    ))
                    .with_hint("pick another host port, or stop that VM first"));
                }
            }
        }
        let mut started: HashMap<u16, PortForwarder> = HashMap::new();
        for port in &row.info.ports {
            match self.spawn_port_forwarder(&row.info.id, &spec.vsock_uds, port) {
                Ok(pf) => {
                    started.insert(port.host, pf);
                }
                Err(e) => {
                    for (_, pf) in started {
                        pf.stop.store(true, Ordering::Relaxed);
                    }
                    return Err(e);
                }
            }
        }
        self.forwarders
            .lock()
            .unwrap()
            .insert(row.info.id.clone(), Forwarders { ports: started });
        Ok(())
    }

    pub async fn stop_forwarders(&self, id: &str) {
        let fwd = self.forwarders.lock().unwrap().remove(id);
        if let Some(fwd) = fwd {
            let _ = tokio::task::spawn_blocking(move || {
                for (_, pf) in fwd.ports {
                    pf.stop_and_join();
                }
            })
            .await;
        }
    }

    async fn stop_port_forwarder(&self, id: &str, host: u16) {
        let pf = {
            let mut g = self.forwarders.lock().unwrap();
            let pf = g.get_mut(id).and_then(|f| f.ports.remove(&host));
            if g.get(id).is_some_and(|f| f.ports.is_empty()) {
                g.remove(id);
            }
            pf
        };
        if let Some(pf) = pf {
            let _ = tokio::task::spawn_blocking(move || pf.stop_and_join()).await;
        }
    }

    pub async fn restart_forwarders(self: &Arc<Self>, row: &VmRow) -> DResult<()> {
        self.stop_forwarders(&row.info.id).await;
        let spec = self.spec_for(row)?;
        self.start_forwarders(row, &spec)
    }

    pub fn list_vm_ports(&self, key: &str) -> DResult<PortList> {
        let row = self.resolve_vm(key)?;
        Ok(PortList {
            ports: row.info.ports,
        })
    }

    /// Add a published port to a VM. On a running/paused VM the host listener
    /// is bound immediately; on a stopped VM the mapping is persisted and
    /// bound on the next start. The whole operation is rolled back on failure.
    pub async fn add_vm_port(
        self: &Arc<Self>,
        key: &str,
        mut port: flint_api::PortMapping,
    ) -> DResult<VmInfo> {
        port.stride = None;
        Self::validate_port_spec(&port)?;
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("no VM", "flintvm ls"))?;
        if row.info.ports.iter().any(|p| p.host == port.host) {
            return Err(DaemonError::conflict(format!(
                "VM {} already publishes host port {}",
                row.info.name, port.host
            ))
            .with_hint(format!(
                "remove it first: `flintvm port rm {} {}`",
                row.info.name, port.host
            )));
        }
        let others = self.store.list_vms()?;
        for other in &others {
            if other.info.id == id || !other.info.state.is_active() {
                continue;
            }
            if other.info.ports.iter().any(|p| p.host == port.host) {
                return Err(DaemonError::conflict(format!(
                    "host port {} is already forwarded by VM {}",
                    port.host, other.info.name
                ))
                .with_hint("pick another host port, or stop that VM first"));
            }
        }
        let forwarder = if matches!(row.info.state, VmState::Running | VmState::Paused) {
            let spec = self.spec_for(&row)?;
            Some(self.spawn_port_forwarder(&id, &spec.vsock_uds, &port)?)
        } else {
            // Persist-only for stopped/error VMs, but still reject a port that
            // cannot be bound right now.
            let addr = port.endpoint().map_err(|e| {
                DaemonError::bad_request(format!("invalid port {}: {e}", port.spec()))
            })?;
            let probe = std::net::TcpListener::bind(addr).map_err(|e| {
                DaemonError::conflict(format!("cannot listen on {addr}: {e}"))
                    .with_hint("another process is using that host port; pick a different one")
            })?;
            drop(probe);
            None
        };
        row.info.ports.push(port.clone());
        if let Err(e) = self.store.update_vm(&row) {
            if let Some(pf) = forwarder {
                pf.stop_and_join();
            }
            return Err(e.into());
        }
        if let Some(pf) = forwarder {
            self.forwarders
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_insert_with(|| Forwarders {
                    ports: HashMap::new(),
                })
                .ports
                .insert(port.host, pf);
        }
        Ok(row.info)
    }

    /// Remove a published port from a VM, closing its listener immediately if
    /// the VM is running/paused.
    pub async fn remove_vm_port(self: &Arc<Self>, key: &str, host: u16) -> DResult<VmInfo> {
        let row = self.resolve_vm(key)?;
        let id = row.info.id.clone();
        let guard = self.lock_for(&id);
        let _held = guard.lock().await;
        let mut row = self
            .store
            .get_vm(&id)?
            .ok_or_else(|| DaemonError::not_found("no VM", "flintvm ls"))?;
        let Some(idx) = row.info.ports.iter().position(|p| p.host == host) else {
            return Err(DaemonError::not_found(
                format!("VM {} has no published port {}", row.info.name, host),
                format!("run `flintvm port ls {}`", row.info.name),
            ));
        };
        row.info.ports.remove(idx);
        self.store.update_vm(&row)?;
        self.stop_port_forwarder(&id, host).await;
        Ok(row.info)
    }

    // -- runtime plumbing --------------------------------------------------

    /// Tail a running VM's VMM log for `net.denied` events emitted by the
    /// userspace gateway and forward them on the daemon event stream.
    fn spawn_net_denied_watcher(self: &Arc<Self>, info: &VmInfo) {
        let me = Arc::clone(self);
        let info = info.clone();
        let path = std::path::PathBuf::from(&info.vmm_log);
        tokio::spawn(async move {
            let mut offset = 0u64;
            let mut partial = String::new();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let running = me
                    .store
                    .get_vm(&info.id)
                    .ok()
                    .flatten()
                    .map(|r| r.info.state == VmState::Running)
                    .unwrap_or(false);
                if !running {
                    return;
                }
                let Ok(mut f) = fsutil::read_private(&path) else {
                    continue;
                };
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                if len < offset {
                    offset = 0;
                    partial.clear();
                }
                if len == offset {
                    continue;
                }
                use std::io::{Read, Seek, SeekFrom};
                if f.seek(SeekFrom::Start(offset)).is_err() {
                    continue;
                }
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_err() {
                    continue;
                }
                offset += buf.len() as u64;
                partial.push_str(&String::from_utf8_lossy(&buf));
                while let Some(pos) = partial.find('\n') {
                    let line: String = partial.drain(..=pos).collect();
                    let line = line.trim();
                    if !line.contains("\"event\":\"net.denied\"") {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let proto = v.get("proto").and_then(|x| x.as_str()).unwrap_or("?");
                    let ip = v.get("ip").and_then(|x| x.as_str()).unwrap_or("?");
                    let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0);
                    let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("denied");
                    let msg = match v.get("domain").and_then(|x| x.as_str()) {
                        Some(d) => format!("{proto} {ip}:{port} ({d}) denied: {reason}"),
                        None => format!("{proto} {ip}:{port} denied: {reason}"),
                    };
                    me.emit("net.denied", Some(&info), None, Some(msg));
                }
            }
        });
    }

    /// The spec of a running VM, for control-socket operations that only make
    /// sense while it runs.
    fn running_spec(&self, key: &str) -> DResult<StartSpec> {
        let row = self.resolve_vm(key)?;
        if row.info.state != VmState::Running {
            return Err(
                DaemonError::conflict(format!("VM {} is not running", row.info.name))
                    .with_hint(format!("start it first: `flintvm start {}`", row.info.name)),
            );
        }
        self.spec_for(&row)
    }

    fn control_ok(reply: serde_json::Value) -> DResult<serde_json::Value> {
        if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(reply)
        } else {
            let msg = reply
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("the VMM refused the request");
            Err(DaemonError::conflict(msg.to_string()))
        }
    }

    /// Current egress policy of a running VM (from the VMM control socket).
    pub async fn net_policy(self: &Arc<Self>, key: &str) -> DResult<serde_json::Value> {
        let spec = self.running_spec(key)?;
        let reply = self
            .backend
            .control(&spec, &serde_json::json!({"op": "net_policy"}))
            .await?;
        Self::control_ok(reply)
    }

    /// Change a running VM's egress policy live. `body` is `{"spec": "..."}`
    /// or `{"policy": {...}}` (the VMM control op's own shape is accepted too).
    pub async fn set_net_policy(
        self: &Arc<Self>,
        key: &str,
        body: serde_json::Value,
    ) -> DResult<serde_json::Value> {
        let spec = self.running_spec(key)?;
        if !body.is_object() {
            return Err(DaemonError::bad_request(
                "expected {\"spec\": \"...\"} or {\"policy\": {...}}",
            ));
        }
        let mut req = body;
        req["op"] = serde_json::json!("net_policy");
        let reply = self.backend.control(&spec, &req).await?;
        Self::control_ok(reply)
    }

    /// The VM's bounded egress audit log (allowed/denied connections).
    pub async fn net_log(
        self: &Arc<Self>,
        key: &str,
        since: Option<u64>,
        limit: usize,
    ) -> DResult<serde_json::Value> {
        let spec = self.running_spec(key)?;
        let reply = self
            .backend
            .control(
                &spec,
                &serde_json::json!({"op": "net_log", "since": since, "limit": limit.clamp(1, 512)}),
            )
            .await?;
        Self::control_ok(reply)
    }

    pub fn spec_for(&self, row: &VmRow) -> DResult<StartSpec> {
        let info = &row.info;
        let dir = PathBuf::from(&info.vm_dir);
        // A missing parent snapshot only blocks *starting*; stop/remove still
        // need the paths and pid, so keep the spec usable either way.
        let mut restore_agent = None;
        let mut restore = None;
        let mut fork_parent = None;
        if let Some(snap_id) = &info.parent
            && let Some(snap) = self.store.get_snapshot(snap_id)?
        {
            restore_agent = Some(snap.agent);
            restore = Some(snap.name.clone());
            fork_parent = Some(format!("{}/{}", snap.vm_name, snap.name));
        }
        // The recorded kernel can disappear (a Homebrew upgrade removes the old
        // keg; the 0.2 rename moved ~/.flint): cold-boot with the current one.
        let mut kernel = PathBuf::from(&info.kernel);
        if !kernel.is_file()
            && let Some(current) = self.cfg.kernel.as_ref().filter(|k| k.is_file())
        {
            tracing::warn!(
                vm = %info.name,
                missing = %kernel.display(),
                using = %current.display(),
                "recorded kernel is gone; using the current kernel"
            );
            kernel = current.clone();
        }
        Ok(StartSpec {
            vm_id: info.id.clone(),
            name: info.name.clone(),
            image: info.image.clone(),
            kernel,
            rootfs: PathBuf::from(&info.rootfs),
            cpus: info.cpus,
            mem_mib: info.mem_mib,
            cmdline: row.cmdline_extra.clone(),
            vm_dir: dir.clone(),
            store: dir.clone(),
            vsock_uds: self.cfg.run_dir.join(&info.id).join("vsock.sock"),
            control_sock: self.cfg.run_dir.join(&info.id).join("control.sock"),
            console_log: PathBuf::from(&info.console_log),
            vmm_log: PathBuf::from(&info.vmm_log),
            clone_id: restore.as_ref().map(|_| clone_id_for(&info.id)),
            restore,
            env: info.env.clone(),
            ports: info.ports.clone(),
            net: info.net.clone(),
            network_config: info.network.as_ref().map(|_| dir.join("net.json")),
            volumes: info.volumes.clone(),
            boot_timeout_ms: self.cfg.boot_timeout.as_millis() as u64,
            expect_agent: restore_agent.unwrap_or(true),
            secrets: self.secret_plan_for(info),
            on_fork: row.on_fork.clone(),
            fork_env: row.fork_env.clone(),
            fork_index: row.fork_index,
            fork_parent,
            strict_reseed: self.cfg.strict_reseed,
        })
    }

    pub fn require_running(&self, row: &VmRow) -> DResult<()> {
        match row.info.state {
            VmState::Running => Ok(()),
            VmState::Paused => Err(DaemonError::conflict(format!(
                "VM {} is paused",
                row.info.name
            ))
            .with_hint(format!("resume it: `flintvm resume {}`", row.info.name))),
            other => Err(DaemonError::conflict(format!(
                "VM {} is {other}, not running",
                row.info.name
            ))
            .with_hint(format!("start it: `flintvm start {}`", row.info.name))),
        }
    }

    /// Blocking connect to the guest agent. Callers run this in `spawn_blocking`.
    pub fn connect_agent(&self, row: &VmRow) -> DResult<AgentClient> {
        let spec = self.spec_for(row)?;
        AgentClient::connect_timeout(&spec.vsock_uds, Duration::from_secs(5)).map_err(|e| {
            DaemonError::unavailable(
                format!("cannot reach the guest agent: {e}"),
                "is the VM still booting? `flintvm logs NAME` shows the console",
            )
        })
    }

    pub fn info(&self) -> Info {
        let used = self.store.used_mem_mib().unwrap_or(0);
        let mut capabilities = vec![
            "exec".to_string(),
            "shell".to_string(),
            "logs".to_string(),
            "events".to_string(),
            "snapshots".to_string(),
            "forks".to_string(),
            "files".to_string(),
            "pause".to_string(),
            "streaming-exec".to_string(),
            "port-forwards".to_string(),
            "images-build".to_string(),
            "builtin-agent".to_string(),
            "net-user".to_string(),
            "networks".to_string(),
            "agent".to_string(),
            "virtio-fs".to_string(),
        ];
        capabilities.push(if self.backend.name() == "fake" {
            "fake-vmm".into()
        } else {
            "hvf".into()
        });
        capabilities.push(format!("{}-images", self.images.kind()));
        Info {
            version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: API_VERSION.to_string(),
            vmm: VmmInfo {
                backend: self.backend.name().to_string(),
                version: self.backend.version(),
                path: self.backend.path(),
            },
            host: self.cfg.host.to_api(),
            capabilities,
            data_dir: self.cfg.data_dir.display().to_string(),
            socket: self.cfg.socket.display().to_string(),
            image_store: self.images.root(),
            kernel: self
                .cfg
                .kernel
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            agent: self
                .cfg
                .agent
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            init: self.cfg.init.clone(),
            budget_mib: self.cfg.budget_mib,
            used_mib: used,
            uptime_s: self.started.elapsed().as_secs(),
            pid: std::process::id(),
            default_image: self.cfg.image.clone(),
        }
    }

    /// Reconcile persisted state with reality at startup.
    pub async fn reconcile(self: &Arc<Self>) -> DResult<()> {
        let rows = self.store.list_vms()?;
        let mut known = HashSet::new();
        let mut changes = 0;
        for row in rows {
            let id = row.info.id.clone();
            known.insert(id.clone());
            let spec = self.spec_for(&row).ok();
            if row.info.state.is_active() {
                let alive = match (row.info.pid, &spec) {
                    (Some(pid), Some(spec)) => self.backend.is_alive(spec, pid).await,
                    _ => false,
                };
                if alive {
                    let pid = row.info.pid.unwrap();
                    let mut row = row.clone();
                    if row.info.state != VmState::Running {
                        row.info.state = VmState::Running;
                        row.info.paused_reason = None;
                        self.store.update_vm(&row)?;
                        self.emit(
                            "vm.ready",
                            Some(&row.info),
                            Some(VmState::Running),
                            Some("adopted after restart".into()),
                        );
                    }
                    if let Some(spec) = &spec {
                        tracing::info!(vm = %row.info.name, "adopted running VM");
                        // Confirm the agent is alive; do not block startup for it.
                        let uds = spec.vsock_uds.clone();
                        let client = AgentClient::connect_timeout(&uds, Duration::from_secs(2))
                            .ok()
                            .map(|mut c| c.ping().is_ok());
                        if client == Some(true) && !row.info.agent {
                            row.info.agent = true;
                            let _ = self.store.update_vm(&row);
                        }
                        if let Err(e) = self.start_forwarders(&row, spec) {
                            tracing::warn!(vm = %row.info.name, "could not restore port forwards: {}", e.body.error);
                        }
                        self.spawn_net_denied_watcher(&row.info);
                        self.spawn_monitor(spec.clone(), pid);
                    }
                } else {
                    let mut row = row.clone();
                    row.info.state = VmState::Stopped;
                    row.info.pid = None;
                    row.info.stopped_at_ms = Some(now_ms());
                    self.store.update_vm(&row)?;
                    if let Some(spec) = &spec {
                        self.backend.cleanup(spec);
                    }
                    changes += 1;
                    self.emit(
                        "vm.stopped",
                        Some(&row.info),
                        Some(VmState::Stopped),
                        Some("reconciled: VM process was gone".into()),
                    );
                }
            } else if let Some(spec) = &spec {
                self.backend.cleanup(spec);
            }
        }

        // Orphan sweep A: processes. A crash or a wiped state directory can leave
        // flintvm-vmm processes running with no record. Only touch processes whose
        // --store lives under *our* data dir.
        let records = self.store.list_vms()?;
        for (pid, vm_id) in parse_vmm_procs(&ps_table(), &self.cfg.data_dir) {
            let keep = records
                .iter()
                .find(|r| r.info.id == vm_id)
                .is_some_and(|r| r.info.state.is_active() && r.info.pid == Some(pid));
            if keep {
                continue;
            }
            tracing::warn!(pid, vm = %vm_id, "killing orphaned flintvm-vmm");
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(750);
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
                    break;
                }
            }
            if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }

        // Orphan sweep B: VM directories without a state record, e.g. after a crash
        // between spawn and commit. Kill a live flintvm-vmm, keep the directory.
        if let Ok(entries) = std::fs::read_dir(&self.cfg.vms_dir) {
            for entry in entries.flatten() {
                let id = entry.file_name().to_string_lossy().to_string();
                if known.contains(&id) {
                    continue;
                }
                let dir = entry.path();
                let pid_file = dir.join("pid");
                if let Ok(text) = fsutil::read_private(&pid_file).and_then(std::io::read_to_string)
                    && let Ok(pid) = text.trim().parse::<u32>()
                    && crate::backend::process::pid_alive(pid)
                    && crate::backend::process::pid_is_flint_vmm(pid)
                {
                    tracing::warn!(pid, "killing orphaned flintvm-vmm from a removed VM");
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                }
                tracing::warn!(dir = %dir.display(), "orphaned VM directory with no state record");
            }
        }
        tracing::info!(reconciled = changes, "state reconciled");
        Ok(())
    }

    pub async fn wait_for_shutdown(&self) {
        self.shutdown.notified().await;
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.shutdown.notify_waiters();
    }

    /// Watches the daemon-wide shutdown flag; streaming handlers use it to end
    /// cleanly instead of holding the socket open.
    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }
}

/// Stable per-VM id for the VMM's `--clone-id` (unique MAC per fork).
fn clone_id_for(id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h & 0x00ff_ffff_ffff_ffff
}

/// `ps -axo pid=,command=` output, or empty if ps is unavailable.
fn ps_table() -> String {
    match std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).to_string(),
        Err(_) => String::new(),
    }
}

/// Extract (pid, vm id) for flintvm-vmm processes whose `--store` is under `data_dir`.
fn parse_vmm_procs(table: &str, data_dir: &Path) -> Vec<(u32, String)> {
    let needle = format!("{}/vms/", data_dir.display());
    let mut out = Vec::new();
    for line in table.lines() {
        if !crate::backend::process::is_vmm_command(line) || !line.contains(&needle) {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(pid) = tokens.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let mut store = None;
        while let Some(tok) = tokens.next() {
            if tok == "--store" || tok == "--store=" {
                store = tokens.next();
                break;
            }
            if let Some(v) = tok.strip_prefix("--store=") {
                store = Some(v);
                break;
            }
        }
        let Some(store) = store else { continue };
        if !store.starts_with(&needle) {
            continue;
        }
        let Some(id) = Path::new(store)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
        else {
            continue;
        };
        out.push((pid, id));
    }
    out
}

// ---------------------------------------------------------------------------
// Workspaces
// ---------------------------------------------------------------------------

impl Daemon {
    fn resolve_workspace(&self, name: &str) -> DResult<WorkspaceRow> {
        self.store.get_workspace(name)?.ok_or_else(|| {
            DaemonError::not_found(
                format!("no workspace named {name:?}"),
                "run `flintvm workspace ls` to see workspaces",
            )
        })
    }

    fn workspace_info_from(&self, w: &WorkspaceRow) -> DResult<WorkspaceInfo> {
        let vm = self.store.get_vm(&w.vm_id)?.ok_or_else(|| {
            DaemonError::not_found(
                format!("workspace {} has no VM record", w.name),
                "remove and recreate the workspace",
            )
        })?;
        Ok(WorkspaceInfo {
            name: w.name.clone(),
            vm_id: w.vm_id.clone(),
            state: vm.info.state,
            image: vm.info.image.clone(),
            cpus: vm.info.cpus,
            mem_mib: vm.info.mem_mib,
            repo_mode: w.repo_mode.clone(),
            repo_source: w.repo_source.clone(),
            host_repo: w.host_repo.clone(),
            base_commit: w.base_commit.clone(),
            workdir: w.workdir.clone(),
            mounts: if vm.info.volumes.is_empty() {
                w.mounts.clone()
            } else {
                vm.info
                    .volumes
                    .iter()
                    .map(WorkspaceMount::from_volume)
                    .collect()
            },
            net: w.net.clone(),
            network: vm.info.network.clone(),
            env: w.env.clone(),
            secrets: w.secret_names.clone(),
            idle_secs: w.idle_secs,
            paused_reason: vm.info.paused_reason.clone(),
            created_at_ms: w.created_at_ms,
            last_used_at_ms: w.last_used_at_ms,
            state_snapshot: w.state_snapshot.clone(),
            warm: w.state_snapshot.is_some() && vm.info.state == VmState::Stopped,
            ports: vm.info.ports.clone(),
            disk_bytes: None,
        })
    }

    fn workspace_disk_bytes(&self, w: &WorkspaceRow) -> u64 {
        let mut bytes =
            crate::fsutil::dir_allocated(&self.cfg.data_dir.join("workspaces").join(&w.name));
        if let Ok(Some(vm)) = self.store.get_vm(&w.vm_id) {
            bytes += crate::fsutil::dir_allocated(Path::new(&vm.info.vm_dir));
        }
        bytes
    }

    pub fn list_workspaces(&self, size: bool) -> DResult<Vec<WorkspaceInfo>> {
        let mut out = Vec::new();
        for w in self.store.list_workspaces()? {
            if let Ok(mut info) = self.workspace_info_from(&w) {
                if size {
                    info.disk_bytes = Some(self.workspace_disk_bytes(&w));
                }
                out.push(info);
            }
        }
        Ok(out)
    }

    pub fn inspect_workspace(&self, name: &str) -> DResult<WorkspaceInfo> {
        let w = self.resolve_workspace(name)?;
        let mut info = self.workspace_info_from(&w)?;
        info.disk_bytes = Some(self.workspace_disk_bytes(&w));
        Ok(info)
    }

    /// Which secrets should a VM start/restore with?
    /// - workspace itself: its stored set (None when empty, so no extra op)
    /// - workspace fork: keep -> file contents, otherwise clear (empty set)
    /// - plain VMs: leave whatever the guest has alone (None)
    fn secret_plan_for(&self, info: &VmInfo) -> Option<BTreeMap<String, String>> {
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&info.id) {
            let map = crate::workspace::read_secrets(&self.cfg, &w.name);
            return if map.is_empty() { None } else { Some(map) };
        }
        if let Some(src) = info
            .labels
            .get("flint.workspace_src")
            .or_else(|| info.labels.get("flint.workspace"))
        {
            if info
                .labels
                .get("flint.secrets")
                .map(|s| s == "keep")
                .unwrap_or(false)
            {
                return Some(crate::workspace::read_secrets(&self.cfg, src));
            }
            return Some(BTreeMap::new());
        }
        None
    }

    async fn set_agent_secrets(&self, row: &VmRow, map: BTreeMap<String, String>) -> DResult<()> {
        let uds = self.cfg.run_dir.join(&row.info.id).join("vsock.sock");
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut c = AgentClient::connect_timeout(&uds, Duration::from_secs(2))?;
            c.set_timeout(Some(Duration::from_secs(5)))?;
            c.set_secrets(map)
        })
        .await
        .map_err(|e| DaemonError::internal(format!("secrets task: {e}")))?
        .map_err(|e| DaemonError::internal(format!("agent secrets: {e}")))
    }

    /// Residual secret state from the guest agent (map + `/run/secrets`).
    async fn agent_secrets_status(
        &self,
        row: &VmRow,
    ) -> DResult<flint_agent_client::SecretsStatus> {
        let uds = self.cfg.run_dir.join(&row.info.id).join("vsock.sock");
        tokio::task::spawn_blocking(
            move || -> std::io::Result<flint_agent_client::SecretsStatus> {
                let mut c = AgentClient::connect_timeout(&uds, Duration::from_secs(2))?;
                c.set_timeout(Some(Duration::from_secs(5)))?;
                c.secrets_status()
            },
        )
        .await
        .map_err(|e| DaemonError::internal(format!("secrets status task: {e}")))?
        .map_err(|e| DaemonError::internal(format!("agent secrets status: {e}")))
    }

    /// What secret map should a VM be scrubbed of and get back after a
    /// snapshot?
    fn snapshot_secret_policy(&self, info: &VmInfo) -> DResult<SnapshotSecretPolicy> {
        if let Some(w) = self.store.get_workspace_by_vm(&info.id)? {
            let map = crate::workspace::read_secrets(&self.cfg, &w.name);
            let configured = !map.is_empty();
            return Ok(SnapshotSecretPolicy {
                map: Some(map),
                configured,
                managed: true,
            });
        }
        if info.has_workspace_origin() {
            let keep = info
                .labels
                .get("flint.secrets")
                .map(|s| s == "keep")
                .unwrap_or(false);
            if keep {
                // The fork may have been injected earlier even if the source
                // file has since been removed; fail closed on the label.
                let map = self.secret_plan_for(info).unwrap_or_default();
                return Ok(SnapshotSecretPolicy {
                    map: Some(map),
                    configured: true,
                    managed: true,
                });
            }
            return Ok(SnapshotSecretPolicy {
                map: Some(BTreeMap::new()),
                configured: false,
                managed: true,
            });
        }
        Ok(SnapshotSecretPolicy {
            map: None,
            configured: false,
            managed: false,
        })
    }

    fn workspace_touch(&self, ws_name: &str) {
        let now = now_ms();
        if let Ok(Some(w)) = self.store.get_workspace(ws_name) {
            let mut g = self.vm_activity.lock().unwrap();
            g.entry(w.vm_id).or_default().last_ms = now;
        }
        let _ = self.store.touch_workspace(ws_name, now);
    }

    /// Mark any VM as active (updates workspace last-used too when applicable).
    pub fn vm_touch(&self, vm_id: &str) {
        let now = now_ms();
        {
            let mut g = self.vm_activity.lock().unwrap();
            g.entry(vm_id.to_string()).or_default().last_ms = now;
        }
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(vm_id) {
            let _ = self.store.touch_workspace(&w.name, now);
        }
    }

    /// Mark a workspace VM as active (compat helper).
    pub fn workspace_touch_vm(&self, vm_id: &str) {
        self.vm_touch(vm_id);
    }

    /// Begin an in-flight guest operation (exec/shell/connect/file/console/port
    /// traffic/workspace operation).
    pub fn vm_activity_begin(&self, vm_id: &str) {
        let now = now_ms();
        {
            let mut g = self.vm_activity.lock().unwrap();
            let e = g.entry(vm_id.to_string()).or_default();
            e.last_ms = now;
            e.busy += 1;
        }
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(vm_id) {
            let _ = self.store.touch_workspace(&w.name, now);
        }
    }

    pub fn vm_activity_end(&self, vm_id: &str) {
        let now = now_ms();
        {
            let mut g = self.vm_activity.lock().unwrap();
            let e = g.entry(vm_id.to_string()).or_default();
            e.busy = e.busy.saturating_sub(1);
            e.last_ms = now;
        }
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(vm_id) {
            let _ = self.store.touch_workspace(&w.name, now);
        }
    }

    pub(crate) fn activity_guard(self: &Arc<Self>, vm_id: &str) -> ActivityGuard {
        self.vm_activity_begin(vm_id);
        ActivityGuard {
            daemon: Arc::clone(self),
            vm_id: vm_id.to_string(),
        }
    }

    fn vm_activity_reset(&self, vm_id: &str) {
        let now = now_ms();
        let mut g = self.vm_activity.lock().unwrap();
        let e = g.entry(vm_id.to_string()).or_default();
        e.last_ms = now;
        e.cpu_ms = None;
        e.cpu_sample_ms = 0;
        e.net_rx = None;
        e.net_tx = None;
    }

    /// Transparently wake a paused VM before an exec/shell/connect/file/console
    /// operation. Stopped VMs are left for the caller's normal error ("start
    /// it"), because restoring memory takes longer than a request retry.
    pub async fn ensure_awake_for_use(self: &Arc<Self>, key: &str) -> DResult<()> {
        let row = match self.resolve_vm(key) {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        match row.info.state {
            VmState::Paused => {
                self.resume_vm(&row.info.id).await?;
            }
            VmState::Running => {
                self.vm_touch(&row.info.id);
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn create_workspace(
        self: &Arc<Self>,
        req: WorkspaceCreateRequest,
    ) -> DResult<WorkspaceInfo> {
        let name = req.name.clone();
        if !names::valid_name(&name) {
            return Err(DaemonError::bad_request(format!(
                "invalid workspace name {name:?}: use lowercase letters, digits, '.', '_' or '-' (max 63 chars)"
            ))
            .with_hint("for example `flintvm workspace create demo`"));
        }
        if self.store.get_workspace(&name)?.is_some() || self.store.get_vm_by_name(&name)?.is_some()
        {
            return Err(DaemonError::conflict(format!(
                "a workspace or VM named {name:?} already exists"
            ))
            .with_hint("pick another name, or remove the existing one first"));
        }
        if let Some(cpus) = req.cpus
            && cpus > MAX_SNAPSHOT_VCPUS
        {
            return Err(DaemonError::bad_request(format!(
                "workspaces support at most {MAX_SNAPSHOT_VCPUS} vCPUs"
            ))
            .with_hint(format!(
                "warm stop and fork use snapshots, which support at most {MAX_SNAPSHOT_VCPUS} vCPUs; use `--cpus {MAX_SNAPSHOT_VCPUS}` or fewer",
            )));
        }
        for s in req.secrets.keys() {
            if !crate::workspace::valid_secret_name(s) {
                return Err(DaemonError::bad_request(format!(
                    "invalid secret name {s:?}: use letters, digits and '_' (not starting with a digit)"
                )));
            }
        }
        let raw_volumes: Vec<flint_api::Volume> =
            req.mounts.iter().map(WorkspaceMount::to_volume).collect();
        let volumes = self.normalize_volumes(&raw_volumes)?;
        let mounts: Vec<WorkspaceMount> = volumes.iter().map(WorkspaceMount::from_volume).collect();
        if req.repo.is_some() && volumes.iter().any(|v| v.guest == "/work" || v.guest == "/") {
            return Err(DaemonError::bad_request(
                "cannot combine --repo with a mount that covers /work",
            )
            .with_hint(
                "choose clone mode (--repo PATH|URL) or live mode (--mount HOST:/work), not both",
            ));
        }
        let net_policy = (req.net.clone()).unwrap_or_else(|| flint_api::DEFAULT_NET.to_string());
        // Same grammar as VM `--net`: full | none | dev | llm | allow:<...> |
        // JSON/@file. The VM's `net` carries the policy straight through to
        // the VMM's `--net-policy`.
        let vm_net = self
            .normalize_net(Some(net_policy.clone()))?
            .unwrap_or_else(|| net_policy.clone());

        // Resolve the repo before creating the VM so labels carry its identity.
        let mut repo_mode = "none".to_string();
        let mut repo_source = None;
        let mut host_repo = None;
        let mut base_commit = None;
        if let Some(repo) = &req.repo {
            if crate::workspace::looks_like_url(repo) {
                repo_mode = "url".into();
                repo_source = Some(repo.clone());
                if let Some(hr) = &req.host_repo {
                    let p = std::fs::canonicalize(hr).unwrap_or_else(|_| PathBuf::from(hr));
                    if !crate::workspace::git_is_repo(&p) {
                        return Err(DaemonError::bad_request(format!(
                            "host repo {} is not a git repository",
                            p.display()
                        )));
                    }
                    host_repo = Some(p.display().to_string());
                }
            } else {
                let root = crate::workspace::git_root(Path::new(repo)).map_err(|e| {
                    DaemonError::bad_request(format!("cannot use repo {repo:?}: {e}"))
                })?;
                let head = crate::workspace::git_head(&root).map_err(|e| {
                    DaemonError::bad_request(format!(
                        "repo {} has no commits to base a workspace on: {e}",
                        root.display()
                    ))
                })?;
                repo_mode = "copy".into();
                repo_source = Some(repo.clone());
                host_repo = Some(root.display().to_string());
                base_commit = Some(head);
            }
        }
        let image = req.image.clone().unwrap_or_else(|| self.cfg.image.clone());
        let mut labels = BTreeMap::new();
        labels.insert("flint.workspace".to_string(), name.clone());
        labels.insert("flint.workdir".to_string(), "/work".to_string());
        if repo_mode != "none" {
            labels.insert("flint.repo_mode".to_string(), repo_mode.clone());
            if let Some(hr) = &host_repo {
                labels.insert("flint.host_repo".to_string(), hr.clone());
            }
            if let Some(bc) = &base_commit {
                labels.insert("flint.base_commit".to_string(), bc.clone());
            }
        }
        let vm_req = CreateVmRequest {
            image: Some(image.clone()),
            name: Some(name.clone()),
            disk_gib: req.disk_gib,
            cpus: req.cpus,
            mem_mib: req.mem_mib,
            env: req.env.clone(),
            ports: req.ports.clone(),
            volumes: volumes.clone(),
            labels,
            net: Some(vm_net),
            network: req.network.clone(),
            aliases: req.aliases.clone(),
            start: Some(false),
            no_cmd: true,
            idle_secs: req.idle_secs,
            ..Default::default()
        };
        let vm = self.create_vm(vm_req).await?;
        let vm_id = vm.id.clone();
        let mut row = self
            .store
            .get_vm(&vm_id)?
            .ok_or_else(|| DaemonError::internal("workspace VM disappeared"))?;
        row.info.workdir = Some("/work".into());
        self.store.update_vm(&row)?;

        let now = now_ms();
        let mut w = WorkspaceRow {
            name: name.clone(),
            vm_id: vm_id.clone(),
            image,
            repo_mode,
            repo_source,
            host_repo,
            base_commit,
            workdir: "/work".into(),
            mounts,
            net: net_policy,
            env: req.env.clone(),
            secret_names: {
                let mut v: Vec<String> = req.secrets.keys().cloned().collect();
                v.sort();
                v
            },
            idle_secs: req.idle_secs,
            created_at_ms: now,
            last_used_at_ms: now,
            state_snapshot: None,
        };
        if !req.secrets.is_empty()
            && let Err(e) = crate::workspace::write_secrets(&self.cfg, &name, &req.secrets)
        {
            let _ = self.remove_vm(&vm_id, true).await;
            return Err(e);
        }
        if let Err(e) = self.store.insert_workspace(&w) {
            crate::workspace::remove_secrets(&self.cfg, &name);
            let _ = self.remove_vm(&vm_id, true).await;
            return Err(e.into());
        }
        // Start + populate /work. Any failure rolls the whole workspace back.
        let result = async {
            let _act = self.activity_guard(&vm_id);
            self.start_vm(&vm_id).await?;
            let uds = self.cfg.run_dir.join(&vm_id).join("vsock.sock");
            let mode = w.repo_mode.clone();
            let source = w.repo_source.clone().unwrap_or_default();
            let host_repo = w.host_repo.clone();
            let base = w.base_commit.clone();
            let setup = tokio::task::spawn_blocking(move || {
                crate::workspace::setup_guest_repo(
                    &uds,
                    &mode,
                    &source,
                    host_repo.as_deref().map(Path::new),
                    base.as_deref(),
                )
            })
            .await
            .map_err(|e| DaemonError::internal(format!("workspace setup task: {e}")))?;
            let base = setup.map_err(DaemonError::internal)?;
            if let Some(base) = base
                && w.base_commit.as_deref() != Some(base.as_str())
            {
                w.base_commit = Some(base.clone());
                self.store.update_workspace(&w)?;
                let mut row = self
                    .store
                    .get_vm(&vm_id)?
                    .ok_or_else(|| DaemonError::internal("workspace VM disappeared"))?;
                row.info.labels.insert("flint.base_commit".into(), base);
                self.store.update_vm(&row)?;
            }
            Ok::<(), DaemonError>(())
        }
        .await;
        if let Err(e) = result {
            // Clean the workspace metadata first so remove_vm does not emit a
            // spurious workspace.removed for a create that never succeeded.
            let _ = self.store.delete_workspace(&name);
            crate::workspace::remove_secrets(&self.cfg, &name);
            let _ = self.remove_vm(&vm_id, true).await;
            return Err(e);
        }
        self.workspace_touch(&name);
        let w = self.resolve_workspace(&name)?;
        if let Ok(Some(vm)) = self.store.get_vm(&w.vm_id) {
            self.emit(
                "workspace.created",
                Some(&vm.info),
                Some(vm.info.state),
                Some(format!("workspace {name} created")),
            );
        }
        self.workspace_info_from(&w)
    }

    pub async fn start_workspace(self: &Arc<Self>, name: &str) -> DResult<WorkspaceInfo> {
        let w = self.resolve_workspace(name)?;
        let row = self
            .store
            .get_vm(&w.vm_id)?
            .ok_or_else(|| DaemonError::internal("workspace VM missing"))?;
        match row.info.state {
            VmState::Running => {}
            VmState::Paused => {
                // resume_vm emits workspace.resumed for workspace VMs.
                self.resume_vm(&row.info.id).await?;
            }
            VmState::Starting | VmState::Creating => {
                return Err(DaemonError::conflict(format!(
                    "workspace {name} is already starting"
                )));
            }
            _ => {
                let warm = w.state_snapshot.is_some();
                let info = self.start_vm(&row.info.id).await?;
                self.emit(
                    "workspace.started",
                    Some(&info),
                    Some(info.state),
                    Some(if warm {
                        "started (warm restore)".to_string()
                    } else {
                        "started (cold boot)".to_string()
                    }),
                );
            }
        }
        self.workspace_touch(name);
        let w = self.resolve_workspace(name)?;
        self.workspace_info_from(&w)
    }

    fn delete_snapshot_named(&self, vm_id: &str, name: &str) {
        if let Ok(Some(s)) = self.store.get_snapshot_by_name(vm_id, name) {
            let _ = self.store.delete_snapshot(&s.id);
            let _ = std::fs::remove_dir_all(&s.path);
        }
    }

    fn unique_internal_snapshot_name(&self, vm_id: &str, prefix: &str) -> String {
        let base = format!("{prefix}-{}", now_ms());
        if self
            .store
            .get_snapshot_by_name(vm_id, &base)
            .ok()
            .flatten()
            .is_none()
        {
            return base;
        }
        for i in 1..100 {
            let cand = format!("{base}-{i}");
            if self
                .store
                .get_snapshot_by_name(vm_id, &cand)
                .ok()
                .flatten()
                .is_none()
            {
                return cand;
            }
        }
        format!("{base}-{}", names::new_id())
    }

    /// Stop a workspace. Default (`cold = false`) snapshots memory+disk so the
    /// next start restores in ~20 ms with processes intact; `--cold` keeps only
    /// the disk (materialised from a temporary snapshot) for a cold boot.
    pub async fn stop_workspace(
        self: &Arc<Self>,
        name: &str,
        cold: bool,
    ) -> DResult<WorkspaceInfo> {
        self.stop_workspace_with_options(name, cold, false).await
    }

    pub async fn stop_workspace_with_options(
        self: &Arc<Self>,
        name: &str,
        cold: bool,
        allow_secrets_in_snapshot: bool,
    ) -> DResult<WorkspaceInfo> {
        let w = self.resolve_workspace(name)?;
        let row = self
            .store
            .get_vm(&w.vm_id)?
            .ok_or_else(|| DaemonError::internal("workspace VM missing"))?;
        if !row.info.state.is_active() {
            return self.workspace_info_from(&w);
        }
        if row.info.state == VmState::Paused {
            self.resume_vm(&row.info.id).await?;
        }
        let _act = self.activity_guard(&row.info.id);
        if row.info.cpus > MAX_SNAPSHOT_VCPUS {
            return Err(DaemonError::conflict(format!(
                "workspace {name} has {} vCPUs; stop/fork snapshots support at most {MAX_SNAPSHOT_VCPUS}",
                row.info.cpus
            ))
            .with_hint(format!(
                "use a workspace with at most {MAX_SNAPSHOT_VCPUS} vCPUs (or a plain VM)",
            )));
        }
        if cold {
            // A cold resume boots the filesystem from what actually reached the
            // disk. Flush the guest's page cache/journal first, or files created
            // just before the stop can be missing after the cold boot.
            let uds = self.cfg.run_dir.join(&row.info.id).join("vsock.sock");
            let _ = tokio::task::spawn_blocking(move || {
                crate::workspace::guest_run(&uds, vec!["sync".into()], None, None)
            })
            .await;
        }
        let old_state = w.state_snapshot.clone();
        let prefix = if cold { "ws-cold" } else { "ws-state" };
        let snap_name = self.unique_internal_snapshot_name(&row.info.id, prefix);
        let snap = self
            .snapshot_vm_with_options(
                &row.info.id,
                Some(snap_name.clone()),
                BTreeMap::new(),
                allow_secrets_in_snapshot,
            )
            .await?;
        // Stop the VMM (plain VM stop, bypassing the workspace guard).
        self.stop_vm_impl(&row.info.id).await?;
        let mut row = self
            .store
            .get_vm(&row.info.id)?
            .ok_or_else(|| DaemonError::internal("workspace VM missing"))?;
        if cold {
            let snap_disk = Path::new(&snap.path).join("disk.img");
            let disk = Path::new(&row.info.vm_dir).join("disk.img");
            if snap_disk.exists() {
                let _ = std::fs::remove_file(&disk);
                crate::fsutil::clone_private_file(&snap_disk, &disk).map_err(|e| {
                    DaemonError::internal(format!("could not keep workspace disk: {e}"))
                })?;
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o600));
            }
            self.store.delete_snapshot(&snap.id)?;
            let _ = std::fs::remove_dir_all(&snap.path);
            row.info.parent = None;
            row.info.rootfs = disk.display().to_string();
        } else {
            row.info.parent = Some(snap.id.clone());
        }
        self.store.update_vm(&row)?;
        if let Some(old) = old_state.clone()
            && old != snap_name
        {
            self.delete_snapshot_named(&row.info.id, &old);
        }
        let mut w = self.resolve_workspace(name)?;
        w.state_snapshot = if cold { None } else { Some(snap_name.clone()) };
        self.store.update_workspace(&w)?;
        if let Ok(Some(vm)) = self.store.get_vm(&row.info.id) {
            self.emit(
                "workspace.stopped",
                Some(&vm.info),
                Some(vm.info.state),
                Some(if cold {
                    "cold (disk kept, memory dropped)".to_string()
                } else {
                    format!("warm (snapshot {snap_name})")
                }),
            );
        }
        self.workspace_touch(name);
        self.workspace_info_from(&w)
    }

    pub async fn remove_workspace(self: &Arc<Self>, name: &str, force: bool) -> DResult<()> {
        let w = self.resolve_workspace(name)?;
        let snaps: Vec<String> = self
            .store
            .list_snapshots(Some(&w.vm_id))?
            .into_iter()
            .map(|s| s.id)
            .collect();
        let forks: Vec<VmInfo> = self
            .store
            .list_vms()?
            .into_iter()
            .filter(|r| {
                r.info
                    .parent
                    .as_ref()
                    .is_some_and(|p| snaps.iter().any(|s| s == p))
            })
            .map(|r| r.info)
            .collect();
        if !forks.is_empty() && !force {
            let names: Vec<&str> = forks.iter().take(3).map(|v| v.name.as_str()).collect();
            return Err(DaemonError::conflict(format!(
                "workspace {name} has {} fork{} ({}{})",
                forks.len(),
                if forks.len() == 1 { "" } else { "s" },
                names.join(", "),
                if forks.len() > 3 { ", …" } else { "" }
            ))
            .with_hint("remove the forks first, or use --force (running forks keep running but cannot restart)"));
        }
        if self.store.get_vm(&w.vm_id)?.is_some() {
            self.remove_vm(&w.vm_id, true).await?;
        } else {
            self.store.delete_workspace(name)?;
            crate::workspace::remove_secrets(&self.cfg, name);
            self.vm_activity.lock().unwrap().remove(&w.vm_id);
            self.emit(
                "workspace.removed",
                None,
                None,
                Some(format!("workspace {name} removed")),
            );
        }
        Ok(())
    }

    pub async fn fork_workspace(
        self: &Arc<Self>,
        name: &str,
        req: WorkspaceForkRequest,
    ) -> DResult<ForkResponse> {
        let w = self.resolve_workspace(name)?;
        let count = req.count.unwrap_or(1).clamp(1, 32);
        let per_clone_ports = self.expand_fork_ports(&req.ports, count)?;
        self.validate_ports_up_front(&per_clone_ports)?;
        let row = self
            .store
            .get_vm(&w.vm_id)?
            .ok_or_else(|| DaemonError::internal("workspace VM missing"))?;
        match row.info.state {
            VmState::Running => {}
            VmState::Paused => {
                self.resume_vm(&row.info.id).await?;
            }
            _ => {
                self.start_workspace(name).await?;
            }
        }
        let row = self
            .store
            .get_vm(&w.vm_id)?
            .ok_or_else(|| DaemonError::internal("workspace VM missing"))?;
        let _act = self.activity_guard(&row.info.id);
        if row.info.cpus > MAX_SNAPSHOT_VCPUS {
            return Err(DaemonError::conflict(format!(
                "workspace {name} has {} vCPUs; forks support at most {MAX_SNAPSHOT_VCPUS}",
                row.info.cpus
            ))
            .with_hint(format!(
                "use a workspace with at most {MAX_SNAPSHOT_VCPUS} vCPUs (or a plain VM)",
            )));
        }
        let snap_name = self.unique_internal_snapshot_name(&row.info.id, "ws-fork");
        let keep_secrets = req.keep_secrets;
        let allow_secrets_in_snapshot = req.allow_secrets_in_snapshot;
        let snap = self
            .snapshot_vm_with_options(
                &row.info.id,
                Some(snap_name),
                BTreeMap::new(),
                allow_secrets_in_snapshot,
            )
            .await?;
        let fork_req = ForkRequest {
            count: Some(count),
            disk_gib: None,
            name: req.name,
            name_prefix: req.name_prefix,
            labels: BTreeMap::new(),
            cpus: None,
            mem_mib: None,
            start: req.start,
            allow_shared_writes: if req.allow_shared_writes {
                Some(true)
            } else {
                None
            },
            idle_secs: req.idle_secs,
            on_fork: req.on_fork,
            env: req.env,
            network: req.network,
            aliases: req.aliases,
            ports: req.ports,
        };
        let result = self
            .fork_snapshot_with_secrets(&snap.id, fork_req, keep_secrets)
            .await;
        self.workspace_touch(name);
        match &result {
            Ok(resp) => {
                self.emit_snapshot(
                    "workspace.forked",
                    Some(&row.info),
                    Some(row.info.state),
                    Some(format!(
                        "forked {} clone{} from workspace {name} (secrets {})",
                        resp.vms.len(),
                        if resp.vms.len() == 1 { "" } else { "s" },
                        if keep_secrets { "kept" } else { "cleared" }
                    )),
                    Some(&snap.name),
                );
            }
            Err(_) => {
                // No clones were left behind; drop the throwaway snapshot too.
                self.delete_snapshot_named(&row.info.id, &snap.name);
            }
        }
        result
    }

    /// Delete a workspace-fork snapshot once no VM references it as parent.
    fn gc_orphan_fork_snapshot(&self, snapshot_id: Option<&str>) -> DResult<()> {
        let Some(pid) = snapshot_id else {
            return Ok(());
        };
        let Some(snap) = self.store.get_snapshot(pid)? else {
            return Ok(());
        };
        if !snap.name.starts_with("ws-fork-") {
            return Ok(());
        }
        let still = self
            .store
            .list_vms()?
            .iter()
            .any(|v| v.info.parent.as_deref() == Some(pid));
        if !still {
            self.store.delete_snapshot(&snap.id)?;
            let _ = std::fs::remove_dir_all(&snap.path);
        }
        Ok(())
    }

    /// GC internal `ws-fork-*` snapshots with no dependent forks.
    /// Returns (pruned names, allocated bytes freed).
    fn gc_ws_fork_snapshots(&self, dry_run: bool) -> DResult<(Vec<String>, u64)> {
        let vms = self.store.list_vms()?;
        let mut pruned = Vec::new();
        let mut freed = 0u64;
        for snap in self.store.list_snapshots(None)? {
            if !snap.name.starts_with("ws-fork-") {
                continue;
            }
            if vms
                .iter()
                .any(|v| v.info.parent.as_deref() == Some(snap.id.as_str()))
            {
                continue;
            }
            pruned.push(format!("{}/{}", snap.vm_name, snap.name));
            if !dry_run {
                freed += crate::fsutil::dir_allocated(Path::new(&snap.path));
                self.store.delete_snapshot(&snap.id)?;
                let _ = std::fs::remove_dir_all(&snap.path);
            }
        }
        Ok((pruned, freed))
    }

    pub fn workspace_secret_names(&self, name: &str) -> DResult<WorkspaceSecretsResponse> {
        let w = self.resolve_workspace(name)?;
        Ok(WorkspaceSecretsResponse {
            names: w.secret_names,
        })
    }

    /// Live-update secrets: persist 0600 first, then push the full set to a
    /// running (or paused, transparently resumed) workspace agent.
    pub async fn workspace_update_secrets(
        self: &Arc<Self>,
        name: &str,
        req: WorkspaceSecretsUpdate,
    ) -> DResult<WorkspaceSecretsResponse> {
        let mut w = self.resolve_workspace(name)?;
        let _act = self.activity_guard(&w.vm_id);
        for k in req.set.keys().chain(req.unset.iter()) {
            if !crate::workspace::valid_secret_name(k) {
                return Err(DaemonError::bad_request(format!(
                    "invalid secret name {k:?}: use letters, digits and '_' (not starting with a digit)"
                )));
            }
        }
        let mut map = crate::workspace::read_secrets(&self.cfg, name);
        for k in &req.unset {
            map.remove(k);
        }
        for (k, v) in &req.set {
            map.insert(k.clone(), v.clone());
        }
        crate::workspace::write_secrets(&self.cfg, name, &map)?;
        let mut names: Vec<String> = map.keys().cloned().collect();
        names.sort();
        w.secret_names = names.clone();
        self.store.update_workspace(&w)?;
        if let Some(row) = self.store.get_vm(&w.vm_id)? {
            if row.info.state == VmState::Paused {
                self.resume_vm(&row.info.id).await?;
            }
            let row = self.store.get_vm(&w.vm_id)?.unwrap_or(row);
            if row.info.state == VmState::Running {
                self.set_agent_secrets(&row, map.clone()).await?;
            }
        }
        self.workspace_touch(name);
        Ok(WorkspaceSecretsResponse { names })
    }

    /// GC orphan `ws-fork-*` snapshots and stale secret dirs, and report disk
    /// allocated per workspace.
    pub async fn gc_workspaces(&self) -> DResult<WorkspaceGcResponse> {
        let (mut pruned, mut freed) = self.gc_ws_fork_snapshots(false)?;
        let rows = self.store.list_workspaces()?;
        let known: HashSet<String> = rows.iter().map(|w| w.name.clone()).collect();
        let ws_root = self.cfg.data_dir.join("workspaces");
        if let Ok(entries) = std::fs::read_dir(&ws_root) {
            for e in entries.flatten() {
                if !e.path().is_dir() {
                    continue;
                }
                let n = e.file_name().to_string_lossy().to_string();
                if !known.contains(&n) {
                    freed += crate::fsutil::dir_allocated(&e.path());
                    let _ = std::fs::remove_dir_all(e.path());
                    pruned.push(format!("secrets/{n}"));
                }
            }
        }
        let mut workspaces = Vec::new();
        for w in &rows {
            workspaces.push(WorkspaceUsage {
                name: w.name.clone(),
                disk_bytes: self.workspace_disk_bytes(w),
                snapshots: self.store.list_snapshots(Some(&w.vm_id))?.len(),
            });
        }
        Ok(WorkspaceGcResponse {
            freed_bytes: freed,
            pruned,
            workspaces,
        })
    }

    fn mount_covering_workdir(&self, row: &VmRow, workdir: &str) -> Option<flint_api::Volume> {
        row.info
            .volumes
            .iter()
            .find(|v| {
                let g = v.guest.trim_end_matches('/');
                g.is_empty()
                    || workdir == g
                    || workdir
                        .strip_prefix(g)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .cloned()
    }

    fn workspace_git_meta(&self, row: &VmRow) -> (Option<String>, Option<String>, String) {
        let mut host_repo = row.info.labels.get("flint.host_repo").cloned();
        let mut base = row.info.labels.get("flint.base_commit").cloned();
        let mut workdir = row
            .info
            .labels
            .get("flint.workdir")
            .cloned()
            .unwrap_or_else(|| "/work".into());
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&row.info.id) {
            if host_repo.is_none() {
                host_repo = w.host_repo.clone();
            }
            if base.is_none() {
                base = w.base_commit.clone();
            }
            if !w.workdir.is_empty() {
                workdir = w.workdir.clone();
            }
        }
        (host_repo, base, workdir)
    }

    async fn wake_for_repo_op(self: &Arc<Self>, key: &str) -> DResult<VmRow> {
        let row = self.resolve_vm(key)?;
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&row.info.id) {
            match row.info.state {
                VmState::Running => self.workspace_touch(&w.name),
                VmState::Paused => {
                    self.resume_vm(&row.info.id).await?;
                    self.workspace_touch(&w.name);
                }
                _ => {
                    self.start_workspace(&w.name).await?;
                }
            }
        } else {
            match row.info.state {
                VmState::Running => {}
                VmState::Paused => {
                    self.resume_vm(&row.info.id).await?;
                }
                _ => {}
            }
        }
        let row = self.store.get_vm(&row.info.id)?.ok_or_else(|| {
            DaemonError::not_found(format!("VM {key} disappeared"), "run `flintvm ls`")
        })?;
        if row.info.state != VmState::Running {
            return Err(DaemonError::conflict(format!(
                "VM {} is {}, not running",
                row.info.name, row.info.state
            ))
            .with_hint(format!("start it first: `flintvm start {}`", row.info.name)));
        }
        self.vm_touch(&row.info.id);
        Ok(row)
    }

    pub async fn workspace_diff(self: &Arc<Self>, key: &str) -> DResult<WorkspaceDiffResponse> {
        let row = self.wake_for_repo_op(key).await?;
        let _act = self.activity_guard(&row.info.id);
        let (host_repo, base, workdir) = self.workspace_git_meta(&row);
        let _ = host_repo;
        let base = base.ok_or_else(|| {
            if let Some(v) = self.mount_covering_workdir(&row, &workdir) {
                DaemonError::bad_request(format!(
                    "VM {}'s {} is a live host mount from {}; diff it in the host repo",
                    row.info.name, workdir, v.host
                ))
                .with_hint("use `git -C <host dir> diff`; `--repo` clone mode has a base commit for workspace diff/pull")
            } else {
                DaemonError::bad_request(format!(
                    "VM {} has no git repo / base commit",
                    row.info.name
                ))
                .with_hint("create the workspace with `--repo PATH|URL`")
            }
        })?;
        let uds = self.cfg.run_dir.join(&row.info.id).join("vsock.sock");
        let base2 = base.clone();
        let workdir2 = workdir.clone();
        let diff = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let check = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "rev-parse".into(),
                    "--is-inside-work-tree".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !check.success() {
                return Err(format!(
                    "{} is not a git checkout in the guest: {}",
                    workdir2,
                    String::from_utf8_lossy(&check.stderr).trim()
                ));
            }
            let _ = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "add".into(),
                    "-N".into(),
                    "--".into(),
                    ".".into(),
                ],
                None,
                None,
            );
            let r = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "diff".into(),
                    "--no-color".into(),
                    base2,
                    "--".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !r.success() {
                return Err(format!(
                    "git diff failed: {}",
                    String::from_utf8_lossy(&r.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&r.stdout).to_string())
        })
        .await
        .map_err(|e| DaemonError::internal(format!("diff task: {e}")))?
        .map_err(DaemonError::internal)?;
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&row.info.id) {
            self.workspace_touch(&w.name);
        }
        Ok(WorkspaceDiffResponse {
            diff,
            base_commit: Some(base),
        })
    }

    pub async fn workspace_pull(
        self: &Arc<Self>,
        key: &str,
        req: WorkspacePullRequest,
    ) -> DResult<WorkspacePullResponse> {
        let row = self.wake_for_repo_op(key).await?;
        let _act = self.activity_guard(&row.info.id);
        let (host_repo_opt, base, workdir) = self.workspace_git_meta(&row);
        if let Some(v) = self.mount_covering_workdir(&row, &workdir) {
            return Err(DaemonError::conflict(format!(
                "VM {}'s {} is a live host mount from {}; there is nothing to pull — the host directory is the source of truth",
                row.info.name, workdir, v.host
            ))
            .with_hint("edit/commit directly in that host directory, or use `--repo` clone mode when you want to pull a branch back"));
        }
        let host_repo = host_repo_opt.ok_or_else(|| {
            DaemonError::bad_request(format!(
                "VM {} has no host git repo to pull into",
                row.info.name
            ))
            .with_hint("for a URL workspace, create it from inside a host git repo or pass host_repo in the API request")
        })?;
        let host_path = PathBuf::from(&host_repo);
        if !crate::workspace::git_is_repo(&host_path) {
            return Err(DaemonError::bad_request(format!(
                "host repo {} is not a git repository",
                host_path.display()
            )));
        }
        let branch = req
            .branch
            .unwrap_or_else(|| format!("flint/{}", row.info.name));
        let check = std::process::Command::new("git")
            .args(["check-ref-format", "--branch", &branch])
            .output();
        if !matches!(check, Ok(o) if o.status.success()) || branch.starts_with('-') {
            return Err(
                DaemonError::bad_request(format!("invalid branch name {branch:?}"))
                    .with_hint("use a valid git branch name, e.g. --branch result-1"),
            );
        }
        if crate::workspace::branch_exists(&host_path, &branch) {
            return Err(DaemonError::conflict(format!(
                "branch {branch:?} already exists in {}",
                host_path.display()
            ))
            .with_hint("pick another name with --branch, or delete the old branch first"));
        }
        let uds = self.cfg.run_dir.join(&row.info.id).join("vsock.sock");
        let workdir2 = workdir.clone();
        let host_path2 = host_path.clone();
        let branch2 = branch.clone();
        let temp_bundle = std::env::temp_dir().join(format!(
            "flint-pull-{}-{}.bundle",
            std::process::id(),
            now_ms()
        ));
        let temp2 = temp_bundle.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let status = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "status".into(),
                    "--porcelain".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "git status failed: {}",
                    String::from_utf8_lossy(&status.stderr).trim()
                ));
            }
            if !status.stdout.is_empty() {
                for argv in [
                    vec!["add".into(), "-A".into()],
                    vec![
                        "-c".into(),
                        "user.name=flint".into(),
                        "-c".into(),
                        "user.email=flint@localhost".into(),
                        "commit".into(),
                        "-q".into(),
                        "-m".into(),
                        "flintvm workspace snapshot".into(),
                    ],
                ] {
                    let mut full = vec!["git".into(), "-C".into(), workdir2.clone()];
                    full.extend(argv);
                    let r = crate::workspace::guest_run(&uds, full, None, None)
                        .map_err(|e| format!("guest agent: {e}"))?;
                    if !r.success() {
                        return Err(format!(
                            "guest git commit failed: {}",
                            String::from_utf8_lossy(&r.stderr).trim()
                        ));
                    }
                }
            }
            let head = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "rev-parse".into(),
                    "--verify".into(),
                    "HEAD".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !head.success() {
                return Err(format!(
                    "guest has no commits: {}",
                    String::from_utf8_lossy(&head.stderr).trim()
                ));
            }
            let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
            if base.as_deref() == Some(head_sha.as_str()) {
                return Err("no changes to pull".into());
            }
            let bundle_guest = format!("/tmp/flint-pull-{}.bundle", flint_api::now_ms());
            let b = crate::workspace::guest_run(
                &uds,
                vec![
                    "git".into(),
                    "-C".into(),
                    workdir2.clone(),
                    "bundle".into(),
                    "create".into(),
                    bundle_guest.clone(),
                    "HEAD".into(),
                ],
                None,
                None,
            )
            .map_err(|e| format!("guest agent: {e}"))?;
            if !b.success() {
                return Err(format!(
                    "git bundle failed: {}",
                    String::from_utf8_lossy(&b.stderr).trim()
                ));
            }
            let data = crate::workspace::guest_read(&uds, &bundle_guest)
                .map_err(|e| format!("read guest bundle: {e}"))?;
            let _ = crate::workspace::guest_run(
                &uds,
                vec!["rm".into(), "-f".into(), bundle_guest],
                None,
                None,
            );
            std::fs::write(&temp2, &data).map_err(|e| format!("write host bundle: {e}"))?;
            let fetch = std::process::Command::new("git")
                .arg("-C")
                .arg(&host_path2)
                .args(["fetch", "--quiet"])
                .arg(&temp2)
                .arg(format!("HEAD:refs/heads/{branch2}"))
                .output()
                .map_err(|e| format!("git fetch: {e}"))?;
            let _ = std::fs::remove_file(&temp2);
            if !fetch.status.success() {
                return Err(format!(
                    "git fetch into host repo failed: {}",
                    String::from_utf8_lossy(&fetch.stderr).trim()
                ));
            }
            let commit = crate::workspace::run_git(
                &host_path2,
                &["rev-parse", &format!("refs/heads/{branch2}")],
            )?;
            Ok(commit)
        })
        .await
        .map_err(|e| DaemonError::internal(format!("pull task: {e}")))?;
        let _ = std::fs::remove_file(&temp_bundle);
        let commit = res.map_err(|e| {
            if e == "no changes to pull" {
                DaemonError::conflict(format!("no changes to pull from {}", row.info.name))
                    .with_hint("make a change in the workspace before pulling")
            } else {
                DaemonError::internal(e)
            }
        })?;
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&row.info.id) {
            self.workspace_touch(&w.name);
        }
        Ok(WorkspacePullResponse {
            branch,
            commit,
            host_repo,
        })
    }

    /// Explicit per-VM idle timeout, with a legacy workspace-row fallback.
    /// `None` means "use the daemon default".
    fn configured_idle_secs(&self, vm: &VmInfo) -> Option<u64> {
        if let Some(secs) = vm.idle_secs {
            return Some(secs);
        }
        if let Ok(Some(w)) = self.store.get_workspace_by_vm(&vm.id) {
            return w.idle_secs;
        }
        None
    }

    /// Effective idle timeout for a VM in seconds (0 = never): configured
    /// per-VM value, else the daemon default.
    fn effective_idle_secs(&self, vm: &VmInfo) -> u64 {
        self.configured_idle_secs(vm)
            .unwrap_or(self.cfg.idle_pause_secs)
    }

    /// Background tick: pause any running VM that has been idle past its
    /// timeout. Idle means no explicit guest use (exec/shell/connect/files/
    /// console/port connections/workspace ops), no meaningful guest CPU, and no
    /// guest network traffic. Busy/attached operations are never paused.
    pub async fn idle_tick(self: &Arc<Self>) {
        let rows = match self.store.list_vms() {
            Ok(r) => r,
            Err(_) => return,
        };
        if rows.is_empty() {
            return;
        }
        let now = now_ms();
        for row in rows {
            let vm = row.info.clone();
            if vm.state != VmState::Running {
                continue;
            }
            let secs = self.effective_idle_secs(&vm);
            if secs == 0 {
                continue;
            }
            let busy = {
                let g = self.vm_activity.lock().unwrap();
                g.get(&vm.id).map(|a| a.busy).unwrap_or(0)
            };
            if busy > 0 {
                continue;
            }
            let pid = vm.pid.unwrap_or(0);
            let spec = self.spec_for(&row).ok();
            let cpu = spec.as_ref().and_then(|s| self.backend.cpu_time_ms(s, pid));
            let net = match &spec {
                Some(s) => self.backend.net_activity(s).await,
                None => None,
            };
            let mut active = false;
            let last = {
                let mut g = self.vm_activity.lock().unwrap();
                let e = g.entry(vm.id.clone()).or_default();
                if e.last_ms == 0 {
                    e.last_ms = vm.started_at_ms.unwrap_or(now);
                }
                if let Some(cpu_ms) = cpu {
                    if let Some(prev) = e.cpu_ms {
                        let wall = now.saturating_sub(e.cpu_sample_ms);
                        let delta = cpu_ms.saturating_sub(prev);
                        if wall > 0
                            && delta.saturating_mul(100)
                                >= (wall as u64).saturating_mul(IDLE_CPU_BUSY_PERCENT)
                        {
                            active = true;
                        }
                    }
                    e.cpu_ms = Some(cpu_ms);
                    e.cpu_sample_ms = now;
                }
                if let Some(n) = net {
                    if let (Some(prx), Some(ptx)) = (e.net_rx, e.net_tx) {
                        let growth = n
                            .rx_bytes
                            .saturating_sub(prx)
                            .saturating_add(n.tx_bytes.saturating_sub(ptx));
                        if growth > 0 || n.open_conns > 0 || n.open_flows > 0 {
                            active = true;
                        }
                    } else if n.open_conns > 0 || n.open_flows > 0 {
                        active = true;
                    }
                    e.net_rx = Some(n.rx_bytes);
                    e.net_tx = Some(n.tx_bytes);
                }
                if active {
                    e.last_ms = now;
                }
                e.last_ms
            };
            if active {
                continue;
            }
            if now.saturating_sub(last) >= (secs as i64).saturating_mul(1000) {
                match self.pause_vm_with_reason(&vm.id, Some("idle")).await {
                    Ok(_) => tracing::info!(
                        vm = %vm.name,
                        idle_secs = secs,
                        "auto-paused idle VM"
                    ),
                    Err(e) => tracing::debug!(
                        vm = %vm.name,
                        "idle pause skipped: {}",
                        e.body.error
                    ),
                }
            }
        }
    }
}

/// Largest disk a VM may ask for (GiB).
pub const MAX_DISK_GIB: u64 = 4096;

fn gib_text(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// Extend a VM's cloned disk to `gib` (sparse; the agent grows the ext4).
fn grow_disk(disk: &Path, gib: u64, image: &str) -> DResult<()> {
    let want = gib << 30;
    let have = std::fs::metadata(disk)?.len();
    check_disk_size(gib, have, image)?;
    if want > have {
        std::fs::OpenOptions::new()
            .write(true)
            .open(disk)
            .and_then(|f| f.set_len(want))
            .map_err(|e| DaemonError::internal(format!("growing {}: {e}", disk.display())))?;
    }
    Ok(())
}

/// `gib` must be in range and at least the image disk's `have` bytes.
fn check_disk_size(gib: u64, have: u64, image: &str) -> DResult<()> {
    if gib == 0 || gib > MAX_DISK_GIB {
        return Err(DaemonError::bad_request(format!(
            "a disk size must be 1-{MAX_DISK_GIB} GiB"
        )));
    }
    if gib << 30 < have {
        return Err(DaemonError::bad_request(format!(
            "image {image}'s disk is {}; a VM's disk can grow but never shrink",
            gib_text(have)
        ))
        .with_hint(format!(
            "ask for at least {} GiB, or leave the size out",
            have.div_ceil(1 << 30)
        )));
    }
    Ok(())
}

/// Clones keep their snapshot's disk: a memory snapshot can't see a new size.
fn check_fork_disk(snap: &SnapshotInfo, want: Option<u64>) -> DResult<()> {
    match want {
        Some(gib) if Some(gib) != snap.disk_gib => Err(DaemonError::bad_request(format!(
            "clones keep their snapshot's disk ({}); {gib} GiB would need a new VM",
            snap.disk_gib
                .map(|g| format!("{g} GiB"))
                .unwrap_or_else(|| "the image's size".into())
        ))
        .with_hint("create a VM from the image with the size you want, or leave the size out")),
        _ => Ok(()),
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn disks_grow_sparsely_and_never_shrink() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk.img");
        std::fs::write(&disk, vec![1u8; 4096]).unwrap();
        // A 2.1 GiB image disk (sparse): 2 GiB would shrink it.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len((2 << 30) + (100 << 20))
            .unwrap();
        let err = super::grow_disk(&disk, 2, "wide").unwrap_err();
        assert!(
            err.body.error.contains("can grow but never shrink"),
            "{}",
            err.body.error
        );
        assert!(err.body.hint.unwrap().contains("at least 3 GiB"));
        super::grow_disk(&disk, 3, "wide").unwrap();
        assert_eq!(std::fs::metadata(&disk).unwrap().len(), 3 << 30);
        use std::os::unix::fs::MetadataExt;
        assert!(
            std::fs::metadata(&disk).unwrap().blocks() * 512 < 16 << 20,
            "sparse"
        );
        assert!(super::check_disk_size(0, 1, "x").is_err());
        assert!(super::check_disk_size(super::MAX_DISK_GIB + 1, 1, "x").is_err());
        assert!(
            super::check_disk_size(3, 3 << 30, "x").is_ok(),
            "equal is fine"
        );
    }

    use super::*;

    #[test]
    fn normalize_net_accepts_policy_specs() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        for ok in [
            "full",
            "user",
            "none",
            "dev",
            "llm",
            "allow:github.com",
            "allow:10.0.2.2/32,port:443",
            "dev,host:11435",
            "none,host:11435,host:8080",
            r#"{"mode":"full","allow_lan":true}"#,
            "@/tmp/p.json",
        ] {
            assert_eq!(
                d.normalize_net(Some(ok.into())).unwrap().as_deref(),
                Some(ok),
                "{ok}"
            );
        }
        for bad in ["bogus", "allow:", "allow", "user2", "{nope}"] {
            assert!(
                d.normalize_net(Some(bad.into())).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    fn config(dir: &Path) -> Config {
        let assets = dir.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("vmlinux"), b"fake-kernel").unwrap();
        std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
        let mut cfg = Config::resolve(true, Some(dir.to_path_buf()));
        cfg.socket = dir.join("flintvmd.sock");
        cfg.fake_boot_ms = 1;
        // Allow the source and four fake clones even on small CI hosts.
        cfg.budget_mib = 4096;
        cfg.kernel = Some(assets.join("vmlinux"));
        cfg.rootfs = Some(assets.join("alpine.ext4"));
        cfg.boot_timeout = Duration::from_secs(5);
        cfg.net = "none".into();
        cfg
    }

    fn daemon(dir: &Path) -> Arc<Daemon> {
        Daemon::new(config(dir)).unwrap()
    }

    #[test]
    fn mount_capability_is_required_and_actionable() {
        assert!(
            Daemon::check_agent_mount_support(&["virtiofs-mounts".to_string()], "agent").is_ok()
        );
        let err = Daemon::check_agent_mount_support(&[], "old-image").unwrap_err();
        assert!(
            err.body.error.contains("does not support virtio-fs mounts"),
            "{}",
            err.body.error
        );
        let hint = err.body.hint.unwrap_or_default();
        assert!(hint.contains("flintvm pull old-image --refresh"), "{hint}");
        assert!(hint.contains("re-import"), "{hint}");
    }

    #[tokio::test]
    async fn missing_host_share_fails_start_with_a_friendly_error() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let host = dir.path().join("share");
        std::fs::create_dir_all(&host).unwrap();
        d.create_workspace(WorkspaceCreateRequest {
            name: "share".into(),
            mounts: vec![WorkspaceMount {
                host: host.display().to_string(),
                guest: "/work".into(),
                read_only: false,
            }],
            ..Default::default()
        })
        .await
        .unwrap();
        d.stop_workspace("share", false).await.unwrap();
        std::fs::remove_dir_all(&host).unwrap();
        let err = d.start_workspace("share").await.unwrap_err();
        assert!(
            err.body.error.contains(&host.display().to_string()),
            "{}",
            err.body.error
        );
        assert!(
            err.body.error.contains("not available"),
            "{}",
            err.body.error
        );
        std::fs::create_dir_all(&host).unwrap();
        d.start_workspace("share").await.unwrap();
    }

    #[tokio::test]
    async fn secret_scrub_failure_refuses_snapshot_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let mut rx = d.subscribe();
        let ws = d
            .create_workspace(WorkspaceCreateRequest {
                name: "sec".into(),
                secrets: BTreeMap::from([("API_KEY".to_string(), "s3cret".to_string())]),
                ..Default::default()
            })
            .await
            .unwrap();
        crate::backend::fake::set_secret_scrub_failure(&ws.vm_id, true);

        // Refused before any snapshot file is written.
        let err = d
            .snapshot_vm("sec", Some("blocked".into()), BTreeMap::new())
            .await
            .unwrap_err();
        assert!(
            err.body.error.contains("refusing to snapshot VM sec"),
            "{}",
            err.body.error
        );
        assert!(
            err.body
                .hint
                .as_deref()
                .unwrap_or_default()
                .contains("--allow-secrets-in-snapshot")
        );
        assert!(d.store.list_snapshots(Some(&ws.vm_id)).unwrap().is_empty());

        // Warm stop snapshots too, so it must fail closed and leave the VM up.
        let err = d.stop_workspace("sec", false).await.unwrap_err();
        assert!(
            err.body.error.contains("refusing to snapshot"),
            "{}",
            err.body.error
        );
        assert_eq!(d.resolve_vm("sec").unwrap().info.state, VmState::Running);

        // Explicit override proceeds and emits a warning event.
        while rx.try_recv().is_ok() {}
        let snap = d
            .snapshot_vm_with_options("sec", Some("leaky".into()), BTreeMap::new(), true)
            .await
            .unwrap();
        assert_eq!(snap.name, "leaky");
        let mut saw_warning = false;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "snapshot.warning" {
                assert!(
                    ev.message
                        .as_deref()
                        .unwrap_or_default()
                        .contains("secrets still in the guest"),
                    "{:?}",
                    ev.message
                );
                saw_warning = true;
            }
        }
        assert!(saw_warning, "expected a snapshot.warning event");

        // The live VM still has its secret after the overridden snapshot.
        let row = d.resolve_vm("sec").unwrap();
        let out = d
            .connect_agent(&row)
            .unwrap()
            .run(
                vec!["printenv".into(), "API_KEY".into()],
                Default::default(),
            )
            .unwrap();
        assert_eq!(out.stdout, b"s3cret\n");
        crate::backend::fake::set_secret_scrub_failure(&ws.vm_id, false);
    }

    #[tokio::test]
    async fn workspace_lifecycle_events_are_on_the_bus() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let mut rx = d.subscribe();
        let ws = d
            .create_workspace(WorkspaceCreateRequest {
                name: "ev".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        d.stop_workspace("ev", false).await.unwrap();
        d.start_workspace("ev").await.unwrap();
        d.pause_vm(&ws.vm_id).await.unwrap();
        d.resume_vm(&ws.vm_id).await.unwrap();
        let fork = d
            .fork_workspace(
                "ev",
                WorkspaceForkRequest {
                    count: Some(1),
                    name: Some("ev-fork".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(fork.vms.len(), 1);
        d.remove_vm("ev-fork", true).await.unwrap();
        d.remove_workspace("ev", true).await.unwrap();
        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(ev.kind);
        }
        for want in [
            "workspace.created",
            "workspace.started",
            "workspace.stopped",
            "workspace.paused",
            "workspace.resumed",
            "workspace.forked",
            "workspace.removed",
        ] {
            assert!(
                kinds.iter().any(|k| k == want),
                "missing {want} in {kinds:?}"
            );
        }
    }

    fn force_idle(d: &Daemon, vm_id: &str) {
        let mut g = d.vm_activity.lock().unwrap();
        let e = g.entry(vm_id.to_string()).or_default();
        e.last_ms = now_ms() - 10_000;
    }

    #[tokio::test]
    async fn idle_workspaces_auto_pause_and_resume_transparently() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.idle_pause_secs = 1;
        let d = Daemon::new(cfg).unwrap();
        let ws = d
            .create_workspace(WorkspaceCreateRequest {
                name: "idle".into(),
                idle_secs: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ws.state, VmState::Running);

        // An in-flight operation keeps it awake even past the timeout.
        d.vm_activity_begin(&ws.vm_id);
        force_idle(&d, &ws.vm_id);
        d.idle_tick().await;
        assert_eq!(d.inspect_workspace("idle").unwrap().state, VmState::Running);
        d.vm_activity_end(&ws.vm_id);

        // Idle past the timeout: pause (in-memory, <1 ms in the VMM).
        force_idle(&d, &ws.vm_id);
        d.idle_tick().await;
        let paused = d.inspect_workspace("idle").unwrap();
        assert_eq!(paused.state, VmState::Paused);
        assert_eq!(paused.paused_reason.as_deref(), Some("idle"));

        // Next use resumes without the caller doing anything.
        d.ensure_awake_for_use("idle").await.unwrap();
        let resumed = d.inspect_workspace("idle").unwrap();
        assert_eq!(resumed.state, VmState::Running);
        assert_eq!(resumed.paused_reason, None);
        assert_eq!(
            d.store.get_vm(&ws.vm_id).unwrap().unwrap().info.state,
            VmState::Running
        );
    }

    #[tokio::test]
    async fn idle_plain_vm_pauses_with_events_and_fork_inherits_or_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.idle_pause_secs = 0; // plain VM default is off unless configured
        let d = Daemon::new(cfg).unwrap();
        let mut rx = d.subscribe();

        // Default (None + daemon default 0): never auto-pauses.
        let default_vm = d
            .create_vm(CreateVmRequest {
                name: Some("never".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        force_idle(&d, &default_vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("never").unwrap().info.state, VmState::Running);

        let vm = d
            .create_vm(CreateVmRequest {
                name: Some("plain".into()),
                idle_secs: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(vm.idle_secs, Some(1));
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        let paused = d.resolve_vm("plain").unwrap().info;
        assert_eq!(paused.state, VmState::Paused);
        assert_eq!(paused.paused_reason.as_deref(), Some("idle"));
        let mut saw_idle_event = false;
        while let Ok(ev) = rx.try_recv() {
            if ev.kind == "vm.state" && ev.state == Some(VmState::Paused) {
                assert_eq!(ev.message.as_deref(), Some("paused (idle)"));
                saw_idle_event = true;
            }
        }
        assert!(saw_idle_event, "expected vm.state paused (idle) event");

        // exec-like use resumes transparently and clears the reason.
        d.ensure_awake_for_use("plain").await.unwrap();
        assert_eq!(d.resolve_vm("plain").unwrap().info.state, VmState::Running);
        assert_eq!(d.resolve_vm("plain").unwrap().info.paused_reason, None);

        // Snapshot carries the idle timeout; forks inherit it unless overridden.
        let snap = d
            .snapshot_vm("plain", Some("base".into()), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(snap.idle_secs, Some(1));
        let inherited = d
            .fork_snapshot(
                "base",
                ForkRequest {
                    name: Some("inherited".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .vms;
        assert_eq!(inherited[0].idle_secs, Some(1));
        let overridden = d
            .fork_snapshot(
                "base",
                ForkRequest {
                    name: Some("override".into()),
                    idle_secs: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .vms;
        assert_eq!(overridden[0].idle_secs, Some(0));
        force_idle(&d, &overridden[0].id);
        d.idle_tick().await;
        assert_eq!(
            d.resolve_vm("override").unwrap().info.state,
            VmState::Running
        );

        // Some(0) opts out even when the daemon default is enabled.
        let mut cfg2 = config(dir.path());
        cfg2.idle_pause_secs = 1;
        let d2 = Daemon::new(cfg2).unwrap();
        let off = d2
            .create_vm(CreateVmRequest {
                name: Some("off".into()),
                idle_secs: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        force_idle(&d2, &off.id);
        d2.idle_tick().await;
        assert_eq!(d2.resolve_vm("off").unwrap().info.state, VmState::Running);
    }

    #[tokio::test]
    async fn idle_activity_cpu_and_network_prevent_pause() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.idle_pause_secs = 0;
        let d = Daemon::new(cfg).unwrap();
        let vm = d
            .create_vm(CreateVmRequest {
                name: Some("busy".into()),
                idle_secs: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();

        // In-flight operation (exec/shell/console/forward) keeps it running.
        d.vm_activity_begin(&vm.id);
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("busy").unwrap().info.state, VmState::Running);
        d.vm_activity_end(&vm.id);

        // Guest CPU above the threshold keeps it running.
        d.vm_activity_reset(&vm.id);
        d.idle_tick().await; // sample baseline
        crate::backend::fake::set_fake_cpu_busy(&vm.id, true);
        tokio::time::sleep(Duration::from_millis(30)).await;
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("busy").unwrap().info.state, VmState::Running);
        crate::backend::fake::set_fake_cpu_busy(&vm.id, false);

        // Network traffic / an open guest connection keeps it running.
        d.vm_activity_reset(&vm.id);
        d.idle_tick().await; // sample baseline
        crate::backend::fake::set_fake_net_activity(&vm.id, 100, 200, 0);
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("busy").unwrap().info.state, VmState::Running);
        crate::backend::fake::set_fake_net_activity(&vm.id, 100, 200, 1);
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("busy").unwrap().info.state, VmState::Running);
        crate::backend::fake::clear_fake_activity(&vm.id);

        // With no activity left, the same VM pauses.
        force_idle(&d, &vm.id);
        d.idle_tick().await;
        assert_eq!(d.resolve_vm("busy").unwrap().info.state, VmState::Paused);
    }

    #[tokio::test]
    async fn idle_pause_preserves_fork_memory_and_secrets_without_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let ws = d
            .create_workspace(WorkspaceCreateRequest {
                name: "secidle".into(),
                idle_secs: Some(1),
                secrets: BTreeMap::from([("API_KEY".to_string(), "s3cret".to_string())]),
                ..Default::default()
            })
            .await
            .unwrap();
        let fork = d
            .fork_workspace(
                "secidle",
                WorkspaceForkRequest {
                    count: Some(1),
                    name: Some("secfork".into()),
                    keep_secrets: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let clone = &fork.vms[0];
        assert_eq!(clone.idle_secs, Some(1), "workspace fork inherits idle");
        force_idle(&d, &clone.id);
        d.idle_tick().await;
        let paused = d.resolve_vm("secfork").unwrap().info;
        assert_eq!(paused.state, VmState::Paused);
        assert_eq!(paused.paused_reason.as_deref(), Some("idle"));
        // Pausing is a vCPU park, not a snapshot: no new snapshot on the fork.
        assert!(
            d.store.list_snapshots(Some(&clone.id)).unwrap().is_empty(),
            "idle pause must not create a snapshot"
        );
        // Resume and verify the secret is intact.
        d.ensure_awake_for_use("secfork").await.unwrap();
        assert_eq!(
            d.resolve_vm("secfork").unwrap().info.state,
            VmState::Running
        );
        let row = d.resolve_vm("secfork").unwrap();
        let out = d
            .connect_agent(&row)
            .unwrap()
            .run(
                vec!["printenv".into(), "API_KEY".into()],
                Default::default(),
            )
            .unwrap();
        assert_eq!(out.stdout, b"s3cret\n");
        let _ = ws;
    }

    fn free_port_block(n: u16) -> u16 {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        // 20000..32000 is below both macOS (49152+) and Linux (32768+)
        // ephemeral ranges, so outgoing connections never land on a test port.
        // Tests run in parallel: hand out disjoint blocks from one counter
        // (offset per process) and still probe, so no two tests share a port.
        const LO: usize = 20_000;
        const SPAN: usize = 12_000;
        static NEXT: AtomicUsize = AtomicUsize::new(usize::MAX);
        let _ = NEXT.compare_exchange(
            usize::MAX,
            (std::process::id() as usize * 997) % SPAN,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        for _ in 0..SPAN {
            let off = NEXT.fetch_add(n as usize + 1, Ordering::SeqCst) % SPAN;
            if off + n as usize >= SPAN {
                continue;
            }
            let base = LO + off;
            let probes: Vec<_> = (0..n)
                .map(|i| TcpListener::bind(("127.0.0.1", (base + i as usize) as u16)))
                .collect();
            if probes.iter().all(Result::is_ok) {
                drop(probes);
                return base as u16;
            }
        }
        panic!("could not find {n} free consecutive ports");
    }

    #[test]
    fn prefixed_generated_names_retry_on_collision() {
        // 1000 draws from 2500 adjective-noun pairs collide many times over;
        // every draw must still yield a fresh, prefixed, valid name.
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let name = d.unique_generated_name("rng-").unwrap();
            assert!(
                name.starts_with("rng-") && names::valid_name(&name),
                "{name}"
            );
            assert!(seen.insert(name.clone()), "duplicate {name}");
        }
        let long = "x".repeat(60);
        assert!(d.unique_generated_name(&long).is_err());
    }

    #[tokio::test]
    async fn fork_ports_expand_per_clone_and_fail_up_front() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                name: Some("web".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        d.snapshot_vm("web", Some("app-base".into()), BTreeMap::new())
            .await
            .unwrap();
        let base = free_port_block(3);
        let forks = d
            .fork_snapshot(
                "app-base",
                ForkRequest {
                    count: Some(2),
                    name_prefix: Some("clone-".into()),
                    ports: vec![PortMapping {
                        host: base,
                        guest: 3000,
                        protocol: None,
                        bind: None,
                        stride: Some(1),
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(forks.vms.len(), 2);
        assert_eq!(forks.vms[0].ports[0].host, base);
        assert_eq!(forks.vms[1].ports[0].host, base + 1);
        assert!(forks.vms.iter().all(|v| v.ports[0].guest == 3000));
        assert!(forks.vms.iter().all(|v| v.ports[0].stride.is_none()));
        assert_eq!(forks.vms[0].lineage.as_deref(), Some("snap:app-base"));
        // The listeners are actually bound on the host now.
        assert!(std::net::TcpListener::bind(("127.0.0.1", base)).is_err());

        // Fixed ports for multiple clones are rejected before any clone exists.
        let before = d.store.list_vms().unwrap().len();
        let err = d
            .fork_snapshot(
                "app-base",
                ForkRequest {
                    count: Some(2),
                    name_prefix: Some("fixed-".into()),
                    ports: vec![PortMapping {
                        host: free_port_block(1),
                        guest: 80,
                        protocol: None,
                        bind: None,
                        stride: None,
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(
            err.body.hint.as_deref().unwrap_or_default().contains("+:"),
            "{err:?}"
        );
        assert_eq!(d.store.list_vms().unwrap().len(), before);

        // A host port held by another process fails the whole fork up front.
        let held_base = free_port_block(2);
        let held = std::net::TcpListener::bind(("127.0.0.1", held_base + 1)).unwrap();
        let err = d
            .fork_snapshot(
                "app-base",
                ForkRequest {
                    count: Some(2),
                    name_prefix: Some("held-".into()),
                    ports: vec![PortMapping {
                        host: held_base,
                        guest: 80,
                        protocol: None,
                        bind: None,
                        stride: Some(1),
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        drop(held);
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(
            err.body.error.contains(&(held_base + 1).to_string()),
            "{err:?}"
        );
        assert_eq!(d.store.list_vms().unwrap().len(), before);
        let _ = vm;
    }

    #[tokio::test]
    async fn workspace_fork_ports_and_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        d.create_workspace(WorkspaceCreateRequest {
            name: "blog".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let base = free_port_block(2);
        let forks = d
            .fork_workspace(
                "blog",
                WorkspaceForkRequest {
                    count: Some(2),
                    name_prefix: Some("blog-".into()),
                    ports: vec![PortMapping {
                        host: base,
                        guest: 8000,
                        protocol: None,
                        bind: None,
                        stride: Some(1),
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(forks.vms.len(), 2);
        assert_eq!(forks.vms[0].ports[0].host, base);
        assert_eq!(forks.vms[1].ports[0].host, base + 1);
        assert!(
            forks
                .vms
                .iter()
                .all(|v| v.lineage.as_deref() == Some("ws:blog"))
        );
    }

    #[tokio::test]
    async fn live_port_add_list_remove_and_bind_address() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                name: Some("ports".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let p1 = free_port_block(1);
        let p2 = free_port_block(1);
        let info = d
            .add_vm_port(
                "ports",
                PortMapping {
                    host: p1,
                    guest: 80,
                    protocol: None,
                    bind: None,
                    stride: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(info.ports.len(), 1);
        assert_eq!(info.ports[0].host, p1);
        assert!(std::net::TcpListener::bind(("127.0.0.1", p1)).is_err());
        let listed = d.list_vm_ports("ports").unwrap();
        assert_eq!(listed.ports, info.ports);
        let dup = d
            .add_vm_port(
                "ports",
                PortMapping {
                    host: p1,
                    guest: 81,
                    protocol: None,
                    bind: None,
                    stride: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(dup.status, axum::http::StatusCode::CONFLICT);
        let info = d
            .add_vm_port(
                "ports",
                PortMapping {
                    host: p2,
                    guest: 81,
                    protocol: None,
                    bind: Some("0.0.0.0".into()),
                    stride: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(info.ports.len(), 2);
        assert_eq!(info.ports[1].bind.as_deref(), Some("0.0.0.0"));
        let info = d.remove_vm_port("ports", p1).await.unwrap();
        assert_eq!(info.ports.len(), 1);
        assert_eq!(info.ports[0].host, p2);
        // The host port is free again after removal. The forwarder's task drops
        // its listener when it is next polled, so allow it a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while let Err(e) = std::net::TcpListener::bind(("127.0.0.1", p1)) {
            assert!(
                std::time::Instant::now() < deadline,
                "port {p1} is still taken: {e}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let missing = d.remove_vm_port("ports", p1).await.unwrap_err();
        assert_eq!(missing.status, axum::http::StatusCode::NOT_FOUND);
        assert!(
            missing
                .body
                .hint
                .unwrap_or_default()
                .contains("flintvm port ls")
        );
        // Stopped VMs can queue a port for their next start.
        let stopped = d
            .create_vm(CreateVmRequest {
                name: Some("later".into()),
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        let p3 = free_port_block(1);
        let info = d
            .add_vm_port(
                "later",
                PortMapping {
                    host: p3,
                    guest: 90,
                    protocol: None,
                    bind: None,
                    stride: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(info.ports[0].host, p3);
        assert_eq!(stopped.state, VmState::Stopped);
        d.start_vm("later").await.unwrap();
        assert!(std::net::TcpListener::bind(("127.0.0.1", p3)).is_err());
        let _ = vm;
    }

    #[tokio::test]
    async fn rm_running_hint_and_missing_snapshot_hint() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        d.create_vm(CreateVmRequest {
            name: Some("web-test".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = d.remove_vm("web-test", false).await.unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(
            err.body
                .hint
                .unwrap_or_default()
                .contains("flintvm rm -f web-test"),
            "hint must name the exact command"
        );
        let err = d.delete_snapshot("missing-name", false).await.unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
        let hint = err.body.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("snapshots go with their VM"), "{hint}");
    }

    #[tokio::test]
    async fn concurrent_names_are_reserved_before_insert() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        // Two creates that pick names before either inserts must not collide.
        let a = d.unique_name(None).unwrap();
        let b = d.unique_name(None).unwrap();
        assert_ne!(a, b);
        let c = d.unique_name(Some("web".into())).unwrap();
        assert_eq!(c, "web");
        assert!(d.unique_name(Some("web".into())).is_err());
        d.release_name(&c);
        assert_eq!(d.unique_name(Some("web".into())).unwrap(), "web");
        d.release_name(&a);
        d.release_name(&b);
    }

    #[tokio::test]
    async fn vm_disk_is_a_writable_private_clone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        let disk = Path::new(&vm.rootfs);
        assert!(disk.is_file());
        let mode = std::fs::metadata(disk).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "VM disks must be writable by this user only");
        // The base image itself stays read-only.
        let base = std::fs::metadata(d.cfg.rootfs.as_ref().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(base, 0o644, "test base mode sanity");
    }

    #[tokio::test]
    async fn create_applies_image_command_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest::default())
            .await
            .expect("create");
        assert_eq!(vm.state, VmState::Running);
        assert_eq!(vm.cmd, vec!["/bin/sh"]);
        assert!(vm.env.get("PATH").unwrap().contains("/usr/bin"));
        assert_eq!(vm.workdir.as_deref(), Some("/"));
        assert_eq!(vm.net.as_deref(), Some("none"));
        assert!(vm.vmm_log.ends_with("vmm.log"));
    }

    #[tokio::test]
    async fn create_start_exec_snapshot_fork_remove() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest::default())
            .await
            .expect("create");
        assert_eq!(vm.state, VmState::Running);
        assert!(vm.boot_ms.is_some());

        let row = d.resolve_vm(&vm.name).unwrap();
        let mut client = d.connect_agent(&row).unwrap();
        let out = client
            .run(vec!["echo".into(), "hi".into()], Default::default())
            .unwrap();
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.code, Some(0));

        let snap = d
            .snapshot_vm(&vm.name, Some("base".into()), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(snap.kind, "full");
        assert_eq!(snap.cmd, vec!["/bin/sh"]);
        assert!(Path::new(&snap.path).join("manifest.json").exists());

        let forks = d
            .fork_snapshot(
                "base",
                ForkRequest {
                    count: Some(4),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .vms;
        assert_eq!(forks.len(), 4);
        assert!(forks.iter().all(|f| f.state == VmState::Running));
        assert!(
            forks
                .iter()
                .all(|f| f.parent.as_deref() == Some(snap.id.as_str()))
        );
        assert!(forks.iter().all(|f| f.ports.is_empty()));
        let fork = d.stop_vm(&forks[0].id).await.unwrap();
        let resize = UpdateVmRequest {
            mem_mib: Some(fork.mem_mib + 64),
            ..Default::default()
        };
        let err = d.update_vm(&fork.id, resize).await.unwrap_err();
        assert!(err.body.error.contains("snapshot-backed"));
        assert_eq!(d.resolve_vm(&fork.id).unwrap().info.mem_mib, fork.mem_mib);

        d.stop_vm(&vm.name).await.unwrap();
        assert_eq!(d.resolve_vm(&vm.name).unwrap().info.state, VmState::Stopped);
        d.start_vm(&vm.name).await.unwrap();
        assert_eq!(d.resolve_vm(&vm.name).unwrap().info.state, VmState::Running);

        d.remove_vm(&vm.name, true).await.unwrap();
        assert!(d.resolve_vm(&vm.name).is_err());
    }

    #[tokio::test]
    async fn admission_control_refuses_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.budget_mib = 1024;
        let d = Daemon::new(cfg).unwrap();
        d.create_vm(CreateVmRequest {
            mem_mib: Some(700),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = d
            .create_vm(CreateVmRequest {
                mem_mib: Some(700),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(err.body.error.contains("not enough VM memory"));
        assert!(err.body.hint.unwrap().contains("vm_budget"));
        assert_eq!(d.store.list_vms().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn duplicate_names_and_missing_vms() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        d.create_vm(CreateVmRequest {
            name: Some("web".into()),
            start: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = d
            .create_vm(CreateVmRequest {
                name: Some("web".into()),
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        let missing = d.resolve_vm("nope").unwrap_err();
        assert_eq!(missing.status, axum::http::StatusCode::NOT_FOUND);
    }

    #[test]
    fn parses_only_our_vmm_processes() {
        let table = "  101 /usr/local/bin/flint-vmm --store /tmp/other/vms/abc --name x\n  202 /Users/me/flint/work/cli/target/release/flintvm-vmm --store /Users/me/.flint/vms/deadbeef --name y /k /r\n  303 /usr/bin/sleep 10\n";
        let got = parse_vmm_procs(table, Path::new("/Users/me/.flint"));
        assert_eq!(got, vec![(202, "deadbeef".to_string())]);
    }

    #[tokio::test]
    async fn snapshots_refuse_more_than_four_vcpus() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                cpus: Some(4),
                ..Default::default()
            })
            .await
            .unwrap();
        // create clamps requested vCPUs to the host's core count, and small CI
        // runners have fewer cores. Force the stored value so this test exercises
        // the snapshot guard rather than the host's CPU count.
        let mut row = d.resolve_vm(&vm.name).unwrap();
        row.info.cpus = 5;
        d.store.update_vm(&row).unwrap();
        let err = d
            .snapshot_vm(&vm.name, Some("s".into()), BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(err.body.error.contains("at most 4"), "{}", err.body.error);
        assert!(!err.body.error.contains("1.0"), "{}", err.body.error);
        assert!(err.body.hint.unwrap().contains("--cpus 4"));
    }

    #[tokio::test]
    async fn snapshots_allow_four_vcpus() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                cpus: Some(4),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut row = d.resolve_vm(&vm.name).unwrap();
        row.info.cpus = 4;
        d.store.update_vm(&row).unwrap();
        let snap = d
            .snapshot_vm(&vm.name, Some("s4".into()), BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(snap.cpus, 4);
    }

    #[tokio::test]
    async fn workspaces_refuse_more_than_four_vcpus() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let err = d
            .create_workspace(WorkspaceCreateRequest {
                name: "toobig".into(),
                image: Some("base".into()),
                cpus: Some(5),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(err.body.error.contains("at most 4"), "{}", err.body.error);
        assert!(!err.body.error.contains("1.0"), "{}", err.body.error);
    }

    #[tokio::test]
    async fn port_conflicts_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let port = free_port_block(1);
        let ports = vec![PortMapping {
            host: port,
            guest: 80,
            protocol: None,
            bind: None,
            stride: None,
        }];
        d.create_vm(CreateVmRequest {
            ports: ports.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
        let err = d
            .create_vm(CreateVmRequest {
                ports,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::CONFLICT);
        assert!(
            err.body.error.contains("already forwarded"),
            "{}",
            err.body.error
        );
    }

    #[tokio::test]
    async fn fork_removal_does_not_need_the_parent_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d.create_vm(CreateVmRequest::default()).await.unwrap();
        d.snapshot_vm(&vm.name, Some("base".into()), BTreeMap::new())
            .await
            .unwrap();
        let fork = d
            .fork_snapshot(
                "base",
                ForkRequest {
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .vms
            .remove(0);
        d.delete_snapshot("base", true).await.unwrap();
        d.remove_vm(&fork.name, true).await.unwrap();
        assert!(d.resolve_vm(&fork.name).is_err());
    }

    #[tokio::test]
    async fn reconcile_marks_vanished_vms_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let vm = d
            .create_vm(CreateVmRequest {
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut row = d.resolve_vm(&vm.id).unwrap();
        row.info.state = VmState::Running;
        row.info.pid = Some(std::process::id());
        d.store.update_vm(&row).unwrap();
        d.reconcile().await.unwrap();
        assert_eq!(d.resolve_vm(&vm.id).unwrap().info.state, VmState::Stopped);
    }

    fn run_resolve(
        entry: &[&str],
        cmd: &[&str],
        req: CreateVmRequest,
    ) -> (Vec<String>, Option<ServiceSpec>) {
        let env = BTreeMap::from([("PATH".to_string(), "/bin".to_string())]);
        resolve_command_service(
            &entry.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &cmd.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &req,
            &env,
            Some("/work"),
            Some("nginx"),
            Some("SIGQUIT"),
        )
    }

    #[test]
    fn service_command_docker_semantics() {
        // Entrypoint + CMD run as the service, carrying env/cwd/user/stop signal.
        let (argv, svc) = run_resolve(
            &["docker-entrypoint.sh"],
            &["postgres"],
            CreateVmRequest::default(),
        );
        assert_eq!(argv, vec!["docker-entrypoint.sh", "postgres"]);
        let svc = svc.expect("service");
        assert_eq!(svc.argv, argv);
        assert_eq!(svc.cwd.as_deref(), Some("/work"));
        assert_eq!(svc.user.as_deref(), Some("nginx"));
        assert_eq!(svc.restart, RestartPolicy::No);
        assert_eq!(svc.stop_signal.as_deref(), Some("SIGQUIT"));
        assert_eq!(svc.env.get("PATH").map(String::as_str), Some("/bin"));

        // Trailing args replace CMD and keep ENTRYPOINT.
        let (argv, svc) = run_resolve(
            &["docker-entrypoint.sh"],
            &["postgres"],
            CreateVmRequest {
                cmd: vec!["postgres".into(), "-c".into(), "fsync=off".into()],
                restart: RestartPolicy::OnFailure,
                ..Default::default()
            },
        );
        assert_eq!(
            argv,
            vec!["docker-entrypoint.sh", "postgres", "-c", "fsync=off"]
        );
        let svc = svc.expect("service");
        assert_eq!(svc.argv, argv);
        assert_eq!(svc.restart, RestartPolicy::OnFailure);

        // --entrypoint replaces ENTRYPOINT.
        let (argv, svc) = run_resolve(
            &["docker-entrypoint.sh"],
            &["postgres"],
            CreateVmRequest {
                entrypoint: Some(vec!["/bin/sh".into()]),
                cmd: vec!["-c".into(), "echo hi".into()],
                ..Default::default()
            },
        );
        assert_eq!(argv, vec!["/bin/sh", "-c", "echo hi"]);
        assert!(svc.is_some());

        // Clearing ENTRYPOINT with an empty vec keeps the image CMD.
        let (argv, _) = run_resolve(
            &["docker-entrypoint.sh"],
            &["postgres"],
            CreateVmRequest {
                entrypoint: Some(Vec::new()),
                ..Default::default()
            },
        );
        assert_eq!(argv, vec!["postgres"]);
    }

    #[test]
    fn shell_cmd_is_not_a_service_and_no_cmd_disables_it() {
        // alpine's /bin/sh and ubuntu's bash are "no service" for -d.
        for shell in ["/bin/sh", "sh", "/bin/bash", "bash", "ash", "/usr/bin/zsh"] {
            let (_, svc) = run_resolve(&[], &[shell], CreateVmRequest::default());
            assert!(svc.is_none(), "{shell} should not be a service");
        }
        // Shell seen via ENTRYPOINT with no CMD also counts.
        let (_, svc) = run_resolve(&["/bin/sh"], &[], CreateVmRequest::default());
        assert!(svc.is_none());
        // Shell with arguments is a real command.
        let (_, svc) = run_resolve(
            &[],
            &["/bin/sh", "-c", "echo hi; sleep 10"],
            CreateVmRequest::default(),
        );
        assert!(svc.is_some());
        // Explicit overrides always run, even a shell.
        let (_, svc) = run_resolve(
            &[],
            &["/bin/sh"],
            CreateVmRequest {
                cmd: vec!["/bin/sh".into()],
                ..Default::default()
            },
        );
        assert!(svc.is_some());
        let (argv, svc) = run_resolve(
            &["docker-entrypoint.sh"],
            &["postgres"],
            CreateVmRequest {
                no_cmd: true,
                ..Default::default()
            },
        );
        assert_eq!(argv, vec!["docker-entrypoint.sh", "postgres"]);
        assert!(svc.is_none());
        // An image with no command gets no service.
        let (argv, svc) = run_resolve(&[], &[], CreateVmRequest::default());
        assert!(argv.is_empty());
        assert!(svc.is_none());
    }

    #[test]
    fn restart_policy_strings() {
        assert_eq!("no".parse::<RestartPolicy>().unwrap(), RestartPolicy::No);
        assert_eq!(
            "on-failure".parse::<RestartPolicy>().unwrap(),
            RestartPolicy::OnFailure
        );
        assert_eq!(
            "always".parse::<RestartPolicy>().unwrap(),
            RestartPolicy::Always
        );
        assert!("sometimes".parse::<RestartPolicy>().is_err());
        assert_eq!(RestartPolicy::OnFailure.to_string(), "on-failure");
    }
}
