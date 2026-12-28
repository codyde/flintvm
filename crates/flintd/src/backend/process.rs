//! Real backend: one `flintvm-vmm` process per VM.
//!
//! Spawn uses today's flags with **absolute** paths. Control requests follow
//! PROTOCOL.md §3 (`info`, `pause`, `resume`, `snapshot`, `stop`). Readiness uses
//! the guest→host push on `<vsock-uds>_5253` when available and always confirms
//! with an agent `ping`; restores are followed by `sync` (clock + entropy) before
//! the VM is reported ready.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use flint_agent_client::{AgentClient, ReadyListener};
use serde_json::json;

use super::{NetActivity, Ready, SnapshotOutcome, StartSpec, VmmBackend, tail_of};
use crate::config::Config;
use crate::control;
use crate::error::{DResult, DaemonError};

pub struct ProcessBackend {
    bin: Option<PathBuf>,
    children: Mutex<HashMap<u32, Child>>,
    exits: Mutex<HashMap<u32, i32>>,
    ready: Mutex<HashMap<String, std::sync::Arc<ReadyListener>>>,
}

impl ProcessBackend {
    pub fn new(cfg: &Config) -> Self {
        let bin = cfg.vmm_bin.clone().or_else(default_vmm_path);
        Self {
            bin,
            children: Mutex::new(HashMap::new()),
            exits: Mutex::new(HashMap::new()),
            ready: Mutex::new(HashMap::new()),
        }
    }

    fn bin(&self) -> DResult<&Path> {
        match &self.bin {
            Some(p) => Ok(p),
            None => Err(DaemonError::unavailable(
                "flintvm-vmm was not found",
                "build it with `cargo build --release -p flint-vmm-bin`, sign it (`codesign -s - -f --entitlements flint.entitlements target/release/flintvm-vmm`), then put it on PATH or set FLINTVM_VMM",
            )),
        }
    }

    fn note_exit(&self, pid: u32) -> Option<i32> {
        self.exits.lock().unwrap().remove(&pid)
    }

    fn take_ready(&self, vm_id: &str) -> Option<std::sync::Arc<ReadyListener>> {
        self.ready.lock().unwrap().remove(vm_id)
    }
}

/// `flintvm-vmm` next to the daemon binary, else on PATH.
fn default_vmm_path() -> Option<PathBuf> {
    for dir in flint_api::exe_dirs() {
        let candidate = dir.join("flintvm-vmm");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("flintvm-vmm"))
            .find(|p| p.is_file())
    })
}

/// A `flintvm-vmm` command line, or a pre-0.2 `flint-vmm` one.
pub(crate) fn is_vmm_command(command: &str) -> bool {
    command.contains("flintvm-vmm") || command.contains("flint-vmm")
}

pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Guard against pid reuse when adopting: only treat it as ours if the process
/// looks like flintvm-vmm.
pub(crate) fn pid_is_flint_vmm(pid: u32) -> bool {
    if let Some(comm) = super::cmd_stdout("ps", &["-p", &pid.to_string(), "-o", "comm="]) {
        return is_vmm_command(&comm);
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            return is_vmm_command(&String::from_utf8_lossy(&cmdline));
        }
    }
    true
}

/// Total CPU time of `pid` in milliseconds (user + system). Best effort.
#[cfg(target_os = "macos")]
fn process_cpu_time_ms(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V4,
            &mut info as *mut libc::rusage_info_v4 as *mut libc::rusage_info_t,
        )
    };
    if rc != 0 {
        return None;
    }
    Some((info.ri_user_time + info.ri_system_time) / 1_000_000)
}

#[cfg(target_os = "linux")]
fn process_cpu_time_ms(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After comm: state(3), ppid(4), ... utime(14), stime(15) => indices 11, 12.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let tck = if tck > 0 { tck as u64 } else { 100 };
    Some((utime + stime).saturating_mul(1000) / tck)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_cpu_time_ms(_pid: u32) -> Option<u64> {
    None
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
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    !pid_alive(pid)
}

/// Connect and ping, retrying every 5 ms until `deadline`.
#[allow(unused_assignments)]
/// Ask the agent for its capability list (`ping` reply features).
async fn probe_agent_features(uds: &Path) -> DResult<Vec<String>> {
    let uds = uds.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<String>> {
        let mut c = AgentClient::connect_timeout(&uds, Duration::from_secs(2))?;
        c.set_timeout(Some(Duration::from_secs(2)))?;
        Ok(c.ping()?.features)
    })
    .await
    .map_err(|e| DaemonError::internal(format!("agent features task: {e}")))?;
    res.map_err(|e| {
        DaemonError::internal(format!("could not query guest agent capabilities: {e}"))
            .with_hint("the guest agent may be too old or unresponsive; check `flintvm logs NAME`")
    })
}

