//! `hello-agent`: the fake publisher's program, used as the hello-agent
//! fixture artifact. One binary, three roles (flintvm passes a clean
//! environment, so everything comes from argv, the config file and the
//! channels flintvm provides):
//!
//! * `serve --config FILE`: `get`s its brokered `hello-token` over the
//!   `FLINTVM_PLUGIN_FD` channel, listens on the config's loopback address,
//!   reports `ready`, and answers every request with a
//!   small JSON status page. `HELLO_FAIL=1` or a `FAIL` file in its state
//!   directory makes it exit at once (health-failure tests); `HELLO_LEAK_TOKEN=1` prints the token to stdout and stderr
//!   (redaction canary tests).
//! * `login --protocol 1 --origin URL [--test-tls ca=…;resolve=…]`: the device
//!   login against the mock device server, over flintvm's auth frames. Like
//!   hatchway-host it first asks the broker for an existing token (a resumed
//!   install) and only `put`s a new one.
//! * `revoke --protocol 1 --origin URL [--test-tls …]`: revokes its record.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};

use crate::fetch::{FetchOptions, ResolveOverride};
use crate::frame;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

/// The plugin channel: the socket in `FLINTVM_PLUGIN_FD`, else (auth hook
/// only) stdin/stdout.
struct Channel {
    r: Box<dyn Read + Send>,
    w: Box<dyn Write + Send>,
    sock: Option<UnixStream>,
}

impl Channel {
    fn open(stdio_ok: bool) -> Result<Self, String> {
        match std::env::var("FLINTVM_PLUGIN_FD")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
        {
            Some(fd) if fd > 2 => {
                // SAFETY: flintvm hands us this descriptor for exactly this purpose.
                let s = unsafe { UnixStream::from_raw_fd(fd) };
                let r = s.try_clone().map_err(|e| e.to_string())?;
                let raw = s.try_clone().map_err(|e| e.to_string())?;
                Ok(Self {
                    r: Box::new(r),
                    w: Box::new(s),
                    sock: Some(raw),
                })
            }
            _ if stdio_ok => Ok(Self {
                r: Box::new(std::io::stdin()),
                w: Box::new(std::io::stdout()),
                sock: None,
            }),
            _ => Err("no FLINTVM_PLUGIN_FD channel".into()),
        }
    }

    fn send(&mut self, v: &Value) -> Result<(), String> {
        frame::write_frame(&mut self.w, v).map_err(|e| e.to_string())
    }

    fn recv(&mut self) -> Result<Value, String> {
        frame::read_frame(&mut self.r).map_err(|e| e.to_string())
    }

    /// `get`: Some(value), None for not_found.
    fn get(&mut self, credential: &str) -> Result<Option<String>, String> {
        self.send(&json!({"op": "get", "credential": credential}))?;
        let v = self.recv()?;
        match frame::op(&v) {
            "value" => Ok(v["value"].as_str().map(str::to_string)),
            "error" if v["code"] == "not_found" => Ok(None),
            _ => Err(format!("broker: {v}")),
        }
    }

    /// `daemon`: a fresh connection to the restricted flintvmd listener.
    fn daemon(&mut self) -> Result<(Value, UnixStream), String> {
        self.send(&json!({"op": "daemon"}))?;
        let sock = self.sock.as_ref().ok_or("no channel socket")?;
        let (v, fd) = crate::fdpass::recv_frame_with_fd(sock).map_err(|e| e.to_string())?;
        match fd {
            Some(fd) if frame::op(&v) == "daemon_ok" => Ok((v, UnixStream::from(fd))),
            _ => Err(format!("daemon: {v}")),
        }
    }

    fn report(&mut self, status: &str) {
        let _ = self.send(&json!({"op": "report", "status": status}));
    }
}

/// Entry point: `args` excludes the program name. Returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let res = match args.first().map(String::as_str) {
        Some("serve") => serve(args),
        Some("login") => login(args),
        Some("revoke") => revoke(args),
        _ => Err("usage: hello-agent serve|login|revoke …".to_string()),
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("hello-agent: {e}");
            1
        }
    }
}

