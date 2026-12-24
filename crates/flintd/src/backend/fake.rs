//! In-process VM simulator.
//!
//! Purpose: exercise every daemon, client and CLI path — boot, readiness, exec
//! streaming, exit codes, files, snapshots, forks, logs, events — on machines
//! where HVF is unavailable. The fake guest agent listens on a real unix socket
//! and speaks real flint-proto frames, so the daemon's production agent client is
//! what gets tested.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use async_trait::async_trait;
use flint_proto::{Event, Request, read_message, write_message};
use serde_json::json;

use super::{NetActivity, Ready, SnapshotOutcome, StartSpec, VmmBackend};
use crate::error::{DResult, DaemonError};

type SecretMap = std::sync::Arc<Mutex<BTreeMap<String, String>>>;
type SecretMaps = Mutex<HashMap<String, SecretMap>>;
type ForkEnvMaps = Mutex<HashMap<String, std::sync::Arc<Mutex<BTreeMap<String, String>>>>>;

pub struct FakeBackend {
    boot_ms: u64,
    running: Mutex<HashSet<String>>,
    listeners: Mutex<HashMap<String, std::sync::Arc<AtomicBool>>>,
    secret_maps: SecretMaps,
    fork_envs: ForkEnvMaps,
    pid: u32,
}

/// VM ids whose fake guest agent rejects clearing secrets (tests).
fn scrub_failures() -> &'static Mutex<HashSet<String>> {
    static FAILURES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Make the fake guest for `vm_id` fail any attempt to clear secrets.
pub fn set_secret_scrub_failure(vm_id: &str, fail: bool) {
    let mut g = scrub_failures().lock().unwrap();
    if fail {
        g.insert(vm_id.to_string());
    } else {
        g.remove(vm_id);
    }
}

/// Simulated CPU-busy VMs for idle-detection tests: when marked busy, the
/// fake backend reports CPU time advancing with wall time.
fn fake_cpu_busy() -> &'static Mutex<HashSet<String>> {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

type FakeNetTuple = (u64, u64, u64, u64);

/// Simulated network counters `(rx_bytes, tx_bytes, open_conns, open_flows)`.
fn fake_net() -> &'static Mutex<HashMap<String, FakeNetTuple>> {
    static NET: OnceLock<Mutex<HashMap<String, FakeNetTuple>>> = OnceLock::new();
    NET.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fake_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

pub fn set_fake_cpu_busy(vm_id: &str, busy: bool) {
    let mut g = fake_cpu_busy().lock().unwrap();
    if busy {
        g.insert(vm_id.to_string());
    } else {
        g.remove(vm_id);
    }
}

pub fn set_fake_net_activity(vm_id: &str, rx_bytes: u64, tx_bytes: u64, open_conns: u64) {
    fake_net()
        .lock()
        .unwrap()
        .insert(vm_id.to_string(), (rx_bytes, tx_bytes, open_conns, 0));
}

pub fn clear_fake_activity(vm_id: &str) {
    fake_cpu_busy().lock().unwrap().remove(vm_id);
    fake_net().lock().unwrap().remove(vm_id);
}

impl FakeBackend {
    pub fn new(boot_ms: u64) -> Self {
        Self {
            boot_ms,
            running: Mutex::new(HashSet::new()),
            listeners: Mutex::new(HashMap::new()),
            secret_maps: Mutex::new(HashMap::new()),
            fork_envs: Mutex::new(HashMap::new()),
            pid: std::process::id(),
        }
    }
}

#[derive(Clone)]
struct FakeService {
    state: String,
    pid: Option<u32>,
    exit_code: Option<i32>,
    restarts: u32,
}

#[derive(Clone)]
struct GuestCtx {
    vm_id: String,
    hostname: String,
    image: String,
    env: BTreeMap<String, String>,
    fork_env: std::sync::Arc<Mutex<BTreeMap<String, String>>>,
    secrets: std::sync::Arc<Mutex<BTreeMap<String, String>>>,
    service: std::sync::Arc<Mutex<Option<FakeService>>>,
    fs: PathBuf,
    /// The VM's disk: a capable fake agent "fills" it (`grow-root`).
    rootfs: PathBuf,
}

