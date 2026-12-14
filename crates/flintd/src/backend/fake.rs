//! In-process VM simulator.
//!
//! Purpose: exercise every daemon, client and CLI path — boot, readiness, exec
//! streaming, exit codes, files, snapshots, forks, logs, events — on machines
//! where HVF is unavailable. It also stands in for the guest agent until the real
//! one lands, implementing PROTOCOL.md §1 framing on an in-memory duplex.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};

use super::{Ready, SnapshotOutcome, StartSpec, VmmBackend};
use crate::agent::{self, AgentClient, BoxStream};
use crate::error::{DResult, DaemonError};

pub struct FakeBackend {
    boot_ms: u64,
    running: Mutex<HashSet<String>>,
    pid: u32,
}

impl FakeBackend {
    pub fn new(boot_ms: u64) -> Self {
        Self { boot_ms, running: Mutex::new(HashSet::new()), pid: std::process::id() }
    }
}

#[derive(Clone)]
struct GuestCtx {
    hostname: String,
    image: String,
    env: BTreeMap<String, String>,
    fs: PathBuf,
}

fn append_log(spec: &StartSpec, line: &str) {
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&spec.console_log) {
        let _ = writeln!(f, "{line}");
    }
}

fn write_text(spec: &StartSpec, text: &str) {
    let _ = std::fs::write(&spec.console_log, text);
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
        write_text(
            spec,
            &format!(
                "[flint-fake] booting {} ({} vCPU, {} MiB)\n[flint-fake] kernel {}\n[flint-fake] rootfs {}\nFLINT_AGENT_READY v=0.1.0 uptime_ms={}\n",
                spec.image,
                spec.cpus,
                spec.mem_mib,
                spec.kernel.display(),
                spec.rootfs.display(),
                self.boot_ms
            ),
        );
        self.running.lock().unwrap().insert(spec.vm_id.clone());
        Ok(self.pid)
    }

    async fn wait_ready(&self, spec: &StartSpec, pid: u32) -> DResult<Ready> {
        if !self.running.lock().unwrap().contains(&spec.vm_id) {
            return Err(DaemonError::internal("fake VM disappeared before it was ready"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(self.boot_ms)).await;
        append_log(spec, &format!("[flint-fake] guest ready, pid {pid}"));
        Ok(Ready { boot_ms: self.boot_ms, agent: true, pid })
    }

    async fn stop(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        self.running.lock().unwrap().remove(&spec.vm_id);
        append_log(spec, "[flint-fake] powered off");
        Ok(())
    }

    async fn pause(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        append_log(spec, "[flint-fake] paused");
        Ok(())
    }

    async fn resume(&self, spec: &StartSpec, _pid: u32) -> DResult<()> {
        append_log(spec, "[flint-fake] resumed");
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

    async fn is_alive(&self, spec: &StartSpec, _pid: u32) -> bool {
        self.running.lock().unwrap().contains(&spec.vm_id)
    }

    async fn exit_code(&self, _pid: u32) -> Option<i32> {
        None
    }

    async fn connect_agent(&self, spec: &StartSpec, _port: u32) -> std::io::Result<BoxStream> {
        if !self.running.lock().unwrap().contains(&spec.vm_id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "fake VM is not running",
            ));
        }
        let (host, guest) = tokio::io::duplex(128 * 1024);
        let ctx = GuestCtx {
            hostname: spec.name.clone(),
            image: spec.image.clone(),
            env: spec.env.clone(),
            fs: spec.vm_dir.join("fs"),
        };
        std::fs::create_dir_all(&ctx.fs)?;
        tokio::spawn(async move {
            service_guest(guest, ctx).await;
        });
        Ok(Box::new(host))
    }

    fn cleanup(&self, _spec: &StartSpec) {}
}

