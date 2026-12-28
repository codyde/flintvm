//! Shared types for the flintvm daemon API.
//!
//! flintvmd speaks HTTP/1.1 + JSON over a unix socket. These types are the wire
//! contract: the CLI, the Rust client and third-party drivers (e.g. hatchway)
//! all use them.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const API_VERSION: &str = "v1";
/// vsock port the real guest agent listens on.
pub const AGENT_PORT: u32 = 5252;
/// vsock port the bootstrap/spike init answers `ping` on.
pub const SPIKE_PORT: u32 = 1024;
pub const DEFAULT_IMAGE: &str = "alpine";
pub const DEFAULT_CPUS: u32 = 2;
pub const DEFAULT_MEM_MIB: u64 = 512;
/// Default share of host RAM a user may hand to VMs.
pub const DEFAULT_BUDGET_PERCENT: u64 = 60;

/// Name of the per-user data directory under `$HOME` (`~/.flintvm`).
pub const HOME_DIR_NAME: &str = ".flintvm";
/// The pre-0.2 data directory name (`~/.flintvm`), read only by the migration.
pub const LEGACY_HOME_DIR_NAME: &str = ".flint";
/// Directory under `<prefix>/share` that holds release assets.
pub const SHARE_DIR_NAME: &str = "flintvm";
/// Daemon socket file name inside the data directory.
pub const SOCKET_NAME: &str = "flintvmd.sock";

/// `FLINTVM_*` environment variables, with the pre-0.2 `FLINT_*` names read
/// as a fallback for one minor release.
pub mod env {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

    /// `FLINTVM_<suffix>`, else `FLINT_<suffix>` (with a one-time deprecation
    /// note on stderr). Empty values count as set.
    pub fn var_os(suffix: &str) -> Option<OsString> {
        if let Some(v) = std::env::var_os(format!("FLINTVM_{suffix}")) {
            return Some(v);
        }
        let legacy = format!("FLINT_{suffix}");
        let v = std::env::var_os(&legacy)?;
        let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
        if warned.insert(legacy.clone()) {
            eprintln!("note: {legacy} is deprecated; set FLINTVM_{suffix} instead");
        }
        Some(v)
    }

    /// [`var_os`] as a UTF-8 string; `None` if unset or not valid UTF-8.
    pub fn var(suffix: &str) -> Option<String> {
        var_os(suffix).and_then(|v| v.into_string().ok())
    }

    /// [`var`], treating an empty value as unset.
    pub fn non_empty(suffix: &str) -> Option<String> {
        var(suffix).filter(|v| !v.is_empty())
    }

    /// True if either the new or the legacy name is set.
    pub fn is_set(suffix: &str) -> bool {
        std::env::var_os(format!("FLINTVM_{suffix}")).is_some()
            || std::env::var_os(format!("FLINT_{suffix}")).is_some()
    }
}

/// The pre-0.2 `~/.flint` store and its move to `~/.flintvm`. The move itself
/// runs in `flintvmd migrate`; these are the shared paths, checks and report.
pub mod legacy {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    /// Marker left in the old directory once its data has moved.
    pub const MOVED_NOTE: &str = "MOVED_TO_FLINTVM";
    pub const LOCK_FILE: &str = ".migrate.lock";
    /// The 0.1 daemon socket and pid file.
    pub const SOCKET: &str = "flintd.sock";
    pub const PID_FILE: &str = "flintd.pid";
    /// Label of the launchd job `flint daemon install` created before 0.2.
    pub const LAUNCH_LABEL: &str = "com.flint.flintd";
    /// Not moved: the old install prefix and runtime files.
    pub const SKIP: &[&str] = &[
        "bin",
        "share",
        SOCKET,
        PID_FILE,
        MOVED_NOTE,
        LOCK_FILE,
        ".DS_Store",
    ];

    /// The legacy and new data directories.
    #[derive(Debug, Clone)]
    pub struct Paths {
        pub old: PathBuf,
        pub new: PathBuf,
    }

    impl Paths {
        /// `~/.flint` and `~/.flintvm` under `$HOME`.
        pub fn default_for_user() -> Self {
            Self::for_home(&super::home_dir())
        }

        pub fn for_home(home: &Path) -> Self {
            Paths {
                old: home.join(super::LEGACY_HOME_DIR_NAME),
                new: home.join(super::HOME_DIR_NAME),
            }
        }

        /// The old daemon's socket.
        pub fn legacy_socket(&self) -> PathBuf {
            self.old.join(SOCKET)
        }
    }

    /// `~/Library/LaunchAgents/com.flint.flintd.plist`.
    pub fn launch_agent_path() -> PathBuf {
        super::home_dir().join(format!("Library/LaunchAgents/{LAUNCH_LABEL}.plist"))
    }

    /// Data entries of the old directory (everything but [`SKIP`]).
    pub fn entries(old: &Path) -> std::io::Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(old)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !SKIP.contains(&name.as_str()) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// True if `paths.old` holds a store that has not moved yet and
    /// `paths.new` has no state of its own.
    pub fn pending(paths: &Paths) -> bool {
        paths.old.is_dir()
            && !paths.old.join(MOVED_NOTE).exists()
            && !paths.new.join("state.db").exists()
            && entries(&paths.old).is_ok_and(|e| !e.is_empty())
    }

    /// True once `paths.old` has been migrated (the note is there).
    pub fn migrated(paths: &Paths) -> bool {
        paths.old.join(MOVED_NOTE).exists()
    }

    /// `/Users/me/.flint` -> `~/.flint`.
    pub fn tilde(path: &Path) -> String {
        let home = super::home_dir();
        match path.strip_prefix(&home) {
            Ok(rest) if home != Path::new(".") => format!("~/{}", rest.display()),
            _ => path.display().to_string(),
        }
    }

    /// What a migration did.
    #[derive(Debug, Default, Clone, Serialize, Deserialize)]
    pub struct Report {
        /// Top-level entries moved (`state.db`, `vms`, ...).
        pub moved: Vec<String>,
        pub vms: usize,
        pub snapshots: usize,
        pub workspaces: usize,
        pub images: usize,
        /// Database values, metadata files and symlinks whose paths changed.
        pub db_values: usize,
        pub files: usize,
        pub symlinks: usize,
        /// The old daemon was running and has been stopped.
        pub stopped_daemon: bool,
        /// `~/.flint/bin` now points at the new binaries.
        pub shimmed_bin: bool,
    }