async fn ping_until(uds: &Path, deadline: Instant) -> std::io::Result<AgentClient> {
    #[allow(unused_assignments)]
    let mut last = None;
    loop {
        let uds = uds.to_path_buf();
        let attempt = tokio::task::spawn_blocking(move || {
            let mut c = AgentClient::connect_timeout(&uds, Duration::from_millis(800))?;
            c.set_timeout(Some(Duration::from_millis(600)))?;
            c.ping().map(|_| c)
        })
        .await;
        match attempt {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(e)) => last = Some(e),
            Err(e) => last = Some(std::io::Error::other(e.to_string())),
        }
        if Instant::now() >= deadline {
            return Err(last.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "agent did not answer ping")
            }));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Actionable text for a boot failure: the first panic/init/fatal line we can
/// find, then a short console tail. Never empty.
fn failure_hint(spec: &StartSpec, detail: &str) -> String {
    let console = tail_of(&spec.console_log, 16 * 1024);
    let vmm = tail_of(&spec.vmm_log, 8 * 1024);
    let mut cause = None;
    for line in console.lines().chain(vmm.lines()) {
        let lower = line.to_ascii_lowercase();
        if lower.contains("kernel panic")
            || lower.contains("panic - not syncing")
            || lower.contains("requested init")
            || lower.contains("panicked at")
            || lower.contains("fatal")
            || lower.contains("error:")
        {
            cause = Some(line.trim().to_string());
            break;
        }
    }
    let tail: Vec<&str> = console
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut out = String::new();
    if !detail.is_empty() {
        out.push_str(detail);
        out.push('\n');
    }
    if let Some(cause) = cause {
        out.push_str(&cause);
        out.push('\n');
    }
    if !tail.is_empty() {
        out.push_str("console tail:\n");
        out.push_str(&tail.join("\n"));
        out.push('\n');
    }
    if out.trim().is_empty() {
        out.push_str(&format!(
            "run `flintvm logs {}` for the guest console and `flintvm logs {} --vmm` for VMM diagnostics",
            spec.name, spec.name
        ));
    } else {
        out.push_str(&format!(
            "`flintvm logs {}` shows the full output",
            spec.name
        ));
    }
    out
}

fn net_args(spec: &StartSpec) -> DResult<Vec<String>> {
    let mode = spec.net.as_deref().unwrap_or("none").trim();
    match mode {
        "user" | "full" => Ok(vec!["--net".into(), "user".into()]),
        // Plain `--net none` boots with no network device at all (stronger than
        // a policy). Only a VM attached to a named network keeps the userspace
        // NIC with policy `none`, so same-network peers work while all other
        // egress stays blocked.
        "none" if spec.network_config.is_some() => Ok(vec![
            "--net".into(),
            "user".into(),
            "--net-policy".into(),
            "none".into(),
        ]),
        "none" => Ok(vec!["--net".into(), "none".into()]),
        // Egress policies run in the userspace gateway.
        "dev" | "llm" => Ok(vec![
            "--net".into(),
            "user".into(),
            "--net-policy".into(),
            mode.into(),
        ]),
        m if m.starts_with("allow:") && m.len() > "allow:".len() => Ok(vec![
            "--net".into(),
            "user".into(),
            "--net-policy".into(),
            m.into(),
        ]),
        // A mode with host ports (`dev,host:11435`, `none,host:11435`): the
        // userspace gateway enforces both.
        m if m.contains(",host:") => Ok(vec![
            "--net".into(),
            "user".into(),
            "--net-policy".into(),
            m.into(),
        ]),
        // A JSON policy object (or @file) passes straight through to the VMM.
        m if m.starts_with('{') || (m.starts_with('@') && m.len() > 1) => Ok(vec![
            "--net".into(),
            "user".into(),
            "--net-policy".into(),
            m.into(),
        ]),
        "socket_vmnet" => {
            if spec.network_config.is_some() {
                return Err(DaemonError::conflict(
                    "named networks need the userspace network backend; socket_vmnet has no switch/directory",
                )
                .with_hint("use --net full (or none/dev/llm/allow:...) on a networked VM"));
            }
            let Some(sock) = flint_api::env::var("NET_SOCKET").filter(|s| !s.is_empty()) else {
                return Err(DaemonError::unavailable(
                    "socket_vmnet networking needs a daemon socket",
                    "set FLINTVM_NET_SOCKET=/path/to/vmnet.sock (socket_vmnet must be running as root), or use --net user",
                ));
            };
            Ok(vec!["--net-socket".into(), sock])
        }
        other => Err(DaemonError::bad_request(format!(
            "unknown network mode {other:?}"
        ))),
    }
}