fn serve(args: &[String]) -> Result<(), String> {
    if std::env::var("HELLO_FAIL").is_ok_and(|v| v == "1") {
        return Err("HELLO_FAIL=1: failing on purpose".into());
    }
    let path = arg(args, "--config").ok_or("serve needs --config")?;
    let cfg: toml::Table =
        toml::from_str(&std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?)
            .map_err(|e| e.to_string())?;
    let get = |k: &str| {
        cfg.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    if std::path::Path::new(&get("state_dir"))
        .join("FAIL")
        .exists()
    {
        return Err("state/FAIL exists: failing on purpose".into());
    }
    let mut ch = Channel::open(false)?;
    // A manifest variant without hello-token (contract tests) is fine.
    let token = ch.get("hello-token").ok().flatten();
    if std::env::var("HELLO_LEAK_TOKEN").is_ok_and(|v| v == "1") {
        println!("leaking token={}", token.as_deref().unwrap_or("-"));
        eprintln!("stderr leak {}", token.as_deref().unwrap_or("-"));
    }
    let listener =
        TcpListener::bind(get("listen")).map_err(|e| format!("bind {}: {e}", get("listen")))?;
    println!("hello-agent listening on {}", get("listen"));
    ch.report("ready");
    let use_daemon = std::env::var("HELLO_DAEMON").is_ok_and(|v| v == "1");
    let page = json!({
        "greeting": get("greeting"),
        "title": get("title"),
        "label": get("label"),
        "has_token": token.is_some(),
        "token_sha256_prefix": token.as_ref().map(|t| crate::trust::sha256_hex(t.as_bytes())[..12].to_string()),
        "pid": std::process::id(),
    })
    .to_string();
    // HELLO_TOOL=${artifact.ID}: report the artifact file it names.
    let page = match std::env::var("HELLO_TOOL") {
        Ok(path) => {
            let mut p: Value = serde_json::from_str(&page).unwrap_or(Value::Null);
            use std::os::unix::fs::PermissionsExt;
            p["tool"] = match std::fs::read(&path) {
                Ok(b) => json!({
                    "path": path,
                    "sha256": crate::trust::sha256_hex(&b),
                    "bytes": b.len(),
                    "mode": std::fs::metadata(&path)
                        .map(|m| format!("{:04o}", m.permissions().mode() & 0o777))
                        .unwrap_or_default(),
                }),
                Err(e) => json!({ "path": path, "error": e.to_string() }),
            };
            p.to_string()
        }
        Err(_) => page,
    };
    let visits = std::path::Path::new(&get("state_dir")).join("visits.log");
    for conn in listener.incoming() {
        let Ok(mut c) = conn else { continue };
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 2048];
        let n = c.read(&mut buf).unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]).to_string();
        let page = if let Some(count) = request
            .strip_prefix("GET /hammer?n=")
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse::<usize>().ok())
        {
            hammer(&mut ch, count.min(256)).to_string()
        } else if let Some(q) = request.strip_prefix("GET /churn?") {
            let arg = |k: &str| {
                q.split_whitespace()
                    .next()
                    .unwrap_or("")
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')?.parse::<u64>().ok())
            };
            churn(
                &mut ch,
                Duration::from_secs(arg("secs").unwrap_or(10).min(3600)),
                arg("threads").unwrap_or(4).clamp(1, 32) as usize,
                Duration::from_millis(arg("pace_ms").unwrap_or(0).min(60_000)),
            )
            .to_string()
        } else if use_daemon {
            let mut p: Value = serde_json::from_str(&page).unwrap_or(Value::Null);
            p["daemon"] = daemon_probe(&mut ch);
            p.to_string()
        } else {
            page.clone()
        };
        let _ = c.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            )
            .as_bytes(),
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&visits)
        {
            let _ = writeln!(f, "visit");
        }
        ch.report("heartbeat");
    }
    Ok(())
}