fn append_log(path: &Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[async_trait]
impl VmmBackend for FakeBackend {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn version(&self) -> Option<String> {
        Some(format!("fake-{}", env!("CARGO_PKG_VERSION")))
    }

    async fn start(&self, spec: &StartSpec) -> DResult<u32> {
        std::fs::create_dir_all(&spec.vm_dir)?;
        std::fs::write(
            &spec.console_log,
            format!(
                "[flint-fake] booting {} ({} vCPU, {} MiB)\n[flint-fake] kernel {}\n[flint-fake] rootfs {}\nFLINT_AGENT_READY v=0.3.11 uptime_ms={}\n",
                spec.image,
                spec.cpus,
                spec.mem_mib,
                spec.kernel.display(),
                spec.rootfs.display(),
                self.boot_ms
            ),
        )?;
        std::fs::write(
            &spec.vmm_log,
            format!(
                "{}\n[flint-fake] console {}\n",
                json!({"event": "running", "restored": spec.restore.is_some(), "ms": self.boot_ms}),
                spec.console_log.display()
            ),
        )?;

        // Bind the vsock UDS and serve the agent protocol for real.
        if let Some(dir) = spec.vsock_uds.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let _ = std::fs::remove_file(&spec.vsock_uds);
        let listener = UnixListener::bind(&spec.vsock_uds).map_err(|e| {
            DaemonError::internal(format!("fake vsock bind {}: {e}", spec.vsock_uds.display()))
        })?;
        listener.set_nonblocking(true).ok();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        {
            let mut listeners = self.listeners.lock().unwrap();
            if let Some(old) = listeners.remove(&spec.vm_id) {
                old.store(true, Ordering::Relaxed);
            }
            listeners.insert(spec.vm_id.clone(), stop.clone());
        }
        let secrets = std::sync::Arc::new(Mutex::new(BTreeMap::new()));
        self.secret_maps
            .lock()
            .unwrap()
            .insert(spec.vm_id.clone(), std::sync::Arc::clone(&secrets));
        let fork_env = std::sync::Arc::new(Mutex::new(BTreeMap::new()));
        self.fork_envs
            .lock()
            .unwrap()
            .insert(spec.vm_id.clone(), std::sync::Arc::clone(&fork_env));
        let ctx = GuestCtx {
            vm_id: spec.vm_id.clone(),
            hostname: spec.name.clone(),
            image: spec.image.clone(),
            env: spec.env.clone(),
            fork_env,
            secrets,
            service: std::sync::Arc::new(Mutex::new(None)),
            fs: spec.vm_dir.join("fs"),
            rootfs: spec.rootfs.clone(),
        };
        std::fs::create_dir_all(&ctx.fs)?;
        std::thread::Builder::new()
            .name(format!("fake-vsock-{}", spec.name))
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // macOS accepted sockets inherit O_NONBLOCK from the
                            // nonblocking listener; the agent protocol needs
                            // blocking reads.
                            let _ = stream.set_nonblocking(false);
                            let ctx = ctx.clone();
                            std::thread::spawn(move || serve_agent(stream, ctx));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| DaemonError::internal(format!("fake vsock thread: {e}")))?;

        self.running.lock().unwrap().insert(spec.vm_id.clone());
        let _ = std::fs::write(spec.vm_dir.join("pid"), format!("{}\n", std::process::id()));
        Ok(self.pid)
    }

    async fn wait_ready(&self, spec: &StartSpec, pid: u32) -> DResult<Ready> {
        tokio::time::sleep(std::time::Duration::from_millis(self.boot_ms)).await;
        if let Some(secrets) = &spec.secrets {
            if let Some(map) = self.secret_maps.lock().unwrap().get(&spec.vm_id) {
                *map.lock().unwrap() = secrets.clone();
            } else {
                self.secret_maps.lock().unwrap().insert(
                    spec.vm_id.clone(),
                    std::sync::Arc::new(Mutex::new(secrets.clone())),
                );
            }
        }
        if !self.running.lock().unwrap().contains(&spec.vm_id) {
            return Err(DaemonError::internal(
                "fake VM disappeared before it was ready",
            ));
        }
        if spec.fork_index.is_some() || spec.on_fork.is_some() || !spec.fork_env.is_empty() {
            if let Some(map) = self.fork_envs.lock().unwrap().get(&spec.vm_id).cloned() {
                *map.lock().unwrap() = spec.fork_env.clone();
            }
            let record = json!({
                "command": spec.on_fork,
                "index": spec.fork_index,
                "parent": spec.fork_parent,
                "vm_name": spec.name,
                "env": spec.fork_env,
            });
            append_log(&spec.vm_dir.join("fork-hook.log"), &record.to_string());
            if let Some(cmd) = &spec.on_fork {
                append_log(
                    &spec.console_log,
                    &format!("[flint-fake] on-fork hook: {cmd}"),
                );
            }
        }
        append_log(
            &spec.console_log,
            &format!("[flint-fake] guest ready, pid {pid}"),
        );
        Ok(Ready {
            boot_ms: self.boot_ms,
            agent: true,
            pid,
            vmm_running_ms: Some(0),
            agent_ready_ms: Some(0),
            features: flint_proto::AGENT_FEATURES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            rng_reseed: Some("confirmed".into()),
        })
    }

    async fn stop(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        self.running.lock().unwrap().remove(&spec.vm_id);
        if let Some(stop) = self.listeners.lock().unwrap().remove(&spec.vm_id) {
            stop.store(true, Ordering::Relaxed);
        }
        append_log(&spec.console_log, "[flint-fake] powered off");
        append_log(
            &spec.vmm_log,
            &json!({"event": "exit", "reason": "poweroff", "ms": 0}).to_string(),
        );
        Ok(())
    }

    async fn pause(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        append_log(&spec.console_log, "[flint-fake] paused");
        Ok(())
    }

    async fn resume(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        append_log(&spec.console_log, "[flint-fake] resumed");
        Ok(())
    }

    async fn snapshot(&self, spec: &StartSpec, name: &str) -> DResult<SnapshotOutcome> {
        if !self.running.lock().unwrap().contains(&spec.vm_id) {
            return Err(DaemonError::conflict("VM is not running"));
        }
        let t0 = Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let dir = spec.store.join("snapshots").join(name);
        std::fs::create_dir_all(&dir)?;
        let manifest = serde_json::to_vec_pretty(&json!({
            "name": name,
            "snapshot_type": "Full",
            "mem_size": spec.mem_mib * 1024 * 1024,
            "vcpu_count": spec.cpus,
        }))
        .map_err(std::io::Error::other)?;
        std::fs::write(dir.join("manifest.json"), manifest)?;
        let vmstate = serde_json::to_vec(&json!({
            "magic": "flint-snapshot",
            "version": 1,
            "fake": true,
            "image": spec.image,
        }))
        .map_err(std::io::Error::other)?;
        std::fs::write(dir.join("vmstate.json"), vmstate)?;
        std::fs::write(dir.join("memory.bin"), vec![0u8; 4096])?;
        std::fs::write(dir.join("gic.bin"), vec![0u8; 256])?;
        std::fs::write(dir.join("disk.img"), b"flint-fake-disk")?;
        Ok(SnapshotOutcome {
            path: dir,
            kind: "full".into(),
            parent: None,
            ms: t0.elapsed().as_millis() as u64,
        })
    }

    fn cpu_time_ms(&self, spec: &StartSpec, _pid: u32) -> Option<u64> {
        let busy = fake_cpu_busy().lock().unwrap().contains(&spec.vm_id);
        let now = fake_epoch().elapsed().as_millis() as u64;
        Some(if busy { now } else { 0 })
    }

    async fn net_activity(&self, spec: &StartSpec) -> Option<NetActivity> {
        let g = fake_net().lock().unwrap();
        let (rx_bytes, tx_bytes, open_conns, open_flows) =
            g.get(&spec.vm_id).copied().unwrap_or_default();
        Some(NetActivity {
            rx_bytes,
            tx_bytes,
            open_conns,
            open_flows,
        })
    }

    async fn is_alive(&self, spec: &StartSpec, _pid: u32) -> bool {
        self.running.lock().unwrap().contains(&spec.vm_id)
    }

    async fn exit_code(&self, _pid: u32) -> Option<i32> {
        None
    }

    async fn connect_guest(
        &self,
        spec: &StartSpec,
        port: u32,
    ) -> std::io::Result<super::BoxStream> {
        if !self.running.lock().unwrap().contains(&spec.vm_id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "fake VM is not running",
            ));
        }
        super::vsock_connect(&spec.vsock_uds, port)
            .await
            .map(|s| Box::new(s) as super::BoxStream)
    }

    fn cleanup(&self, spec: &StartSpec) {
        if let Some(stop) = self.listeners.lock().unwrap().remove(&spec.vm_id) {
            stop.store(true, Ordering::Relaxed);
        }
        let _ = std::fs::remove_file(&spec.vsock_uds);
        let _ = std::fs::remove_file(&spec.control_sock);
        let _ = std::fs::remove_file(flint_agent_client::ready_socket_path(&spec.vsock_uds));
    }
}