/// The complete `flintvm-vmm` argument list for a boot or restore. Kept separate
/// from `start` so tests can assert device wiring (notably `--net user`) without
/// spawning a VM.
fn vmm_args(spec: &StartSpec) -> DResult<Vec<std::ffi::OsString>> {
    use std::ffi::OsString;
    let mut a: Vec<OsString> = Vec::new();
    if let Some(restore) = &spec.restore {
        a.push("--restore".into());
        a.push(OsString::from(restore));
        a.push("--store".into());
        a.push(spec.store.clone().into_os_string());
        a.push("--name".into());
        a.push(OsString::from(&spec.name));
        if let Some(id) = spec.clone_id {
            a.push("--clone-id".into());
            a.push(id.to_string().into());
        }
    } else {
        a.push("--mem".into());
        a.push(spec.mem_mib.to_string().into());
        a.push("--smp".into());
        a.push(spec.cpus.to_string().into());
        a.push("--store".into());
        a.push(spec.store.clone().into_os_string());
        a.push("--name".into());
        a.push(OsString::from(&spec.name));
        a.push("--append".into());
        a.push(OsString::from(&spec.cmdline));
    }
    a.push("--control-sock".into());
    a.push(spec.control_sock.clone().into_os_string());
    a.push("--vsock-uds".into());
    a.push(spec.vsock_uds.clone().into_os_string());
    a.push("--console-log".into());
    a.push(spec.console_log.clone().into_os_string());
    for arg in net_args(spec)? {
        a.push(OsString::from(arg));
    }
    if let Some(cfg) = &spec.network_config {
        a.push("--net-config".into());
        a.push(cfg.clone().into_os_string());
    }
    for (i, v) in spec.volumes.iter().enumerate() {
        let mut arg = format!("{}={}", flint_api::volume_tag(i), v.host);
        if v.read_only {
            arg.push_str(":ro");
        }
        a.push("--share".into());
        a.push(OsString::from(arg));
    }
    if spec.restore.is_none() {
        a.push(spec.kernel.clone().into_os_string());
        a.push(spec.rootfs.clone().into_os_string());
    }
    Ok(a)
}