/// List VMs through a fresh restricted-listener connection.
/// One `GET /v1/vms` on a brokered connection: `ok`, or how it failed.
fn list_on(mut conn: UnixStream) -> String {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(60)));
    if conn
        .write_all(b"GET /v1/vms HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return "write_failed".into();
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match conn.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return "timeout".into();
            }
            // Which error, and whether anything had arrived.
            Err(e) => return format!("read_error({e}; {} bytes read)", out.len()),
        }
    }
    if !out.windows(4).any(|w| w == b"\r\n\r\n") {
        return "closed_before_headers".into();
    }
    if out.starts_with(b"HTTP/1.1 200") {
        "ok".into()
    } else {
        "http_error".into()
    }
}

/// Like vmd-flint: `n` connections from the launcher one after another,
/// then `n` requests on them at once. Counts each outcome.
fn hammer(ch: &mut Channel, n: usize) -> Value {
    let mut conns = Vec::new();
    let mut counts: std::collections::BTreeMap<String, u64> = Default::default();
    for _ in 0..n {
        match ch.daemon() {
            Ok((_, c)) => conns.push(c),
            Err(_) => *counts.entry("no_connection".into()).or_default() += 1,
        }
    }
    // HELLO_HAMMER_DELAY_MS: hold the connections first, like a plugin
    // starved for CPU between getting a connection and using it.
    if let Some(ms) = std::env::var("HELLO_HAMMER_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let results: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = conns
            .into_iter()
            .map(|c| s.spawn(move || list_on(c)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| "panicked".into()))
            .collect()
    });
    for r in results {
        *counts.entry(r).or_default() += 1;
    }
    json!(counts)
}

/// Like vmd-flint: `threads` workers share the channel (one at a time), and
/// each takes a fresh brokered connection per request, sends `GET /v1/vms`
/// (`Connection: close`), reads the answer and closes it, every `pace` (0:
/// back to back), for `secs`. Counts each outcome.
fn churn(ch: &mut Channel, secs: Duration, threads: usize, pace: Duration) -> Value {
    let ch = std::sync::Mutex::new(ch);
    let until = std::time::Instant::now() + secs;
    let counts = std::sync::Mutex::new(std::collections::BTreeMap::<String, u64>::new());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                while std::time::Instant::now() < until {
                    let got = ch.lock().unwrap().daemon();
                    let outcome = match got {
                        Ok((_, c)) => list_on(c),
                        Err(e) => format!("no_connection({e})"),
                    };
                    *counts.lock().unwrap().entry(outcome).or_default() += 1;
                    std::thread::sleep(pace);
                }
            });
        }
    });
    json!(counts.into_inner().unwrap())
}