// ---------------------------------------------------------------------------
// Fake guest agent (real frames over the unix socket)
// ---------------------------------------------------------------------------

/// Consume frames the client may still be writing before the socket closes.
///
/// Closing a unix socket with unread data makes macOS send a reset, which can
/// discard the final frames we just wrote. Drain briefly first.
fn drain(rd: &mut BufReader<UnixStream>) {
    let _ = rd
        .get_ref()
        .set_read_timeout(Some(std::time::Duration::from_millis(200)));
    while let Ok(Some(_)) = read_message::<_, Request>(rd) {}
}

fn serve_agent(stream: UnixStream, ctx: GuestCtx) {
    let mut rd = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() || !line.starts_with("CONNECT") {
        return;
    }
    let port: u32 = line
        .trim()
        .strip_prefix("CONNECT ")
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(5252);
    let mut wr = stream;
    if writeln!(wr, "OK {port}").is_err() {
        return;
    }
    let _ = wr.flush();
    if port != flint_proto::AGENT_PORT {
        // Raw TCP-like echo service for `flintvm connect NAME PORT` tests.
        //
        // The host half-closes after its last byte and waits for our EOF. On
        // macOS a blocking recv() here can miss that half-close: under load the
        // read sleeps forever although the socket is already at EOF (a re-read
        // returns 0 at once). Wake up every 50 ms and read again instead of
        // trusting the wakeup.
        let _ = rd
            .get_ref()
            .set_read_timeout(Some(std::time::Duration::from_millis(50)));
        let mut buf = [0u8; 8192];
        loop {
            match rd.get_mut().read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if wr.write_all(&buf[..n]).is_err() || wr.flush().is_err() {
                        return;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
        }
    }
    let started = Instant::now();
    loop {
        let req: Request = match read_message(&mut rd) {
            Ok(Some(r)) => r,
            _ => return,
        };
        match req {
            Request::TcpConnect { port } => {
                // A stand-in guest TCP service: an SSH-style banner on 22,
                // then echo, until the host closes.
                if write_message(&mut wr, &Event::Connected).is_err() {
                    return;
                }
                if port == 22 {
                    let _ = wr.write_all(b"SSH-2.0-flint-fake-guest\r\n");
                    let _ = wr.flush();
                }
                let _ = rd
                    .get_ref()
                    .set_read_timeout(Some(std::time::Duration::from_millis(50)));
                let mut buf = [0u8; 8192];
                loop {
                    match rd.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => {
                            if wr.write_all(&buf[..n]).is_err() || wr.flush().is_err() {
                                return;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::Interrupted
                                    | std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    }
                }
            }
            Request::Ping => {
                if write_message(&mut wr, &{
                    // Images named `old-agent*` play an agent from before
                    // `grow-root` (tests of the refusal).
                    let old = ctx.image.starts_with("old-agent");
                    Event::Pong {
                        version: flint_proto::AGENT_VERSION.into(),
                        uptime_ms: started.elapsed().as_millis() as u64,
                        features: flint_proto::AGENT_FEATURES
                            .iter()
                            .filter(|f| !(old && **f == "grow-root"))
                            .map(|s| s.to_string())
                            .collect(),
                        root_bytes: (!old)
                            .then(|| std::fs::metadata(&ctx.rootfs).map(|m| m.len()).ok())
                            .flatten(),
                        root_error: None,
                    }
                })
                .is_err()
                {
                    return;
                }
            }
            Request::Exec {
                argv,
                env: req_env,
                tty,
                rows: _,
                cols: _,
                cwd,
                user: _,
            } => {
                let mut env = ctx.secrets.lock().unwrap().clone();
                env.extend(ctx.env.clone());
                env.extend(ctx.fork_env.lock().unwrap().clone());
                env.extend(req_env);
                if write_message(&mut wr, &Event::Started { pid: 1 }).is_err() {
                    return;
                }
                if tty {
                    shell_session(&mut wr, &mut rd, &ctx, &env);
                    return;
                }
                let argv = if let Some(cwd) = cwd {
                    let _ = cwd;
                    argv
                } else {
                    argv
                };
                if argv.len() == 1 && argv[0] == "cat" {
                    // Echo each stdin frame as it arrives so streaming/latency
                    // tests observe output before stdin closes.
                    loop {
                        match read_message::<_, Request>(&mut rd) {
                            Ok(Some(Request::Stdin { data: d })) => {
                                if let Ok(bytes) = flint_proto::b64_decode(&d)
                                    && !bytes.is_empty()
                                    && write_message(&mut wr, &Event::stdout(&bytes)).is_err()
                                {
                                    return;
                                }
                            }
                            Ok(Some(Request::StdinClose)) | Err(_) | Ok(None) => break,
                            Ok(Some(_)) => {}
                        }
                    }
                    let _ = write_message(
                        &mut wr,
                        &Event::Exit {
                            code: Some(0),
                            signal: None,
                        },
                    );
                    drain(&mut rd);
                    return;
                }
                if argv.first().is_some_and(|a| a == "flint-fake-stream") {
                    let _ = write_message(&mut wr, &Event::stdout(b"one\n"));
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    let _ = write_message(&mut wr, &Event::stdout(b"two\n"));
                    let _ = write_message(&mut wr, &Event::stderr(b"warn: fake stderr\n"));
                    let _ = write_message(
                        &mut wr,
                        &Event::Exit {
                            code: Some(3),
                            signal: None,
                        },
                    );
                    drain(&mut rd);
                    return;
                }
                let (out, err, code) = run_argv(&argv, &ctx, &env);
                if !out.is_empty() {
                    let _ = write_message(&mut wr, &Event::stdout(out.as_bytes()));
                }
                if !err.is_empty() {
                    let _ = write_message(&mut wr, &Event::stderr(err.as_bytes()));
                }
                let _ = write_message(
                    &mut wr,
                    &Event::Exit {
                        code: Some(code),
                        signal: None,
                    },
                );
                drain(&mut rd);
                return;
            }
            Request::ReadFile { path } => match read_fs(&ctx, &path) {
                Ok(data) => {
                    let _ = write_message(
                        &mut wr,
                        &Event::File {
                            mode: 0o644,
                            size: data.len() as u64,
                        },
                    );
                    for chunk in data.chunks(64 * 1024) {
                        let _ = write_message(&mut wr, &Event::chunk(chunk));
                    }
                    let _ = write_message(&mut wr, &Event::Eof);
                    drain(&mut rd);
                    return;
                }
                Err(code) => {
                    let _ = write_message(
                        &mut wr,
                        &Event::Error {
                            message: format!("cannot read {path}"),
                            code,
                        },
                    );
                    return;
                }
            },
            Request::WriteFile {
                path,
                mode: _,
                mkdirs,
            } => {
                let Some(p) = fs_path(&ctx, &path) else {
                    let _ = write_message(
                        &mut wr,
                        &Event::Error {
                            message: "bad path".into(),
                            code: "EINVAL".into(),
                        },
                    );
                    return;
                };
                if mkdirs.unwrap_or(false)
                    && let Some(parent) = p.parent()
                {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = write_message(&mut wr, &Event::ready());
                let mut data = Vec::new();
                loop {
                    match read_message::<_, Request>(&mut rd) {
                        Ok(Some(Request::Chunk { data: d })) => {
                            if let Ok(mut b) = flint_proto::b64_decode(&d) {
                                data.append(&mut b);
                            }
                        }
                        Ok(Some(Request::Eof)) | Err(_) | Ok(None) => break,
                        Ok(Some(_)) => {}
                    }
                }
                match std::fs::write(&p, &data) {
                    Ok(()) => {
                        let _ = write_message(
                            &mut wr,
                            &Event::Written {
                                size: data.len() as u64,
                            },
                        );
                        drain(&mut rd);
                        return;
                    }
                    Err(e) => {
                        let _ = write_message(
                            &mut wr,
                            &Event::Error {
                                message: e.to_string(),
                                code: "EIO".into(),
                            },
                        );
                        return;
                    }
                }
            }
            Request::Sync {
                secrets,
                env,
                on_fork,
                ..
            } => {
                if let Some(map) = secrets {
                    *ctx.secrets.lock().unwrap() = map;
                }
                if let Some(map) = env {
                    *ctx.fork_env.lock().unwrap() = map;
                }
                if let Some(cmd) = on_fork {
                    append_log(
                        &ctx.fs.join("fork-hook.log"),
                        &json!({"command": cmd}).to_string(),
                    );
                }
                let _ = write_message(&mut wr, &Event::Synced);
            }
            Request::Spawn { .. } => {
                let _ = write_message(&mut wr, &Event::Spawned { pid: 4242 });
                return;
            }
            Request::Secrets { secrets } => {
                if secrets.is_empty() && scrub_failures().lock().unwrap().contains(&ctx.vm_id) {
                    let _ = write_message(
                        &mut wr,
                        &Event::error("simulated secret scrub failure", "EIO"),
                    );
                    return;
                }
                *ctx.secrets.lock().unwrap() = secrets;
                let _ = write_message(&mut wr, &Event::SecretsApplied);
            }
            Request::SecretsStatus => {
                let count = ctx.secrets.lock().unwrap().len();
                let _ = write_message(&mut wr, &Event::SecretsStatus { count, files: 0 });
            }
            Request::ServiceStart { .. } => {
                let mut svc = ctx.service.lock().unwrap();
                if svc.is_some() {
                    let _ = write_message(
                        &mut wr,
                        &Event::error("the VM already has a main service", "EINVAL"),
                    );
                    return;
                }
                *svc = Some(FakeService {
                    state: "running".into(),
                    pid: Some(1),
                    exit_code: None,
                    restarts: 0,
                });
                let _ = write_message(&mut wr, &Event::ServiceStarted { pid: Some(1) });
            }
            Request::ServiceStatus => {
                let svc = ctx.service.lock().unwrap().clone();
                let ev = match svc {
                    Some(s) => Event::ServiceStatus {
                        state: s.state,
                        pid: s.pid,
                        exit_code: s.exit_code,
                        signal: None,
                        restarts: s.restarts,
                        error: None,
                    },
                    None => Event::ServiceStatus {
                        state: "none".into(),
                        pid: None,
                        exit_code: None,
                        signal: None,
                        restarts: 0,
                        error: None,
                    },
                };
                let _ = write_message(&mut wr, &ev);
            }
            Request::Configure { .. } => {
                let _ = write_message(&mut wr, &Event::Configured);
            }
            Request::Shutdown { .. } => {
                let _ = write_message(&mut wr, &Event::Ok);
                return;
            }
            _ => {
                let _ = write_message(
                    &mut wr,
                    &Event::Error {
                        message: "unsupported in fake guest".into(),
                        code: "UNSUPPORTED".into(),
                    },
                );
                return;
            }
        }
    }
}

fn shell_session(
    wr: &mut UnixStream,
    rd: &mut BufReader<UnixStream>,
    ctx: &GuestCtx,
    env: &BTreeMap<String, String>,
) {
    let prompt = format!(
        "\r\nWelcome to flintvm (fake guest)\r\n{}:~# ",
        ctx.hostname
    );
    let _ = write_message(wr, &Event::stdout(prompt.as_bytes()));
    let mut line = String::new();
    loop {
        let req: Request = match read_message(rd) {
            Ok(Some(r)) => r,
            _ => return,
        };
        match req {
            Request::Stdin { data } => {
                let Ok(bytes) = flint_proto::b64_decode(&data) else {
                    continue;
                };
                let mut echo = Vec::new();
                for b in bytes {
                    if b == b'\r' || b == b'\n' {
                        echo.extend_from_slice(b"\r\n");
                        let cmd = line.trim().to_string();
                        line.clear();
                        if cmd == "exit" || cmd == "logout" {
                            let _ = write_message(wr, &Event::stdout(&echo));
                            let _ = write_message(
                                wr,
                                &Event::Exit {
                                    code: Some(0),
                                    signal: None,
                                },
                            );
                            return;
                        }
                        if !cmd.is_empty() {
                            let argv: Vec<String> =
                                cmd.split_whitespace().map(str::to_string).collect();
                            let (out, err, _) = run_argv(&argv, ctx, env);
                            echo.extend_from_slice(out.as_bytes());
                            echo.extend_from_slice(err.as_bytes());
                        }
                        echo.extend_from_slice(format!("{}:~# ", ctx.hostname).as_bytes());
                    } else if (0x20..0x7f).contains(&b) {
                        line.push(b as char);
                        echo.push(b);
                    } else if b == 0x7f || b == 0x08 {
                        line.pop();
                        echo.extend_from_slice(b"\x08 \x08");
                    }
                }
                let _ = write_message(wr, &Event::stdout(&echo));
            }
            Request::StdinClose => {
                let _ = write_message(
                    wr,
                    &Event::Exit {
                        code: Some(0),
                        signal: None,
                    },
                );
                return;
            }
            Request::Resize { .. } | Request::Signal { .. } => {}
            _ => return,
        }
    }
}

fn fs_path(ctx: &GuestCtx, path: &str) -> Option<PathBuf> {
    let clean = path.trim_start_matches('/');
    if clean.split('/').any(|p| p == "..") {
        return None;
    }
    Some(ctx.fs.join(clean))
}

fn default_file(ctx: &GuestCtx, path: &str) -> Option<String> {
    match path {
        "/etc/os-release" => Some(format!(
            "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.21.0\nPRETTY_NAME=\"Alpine Linux v3.21 (flintvm {})\"\n",
            ctx.image
        )),
        "/etc/hostname" => Some(format!("{}\n", ctx.hostname)),
        "/proc/version" => {
            Some("Linux version 6.6.30-flint (flintvm@build) #1 SMP PREEMPT aarch64\n".into())
        }
        "/etc/alpine-release" => Some("3.21.0\n".into()),
        _ => None,
    }
}

fn read_fs(ctx: &GuestCtx, path: &str) -> Result<Vec<u8>, String> {
    if let Some(text) = default_file(ctx, path) {
        return Ok(text.into_bytes());
    }
    let p = fs_path(ctx, path).ok_or_else(|| "EINVAL".to_string())?;
    std::fs::read(&p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "ENOENT".into()
        } else {
            "EIO".into()
        }
    })
}

fn run_argv(
    argv: &[String],
    ctx: &GuestCtx,
    env: &BTreeMap<String, String>,
) -> (String, String, i32) {
    let cmd = argv[0].as_str();
    let args = &argv[1..];
    match cmd {
        "echo" => (format!("{}\n", args.join(" ")), String::new(), 0),
        "printenv" | "env" => {
            if let Some(k) = args.first() {
                match env.get(k) {
                    Some(v) => (format!("{v}\n"), String::new(), 0),
                    None => (String::new(), String::new(), 1),
                }
            } else {
                let text: String = env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
                (text, String::new(), 0)
            }
        }
        "uname" => {
            let line = if args.iter().any(|a| a == "-a") || args.is_empty() {
                format!(
                    "Linux {} 6.6.30-flint #1 SMP PREEMPT aarch64\n",
                    ctx.hostname
                )
            } else if args.iter().any(|a| a == "-m") {
                "aarch64\n".into()
            } else {
                "Linux\n".into()
            };
            (line, String::new(), 0)
        }
        "hostname" => (format!("{}\n", ctx.hostname), String::new(), 0),
        "pwd" => ("/\n".into(), String::new(), 0),
        "whoami" => ("root\n".into(), String::new(), 0),
        "python3" => {
            // Enough for the demo commands the CLI tests run against a fake VM.
            let script = args
                .iter()
                .position(|a| a == "-c")
                .and_then(|i| args.get(i + 1));
            if let Some(script) = script {
                if script.replace(' ', "") == "print(2+2)" {
                    return ("4\n".into(), String::new(), 0);
                }
                return (format!("{script}\n"), String::new(), 0);
            }
            (String::new(), "python3: fake REPL needs -c\n".into(), 1)
        }
        "cat" => {
            if args.is_empty() {
                return (String::new(), "cat: missing operand\n".into(), 1);
            }
            let mut out = String::new();
            let mut err = String::new();
            let mut code = 0;
            for path in args {
                match read_fs(ctx, path) {
                    Ok(data) => out.push_str(&String::from_utf8_lossy(&data)),
                    Err(e) => {
                        err.push_str(&format!("cat: {path}: {e}\n"));
                        code = 1;
                    }
                }
            }
            (out, err, code)
        }
        "ls" => {
            let rel = args
                .iter()
                .find(|a| !a.starts_with('-'))
                .cloned()
                .unwrap_or_else(|| "/".into());
            if rel == "/" {
                (
                    "bin  dev  etc  home  lib  media  mnt  opt  proc  root  run  sbin  srv  sys  tmp  usr  var\n"
                        .into(),
                    String::new(),
                    0,
                )
            } else {
                match fs_path(ctx, &rel).and_then(|p| std::fs::read_dir(p).ok()) {
                    Some(entries) => {
                        let mut names: Vec<String> = entries
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().to_string())
                            .collect();
                        names.sort();
                        (format!("{}\n", names.join("  ")), String::new(), 0)
                    }
                    None => (
                        String::new(),
                        format!("ls: {rel}: No such file or directory\n"),
                        1,
                    ),
                }
            }
        }
        "mkdir" => {
            let mut err = String::new();
            let mut code = 0;
            for a in args.iter().filter(|a| !a.starts_with('-')) {
                match fs_path(ctx, a) {
                    Some(p) => {
                        if let Err(e) = std::fs::create_dir_all(&p) {
                            err.push_str(&format!("mkdir: {a}: {e}\n"));
                            code = 1;
                        }
                    }
                    None => {
                        err.push_str(&format!("mkdir: {a}: Invalid argument\n"));
                        code = 1;
                    }
                }
            }
            (String::new(), err, code)
        }
        "true" => (String::new(), String::new(), 0),
        "false" => (String::new(), String::new(), 1),
        "sh" | "ash" | "bash" => {
            if let Some(i) = args.iter().position(|a| a == "-c")
                && let Some(script) = args.get(i + 1)
            {
                return run_script(script, ctx, env);
            }
            (String::new(), String::new(), 0)
        }
        "sleep" => {
            let secs: f64 = args
                .first()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                .min(3.0);
            std::thread::sleep(std::time::Duration::from_secs_f64(secs));
            (String::new(), String::new(), 0)
        }
        "exit" => (
            String::new(),
            String::new(),
            args.first().and_then(|s| s.parse().ok()).unwrap_or(0),
        ),
        other => (
            format!("flint-fake: {other}: command not found\n"),
            String::new(),
            127,
        ),
    }
}