    impl Report {
        /// One line for the user.
        pub fn summary(&self, paths: &Paths) -> String {
            format!(
                "moved {} to {} ({} VMs, {} snapshots, {} workspaces, {} images)",
                tilde(&paths.old),
                tilde(&paths.new),
                self.vms,
                self.snapshots,
                self.workspaces,
                self.images
            )
        }
    }

    /// Why a migration did not happen.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "error", rename_all = "snake_case")]
    pub enum MigrateError {
        /// The old daemon still has live VMs (names), or orphaned VMM processes.
        VmsRunning { vms: Vec<String> },
        Failed {
            message: String,
            hint: Option<String>,
        },
    }

    impl MigrateError {
        pub fn failed(message: impl Into<String>, hint: impl Into<String>) -> Self {
            MigrateError::Failed {
                message: message.into(),
                hint: Some(hint.into()),
            }
        }

        pub fn message(&self, paths: &Paths) -> String {
            match self {
                MigrateError::VmsRunning { vms } => format!(
                    "flint is now flintvm, and {} can't move to {} while VMs are running ({})",
                    tilde(&paths.old),
                    tilde(&paths.new),
                    vms.join(", ")
                ),
                MigrateError::Failed { message, .. } => message.clone(),
            }
        }

        pub fn hint(&self) -> Option<String> {
            match self {
                MigrateError::VmsRunning { .. } => Some(
                    "run `flint stop --all` first; your data moves on the next flintvm command"
                        .to_string(),
                ),
                MigrateError::Failed { hint, .. } => hint.clone(),
            }
        }
    }

    impl std::fmt::Display for MigrateError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                MigrateError::VmsRunning { vms } => {
                    write!(f, "VMs are still running: {}", vms.join(", "))
                }
                MigrateError::Failed { message, .. } => f.write_str(message),
            }
        }
    }

    /// The JSON line `flintvmd migrate` prints.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    pub enum Outcome {
        Nothing,
        Migrated { report: Report },
        Blocked { error: MigrateError },
    }
}

/// `$HOME`, or `.` when unset.
pub fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// The default data directory, `~/.flintvm`, ignoring overrides.
pub fn default_data_dir() -> std::path::PathBuf {
    home_dir().join(HOME_DIR_NAME)
}

/// The data directory: `$FLINTVM_DATA_DIR`, else `~/.flintvm`.
pub fn data_dir() -> std::path::PathBuf {
    env::non_empty("DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_data_dir)
}

/// Directories holding the running executable: as invoked and with symlinks
/// resolved (so `~/.flint/bin/flintd -> ~/.flintvm/bin/flintvmd` still finds
/// its siblings and `share/flintvm`).
pub fn exe_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
        if let Ok(real) = std::fs::canonicalize(&exe)
            && let Some(dir) = real.parent()
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

/// `<prefix>/share/flintvm` for each of [`exe_dirs`] (release tarball layout).
pub fn share_dirs() -> Vec<std::path::PathBuf> {
    exe_dirs()
        .iter()
        .filter_map(|bin| bin.parent())
        .map(|prefix| prefix.join("share").join(SHARE_DIR_NAME))
        .collect()
}

/// Where release/install assets live, in lookup order.
///
/// `$FLINTVM_ASSETS`, then `<exe>/../share/flintvm` (release tarball layout),
/// then `~/.flintvm/assets` (source/dev layout).
pub fn asset_dirs() -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut dirs = Vec::new();
    if let Some(dir) = env::non_empty("ASSETS") {
        dirs.push(PathBuf::from(dir));
    } else {
        dirs.extend(share_dirs());
        dirs.push(default_data_dir().join("assets"));
    }
    dirs
}

/// Find a named asset (`vmlinux`, `flint-agent`) in [`asset_dirs`].
pub fn find_asset(name: &str) -> Option<std::path::PathBuf> {
    asset_dirs()
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

// ---------------------------------------------------------------------------
// VM state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    /// Record exists, backend process is being prepared.
    Creating,
    /// Process spawned, waiting for the guest to answer.
    Starting,
    Running,
    Paused,
    Stopped,
    Error,
}

impl VmState {
    pub fn as_str(self) -> &'static str {
        match self {
            VmState::Creating => "creating",
            VmState::Starting => "starting",
            VmState::Running => "running",
            VmState::Paused => "paused",
            VmState::Stopped => "stopped",
            VmState::Error => "error",
        }
    }

    /// True when the VM holds memory and therefore counts against the budget.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            VmState::Creating | VmState::Starting | VmState::Running | VmState::Paused
        )
    }
}

impl fmt::Display for VmState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for VmState {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "creating" => Ok(VmState::Creating),
            "starting" => Ok(VmState::Starting),
            "running" => Ok(VmState::Running),
            "paused" => Ok(VmState::Paused),
            "stopped" => Ok(VmState::Stopped),
            "error" => Ok(VmState::Error),
            other => Err(format!("unknown VM state {other:?}")),
        }
    }
}

// ---------------------------------------------------------------------------
// VMs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PortMapping {
    pub host: u16,
    pub guest: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Bind address (IPv4). `None` means 127.0.0.1 (loopback only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    /// Request-only per-clone host port increment (CLI `8081+:3000`);
    /// resolved to concrete host ports before a fork is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stride: Option<u16>,
}

impl PortMapping {
    /// Parse and validate the bind address (default loopback).
    pub fn bind_ip(&self) -> Result<std::net::Ipv4Addr, String> {
        match &self.bind {
            Some(b) => b
                .parse::<std::net::Ipv4Addr>()
                .map_err(|e| format!("bad bind address {b:?}: {e}")),
            None => Ok(std::net::Ipv4Addr::LOCALHOST),
        }
    }

    pub fn bind_ip_or_default(&self) -> std::net::Ipv4Addr {
        self.bind_ip().unwrap_or(std::net::Ipv4Addr::LOCALHOST)
    }