async fn service_guest(mut io: tokio::io::DuplexStream, ctx: GuestCtx) {
    let t0 = Instant::now();
    loop {
        let frame = match agent::read_frame(&mut io).await {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(_) => return,
        };
        let op = frame.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let reply = match op {
            "ping" => {
                let _ = agent::write_frame(
                    &mut io,
                    &json!({
                        "kind": "pong",
                        "version": "0.1.0",
                        "uptime_ms": t0.elapsed().as_millis() as u64,
                        "image": ctx.image,
                    }),
                )
                .await;
                None
            }
            "exec" => {
                exec_op(&mut io, &frame, &ctx).await;
                None
            }
            "read_file" => {
                let path = frame.get("path").and_then(|v| v.as_str()).unwrap_or("");
                read_op(&mut io, path, &ctx).await;
                None
            }
            "write_file" => {
                write_op(&mut io, &frame, &ctx).await;
                None
            }
            "sync" => Some(json!({"kind": "synced"})),
            "configure" => Some(json!({"kind": "configured"})),
            "shutdown" => Some(json!({"kind": "ok"})),
            other => Some(json!({"kind": "error", "message": format!("unknown op {other:?}"), "code": "EINVAL"})),
        };
        if let Some(r) = reply {
            if agent::write_frame(&mut io, &r).await.is_err() {
                return;
            }
        }
    }
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

async fn send(io: &mut tokio::io::DuplexStream, v: Value) {
    let _ = agent::write_frame(io, &v).await;
}

async fn exec_op(io: &mut tokio::io::DuplexStream, frame: &Value, ctx: &GuestCtx) {
    let argv: Vec<String> = frame
        .get("argv")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let tty = frame.get("tty").and_then(|v| v.as_bool()).unwrap_or(false);
    if argv.is_empty() {
        send(io, json!({"kind": "error", "message": "empty argv", "code": "EINVAL"})).await;
        return;
    }
    let mut env = ctx.env.clone();
    if let Some(e) = frame.get("env").and_then(|v| v.as_object()) {
        for (k, v) in e {
            if let Some(s) = v.as_str() {
                env.insert(k.clone(), s.to_string());
            }
        }
    }
    send(io, json!({"kind": "started", "pid": 1})).await;
    if tty {
        shell_session(io, ctx, &env).await;
        return;
    }
    // `cat` with no arguments reads stdin; the daemon has already queued any
    // stdin frames and the close marker on this connection.
    if argv.len() == 1 && argv[0] == "cat" {
        let mut data = Vec::new();
        loop {
            match agent::read_frame(io).await {
                Ok(Some(f)) => match f.get("op").and_then(|o| o.as_str()).unwrap_or("") {
                    "stdin" | "chunk" => {
                        if let Some(s) = f.get("data").and_then(|d| d.as_str()) {
                            if let Ok(mut bytes) = base64::engine::general_purpose::STANDARD.decode(s) {
                                data.append(&mut bytes);
                            }
                        }
                    }
                    "stdin_close" | "eof" => break,
                    _ => {}
                },
                _ => break,
            }
        }
        if !data.is_empty() {
            send(io, json!({"kind": "stdout", "data": b64(&data)})).await;
        }
        send(io, json!({"kind": "exit", "code": 0})).await;
        return;
    }
    if argv.first().is_some_and(|a| a == "flint-fake-stream") {
        for chunk in ["one\n", "two\n"] {
            send(io, json!({"kind": "stdout", "data": b64(chunk.as_bytes())})).await;
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        send(io, json!({"kind": "stderr", "data": b64(b"warn: fake stderr\n")})).await;
        send(io, json!({"kind": "exit", "code": 3})).await;
        return;
    }
    let (out, err, code) = run_argv(&argv, ctx, &env);
    if !out.is_empty() {
        send(io, json!({"kind": "stdout", "data": b64(out.as_bytes())})).await;
    }
    if !err.is_empty() {
        send(io, json!({"kind": "stderr", "data": b64(err.as_bytes())})).await;
    }
    send(io, json!({"kind": "exit", "code": code})).await;
}

async fn shell_session(
    io: &mut tokio::io::DuplexStream,
    ctx: &GuestCtx,
    env: &BTreeMap<String, String>,
) {
    let prompt = format!("\r\nWelcome to flint (fake guest)\r\n{}:~# ", ctx.hostname);
    send(io, json!({"kind": "stdout", "data": b64(prompt.as_bytes())})).await;
    let mut line = String::new();
    loop {
        let frame = match agent::read_frame(io).await {
            Ok(Some(v)) => v,
            _ => return,
        };
        match frame.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            "stdin" => {
                let data = frame
                    .get("data")
                    .and_then(|d| d.as_str())
                    .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
                    .unwrap_or_default();
                let mut echo = Vec::new();
                for b in data {
                    if b == b'\r' || b == b'\n' {
                        echo.extend_from_slice(b"\r\n");
                        let cmd = line.trim().to_string();
                        line.clear();
                        if cmd == "exit" || cmd == "logout" {
                            send(io, json!({"kind": "stdout", "data": b64(&echo)})).await;
                            send(io, json!({"kind": "exit", "code": 0})).await;
                            return;
                        }
                        if !cmd.is_empty() {
                            let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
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
                send(io, json!({"kind": "stdout", "data": b64(&echo)})).await;
            }
            "stdin_close" => {
                send(io, json!({"kind": "exit", "code": 0})).await;
                return;
            }
            _ => {}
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
            "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.21.0\nPRETTY_NAME=\"Alpine Linux v3.21 (flint {})\"\n",
            ctx.image
        )),
        "/etc/hostname" => Some(format!("{}\n", ctx.hostname)),
        "/proc/version" => Some("Linux version 6.6.30-flint (flint@build) #1 SMP PREEMPT aarch64\n".into()),
        "/etc/alpine-release" => Some("3.21.0\n".into()),
        _ => None,
    }
}

fn read_fs(ctx: &GuestCtx, path: &str) -> Result<Vec<u8>, String> {
    if let Some(text) = default_file(ctx, path) {
        return Ok(text.into_bytes());
    }
    let p = fs_path(ctx, path).ok_or_else(|| "EINVAL".to_string())?;
    std::fs::read(&p).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "ENOENT".into() } else { "EIO".into() })
}

async fn read_op(io: &mut tokio::io::DuplexStream, path: &str, ctx: &GuestCtx) {
    match read_fs(ctx, path) {
        Ok(data) => {
            send(io, json!({"kind": "file", "mode": 0o644, "size": data.len()})).await;
            for chunk in data.chunks(64 * 1024) {
                send(io, json!({"kind": "chunk", "data": b64(chunk)})).await;
            }
            send(io, json!({"kind": "eof"})).await;
        }
        Err(code) => {
            send(io, json!({"kind": "error", "message": format!("cannot read {path}"), "code": code})).await;
        }
    }
}

async fn write_op(io: &mut tokio::io::DuplexStream, frame: &Value, ctx: &GuestCtx) {
    let path = frame.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let Some(p) = fs_path(ctx, path) else {
        send(io, json!({"kind": "error", "message": "bad path", "code": "EINVAL"})).await;
        return;
    };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    send(io, json!({"kind": "ready"})).await;
    let mut data = Vec::new();
    loop {
        let f = match agent::read_frame(io).await {
            Ok(Some(v)) => v,
            _ => return,
        };
        match f.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            "chunk" => {
                if let Some(s) = f.get("data").and_then(|d| d.as_str()) {
                    if let Ok(mut bytes) = base64::engine::general_purpose::STANDARD.decode(s) {
                        data.append(&mut bytes);
                    }
                }
            }
            "eof" => break,
            _ => {}
        }
    }
    match std::fs::write(&p, &data) {
        Ok(()) => send(io, json!({"kind": "written", "size": data.len()})).await,
        Err(e) => {
            send(io, json!({"kind": "error", "message": e.to_string(), "code": "EIO"})).await;
        }
    }
}