fn run_script(
    script: &str,
    ctx: &GuestCtx,
    env: &BTreeMap<String, String>,
) -> (String, String, i32) {
    let mut out = String::new();
    let mut err = String::new();
    let mut code = 0;
    for raw in script.split(';').flat_map(|s| s.split('\n')) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (line, to_stderr) = match line.strip_suffix(">&2") {
            Some(rest) => (rest.trim(), true),
            None => (line, false),
        };
        let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        if words.is_empty() {
            continue;
        }
        let (mut o, mut e, c) = run_argv(&words, ctx, env);
        if to_stderr {
            std::mem::swap(&mut o, &mut e);
        }
        out.push_str(&o);
        err.push_str(&e);
        code = c;
        if words[0] == "exit" {
            break;
        }
    }
    (out, err, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dir: &Path) -> StartSpec {
        StartSpec {
            vm_id: "vm1".into(),
            name: "brave-otter".into(),
            image: "alpine".into(),
            kernel: dir.join("kernel"),
            rootfs: dir.join("rootfs"),
            cpus: 2,
            mem_mib: 512,
            cmdline: "init=/sbin/flint-agent".into(),
            vm_dir: dir.to_path_buf(),
            store: dir.to_path_buf(),
            vsock_uds: dir.join("vsock.sock"),
            control_sock: dir.join("control.sock"),
            console_log: dir.join("console.log"),
            vmm_log: dir.join("vmm.log"),
            restore: None,
            clone_id: None,
            env: [("FOO".into(), "bar".into())].into(),
            ports: vec![],
            net: Some("none".into()),
            network_config: None,
            volumes: vec![],
            boot_timeout_ms: 5_000,
            expect_agent: true,
            secrets: None,
            on_fork: None,
            fork_env: BTreeMap::new(),
            fork_index: None,
            fork_parent: None,
            strict_reseed: false,
        }
    }

    #[tokio::test]
    async fn fake_boot_and_real_agent_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let b = FakeBackend::new(1);
        let pid = b.start(&spec).await.unwrap();
        let ready = b.wait_ready(&spec, pid).await.unwrap();
        assert!(ready.agent);
        assert!(spec.console_log.exists());

        let mut c = flint_agent_client::AgentClient::connect(&spec.vsock_uds).unwrap();
        let pong = c.ping().unwrap();
        assert_eq!(pong.version, flint_proto::AGENT_VERSION);

        let mut c = flint_agent_client::AgentClient::connect(&spec.vsock_uds).unwrap();
        let out = c
            .run(vec!["echo".into(), "hi".into()], Default::default())
            .unwrap();
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.code, Some(0));

        let mut c = flint_agent_client::AgentClient::connect(&spec.vsock_uds).unwrap();
        let out = c
            .run(
                vec!["sh".into(), "-c".into(), "exit 9".into()],
                Default::default(),
            )
            .unwrap();
        assert_eq!(out.code, Some(9));

        let snap = b.snapshot(&spec, "base").await.unwrap();
        assert!(snap.path.join("manifest.json").exists());
        assert!(b.is_alive(&spec, pid).await);
        b.stop(&spec, pid).await.unwrap();
        assert!(!b.is_alive(&spec, pid).await);
    }

    #[tokio::test]
    async fn fake_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let b = FakeBackend::new(0);
        b.start(&spec).await.unwrap();
        let mut c = flint_agent_client::AgentClient::connect(&spec.vsock_uds).unwrap();
        c.write_file("/tmp/hello.txt", Some(0o644), true, b"hey")
            .unwrap();
        let mut c = flint_agent_client::AgentClient::connect(&spec.vsock_uds).unwrap();
        let (mode, data) = c.read_file("/tmp/hello.txt").unwrap();
        assert_eq!(mode, 0o644);
        assert_eq!(data, b"hey");
    }
}