    pub fn is_non_loopback(&self) -> bool {
        self.bind_ip().is_ok_and(|ip| !ip.is_loopback())
    }

    pub fn endpoint(&self) -> Result<std::net::SocketAddr, String> {
        Ok(std::net::SocketAddr::from((self.bind_ip()?, self.host)))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.host == 0 {
            return Err("host port must be 1-65535".into());
        }
        if self.guest == 0 {
            return Err("guest port must be 1-65535".into());
        }
        self.bind_ip()?;
        if self.stride == Some(0) {
            return Err("port increment must be at least 1".into());
        }
        Ok(())
    }

    /// Human/CLI spec: `[ADDR:]HOST:GUEST`.
    pub fn spec(&self) -> String {
        match &self.bind {
            Some(b) => format!("{b}:{}:{}", self.host, self.guest),
            None => format!("{}:{}", self.host, self.guest),
        }
    }
}

impl fmt::Display for PortMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.spec())
    }
}

impl std::str::FromStr for PortMapping {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split(':').collect();
        let (bind, host, guest) = match parts.as_slice() {
            [h, g] => (None, *h, *g),
            [b, h, g] => {
                let ip: std::net::Ipv4Addr = b
                    .parse()
                    .map_err(|e| format!("bad bind address {b:?}: {e}"))?;
                (Some(ip.to_string()), *h, *g)
            }
            _ => {
                return Err(format!(
                    "port mapping {s:?} must look like HOST:GUEST or ADDR:HOST:GUEST"
                ));
            }
        };
        let host: u16 = host
            .parse()
            .map_err(|_| format!("bad host port {host:?} (want 1-65535)"))?;
        let guest: u16 = guest
            .parse()
            .map_err(|_| format!("bad guest port {guest:?} (want 1-65535)"))?;
        if host == 0 {
            return Err("host port must be 1-65535".into());
        }
        if guest == 0 {
            return Err("guest port must be 1-65535".into());
        }
        Ok(PortMapping {
            host,
            guest,
            protocol: None,
            bind,
            stride: None,
        })
    }
}

/// Restart policy for the VM's supervised main service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RestartPolicy {
    /// Do not restart (default, like `docker run`).
    #[default]
    #[serde(rename = "no")]
    No,
    /// Restart only after a non-zero exit or signal.
    #[serde(rename = "on-failure")]
    OnFailure,
    /// Always restart.
    #[serde(rename = "always")]
    Always,
}

impl RestartPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RestartPolicy::No => "no",
            RestartPolicy::OnFailure => "on-failure",
            RestartPolicy::Always => "always",
        }
    }
}

impl fmt::Display for RestartPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RestartPolicy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "no" => Ok(RestartPolicy::No),
            "on-failure" => Ok(RestartPolicy::OnFailure),
            "always" => Ok(RestartPolicy::Always),
            other => Err(format!(
                "unknown restart policy {other:?} (use no, on-failure or always)"
            )),
        }
    }
}

/// How the daemon configures and starts the VM's main service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ServiceSpec {
    /// Final argv (entrypoint + cmd/args) executed as the service.
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Running,
    Exited,
}

/// Last known status of the VM's supervised main service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub state: ServiceState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default)]
    pub restarts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ServiceStatus {
    /// Compact status shown by `flintvm inspect` (`running`, `exited(1)`).
    pub fn status_text(&self) -> String {
        match self.state {
            ServiceState::Running => "running".to_string(),
            ServiceState::Exited => match self.exit_code {
                Some(code) => format!("exited({code})"),
                None => "exited".to_string(),
            },
        }
    }
}

/// `GET /v1/vms/{key}/ports` response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortList {
    pub ports: Vec<PortMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: VmState,
    pub cpus: u32,
    pub mem_mib: u64,
    /// Unix epoch milliseconds.
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Time from spawn to first successful guest ping / readiness marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_ms: Option<u64>,
    /// Snapshot this VM was forked from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Human-readable fork lineage, e.g. `snap:app-base` or `ws:blog`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Ports the image exposes (OCI `ExposedPorts`, informational).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    /// Main service configuration when the VM was created with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_spec: Option<ServiceSpec>,
    /// Last known state of the main service (`running` / `exited(N)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceStatus>,
    /// Working directory for exec/shell (from the image config or a request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// User for exec/shell (from the image config: name or numeric uid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Network mode: "user", "socket_vmnet" or None for no NIC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Named network this VM is attached to (None = isolated private network).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// This VM's overlay IP on its named network (10.89.N.x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ip: Option<String>,
    /// Extra DNS aliases for this VM on its named network.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Host directories shared into this VM over virtio-fs.
    #[serde(default)]
    pub volumes: Vec<Volume>,
    pub kernel: String,
    pub rootfs: String,
    pub vm_dir: String,
    /// Guest console (what `flintvm logs` shows).
    pub console_log: String,
    /// VMM diagnostics and machine-readable events.
    #[serde(default)]
    pub vmm_log: String,
    /// True when the real guest agent answered a ping.
    #[serde(default)]
    pub agent: bool,
    /// Last failure message, for `ls --wide` / `inspect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Per-VM idle auto-pause timeout in seconds. `None` uses the daemon
    /// default (`FLINTVM_IDLE_PAUSE_SECS` / config `idle_pause_secs`); `Some(0)`
    /// disables auto-pause for this VM. Inherited by forks from snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Why the VM is paused, e.g. `"idle"` for idle auto-pause (manual pause
    /// leaves this unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    /// RNG reseed evidence for a restored/forked VM: `"confirmed"` (agent
    /// sync applied RNDADDENTROPY + RNDRESEEDCRNG) or `"vmgenid-only"` (old
    /// agent; kernel VMGenID reseed only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rng_reseed: Option<String>,
    /// Phase breakdown from the create call (not persisted; present on the
    /// response to `POST /v1/vms` and `flintvm run --timings`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<VmTimings>,
    /// The disk size asked for at create (GiB), if it was grown; forks keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
}

