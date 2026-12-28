//! VM backends. The daemon owns lifecycle and state; a backend owns the thing
//! that actually runs a guest. Two implementations:
//!
//! - [`process::ProcessBackend`] spawns one `flintvm-vmm` process per VM (HVF
//!   permits one VM per process).
//! - [`fake::FakeBackend`] simulates VMs, consoles and the guest agent
//!   in-process so the daemon, client and CLI can be tested anywhere, including
//!   hosts without Apple silicon. The fake agent listens on a real unix socket
//!   and speaks the real flint-proto frames.

pub mod fake;
pub mod process;

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;

use crate::error::{DResult, DaemonError};

/// A raw bidirectional guest stream (an arbitrary vsock port).
pub trait RawStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> RawStream for T {}
pub type BoxStream = Box<dyn RawStream>;

/// Firecracker-style `CONNECT <port>` handshake on the VMM's vsock UDS, async.
pub(crate) async fn vsock_connect(
    uds: &std::path::Path,
    port: u32,
) -> std::io::Result<tokio::net::UnixStream> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(uds).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    stream.flush().await?;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                format!("nothing listening on guest vsock port {port}"),
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "vsock handshake line too long",
            ));
        }
    }
    let line = String::from_utf8_lossy(&line);
    if line.trim_end().starts_with("OK") {
        Ok(stream)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("vsock handshake refused: {}", line.trim_end()),
        ))
    }
}

/// Everything a backend needs to boot or restore one VM.
#[derive(Debug, Clone, Default)]
pub struct StartSpec {
    pub vm_id: String,
    pub name: String,
    pub image: String,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub cpus: u32,
    pub mem_mib: u64,
    /// Extra kernel cmdline (appended to the VMM's default).
    pub cmdline: String,
    pub vm_dir: PathBuf,
    /// Per-VM snapshot store passed to the VMM (`--store`).
    pub store: PathBuf,
    pub vsock_uds: PathBuf,
    pub control_sock: PathBuf,
    /// Guest console (what `flintvm logs` shows).
    pub console_log: PathBuf,
    /// VMM diagnostics + machine-readable events.
    pub vmm_log: PathBuf,
    /// Snapshot name to restore, instead of a cold boot.
    pub restore: Option<String>,
    /// Distinct id per fork; the VMM derives a unique MAC from it.
    pub clone_id: Option<u64>,
    pub env: BTreeMap<String, String>,
    pub ports: Vec<flint_api::PortMapping>,
    /// "user", "socket_vmnet" or "none".
    pub net: Option<String>,
    /// Named-network membership file (`--net-config`), written by flintvmd.
    pub network_config: Option<PathBuf>,
    /// Host directory shares passed as `--share volN=HOST[:ro]`.
    pub volumes: Vec<flint_api::Volume>,
    /// How long to wait for the guest before declaring boot failure.
    pub boot_timeout_ms: u64,
    /// Restores of an agent-image snapshot must see the agent answer; bootstrap
    /// images (spike init) do not have one.
    pub expect_agent: bool,
    /// Managed secrets to install at start/restore. `None` leaves the guest's
    /// current set alone; `Some(map)` replaces it (empty clears, used for forks).
    pub secrets: Option<BTreeMap<String, String>>,
    /// Post-restore hook command for a fork (runs after reseed, before ready).
    pub on_fork: Option<String>,
    /// `/run/flint/env` overrides for a fork (cleared when empty on forks).
    pub fork_env: BTreeMap<String, String>,
    /// 0-based fork index exported as FLINTVM_FORK_INDEX.
    pub fork_index: Option<u32>,
    /// Parent identifier (`vm/snapshot`) exported as FLINTVM_PARENT.
    pub fork_parent: Option<String>,
    /// Reject restores when the guest agent cannot confirm an immediate CRNG
    /// reseed (old images fall back to VMGenID-only otherwise).
    pub strict_reseed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Ready {
    pub boot_ms: u64,
    /// True if the real guest agent answered on its vsock port.
    pub agent: bool,
    pub pid: u32,
    /// Spawn → VMM `{"event":"running"}` (or ready, whichever we wait on).
    pub vmm_running_ms: Option<u64>,
    /// Running event → agent sync/readiness confirmed.
    pub agent_ready_ms: Option<u64>,
    /// Capability names reported by the guest agent (empty for old agents).
    pub features: Vec<String>,
    /// RNG reseed evidence: `"confirmed"` or `"vmgenid-only"`.
    pub rng_reseed: Option<String>,
}

/// Userspace-net counters used by idle detection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetActivity {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub open_conns: u64,
    pub open_flows: u64,
}