/// Gate restore/fork features. Hook/env features fail closed whenever the
/// user requested them. The host-entropy reseed is fail-closed only in strict
/// mode (`FLINTVM_STRICT_RESEED=1` / config `strict_reseed`); otherwise old
/// agents fall back to the kernel's VMGenID reseed and the clone is marked
/// `rng_reseed: "vmgenid-only"`.
fn check_restore_features(features: &[String], spec: &StartSpec) -> DResult<&'static str> {
    let has = |f: &str| features.iter().any(|x| x == f);
    let want_env = !spec.fork_env.is_empty() || spec.on_fork.is_some();
    let missing = if spec.on_fork.is_some() && !has("on-fork") {
        Some("run the post-restore --on-fork hook")
    } else if want_env && !has("fork-env") {
        Some("write /run/flint/env overrides")
    } else if spec.strict_reseed && !has("rng-reseed") {
        Some("confirm the RNG reseed")
    } else {
        None
    };
    if let Some(what) = missing {
        return Err(DaemonError::unavailable(
            format!(
                "the guest agent in image {} cannot {} (older agent)",
                spec.image, what
            ),
            format!(
                "image built by an older flintvm; rebuild it: `flintvm pull {} --refresh` (or re-import an updated disk)",
                spec.image
            ),
        ));
    }
    Ok(if has("rng-reseed") {
        "confirmed"
    } else {
        "vmgenid-only"
    })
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
        for p in [
            &spec.vm_dir,
            &spec.kernel,
            &spec.rootfs,
            &spec.console_log,
            &spec.vmm_log,
            &spec.vsock_uds,
            &spec.control_sock,
        ] {
            if !p.is_absolute() {
                return Err(DaemonError::internal(format!(
                    "internal error: path {} is not absolute (flintvm-vmm needs absolute paths)",
                    p.display()
                )));
            }
        }
        std::fs::create_dir_all(&spec.vm_dir)?;
        if let Some(dir) = spec.vsock_uds.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let _ = std::fs::remove_file(&spec.control_sock);
        let _ = std::fs::remove_file(&spec.vsock_uds);
        let _ = std::fs::remove_file(flint_agent_client::ready_socket_path(&spec.vsock_uds));

        // Bind the readiness push listener *before* the VMM can start.
        if spec.expect_agent || spec.restore.is_none() {
            match ReadyListener::bind(&spec.vsock_uds) {
                Ok(l) => {
                    self.ready
                        .lock()
                        .unwrap()
                        .insert(spec.vm_id.clone(), std::sync::Arc::new(l));
                }
                Err(e) => tracing::warn!(vm = %spec.name, "readiness listener unavailable: {e}"),
            }
        }

        let mut cmd = Command::new(&bin);
        cmd.args(vmm_args(spec)?);
        let vmm_log = crate::fsutil::create_private(&spec.vmm_log)?;
        let vmm_err = vmm_log.try_clone()?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(vmm_log))
            .stderr(Stdio::from(vmm_err))
            .current_dir(&spec.vm_dir);
        tracing::info!(
            vm = %spec.name,
            restore = ?spec.restore,
            net = ?spec.net,
            "spawning {}",
            bin.display()
        );
        let child = cmd.spawn().map_err(|e| {
            DaemonError::unavailable(
                format!("could not start flintvm-vmm ({}): {e}", bin.display()),
                "check that the binary is signed for Hypervisor.framework: `codesign -s - -f --entitlements flint.entitlements <flintvm-vmm>`",
            )
        })?;
        let pid = child.id();
        self.children.lock().unwrap().insert(pid, child);
        let _ = crate::fsutil::create_private(&spec.vm_dir.join("pid"))
            .and_then(|mut f| writeln!(f, "{pid}"));
        Ok(pid)
    }

    async fn wait_ready(&self, spec: &StartSpec, pid: u32) -> DResult<Ready> {
        let started = Instant::now();
        let timeout = Duration::from_millis(spec.boot_timeout_ms.max(1_000));
        let deadline = started + timeout;
        let mut watch = super::EventWatch::new(&spec.vmm_log);

        let dead_error = |backend: &Self, detail: String| {
            let code = backend.note_exit(pid);
            DaemonError::internal(format!(
                "flintvm-vmm exited before the guest was ready{}",
                code.map(|c| format!(" (exit {c})")).unwrap_or_default()
            ))
            .with_hint(failure_hint(spec, &detail))
        };

        if let Some(restore) = &spec.restore {
            // A restore resumes without re-running init. Wait briefly for the
            // VMM to report `running` (it takes ~20 ms); connecting before the
            // vsock device is live leaves the CONNECT waiting for the guest and
            // costs ~100 ms per attempt. Then a single agent op (`sync` with
            // hostname) proves readiness and reseeds clock/RNG.
            let mut running_ms = None;
            let event_cap = started + Duration::from_millis(40);
            while Instant::now() < event_cap {
                if watch.has_event("running") {
                    running_ms = Some(started.elapsed().as_millis() as u64);
                    break;
                }
                if !self.is_alive(spec, pid).await {
                    return Err(dead_error(self, format!("while restoring {restore}")));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let uds = spec.vsock_uds.clone();
            let name = spec.name.clone();
            let secrets = spec.secrets.clone();
            let on_fork = spec.on_fork.clone();
            // Only send /run/flint/env (and require fork-env) when the user
            // actually asked for env overrides (or a hook, which may use them).
            let want_env = !spec.fork_env.is_empty() || on_fork.is_some();
            let fork_env = want_env.then(|| spec.fork_env.clone());
            let fork_index = spec.fork_index;
            let fork_parent = spec.fork_parent.clone();
            let fork_name = Some(name.clone());
            let sync_deadline = Instant::now() + timeout;
            let mut sync = tokio::task::spawn_blocking(move || {
                #[allow(unused_assignments)]
                let mut last: Option<std::io::Error> = None;
                let mut attempt_no = 0u32;
                loop {
                    attempt_no += 1;
                    let attempt = (|| -> std::io::Result<()> {
                        // A restored guest can briefly not service its vsock
                        // listener. Bound each attempt tightly and retry: a
                        // long connect timeout turns a missed fast path into a
                        // multi-second fork.
                        let mut c = AgentClient::connect_timeout(&uds, Duration::from_millis(250))?;
                        c.set_timeout(Some(Duration::from_millis(500)))?;
                        c.sync_restore(
                            Some(name.clone()),
                            secrets.clone(),
                            on_fork.clone(),
                            fork_env.clone(),
                            fork_index,
                            fork_parent.clone(),
                            fork_name.clone(),
                        )
                    })();
                    match attempt {
                        Ok(()) => {
                            if attempt_no > 1 {
                                tracing::debug!(
                                    vm = %name,
                                    attempts = attempt_no,
                                    "restore sync needed retries"
                                );
                            }
                            return Ok::<(), std::io::Error>(());
                        }
                        Err(e) => {
                            if attempt_no <= 5 {
                                tracing::debug!(
                                    vm = %name,
                                    attempt = attempt_no,
                                    error = %e,
                                    "restore sync not ready; retrying"
                                );
                            }
                            last = Some(e);
                        }
                    }
                    if Instant::now() >= sync_deadline {
                        return Err(last.unwrap_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "agent sync timed out",
                            )
                        }));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            let wait = async {
                loop {
                    tokio::select! {
                        r = &mut sync => {
                            break r.map_err(|e| {
                                DaemonError::internal(format!("agent sync task: {e}"))
                            })
                        }
                        // Liveness is a backstop; the sync task itself reports
                        // a dead VMM. Polling `waitpid` every millisecond for
                        // every clone in a big fork adds avoidable contention.
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {
                            if !self.is_alive(spec, pid).await {
                                return Err(dead_error(self, format!("while restoring {restore}")));
                            }
                        }
                    }
                }
            };
            let joined = tokio::time::timeout(timeout + Duration::from_secs(1), wait)
                .await
                .map_err(|_| DaemonError::internal("agent sync timed out after restore"))??;
            joined.map_err(|e| {
                DaemonError::internal(format!("agent sync failed after restore: {e}"))
                    .with_hint(format!(
                        "inspect `flintvm logs {}`; if the image bakes an older flint-agent, rebuild it with `flintvm pull {} --refresh`",
                        spec.name, spec.image
                    ))
            })?;
            // Confirm the agent actually supports an immediate CRNG reseed
            // (RNDADDENTROPY + RNDRESEEDCRNG) and any fork features we asked
            // for. Old agents silently ignore extra sync fields, so the
            // feature list is what makes this fail closed.
            let features = probe_agent_features(&spec.vsock_uds).await?;
            let reseed = check_restore_features(&features, spec)?;
            if reseed == "vmgenid-only" {
                tracing::warn!(
                    vm = %spec.name,
                    image = %spec.image,
                    "clone RNG reseeded by kernel VMGenID only; rebuild the image (flintvm pull {} --refresh) for host-entropy reseed",
                    spec.image
                );
            }
            let boot_ms = started.elapsed().as_millis() as u64;
            let running_ms = running_ms.unwrap_or(boot_ms).min(boot_ms);
            return Ok(Ready {
                boot_ms,
                agent: true,
                pid,
                vmm_running_ms: Some(running_ms),
                agent_ready_ms: Some(boot_ms.saturating_sub(running_ms)),
                features,
                rng_reseed: Some(reseed.to_string()),
            });
        }

        // Cold boot: wait until the vCPUs are executing, then race the guest's
        // readiness push against a ping. Either proves the agent is up; the push
        // usually wins and avoids a vsock round trip on the critical path.
        let listener = self.take_ready(&spec.vm_id);
        let run_deadline = deadline.min(Instant::now() + Duration::from_secs(3));
        let mut running_ms = None;
        while Instant::now() < run_deadline {
            if watch.has_event("running") {
                running_ms = Some(started.elapsed().as_millis() as u64);
                break;
            }
            if !self.is_alive(spec, pid).await {
                return Err(dead_error(self, String::new()));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let agent_start = Instant::now();

        let push_uds = spec.vsock_uds.clone();
        let push = async move {
            let Some(listener) = listener else {
                std::future::pending::<()>().await;
                return;
            };
            loop {
                let l = std::sync::Arc::clone(&listener);
                if let Ok(Ok(_)) =
                    tokio::task::spawn_blocking(move || l.wait(1, Duration::from_millis(100))).await
                {
                    return;
                }
            }
        };
        let ping = ping_until(&spec.vsock_uds, deadline);
        tokio::pin!(push);
        tokio::pin!(ping);
        let ready = tokio::select! {
            _ = &mut push => Ok(true),
            r = &mut ping => r.map(|_| true),
        };
        match ready {
            Ok(_) => {
                let agent_ready_ms = agent_start.elapsed().as_millis() as u64;
                let uds = push_uds;
                let name = spec.name.clone();
                if let Some(secrets) = spec.secrets.clone() {
                    let s_uds = uds.clone();
                    let delivered = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                        let mut c = AgentClient::connect_timeout(&s_uds, Duration::from_secs(2))?;
                        c.set_timeout(Some(Duration::from_secs(2)))?;
                        c.set_secrets(secrets)
                    })
                    .await
                    .map_err(|e| DaemonError::internal(format!("secrets task: {e}")))?;
                    delivered.map_err(|e| {
                        DaemonError::internal(format!(
                            "guest reported ready but secrets could not be installed: {e}"
                        ))
                    })?;
                } else {
                    tokio::spawn(async move {
                        let check = tokio::task::spawn_blocking(move || {
                            let mut c = AgentClient::connect_timeout(&uds, Duration::from_secs(2))?;
                            c.set_timeout(Some(Duration::from_secs(2)))?;
                            c.ping()
                        })
                        .await;
                        if !matches!(check, Ok(Ok(_))) {
                            tracing::warn!(vm = %name, "guest reported ready but a follow-up ping failed");
                        }
                    });
                }
                let features = if spec.volumes.is_empty() {
                    Vec::new()
                } else {
                    probe_agent_features(&spec.vsock_uds).await?
                };
                Ok(Ready {
                    boot_ms: started.elapsed().as_millis() as u64,
                    agent: true,
                    pid,
                    vmm_running_ms: running_ms,
                    agent_ready_ms: Some(agent_ready_ms),
                    features,
                    rng_reseed: None,
                })
            }
            Err(e) => {
                if !self.is_alive(spec, pid).await {
                    return Err(dead_error(self, String::new()));
                }
                Err(DaemonError::internal(format!(
                    "guest did not become ready within {} ms: {e}",
                    timeout.as_millis()
                ))
                .with_hint(failure_hint(spec, "")))
            }
        }
    }

    async fn stop(&self, spec: &StartSpec, pid: u32) -> DResult<()> {
        // Prefer a graceful guest poweroff: the agent syncs and powers off so
        // the guest page cache is flushed, and the VMM fsyncs the disk on exit.
        // Falls through to the control stop / signals for dead or agent-less VMs.
        let uds = spec.vsock_uds.clone();
        let graceful = tokio::task::spawn_blocking(move || -> bool {
            match AgentClient::connect_timeout(&uds, Duration::from_millis(300)) {
                Ok(mut c) => c.shutdown(false).is_ok(),
                Err(_) => false,
            }
        })
        .await
        .unwrap_or(false);
        if graceful && wait_dead(pid, Duration::from_secs(4)).await {
            self.cleanup(spec);
            return Ok(());
        }
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "stop"}),
            Duration::from_secs(2),
        )
        .await;
        let acked = reply
            .as_ref()
            .ok()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            == Some(true);
        if acked && wait_dead(pid, Duration::from_secs(5)).await {
            self.cleanup(spec);
            return Ok(());
        }
        if !acked {
            tracing::warn!(vm = %spec.name, "control stop unavailable, terminating process");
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

    async fn pause(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "pause"}),
            Duration::from_secs(2),
        )
        .await
        .map_err(|e| DaemonError::internal(format!("pause failed: {e}")))?;
        if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(())
        } else {
            Err(DaemonError::conflict(format!(
                "the VMM refused to pause: {}",
                reply
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown reason")
            )))
        }
    }

    async fn resume(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "resume"}),
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| DaemonError::internal(format!("resume failed: {e}")))?;
        if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            Ok(())
        } else {
            Err(DaemonError::conflict(format!(
                "the VMM refused to resume: {}",
                reply
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown reason")
            )))
        }
    }

    async fn snapshot(&self, spec: &StartSpec, name: &str) -> DResult<SnapshotOutcome> {
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "snapshot", "name": name}),
            Duration::from_secs(120),
        )
        .await
        .map_err(|e| {
            DaemonError::internal(format!("snapshot request failed: {e}"))
                .with_hint("the VM must be running; `flintvm logs` shows the console")
        })?;
        if reply.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(DaemonError::internal(format!(
                "snapshot failed: {}",
                reply
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown reason")
            )));
        }
        let path = reply
            .get("path")
            .and_then(|p| p.as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| spec.store.join("snapshots").join(name));
        let ms = reply.get("ms").and_then(|m| m.as_u64()).unwrap_or(0);
        let manifest = path.join("manifest.json");
        let parsed = std::fs::read(&manifest)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok());
        let kind = parsed
            .as_ref()
            .and_then(|v| {
                v.get("snapshot_type")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_ascii_lowercase())
            })
            .unwrap_or_else(|| "full".into());
        let parent = parsed
            .as_ref()
            .and_then(|v| v.get("parent").and_then(|p| p.as_str()).map(str::to_string));
        Ok(SnapshotOutcome {
            path,
            kind,
            parent,
            ms,
        })
    }

    fn cpu_time_ms(&self, _spec: &StartSpec, pid: u32) -> Option<u64> {
        process_cpu_time_ms(pid)
    }

    async fn net_activity(&self, spec: &StartSpec) -> Option<NetActivity> {
        if matches!(spec.net.as_deref(), None | Some("none")) && spec.network_config.is_none() {
            return None;
        }
        let reply = control::request(
            &spec.control_sock,
            &json!({"op": "stats"}),
            Duration::from_millis(750),
        )
        .await
        .ok()?;
        if reply.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return None;
        }
        let g = |k: &str| reply.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        Some(NetActivity {
            rx_bytes: g("net_rx_bytes"),
            tx_bytes: g("net_tx_bytes"),
            open_conns: g("net_open_conns"),
            open_flows: g("net_open_flows"),
        })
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

    async fn connect_guest(
        &self,
        spec: &StartSpec,
        port: u32,
    ) -> std::io::Result<super::BoxStream> {
        super::vsock_connect(&spec.vsock_uds, port)
            .await
            .map(|s| Box::new(s) as super::BoxStream)
    }
}