/// Where a started VM's boot time went (milliseconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTimings {
    /// Process spawn call.
    pub spawn_ms: u64,
    /// Spawn → VMM reported `running`.
    pub vmm_running_ms: u64,
    /// Running → agent ready (push/sync) confirmed.
    pub agent_ready_ms: u64,
    /// Recording Running, filters/forwarders, events.
    pub finalize_ms: u64,
    /// Spawn → ready as measured by the backend.
    pub boot_ms: u64,
}

/// Breakdown for a cold `flintvm run` create.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmTimings {
    pub image_ms: u64,
    pub disk_clone_ms: u64,
    pub db_insert_ms: u64,
    pub spawn_ms: u64,
    pub vmm_running_ms: u64,
    pub agent_ready_ms: u64,
    pub finalize_ms: u64,
    pub boot_ms: u64,
}

/// Breakdown for one fork clone (milliseconds, from the daemon's clock).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneTiming {
    pub name: String,
    pub vm_id: String,
    pub total_ms: u64,
    pub chain_copy_ms: u64,
    pub db_insert_ms: u64,
    pub spawn_ms: u64,
    pub vmm_running_ms: u64,
    pub agent_sync_ms: u64,
    pub finalize_ms: u64,
}

/// `POST /v1/vms/{id}/fork` response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkResponse {
    pub vms: Vec<VmInfo>,
    #[serde(default)]
    pub timings: Vec<CloneTiming>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMount {
    pub host: String,
    pub guest: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

impl WorkspaceMount {
    pub fn to_volume(&self) -> Volume {
        Volume {
            host: self.host.clone(),
            guest: self.guest.clone(),
            read_only: self.read_only,
        }
    }

    pub fn from_volume(v: &Volume) -> Self {
        WorkspaceMount {
            host: v.host.clone(),
            guest: v.guest.clone(),
            read_only: v.read_only,
        }
    }
}

/// A persistent agent workspace: a named VM with a repo in `/work`, its own
/// disk, managed secrets (never on the disk), and warm stop/resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub name: String,
    pub vm_id: String,
    pub state: VmState,
    pub image: String,
    pub cpus: u32,
    pub mem_mib: u64,
    /// `none`, `copy` (local path copied in) or `url` (cloned in the guest).
    pub repo_mode: String,
    pub repo_source: Option<String>,
    /// Host git repo that `pull` fetches into (never touches its worktree).
    pub host_repo: Option<String>,
    pub base_commit: Option<String>,
    pub workdir: String,
    #[serde(default)]
    pub mounts: Vec<WorkspaceMount>,
    /// Policy: `full`, `allow:...` or `none`.
    pub net: String,
    /// Named network the workspace VM is attached to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Secret names only; values live in a 0600 file outside the VM disk.
    #[serde(default)]
    pub secrets: Vec<String>,
    pub idle_secs: Option<u64>,
    /// Why the workspace VM is paused (`"idle"` for idle auto-pause).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    pub created_at_ms: i64,
    pub last_used_at_ms: i64,
    /// Internal snapshot backing a warm stop (`state` is Stopped).
    pub state_snapshot: Option<String>,
    pub warm: bool,
    /// Host port forwards tied to the workspace VM lifecycle.
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    /// Allocated disk for the VM dir + snapshots + stored workspace files.
    /// Present on inspect and `ls --size` (None to keep plain `ls` cheap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCreateRequest {
    pub name: String,
    /// Grow the VM's disk to this many GiB (the guest's ext4 grows with it
    /// at boot). Never shrinks: smaller than the image's disk is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Host git repo path (copied into `/work`) or git URL (cloned in guest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u64>,
    #[serde(default)]
    pub mounts: Vec<WorkspaceMount>,
    /// Publish host ports, e.g. {"host": 8080, "guest": 80}.
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    /// `full` (default), `none`, `dev`, `llm`, `allow:...`, JSON or @file.

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Named network to attach the workspace VM to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Extra DNS aliases on that named network.
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Secret values resolved by the client; stored 0600 by the daemon.
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Optional host repo to `pull` a URL workspace into (defaults to none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceStopRequest {
    #[serde(default)]
    pub cold: bool,
    /// Allow the stop snapshot to proceed even when the guest agent cannot
    /// confirm secrets were cleared (secrets may remain in memory/snapshot).
    #[serde(default)]
    pub allow_secrets_in_snapshot: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceForkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_prefix: Option<String>,
    /// Re-inject the workspace's secrets into the forks (default: clear).
    #[serde(default)]
    pub keep_secrets: bool,
    /// Allow forks to share writable host mounts with the source workspace.
    #[serde(default)]
    pub allow_shared_writes: bool,
    /// Allow the internal fork snapshot even when secrets cannot be confirmed
    /// cleared (secrets may remain in the snapshot).
    #[serde(default)]
    pub allow_secrets_in_snapshot: bool,
    /// Per-clone idle auto-pause seconds (overrides the source workspace's
    /// value inherited through the snapshot; 0 disables).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Host port forwards to publish on the new clones (empty by default;
    /// `stride` expands `HOST+:GUEST` per clone).
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
    /// Post-restore hook for the clones (overrides the snapshot's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fork: Option<String>,
    /// KEY=VALUE overrides written to /run/flint/env in each clone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Join a named network (default: inherit the source workspace's network).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Extra DNS aliases for each fork (single-fork only).
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePullRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDiffResponse {
    pub diff: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePullResponse {
    pub branch: String,
    pub commit: String,
    pub host_repo: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSecretsResponse {
    /// Names only; values are never returned by the API.
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSecretsUpdate {
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceUsage {
    pub name: String,
    /// Allocated bytes (VM dir, state/fork snapshots, secrets dir).
    pub disk_bytes: u64,
    pub snapshots: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGcResponse {
    pub freed_bytes: u64,
    pub pruned: Vec<String>,
    pub workspaces: Vec<WorkspaceUsage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceList {
    pub workspaces: Vec<WorkspaceInfo>,
}

/// A host directory shared into the guest over virtio-fs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    /// Absolute host directory path.
    pub host: String,
    /// Absolute mount point inside the guest.
    pub guest: String,
    /// Mount read-only (device also rejects mutating operations).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// The mount tag the VMM/agent use for volume `i`.
pub fn volume_tag(i: usize) -> String {
    format!("vol{i}")
}

impl Volume {
    /// `flint.mounts=` entry (`TAG:/guest[:ro]`).
    pub fn mount_spec(&self, tag: &str) -> String {
        format!(
            "{tag}:{}{}",
            self.guest,
            if self.read_only { ":ro" } else { "" }
        )
    }
}

/// The network of a new VM that asks for nothing else: the internet, but not the host's own
/// loopback services, which `host:PORT` opens one by one.
pub const DEFAULT_NET: &str = "full,host:none";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateVmRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Grow the VM's disk to this many GiB (the guest's ext4 grows with it
    /// at boot). Never shrinks: smaller than the image's disk is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Override the image ENTRYPOINT (an empty vec clears it). `None` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    /// Do not run the image command as the VM's main service.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_cmd: bool,
    /// Restart policy for the main service (default `no`).
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Boot immediately (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
    /// Fork from this snapshot id/name instead of a cold boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Network mode or egress policy ([`DEFAULT_NET`] unless flintvmd is configured
    /// otherwise; "none" disables the NIC). An explicit "full", or its older name "user",
    /// also opens the host's loopback at 10.0.2.2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Attach to a named network (created with `flintvm network create`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Extra DNS aliases on that network.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Host directories shared over virtio-fs (read-write unless marked).
    #[serde(default)]
    pub volumes: Vec<Volume>,
    /// Per-VM idle auto-pause seconds (`None` uses the daemon default;
    /// `Some(0)` disables; forks inherit the snapshot's value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
}

/// Partial update for a stopped VM. Labels merge by key; null removes a key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateVmRequest {
    pub cpus: Option<u32>,
    pub mem_mib: Option<u64>,
    #[serde(default)]
    pub labels: BTreeMap<String, Option<String>>,
}

impl VmInfo {
    pub fn has_workspace_origin(&self) -> bool {
        self.labels.contains_key("flint.workspace")
            || self.labels.contains_key("flint.workspace_src")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// Clones keep their snapshot's disk; this only confirms the size (a
    /// different value is refused: a memory snapshot can't see a new disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    /// Explicit name; requires `count <= 1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Prefix for generated names, e.g. `--name-prefix web-`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_prefix: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Fork overrides must match the snapshot (1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
    /// Permit forking a snapshot with writable host shares (clones then write
    /// the same host directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_shared_writes: Option<bool>,
    /// Override the idle auto-pause timeout inherited from the snapshot
    /// (`Some(0)` disables; `None` inherits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Post-restore hook for these clones (overrides the snapshot default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fork: Option<String>,
    /// KEY=VALUE overrides written to /run/flint/env in each clone (merged over
    /// the snapshot's recorded overrides).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Join a named network (default: inherit the snapshot's network).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Extra DNS aliases for the clones (single-clone forks only).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Host port forwards to publish on the new clones (empty by default;
    /// `stride` expands `HOST+:GUEST` per clone).
    #[serde(default)]
    pub ports: Vec<PortMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// The source VM's grown disk size (GiB), if any; clones keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u64>,
    pub id: String,
    pub name: String,
    pub vm_id: String,
    pub vm_name: String,
    pub created_at_ms: i64,
    /// Directory holding vmstate/manifest/memory.
    pub path: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub size_bytes: u64,
    pub mem_mib: u64,
    pub cpus: u32,
    pub image: String,
    /// Network mode of the source VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Named network of the source VM (forks inherit it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Host shares the VM had at snapshot time (restore/fork need the same).
    #[serde(default)]
    pub volumes: Vec<Volume>,
    /// The source VM had a working guest agent when snapshotted.
    #[serde(default)]
    pub agent: bool,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Environment a fork should get for exec.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The source VM's effective command (image default or explicit).
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    /// Main service configuration inherited by forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_spec: Option<ServiceSpec>,
    /// Service status at snapshot time (refreshed after restore).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceStatus>,
    /// Per-VM idle auto-pause timeout of the source VM (inherited by forks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
    /// Default post-restore hook run in forks of this snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fork: Option<String>,
    /// Default KEY=VALUE overrides written to /run/flint/env in forks.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fork_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSnapshotRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Snapshot anyway when agent-managed secrets cannot be confirmed cleared.
    /// The snapshot may then contain secrets still held in guest memory.
    #[serde(default)]
    pub allow_secrets_in_snapshot: bool,
    /// Default post-restore hook recorded for forks of this snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fork: Option<String>,
    /// Default KEY=VALUE overrides recorded for forks of this snapshot.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// Exec
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    /// User name or numeric uid (from the image config by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Optional stdin delivered before EOF (base64). Omit for an empty stdin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// Use the agent's `image_exec` op (entrypoint + args, or entrypoint +
    /// image cmd when `argv` is empty) instead of a plain argv exec.
    #[serde(default)]
    pub image_exec: bool,
    /// Remove the VM in the background once this exec exits (ephemeral `run`).
    #[serde(default)]
    pub cleanup: bool,
    /// Start the command detached and return `{"pid": N}` (JSON) instead of
    /// streaming its output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detach: bool,
}

/// Response to a detached exec request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedExec {
    pub pid: u32,
}

/// One line of the streaming exec response (`application/x-ndjson`):
/// `{"stream":"stdout","data":"<b64>"}`, `{"exit":0}` or `{"error":"..."}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit {
        code: Option<i32>,
        signal: Option<i32>,
    },
    Error(String),
}

pub fn b64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn b64(bytes: &[u8]) -> String {
    b64_encode(bytes)
}

pub fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("bad base64: {e}"))
}

/// Serialise one exec frame as a JSON line (without the trailing newline).
pub fn encode_exec_event(ev: &ExecEvent) -> String {
    match ev {
        ExecEvent::Stdout(d) => serde_json::json!({"stream": "stdout", "data": b64(d)}).to_string(),
        ExecEvent::Stderr(d) => serde_json::json!({"stream": "stderr", "data": b64(d)}).to_string(),
        ExecEvent::Exit { code, signal } => match (code, signal) {
            (Some(c), _) => serde_json::json!({"exit": c}).to_string(),
            (None, Some(s)) => serde_json::json!({"exit": null, "signal": s}).to_string(),
            (None, None) => serde_json::json!({"exit": null}).to_string(),
        },
        ExecEvent::Error(m) => serde_json::json!({"error": m}).to_string(),
    }
}

/// Parse one exec frame line.
pub fn decode_exec_event(line: &str) -> Result<ExecEvent, String> {
    let v: serde_json::Value =
        serde_json::from_str(line).map_err(|e| format!("bad exec frame: {e}"))?;
    if let Some(s) = v.get("stream").and_then(|s| s.as_str()) {
        let data = v.get("data").and_then(|d| d.as_str()).unwrap_or_default();
        let bytes = b64_decode(data)?;
        return Ok(match s {
            "stdout" => ExecEvent::Stdout(bytes),
            "stderr" => ExecEvent::Stderr(bytes),
            other => return Err(format!("unknown exec stream {other:?}")),
        });
    }
    if let Some(e) = v.get("error") {
        return Ok(ExecEvent::Error(
            e.as_str().unwrap_or("exec failed").to_string(),
        ));
    }
    if v.get("exit").is_some() || v.get("signal").is_some() {
        return Ok(ExecEvent::Exit {
            code: v.get("exit").and_then(|c| c.as_i64()).map(|c| c as i32),
            signal: v.get("signal").and_then(|s| s.as_i64()).map(|s| s as i32),
        });
    }
    Err(format!("unrecognised exec frame: {line}"))
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInfo {
    pub reference: String,
    pub id: String,
    pub size_bytes: u64,
    pub kernel: String,
    pub rootfs: String,
    pub created_at_ms: i64,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// "oci", "imported" or "local".
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullImageRequest {
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullImageResponse {
    pub image: ImageInfo,
    /// False when the image was already present.
    pub pulled: bool,
}

/// Image-level defaults (OCI config subset) carried by images created by
/// `flintvm build` and imported disks. Additive: older clients omit it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageConfigInfo {
    #[serde(default)]
    pub entrypoint: Vec<String>,
    #[serde(default)]
    pub cmd: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// OCI `StopSignal` (name like `SIGTERM` or a number).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    /// OCI `ExposedPorts` (e.g. `80/tcp`), informational.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportImageRequest {
    /// Name to register, usable as `flintvm run NAME`.
    pub name: String,
    /// Host path to a prebuilt arm64 ext4 disk.
    pub path: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Optional image defaults (entrypoint/cmd/env/workdir/user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ImageConfigInfo>,
}

/// Request to build an image from a Flintfile recipe (`POST /v1/images/build`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildImageRequest {
    /// Name to register the result under.
    pub tag: String,
    /// Flintfile text.
    pub recipe: String,
    /// Host directory that COPY sources are resolved against (absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_dir: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Skip the whole-build recipe cache.
    #[serde(default)]
    pub no_cache: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_mib: Option<u64>,
    /// Optional build-VM disk size override (bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildImageResponse {
    pub image: ImageInfo,
    /// True when an identical recipe build was already cached.
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub build_ms: u64,
    #[serde(default)]
    pub steps: usize,
    #[serde(default)]
    pub recipe_hash: String,
}

/// One progress/output frame from `POST /v1/images/build?stream=1`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildProgress {
    /// "resolve", "pull", "step", "import", "done".
    pub phase: String,
    #[serde(default)]
    pub step: usize,
    #[serde(default)]
    pub step_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// "stdout" / "stderr" for streamed step output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneSnapshotsRequest {
    /// Also remove snapshots whose VM records are gone (always true) or only
    /// those with missing files.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PruneSnapshotsResponse {
    pub pruned: Vec<String>,
}

// ---------------------------------------------------------------------------
// Info
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostInfo {
    pub os: String,
    pub os_version: String,
    pub chip: String,
    pub arch: String,
    pub cpus: u32,
    pub mem_mib: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmmInfo {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Info {
    pub version: String,
    pub api_version: String,
    pub vmm: VmmInfo,
    pub host: HostInfo,
    pub capabilities: Vec<String>,
    pub data_dir: String,
    pub socket: String,
    #[serde(default)]
    pub image_store: String,
    /// Effective guest kernel path, agent binary and init command.
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub init: String,
    pub budget_mib: u64,
    pub used_mib: u64,
    pub uptime_s: u64,
    pub pid: u32,
    pub default_image: String,
}

/// One progress sample from `POST /v1/images/pull?stream=1`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageProgress {
    pub phase: String,
    pub layer_index: usize,
    pub layer_count: usize,
    pub layer_done: u64,
    pub layer_total: u64,
    pub overall_done: u64,
    pub overall_total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub at_ms: i64,
    /// `vm.created`, `vm.state`, `vm.removed`, `snapshot.created`, `snapshot.removed`, `daemon`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<VmState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Labels of the VM (or of the snapshot's source VM).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Snapshot name for snapshot/fork events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
}

// ---------------------------------------------------------------------------
// Networks
// ---------------------------------------------------------------------------

/// A named userspace network: a private 10.89.N.0/24 overlay with a per-VM DNS
/// directory and direct VMM-to-VMM TCP/UDP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
    pub name: String,
    /// Overlay subnet, e.g. `10.89.1.0/24`.
    pub subnet: String,
    pub created_at_ms: i64,
    /// Names of VMs currently referencing this network.
    #[serde(default)]
    pub vms: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkList {
    pub networks: Vec<NetworkInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNetworkRequest {
    pub name: String,
}

// ---------------------------------------------------------------------------
// Lists and errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmList {
    pub vms: Vec<VmInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageList {
    pub images: Vec<ImageInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotList {
    pub snapshots: Vec<SnapshotInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ApiErrorBody {
    pub fn new(error: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            code: code.into(),
            hint: None,
        }
    }
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for ApiErrorBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.error)
    }
}

// ---------------------------------------------------------------------------
// Size / duration helpers (shared by CLI and daemon for consistent messages)
// ---------------------------------------------------------------------------

/// Parse a human memory size (`512`, `512m`, `1g`, `1.5g`) into MiB.
/// A VM disk size in whole GiB: `20g`, `20GiB`, `1t`, or a bare number of
/// GiB. Disks are sized in GiB.
pub fn parse_disk_gib(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let t = if let Some(v) = t.strip_suffix("tib").or_else(|| t.strip_suffix('t')) {
        let n: u64 = v
            .trim()
            .parse()
            .map_err(|_| format!("bad disk size {s:?}: expected something like 20g"))?;
        format!("{}g", n.saturating_mul(1024))
    } else if t.chars().all(|c| c.is_ascii_digit()) {
        format!("{t}g")
    } else {
        t
    };
    let mib = parse_size_mib(&t)?;
    if mib % 1024 != 0 {
        return Err(format!(
            "bad disk size {s:?}: disks are sized in whole GiB (e.g. 20g)"
        ));
    }
    Ok(mib / 1024)
}

pub fn parse_size_mib(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err("empty size".into());
    }
    let (num, mult) = if let Some(v) = t.strip_suffix("gib") {
        (v, 1024.0)
    } else if let Some(v) = t.strip_suffix("gb") {
        (v, 1000.0)
    } else if let Some(v) = t.strip_suffix('g') {
        (v, 1024.0)
    } else if let Some(v) = t.strip_suffix("mib") {
        (v, 1.0)
    } else if let Some(v) = t.strip_suffix("mb") {
        (v, 1.0)
    } else if let Some(v) = t.strip_suffix('m') {
        (v, 1.0)
    } else {
        (t.as_str(), 1.0)
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("bad size {s:?}: expected something like 512m or 1g"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("bad size {s:?}: must be positive"));
    }
    let mib = n * mult;
    if mib < 1.0 {
        return Err(format!("bad size {s:?}: minimum is 1 MiB"));
    }
    Ok(mib.round() as u64)
}

/// `1536` -> `1.5 GiB`, `512` -> `512 MiB`.
pub fn format_mib(mib: u64) -> String {
    if mib >= 1024 {
        let g = mib as f64 / 1024.0;
        let s = format!("{g:.2}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s} GiB")
    } else {
        format!("{mib} MiB")
    }
}

/// `112` -> `112 ms`, `1234` -> `1.23 s`.
pub fn format_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.2} s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// Age from epoch-ms to now, docker-style: `3s`, `2m`, `1h`, `4d`.
pub fn format_age(created_ms: i64, now_ms: i64) -> String {
    let secs = (now_ms - created_ms).max(0) / 1000;
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{}s", s / 60, s % 60),
        s if s < 86_400 => format!("{}h{}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d", s / 86_400),
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 12-character lowercase hex id.
pub fn new_id() -> String {
    // No rng dependency in the wire-types crate: mix the clock, pid and a static
    // counter. Ids only need to be unique on one host.
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut z = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    format!("{:012x}", z & 0xffff_ffff_ffff)
}

// ---------------------------------------------------------------------------
// Plugins: the restricted listener (PROTOCOL.md §7)
// ---------------------------------------------------------------------------

/// The reserved label naming the plugin installation that owns a VM,
/// snapshot or image. Set only by the daemon (scoped creates and explicit
/// adoption); every API request that tries to set it is refused.
pub const OWNER_LABEL: &str = "flint.owner";

/// VM names in a plugin's namespace are stored as `plugin.<tag>.<name>`;
/// local creates may not use this prefix.
pub const PLUGIN_NAME_PREFIX: &str = "plugin.";

/// What one plugin installation's daemon client may do, from its verified
/// manifest (`[flintvmd]`). The daemon enforces every field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginGrants {
    pub operations: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub guest_vsock_ports: Vec<u32>,
    #[serde(default)]
    pub guest_tcp_ports: Vec<u16>,
    /// `127.0.0.1:auto|PORT:GUEST`.
    #[serde(default)]
    pub forward: Vec<String>,
    pub max_vms: u32,
    pub max_cpus_per_vm: u32,
    pub max_total_mem_mib: u64,
    /// Image alias → sha256 of the registered guest disk.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// Allowed egress presets (`none`, `dev`, `llm`).
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_egress: Option<String>,
    #[serde(default)]
    pub default_env: BTreeMap<String, String>,
    /// Largest `disk_gib` a create may ask for (`[flintvmd] max_disk_gib`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_disk_gib: Option<u64>,
    /// `disk_gib` for creates that don't say (`[flintvmd.defaults] disk_gib`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_disk_gib: Option<u64>,
    /// Host-loopback TCP ports boxes may reach at `10.0.2.2`, on top of their
    /// egress (`[flintvmd] host_ports`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_ports: Vec<u16>,
}

/// `POST /v1/plugins/sessions` (main socket only): mint a capability for one
/// plugin service. The flintvm launcher calls this; plugins never see it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSessionRequest {
    /// Installation ID (`i_` + 16 hex): the owner of everything it creates.
    pub installation: String,
    pub plugin: String,
    pub release: u64,
    pub service: String,
    pub grants: PluginGrants,
    /// Session lifetime (default 600, at most 3600). Connections close when
    /// it ends; the client asks its launcher for a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSession {
    /// Opaque; presented on the restricted socket as `FLINTVM-CAP <token>\n`.
    pub token: String,
    /// The restricted listener's socket path.
    pub socket: String,
    pub expires_in: u64,
}

/// `GET /v1/plugins/sessions[?installation=]` (main socket only): live
/// restricted-listener sessions, for `flintvm plugin status` and `doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSessionInfo {
    pub installation: String,
    pub plugin: String,
    pub service: String,
    pub release: u64,
    pub expires_in: u64,
    /// Capability connections open now (requests, upgrades, event streams).
    pub connections_open: u64,
    /// Capability connections accepted over the session's lifetime.
    pub connections_total: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSessionList {
    pub sessions: Vec<PluginSessionInfo>,
}

/// `POST /v1/vms/import` (main socket only): move stopped VMs from another
/// flint/flintvm data directory (0.1 `~/.flint` layout or 0.2) into this
/// daemon's store, with their disks, snapshots and needed image bases.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmImportRequest {
    /// The other store's data directory (holds its `state.db` and `vms/`).
    pub data_dir: String,
    /// Its image store, if not `<data_dir>/images`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_store: Option<String>,
    /// VM names or IDs in that store.
    pub vms: Vec<String>,
    /// Stamp the imported VMs and snapshots with this plugin installation
    /// (`flint.owner`), in the same transaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedVm {
    pub source_id: String,
    pub id: String,
    pub name: String,
    pub snapshots: usize,
    /// The image reference and whether its base was copied over.
    pub image: String,
    pub image_copied: bool,
    pub kernel: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmImportResponse {
    pub imported: Vec<ImportedVm>,
    /// Things worth knowing (a missing image base, a replaced kernel, …).
    #[serde(default)]
    pub notes: Vec<String>,
}

/// `POST /v1/plugins/images` (main socket only): register a verified guest
/// disk as an installation's image alias.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginImageRequest {
    pub installation: String,
    pub alias: String,
    /// A path the flintvm manager staged and verified.
    pub path: String,
    pub sha256: String,
}

/// `POST /v1/plugins/{installation}/adopt` (main socket only): explicitly
/// move unowned VMs (and their snapshots) into an installation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginAdoptRequest {
    pub vms: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginAdoptResponse {
    pub adopted: Vec<String>,
    pub snapshots: usize,
}

/// One event on the restricted listener's `/v1/events`: owned objects only,
/// no labels or messages, a per-subscription sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedEvent {
    pub seq: u64,
    pub at_ms: i64,
    pub kind: String,
    pub vm_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<VmState>,
}

/// The short namespace tag for an installation (8 hex).
pub fn plugin_tag(installation: &str) -> String {
    // FNV-1a 64 → 8 hex: stable, dependency-free; collisions only cost a
    // name clash between two installations, never access (owner is the label).
    let mut h: u64 = 0xcbf29ce484222325;
    for b in installation.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h >> 32) as u32 ^ h as u32)
}