#[derive(Debug, Clone)]
pub struct SnapshotOutcome {
    pub path: PathBuf,
    pub kind: String,
    /// Parent snapshot name when the VMM wrote a diff layer.
    pub parent: Option<String>,
    pub ms: u64,
}

#[async_trait]
pub trait VmmBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn version(&self) -> Option<String> {
        None
    }
    fn path(&self) -> Option<String> {
        None
    }

    /// Spawn the VM. Returns the pid. Does not wait for the guest.
    async fn start(&self, spec: &StartSpec) -> DResult<u32>;

    /// Wait until the guest is executing and the agent answers (or the VMM's
    /// console reports readiness for images without an agent).
    async fn wait_ready(&self, spec: &StartSpec, pid: u32) -> DResult<Ready>;

    async fn stop(&self, spec: &StartSpec, pid: u32) -> DResult<()>;
    async fn pause(&self, spec: &StartSpec, pid: u32) -> DResult<()>;
    async fn resume(&self, spec: &StartSpec, pid: u32) -> DResult<()>;
    async fn snapshot(&self, spec: &StartSpec, name: &str) -> DResult<SnapshotOutcome>;

    /// Send one JSON request to the VM's VMM control socket (net policy / log).
    /// Default implementation talks to `spec.control_sock`; the fake backend
    /// keeps the default and fails cleanly when no socket is listening.
    async fn control(
        &self,
        spec: &StartSpec,
        value: &serde_json::Value,
    ) -> DResult<serde_json::Value> {
        crate::control::request(&spec.control_sock, value, std::time::Duration::from_secs(3))
            .await
            .map_err(|e| DaemonError::internal(format!("VMM control socket: {e}")))
    }

    /// Total CPU time consumed by the VM process in milliseconds, if known.
    /// Used by idle detection so a busy guest is not paused.
    fn cpu_time_ms(&self, _spec: &StartSpec, _pid: u32) -> Option<u64> {
        None
    }

    /// Guest network counters, if the backend can report them.
    async fn net_activity(&self, _spec: &StartSpec) -> Option<NetActivity> {
        None
    }

    /// True while the VM's process (and therefore the guest) is alive.
    async fn is_alive(&self, spec: &StartSpec, pid: u32) -> bool;
    /// Exit code if the backend has reaped the process.
    async fn exit_code(&self, pid: u32) -> Option<i32>;

    /// Open a raw byte stream to an arbitrary guest vsock port.
    async fn connect_guest(&self, spec: &StartSpec, port: u32) -> std::io::Result<BoxStream>;

    /// Remove sockets and other ephemeral files after the process is gone.
    fn cleanup(&self, spec: &StartSpec) {
        let _ = std::fs::remove_file(&spec.control_sock);
        let ready = flint_agent_client::ready_socket_path(&spec.vsock_uds);
        let _ = std::fs::remove_file(&ready);
        if let Some(dir) = spec.control_sock.parent() {
            let _ = std::fs::remove_file(dir.join("peer.sock"));
            let _ = std::fs::remove_file(dir.join("udp.sock"));
        }
        if let Some(dir) = spec.vsock_uds.parent()
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            let base = spec
                .vsock_uds
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == base || name.starts_with(&format!("{base}_")) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Run a command and return stdout, or `None` if it failed.
pub(crate) fn cmd_stdout(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Last `max_bytes` of a file, lossily decoded.
pub(crate) fn tail_of(path: &std::path::Path, max_bytes: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = crate::fsutil::read_private(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes as u64);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Incremental reader for machine-readable VMM events in `vmm.log`.
///
/// Polling used to re-read the last 64 KiB of the log on every iteration; this
/// only reads bytes appended since the previous call.
pub(crate) struct EventWatch {
    path: PathBuf,
    offset: u64,
    text: String,
}

impl EventWatch {
    pub(crate) fn new(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            offset: 0,
            text: String::new(),
        }
    }

    fn poll(&mut self) {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = crate::fsutil::read_private(&self.path) else {
            return;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len <= self.offset {
            return;
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            return;
        }
        self.offset += buf.len() as u64;
        self.text.push_str(&String::from_utf8_lossy(&buf));
        if self.text.len() > 64 * 1024 {
            let mut cut = self.text.len() - 32 * 1024;
            while !self.text.is_char_boundary(cut) {
                cut -= 1;
            }
            self.text.drain(..cut);
        }
    }

    /// The VMM emits compact JSON (`{"event":"running",...}`).
    pub(crate) fn has_event(&mut self, kind: &str) -> bool {
        self.poll();
        self.text.contains(&format!("\"event\":\"{kind}\""))
    }
}
