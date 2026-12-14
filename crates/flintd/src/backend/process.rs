//! Real backend: one `flint-vmm` process per VM.
//!
//! Spawn matches today's CLI (`--mem/--smp/--store/--name/--control-sock/
//! --vsock-uds/--append KERNEL ROOTFS`, `--restore SNAP` for restores). Control
//! requests follow PROTOCOL.md §3; because the VMM is growing those ops in
//! parallel, unsupported ops fall back to signals (and the legacy
//! `{"action":"snapshot"}` form) instead of failing the user.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;

use super::{Marker, Ready, SnapshotOutcome, StartSpec, VmmBackend, console_marker, tail_of};
use crate::agent::{self, BoxStream};
use crate::config::Config;
use crate::control;
use crate::error::{DResult, DaemonError};

pub struct ProcessBackend {
    bin: Option<PathBuf>,
    children: Mutex<HashMap<u32, Child>>,
    exits: Mutex<HashMap<u32, i32>>,
}

impl ProcessBackend {
    pub fn new(cfg: &Config) -> Self {
        let bin = cfg.vmm_bin.clone().or_else(default_vmm_path);
        Self { bin, children: Mutex::new(HashMap::new()), exits: Mutex::new(HashMap::new()) }
    }

    fn bin(&self) -> DResult<&Path> {
        match &self.bin {
            Some(p) => Ok(p),
            None => Err(DaemonError::unavailable(
                "flint-vmm was not found",
                "build it with `cargo build --release -p flint-vmm-bin`, sign it (`codesign -s - -f --entitlements flint.entitlements target/release/flint-vmm`), then put it on PATH or set FLINT_VMM",
            )),
        }
    }

    fn note_exit(&self, pid: u32) -> Option<i32> {
        self.exits.lock().unwrap().remove(&pid)
    }
}

/// `flint-vmm` next to the daemon binary, else on PATH.
fn default_vmm_path() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("flint-vmm");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("flint-vmm"))
            .find(|p| p.is_file())
    })
}

pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Guard against pid reuse when adopting: only treat it as ours if the process
/// looks like flint-vmm.
pub(crate) fn pid_is_flint_vmm(pid: u32) -> bool {
    if let Some(comm) = super::cmd_stdout("ps", &["-p", &pid.to_string(), "-o", "comm="]) {
        return comm.contains("flint-vmm");
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            return String::from_utf8_lossy(&cmdline).contains("flint-vmm");
        }
    }
    // If we cannot inspect it, trust the pid file.
    true
}

fn signal(pid: u32, sig: i32) {
    if pid > 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

async fn wait_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    !pid_alive(pid)
}