fn daemon_probe(ch: &mut Channel) -> Value {
    let (ok, mut conn) = match ch.daemon() {
        Ok(x) => x,
        Err(e) => return json!({"error": e}),
    };
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = conn.write_all(b"GET /v1/vms HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut out = String::new();
    let _ = conn.read_to_string(&mut out);
    let body = out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    let vms: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    json!({
        "images": ok["images"],
        "status": out.split_whitespace().nth(1).unwrap_or(""),
        "vms": vms["vms"].as_array().map(|a| a.iter().map(|v| v["name"].clone()).collect::<Vec<_>>()),
    })
}

struct Client {
    agent: ureq::Agent,
    origin: String,
}

impl Client {
    fn new(args: &[String]) -> Result<Self, String> {
        let origin = arg(args, "--origin").ok_or("needs --origin")?;
        let mut opts = FetchOptions::default();
        if let Some(t) = arg(args, "--test-tls") {
            for part in t.split(';') {
                if let Some(ca) = part.strip_prefix("ca=") {
                    opts.ca_pem = Some(std::fs::read(ca).map_err(|e| format!("{ca}: {e}"))?);
                } else if let Some(r) = part.strip_prefix("resolve=") {
                    opts.resolve = ResolveOverride::parse_list(r)?;
                }
            }
        }
        Ok(Self {
            agent: crate::fetch::build_agent(&opts).map_err(|e| e.to_string())?,
            origin,
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let mut resp = self
            .agent
            .post(&format!("{}{path}", self.origin))
            .header("content-type", "application/json")
            .send(body.to_string())
            .map_err(|e| format!("POST {path}: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| e.to_string())?;
        if status != 200 {
            return Err(format!("POST {path}: HTTP {status} {text}"));
        }
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
}

fn fail(ch: &mut Channel, code: &str, message: &str) -> String {
    let _ = ch.send(&json!({"op": "error", "code": code, "message": message}));
    message.to_string()
}

fn login(args: &[String]) -> Result<(), String> {
    let mut ch = Channel::open(true)?;
    let hello = ch.recv()?;
    if frame::op(&hello) != "login" {
        return Err(fail(&mut ch, "protocol", "expected login"));
    }
    let installation = hello["installation"].as_str().unwrap_or("").to_string();
    let title = hello
        .pointer("/config/title")
        .and_then(Value::as_str)
        .unwrap_or("mac")
        .to_string();
    let client = match Client::new(args) {
        Ok(c) => c,
        Err(e) => return Err(fail(&mut ch, "config", &e)),
    };
    // Resume check: a token from an earlier attempt of this installation.
    let existing = ch.get("hello-token")?;
    let start = match client.post(
        "/device/start",
        &json!({"installation": installation, "title": title}),
    ) {
        Ok(v) => v,
        Err(e) => return Err(fail(&mut ch, "hub_unreachable", &e)),
    };
    ch.send(&json!({"op": "verify", "uri": start["verification_uri"], "code": start["user_code"], "expires_in": start["expires_in"]}))?;
    let device_code = start["device_code"].clone();
    let grant = loop {
        let v = match client.post("/device/poll", &json!({"device_code": device_code})) {
            Ok(v) => v,
            Err(e) => return Err(fail(&mut ch, "poll_failed", &e)),
        };
        match v["status"].as_str() {
            Some("approved") => break v["grant"].as_str().unwrap_or("").to_string(),
            Some("pending") => std::thread::sleep(Duration::from_millis(50)),
            Some(other) => return Err(fail(&mut ch, "grant_denied", &format!("login {other}"))),
            None => return Err(fail(&mut ch, "protocol", "bad poll reply")),
        }
    };
    // Store a new secret with the broker before the remote side learns it.
    let token = match existing {
        Some(t) => t,
        None => {
            let token = format!("hello_tok_{}", crate::fsx::random_hex(16));
            ch.send(&json!({"op": "put", "credential": "hello-token", "value": token}))?;
            let ack = ch.recv()?;
            if frame::op(&ack) != "put_ok" {
                return Err(format!(
                    "the broker refused the credential: {}",
                    ack["code"]
                ));
            }
            token
        }
    };
    let enrolled = match client.post(
        "/device/enrol",
        &json!({"grant": grant, "installation": installation, "title": title, "token_sha256": crate::trust::sha256_hex(token.as_bytes())}),
    ) {
        Ok(v) => v,
        Err(e) => return Err(fail(&mut ch, "enrol_failed", &e)),
    };
    ch.send(&json!({"op": "enrolled", "outputs": {"label": enrolled["label"]}}))
}

fn revoke(args: &[String]) -> Result<(), String> {
    let mut ch = Channel::open(true)?;
    let hello = ch.recv()?;
    if frame::op(&hello) != "revoke" {
        return Err(fail(&mut ch, "protocol", "expected revoke"));
    }
    let label = hello
        .pointer("/outputs/label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let token = ch.get("hello-token")?.unwrap_or_default();
    let client = match Client::new(args) {
        Ok(c) => c,
        Err(e) => return Err(fail(&mut ch, "config", &e)),
    };
    let r = match client.post("/device/revoke", &json!({"label": label, "token": token})) {
        Ok(v) => v,
        Err(e) => return Err(fail(&mut ch, "revoke_failed", &e)),
    };
    ch.send(&json!({"op": "revoked", "label": label, "already": r["already"].as_bool().unwrap_or(false)}))
}