/// The fake guest's tiny command set.
fn run_argv(argv: &[String], ctx: &GuestCtx, env: &BTreeMap<String, String>) -> (String, String, i32) {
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
            let line = if args.iter().any(|a| a == "-a") {
                format!(
                    "Linux {} 6.6.30-flint #1 SMP PREEMPT {} aarch64 Linux\n",
                    ctx.hostname,
                    chrono_like_now()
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
            let rel = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "/".into());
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
                    None => (String::new(), format!("ls: {rel}: No such file or directory\n"), 1),
                }
            }
        }
        "true" => (String::new(), String::new(), 0),
        "false" => (String::new(), String::new(), 1),
        "sh" | "ash" | "bash" => {
            if let Some(i) = args.iter().position(|a| a == "-c") {
                if let Some(script) = args.get(i + 1) {
                    return run_script(script, ctx, env);
                }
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
        "exit" => (String::new(), String::new(), args.first().and_then(|s| s.parse().ok()).unwrap_or(0)),
        other => (format!("flint-fake: {other}: command not found\n"), String::new(), 127),
    }
}

fn chrono_like_now() -> String {
    // Mon Dec 14 00:00:00 UTC 2026 — fixed is fine for a simulator.
    "Mon Dec 14 00:00:00 UTC 2026".into()
}