#[async_trait]
impl VmmBackend for ProcessBackend {
    fn name(&self) -> &'static str {
        "process"
    }

    fn path(&self) -> Option<String> {
        self.bin.as_ref().map(|p| p.display().to_string())
    }

    async fn start(&self, spec: &StartSpec) -> DResult<u32> {
        let bin = self.bin()?.to_path_buf();
        std::fs::create_dir_all(&spec.vm_dir)?;
        let _ = std::fs::remove_file(&spec.control_sock);
        let _ = std::fs::remove_file(&spec.vsock_uds);

        let mut cmd = Command::new(&bin);
        if let Some(restore) = &spec.restore {
            cmd.arg("--restore")
                .arg(restore)
                .arg("--store")
                .arg(&spec.store)
                .arg("--name")
                .arg(&spec.name);
        } else {
            cmd.arg("--mem")
                .arg(spec.mem_mib.to_string())
                .arg("--smp")
                .arg(spec.cpus.to_string())
                .arg("--store")
                .arg(&spec.store)
                .arg("--name")
                .arg(&spec.name)
                .arg("--append")
                .arg(&spec.cmdline);
        }
        cmd.arg("--control-sock")
            .arg(&spec.control_sock)
            .arg("--vsock-uds")
            .arg(&spec.vsock_uds);
        if spec.restore.is_none() {
            // Positional kernel + rootfs, last.
            cmd.arg(&spec.kernel).arg(&spec.rootfs);
        }
        let console = std::fs::File::create(&spec.console_log)?;
        let console_err = console.try_clone()?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(console))
            .stderr(Stdio::from(console_err))
            .current_dir(&spec.vm_dir);
        tracing::info!(
            vm = %spec.name,
            restore = ?spec.restore,
            "spawning {}",
            bin.display()
        );
        let child = cmd.spawn().map_err(|e| {
            DaemonError::unavailable(
                format!("could not start flint-vmm ({}): {e}", bin.display()),
                "check that the binary is signed for Hypervisor.framework: `codesign -s - -f --entitlements flint.entitlements <flint-vmm>`",
            )
        })?;
        let pid = child.id();
        self.children.lock().unwrap().insert(pid, child);
        let pid_file = spec.vm_dir.join("pid");
        let _ = std::fs::write(pid_file, format!("{pid}\n"));
        Ok(pid)
    }

    async fn wait_ready(&self, spec: &StartSpec, pid: u32) -> DResult<Ready> {
        let started = Instant::now();
        let timeout = Duration::from_millis(spec.boot_timeout_ms.max(1_000));
        // Do not ping while the guest is still booting: each attempt occupies a
        // vsock handshake slot and this VMM services its listener on a 200 ms
        // tick. The console marker is cheap and authoritative for "init is up";
        // only then do we ask the agent, once, with a generous timeout.
        let mut next_probe = started;
        loop {
            if !self.is_alive(spec, pid).await {
                let tail = tail_of(&spec.console_log, 4096);
                let code = self.note_exit(pid);
                return Err(DaemonError::internal(format!(
                    "flint-vmm exited before the guest was ready{}",
                    code.map(|c| format!(" (exit {c})")).unwrap_or_default()
                ))
                .with_hint(if tail.trim().is_empty() {
                    "the VMM printed nothing; check that the kernel and rootfs paths exist".to_string()
                } else {
                    format!("last console output:\n{}", tail.trim_end())
                }));
            }

            if spec.restore.is_some() {
                // A restore does not re-run init, so there is no marker. The VMM
                // answers on its control socket once the guest is resumed.
                if control::request(
                    &spec.control_sock,
                    &json!({"op": "info"}),
                    Duration::from_millis(400),
                )
                .await
                .is_ok()
                {
                    if !spec.expect_agent {
                        return Ok(Ready {
                            boot_ms: started.elapsed().as_millis() as u64,
                            agent: false,
                            pid,
                        });
                    }
                    // expect_agent: fall through and confirm the agent once.
                } else {
                    if started.elapsed() > timeout {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
            } else if let Some(marker) = console_marker(&spec.console_log) {
                if marker == Marker::Bootstrap {
                    // The spike init's listener is up as soon as it prints.
                    tracing::info!(boot_ms = started.elapsed().as_millis() as u64, "guest ready (bootstrap init)");
                    return Ok(Ready {
                        boot_ms: started.elapsed().as_millis() as u64,
                        agent: false,
                        pid,
                    });
                }
            } else if started.elapsed() < Duration::from_millis(800) {
                // No marker yet; give init a moment before falling back to the
                // agent port (for images that print nothing).
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }

            if Instant::now() >= next_probe {
                if agent::ping(&spec.vsock_uds, 5252, Duration::from_millis(1500))
                    .await
                    .is_ok()
                {
                    tracing::info!(boot_ms = started.elapsed().as_millis() as u64, "guest ready (agent)");
                    return Ok(Ready {
                        boot_ms: started.elapsed().as_millis() as u64,
                        agent: true,
                        pid,
                    });
                }
                next_probe = Instant::now() + Duration::from_millis(250);
            }

            if started.elapsed() > timeout {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let tail = tail_of(&spec.console_log, 4096);
        Err(DaemonError::internal(format!(
            "guest did not become ready within {} ms",
            timeout.as_millis()
        ))
        .with_hint(format!(
            "the VM is still running; inspect it with `flint logs {}`{}",
            spec.name,
            if tail.trim().is_empty() {
                String::new()
            } else {
                format!(" — last output:\n{}", tail.trim_end())
            }
        )))
    }

    async fn stop(&self, spec: &StartSpec, pid: u32) -> DResult<()> {
        let _ = control::request(
            &spec.control_sock,
            &json!({"op": "stop"}),
            Duration::from_millis(500),
        )
        .await;
        if wait_dead(pid, Duration::from_millis(1500)).await {
            self.cleanup(spec);
            return Ok(());
        }
        signal(pid, libc::SIGTERM);
        if wait_dead(pid, Duration::from_millis(1500)).await {
            self.cleanup(spec);
            return Ok(());
        }
        signal(pid, libc::SIGKILL);
        wait_dead(pid, Duration::from_millis(1000)).await;
        self.cleanup(spec);
        Ok(())
    }

    async fn pause(&self, spec: &StartSpec, pid: u32) -> DResult<()> {
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "pause"}),
            Duration::from_millis(500),
        )
        .await
        .ok();
        let acked = reply
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            == Some(true);
        if !acked {
            // Today's VMM has no pause op; SIGSTOP is an honest freeze.
            signal(pid, libc::SIGSTOP);
        }
        Ok(())
    }

    async fn resume(&self, spec: &StartSpec, pid: u32) -> DResult<()> {
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "resume"}),
            Duration::from_millis(500),
        )
        .await
        .ok();
        let acked = reply
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            == Some(true);
        if !acked {
            signal(pid, libc::SIGCONT);
        }
        Ok(())
    }

    async fn snapshot(&self, spec: &StartSpec, name: &str) -> DResult<SnapshotOutcome> {
        let t0 = Instant::now();
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "snapshot", "name": name}),
            Duration::from_secs(30),
        )
        .await;
        let mut ok = reply.as_ref().ok().and_then(|v| v.get("ok")).and_then(|v| v.as_bool()) == Some(true);
        if !ok {
            // Legacy control op used by ignition today.
            let legacy = control::request(
                &spec.control_sock,
                &json!({"action": "snapshot", "name": name}),
                Duration::from_secs(30),
            )
            .await;
            ok = legacy.as_ref().ok().and_then(|v| v.get("ok")).and_then(|v| v.as_bool()) == Some(true);
            if !ok {
                let detail = match (&legacy, &reply) {
                    (Err(e), _) => e.to_string(),
                    (_, Err(e)) => e.to_string(),
                    (Ok(v), _) => v.to_string(),
                };
                return Err(DaemonError::internal(format!("snapshot failed: {detail}"))
                    .with_hint("the VM must be running; try `flint logs` to see VMM output"));
            }
        }
        // Replies may be a receipt; wait for the snapshot to hit disk.
        let dir = spec.store.join("snapshots").join(name);
        let manifest = dir.join("manifest.json");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !manifest.exists() {
            if Instant::now() > deadline {
                return Err(DaemonError::internal(format!(
                    "snapshot {name:?} did not appear under {}",
                    dir.display()
                ))
                .with_hint("check `flint logs`; the guest may be wedged"));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let parsed = std::fs::read(&manifest)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok());
        let kind = parsed
            .as_ref()
            .and_then(|v| v.get("snapshot_type").and_then(|t| t.as_str()).map(|s| s.to_ascii_lowercase()))
            .unwrap_or_else(|| "full".into());
        let parent = parsed
            .as_ref()
            .and_then(|v| v.get("parent").and_then(|p| p.as_str()).map(str::to_string));
        Ok(SnapshotOutcome { path: dir, kind, parent, ms: t0.elapsed().as_millis() as u64 })
    }

    async fn is_alive(&self, _spec: &StartSpec, pid: u32) -> bool {
        {
            let mut children = self.children.lock().unwrap();
            if let Some(child) = children.get_mut(&pid) {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let code = status.code().unwrap_or(-1);
                        self.exits.lock().unwrap().insert(pid, code);
                        children.remove(&pid);
                        return false;
                    }
                    Ok(None) => return true,
                    Err(_) => return false,
                }
            }
        }
        pid_alive(pid) && pid_is_flint_vmm(pid)
    }

    async fn exit_code(&self, pid: u32) -> Option<i32> {
        self.exits.lock().unwrap().get(&pid).copied()
    }

    async fn connect_agent(&self, spec: &StartSpec, port: u32) -> std::io::Result<BoxStream> {
        agent::connect_port(&spec.vsock_uds, port)
            .await
            .map(|s| Box::new(s) as BoxStream)
    }
}
