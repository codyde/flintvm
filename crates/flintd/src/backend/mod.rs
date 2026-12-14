//! VM backends. The daemon owns lifecycle and state; a backend owns the thing
//! that actually runs a guest. Two implementations:
//!
//! - [`process::ProcessBackend`] spawns one `flint-vmm` process per VM (HVF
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

use crate::error::DResult;

/// Everything a backend needs to boot or restore one VM.
#[derive(Debug, Clone)]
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
    /// Guest console (what `flint logs` shows).
    pub console_log: PathBuf,
    /// VMM diagnostics + machine-readable events.
    pub vmm_log: PathBuf,
    /// Snapshot name to restore, instead of a cold boot.
    pub restore: Option<String>,
    pub env: BTreeMap<String, String>,
    pub ports: Vec<flint_api::PortMapping>,
    /// "user", "socket_vmnet" or "none".
    pub net: Option<String>,
    /// How long to wait for the guest before declaring boot failure.
    pub boot_timeout_ms: u64,
    /// Restores of an agent-image snapshot must see the agent answer; bootstrap
    /// images (spike init) do not have one.
    pub expect_agent: bool,
}

#[derive(Debug, Clone)]
pub struct Ready {
    pub boot_ms: u64,
    /// True if the real guest agent answered on its vsock port.
    pub agent: bool,
    pub pid: u32,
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

    /// True while the VM's process (and therefore the guest) is alive.
    async fn is_alive(&self, spec: &StartSpec, pid: u32) -> bool;
    /// Exit code if the backend has reaped the process.
    async fn exit_code(&self, pid: u32) -> Option<i32>;

    /// Remove sockets and other ephemeral files after the process is gone.
    fn cleanup(&self, spec: &StartSpec) {
        let _ = std::fs::remove_file(&spec.control_sock);
        let ready = flint_agent_client::ready_socket_path(&spec.vsock_uds);
        let _ = std::fs::remove_file(&ready);
        if let Some(dir) = spec.vsock_uds.parent() {
            if let Ok(entries) = std::fs::read_dir(dir) {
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
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes as u64);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Does the log contain a machine-readable VMM event of this kind?
pub(crate) fn has_event(path: &std::path::Path, kind: &str) -> bool {
    tail_of(path, 64 * 1024)
        .lines()
        .filter(|l| l.starts_with('{'))
        .any(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v.get("event").and_then(|e| e.as_str()).map(|e| e == kind))
                .unwrap_or(false)
        })
}

/// Last few non-event lines of a VMM log, for error hints.
pub(crate) fn log_tail_text(path: &std::path::Path, max_bytes: usize) -> String {
    tail_of(path, max_bytes)
        .lines()
        .filter(|l| !l.trim_start().starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n")
}