#[allow(dead_code)]
fn atomic_counter() -> AtomicU32 {
    AtomicU32::new(0)
}

#[allow(dead_code)]
fn tail(path: &Path) -> String {
    tail_of(path, 4096)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_policy_specs_map_to_vmm_flags() {
        let args = |net: &str| -> Vec<String> {
            let spec = StartSpec {
                net: Some(net.into()),
                ..Default::default()
            };
            net_args(&spec).unwrap()
        };
        assert_eq!(args("full"), vec!["--net", "user"]);
        assert_eq!(args("user"), vec!["--net", "user"]);
        assert_eq!(args("none"), vec!["--net", "none"]);
        assert_eq!(args("dev"), vec!["--net", "user", "--net-policy", "dev"]);
        assert_eq!(args("llm"), vec!["--net", "user", "--net-policy", "llm"]);
        assert_eq!(
            args("none,host:11435"),
            vec!["--net", "user", "--net-policy", "none,host:11435"],
            "host ports need the userspace gateway even without egress"
        );
        assert_eq!(
            args("allow:github.com,pypi.org"),
            vec!["--net", "user", "--net-policy", "allow:github.com,pypi.org"]
        );
        assert_eq!(
            args(r#"{"mode":"full","allow_lan":true}"#),
            vec![
                "--net",
                "user",
                "--net-policy",
                r#"{"mode":"full","allow_lan":true}"#
            ]
        );
        assert_eq!(
            args("@/tmp/policy.json"),
            vec!["--net", "user", "--net-policy", "@/tmp/policy.json"]
        );
        let bad = StartSpec {
            net: Some("allow:".into()),
            ..Default::default()
        };
        assert!(net_args(&bad).is_err());
        let bogus = StartSpec {
            net: Some("bogus".into()),
            ..Default::default()
        };
        assert!(net_args(&bogus).is_err());
    }

    #[test]
    fn default_create_passes_net_user() {
        let spec = StartSpec {
            name: "imported".into(),
            image: "hatchway-base".into(),
            net: Some("user".into()),
            ports: vec![flint_api::PortMapping {
                host: 2222,
                guest: 22,
                protocol: None,
                bind: None,
                stride: None,
            }],
            ..Default::default()
        };
        let got: Vec<String> = vmm_args(&spec)
            .unwrap()
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(got.windows(2).any(|w| w == ["--net", "user"]), "{got:?}");
    }

    #[test]
    fn volumes_become_share_args() {
        let spec = StartSpec {
            volumes: vec![
                flint_api::Volume {
                    host: "/tmp/rw".into(),
                    guest: "/work".into(),
                    read_only: false,
                },
                flint_api::Volume {
                    host: "/tmp/ro".into(),
                    guest: "/src".into(),
                    read_only: true,
                },
            ],
            ..Default::default()
        };
        let got: Vec<String> = vmm_args(&spec)
            .unwrap()
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            got.windows(2).any(|w| w == ["--share", "vol0=/tmp/rw"]),
            "{got:?}"
        );
        assert!(
            got.windows(2).any(|w| w == ["--share", "vol1=/tmp/ro:ro"]),
            "{got:?}"
        );
    }

    #[test]
    fn restore_feature_gate_policy_for_old_agents() {
        // Default (non-strict): old agents without rng-reseed are allowed for a
        // plain fork, marked vmgenid-only.
        let mut spec = StartSpec {
            image: "oldimg".into(),
            fork_index: Some(0),
            ..Default::default()
        };
        assert_eq!(
            check_restore_features(&["virtiofs-mounts".into()], &spec).unwrap(),
            "vmgenid-only"
        );
        // Strict mode keeps fail-closed for the reseed.
        spec.strict_reseed = true;
        let err = check_restore_features(&["virtiofs-mounts".into()], &spec).unwrap_err();
        assert!(err.body.error.contains("RNG reseed"), "{}", err.body.error);
        assert!(
            err.body
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("flintvm pull oldimg --refresh")
        );
        spec.strict_reseed = false;

        // on-fork / env requests always require their features, even non-strict.
        spec.on_fork = Some("echo hi".into());
        let err = check_restore_features(&["virtiofs-mounts".into()], &spec).unwrap_err();
        assert!(
            err.body.error.contains("--on-fork hook"),
            "{}",
            err.body.error
        );
        let ok = vec![
            "rng-reseed".to_string(),
            "on-fork".to_string(),
            "fork-env".to_string(),
        ];
        assert_eq!(check_restore_features(&ok, &spec).unwrap(), "confirmed");
        spec.on_fork = None;
        spec.fork_env = [("DB".to_string(), "x".to_string())].into();
        assert!(check_restore_features(&["on-fork".to_string()], &spec).is_err());
        assert_eq!(
            check_restore_features(&["fork-env".to_string()], &spec).unwrap(),
            "vmgenid-only"
        );
        // Plain fork with an old agent that lacks fork-env is fine too.
        spec.fork_env.clear();
        assert_eq!(check_restore_features(&[], &spec).unwrap(), "vmgenid-only");
    }

    #[test]
    fn explicit_net_none_has_no_nic_without_a_network() {
        let spec = StartSpec {
            net: Some("none".into()),
            ..Default::default()
        };
        let got: Vec<String> = vmm_args(&spec)
            .unwrap()
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(got.windows(2).any(|w| w == ["--net", "none"]), "{got:?}");
        assert!(!got.windows(2).any(|w| w == ["--net", "user"]), "{got:?}");
        assert!(!got.iter().any(|a| a == "--net-policy"), "{got:?}");
        assert!(
            !got.windows(2)
                .any(|w| w == ["--net-config", "/tmp/vm/net.json"]),
            "{got:?}"
        );
    }

    #[test]
    fn network_config_with_net_none_keeps_userspace_nic_policy_none() {
        let spec = StartSpec {
            net: Some("none".into()),
            network_config: Some(PathBuf::from("/tmp/vm/net.json")),
            ..Default::default()
        };
        let got: Vec<String> = vmm_args(&spec)
            .unwrap()
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(got.windows(2).any(|w| w == ["--net", "user"]), "{got:?}");
        assert!(
            got.windows(2).any(|w| w == ["--net-policy", "none"]),
            "{got:?}"
        );
        assert!(
            got.windows(2)
                .any(|w| w == ["--net-config", "/tmp/vm/net.json"]),
            "{got:?}"
        );
    }
}