fn run_script(script: &str, ctx: &GuestCtx, env: &BTreeMap<String, String>) -> (String, String, i32) {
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

/// Convenience for tests: a fake agent connection to an already-running backend.
pub async fn fake_agent(backend: &FakeBackend, spec: &StartSpec) -> std::io::Result<AgentClient> {
    backend.connect_agent(spec, 5252).await.map(AgentClient::new)
}

#[allow(dead_code)]
fn touch(path: &Path) {
    let _ = std::fs::File::create(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::console_ready;

    fn spec(dir: &Path) -> StartSpec {
        StartSpec {
            vm_id: "vm1".into(),
            name: "brave-otter".into(),
            image: "alpine".into(),
            kernel: dir.join("kernel"),
            rootfs: dir.join("rootfs"),
            cpus: 2,
            mem_mib: 512,
            cmdline: "init=/sbin/flint-init".into(),
            vm_dir: dir.to_path_buf(),
            store: dir.to_path_buf(),
            vsock_uds: dir.join("vsock.sock"),
            control_sock: dir.join("control.sock"),
            console_log: dir.join("console.log"),
            restore: None,
            env: [("FOO".into(), "bar".into())].into(),
            ports: vec![],
            boot_timeout_ms: 5_000,
            expect_agent: false,
        }
    }

    #[tokio::test]
    async fn fake_boot_exec_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let b = FakeBackend::new(1);
        let pid = b.start(&spec).await.unwrap();
        let ready = b.wait_ready(&spec, pid).await.unwrap();
        assert!(ready.agent);
        assert!(console_ready(&spec.console_log));

        let mut c = fake_agent(&b, &spec).await.unwrap();
        let pong = c.ping().await.unwrap();
        assert_eq!(pong["kind"], "pong");

        let c = fake_agent(&b, &spec).await.unwrap();
        let mut out = Vec::new();
        agent::exec(
            c,
            &flint_api::ExecRequest { argv: vec!["echo".into(), "hi".into()], ..Default::default() },
            |e| {
                if let flint_api::ExecEvent::Stdout(d) = e {
                    out.extend_from_slice(&d);
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(out, b"hi\n");

        let snap = b.snapshot(&spec, "base").await.unwrap();
        assert!(snap.path.join("manifest.json").exists());
        assert!(b.is_alive(&spec, pid).await);
        b.stop(&spec, pid).await.unwrap();
        assert!(!b.is_alive(&spec, pid).await);
    }

    #[tokio::test]
    async fn fake_script_and_file_io() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec(dir.path());
        let b = FakeBackend::new(0);
        b.start(&spec).await.unwrap();
        let c = fake_agent(&b, &spec).await.unwrap();
        let mut out = Vec::new();
        let mut code = None;
        agent::exec(
            c,
            &flint_api::ExecRequest {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo out; echo err >&2; exit 9".into(),
                ],
                ..Default::default()
            },
            |e| match e {
                flint_api::ExecEvent::Stdout(d) => out.extend_from_slice(&d),
                flint_api::ExecEvent::Exit { code: c, .. } => code = c,
                _ => {}
            },
        )
        .await
        .unwrap();
        assert_eq!(code, Some(9));
        assert!(String::from_utf8_lossy(&out).contains("out"));

        let c = fake_agent(&b, &spec).await.unwrap();
        agent::write_file(c, "/tmp/hello.txt", 0o644, b"hey").await.unwrap();
        let c = fake_agent(&b, &spec).await.unwrap();
        let data = agent::read_file(c, "/tmp/hello.txt").await.unwrap();
        assert_eq!(data, b"hey");
    }
}