/// Whether a string looks like an installation ID (`i_` + 16 hex).
pub fn is_installation_id(s: &str) -> bool {
    s.len() == 18
        && s.starts_with("i_")
        && s[2..]
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sizes() {
        assert_eq!(parse_disk_gib("20g").unwrap(), 20);
        assert_eq!(parse_disk_gib("20GiB").unwrap(), 20);
        assert_eq!(parse_disk_gib("16").unwrap(), 16, "bare numbers are GiB");
        assert_eq!(parse_disk_gib("1t").unwrap(), 1024);
        assert_eq!(parse_disk_gib("2048m").unwrap(), 2);
        assert!(parse_disk_gib("1.5g").unwrap_err().contains("whole GiB"));
        assert!(parse_disk_gib("512m").is_err());
        assert!(parse_disk_gib("big").is_err());
        assert_eq!(parse_size_mib("512").unwrap(), 512);
        assert_eq!(parse_size_mib("512m").unwrap(), 512);
        assert_eq!(parse_size_mib("1g").unwrap(), 1024);
        assert_eq!(parse_size_mib("1.5G").unwrap(), 1536);
        assert_eq!(parse_size_mib("2GiB").unwrap(), 2048);
        assert!(parse_size_mib("nope").is_err());
        assert!(parse_size_mib("0").is_err());
    }

    #[test]
    fn format_sizes() {
        assert_eq!(format_mib(512), "512 MiB");
        assert_eq!(format_mib(1536), "1.5 GiB");
        assert_eq!(format_ms(112), "112 ms");
        assert_eq!(format_ms(1234), "1.23 s");
        assert_eq!(format_age(0, 3000), "3s");
    }

    #[test]
    fn exec_frames_round_trip() {
        let ev = ExecEvent::Stdout(b"hi\n".to_vec());
        let line = encode_exec_event(&ev);
        assert_eq!(line, r#"{"data":"aGkK","stream":"stdout"}"#);
        assert_eq!(decode_exec_event(&line).unwrap(), ev);
        assert_eq!(
            decode_exec_event(r#"{"exit":3}"#).unwrap(),
            ExecEvent::Exit {
                code: Some(3),
                signal: None
            }
        );
        assert_eq!(
            decode_exec_event(r#"{"stream":"stderr","data":"aGkK"}"#).unwrap(),
            ExecEvent::Stderr(b"hi\n".to_vec())
        );
        assert_eq!(
            decode_exec_event(r#"{"error":"boom"}"#).unwrap(),
            ExecEvent::Error("boom".into())
        );
    }

    #[test]
    fn shared_types_ignore_future_fields_in_responses() {
        let p: PortMapping =
            serde_json::from_str(r#"{"host":8080,"guest":80,"bind":null,"future_field":true}"#)
                .unwrap();
        assert_eq!(p.host, 8080);
        let v: Volume =
            serde_json::from_str(r#"{"host":"/h","guest":"/g","future_field":true}"#).unwrap();
        assert_eq!(v.guest, "/g");
        let m: WorkspaceMount =
            serde_json::from_str(r#"{"host":"/h","guest":"/g","future_field":true}"#).unwrap();
        assert_eq!(m.host, "/h");
        let c: ImageConfigInfo =
            serde_json::from_str(r#"{"cmd":["sh"],"future_field":true}"#).unwrap();
        assert_eq!(c.cmd, vec!["sh"]);
    }

    #[test]
    fn port_mapping_parse() {
        assert_eq!(
            "8080:80".parse::<PortMapping>().unwrap(),
            PortMapping {
                host: 8080,
                guest: 80,
                protocol: None,
                bind: None,
                stride: None,
            }
        );
        assert_eq!(
            "0.0.0.0:8080:80".parse::<PortMapping>().unwrap().spec(),
            "0.0.0.0:8080:80"
        );
        assert!("80".parse::<PortMapping>().is_err());
    }

    #[test]
    fn ids_are_12_hex() {
        let id = new_id();
        assert_eq!(id.len(), 12);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(id, new_id());
    }

    #[test]
    fn state_strings_round_trip() {
        for s in [
            "creating", "starting", "running", "paused", "stopped", "error",
        ] {
            assert_eq!(s.parse::<VmState>().unwrap().as_str(), s);
        }
        assert!(VmState::Running.is_active());
        assert!(!VmState::Stopped.is_active());
    }
}
