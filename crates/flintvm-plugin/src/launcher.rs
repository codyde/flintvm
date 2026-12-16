//! `flintvm plugin launch`: what every plugin LaunchAgent runs.
//!
//! Before starting anything it re-checks the active receipt (right plugin,
//! right generation, an installed state), re-verifies the stored manifest's
//! signature and digest and the program's SHA-256, and stops a crash loop
//! (five starts in two minutes). Then it starts the declared argv in a clean
//! environment (fixed `PATH`, `HOME`, the manifest's env) and stays as the
//! program's parent:
//!
//! * One inherited, connected Unix socket on fd 3, named by
//!   `FLINTVM_PLUGIN_FD` (hatchway's `CONTRACT.md` §1, §3): the program sends
//!   `get`/`put`/`delete` requests, which the launcher answers from the
//!   Keychain under the manifest's credential table (see [`crate::broker`]),
//!   and one-way `{"op":"report","status":"ready"[,"detail":…]}` frames
//!   (any short status; the manifest's `health.expect` names the ready one),
//!   which the launcher records in `health/<service>.json` for install,
//!   upgrade and status.
//! * stdout/stderr go to `logs/<service>.log` (bounded and rotated, see
//!   [`crate::logs`]), with every value that crossed the broker replaced by
//!   `[redacted]`.
//! * The manifest's flintvmd client also gets `daemon` connections
//!   ([`crate::daemon`]). It isn't started until flintvmd answers (state
//!   `waiting`), so a login that starts plugins before the daemon, or a
//!   daemon restart, doesn't burn the crash-loop budget.
//!
//! SIGTERM/SIGINT are forwarded; the launcher exits with the program's code
//! so launchd's `KeepAlive { SuccessfulExit = false }` restarts real failures.
//! Conditions that a restart cannot fix (removed plugin, stale generation,
//! changed binary, missing credentials, crash loop) exit 0 after recording
//! why, so launchd stops retrying.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result, code};
use crate::frame;
use crate::keychain;
use crate::lifecycle::Machine;
use crate::state::{InstallState, Layout, Store};

const CRASH_WINDOW_SECS: i64 = 120;
const CRASH_STARTS: usize = 5;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct Health {
    pub service: String,
    pub release: u64,
    /// `launching` (verifying), `starting` (program running), a reported
    /// state (`ready`, …), `heartbeat`, `error`,
    /// `exited`, `stopped`, `needs-auth`, `needs-approval` (a credential
    /// stored by an older flintvm build: `flintvm plugin approve`),
    /// `crash-loop`, `refused`.
    pub state: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Milliseconds since the epoch of this update.
    pub at_ms: u64,
    /// When the state last changed to something other than a heartbeat.
    #[serde(default)]
    pub since_ms: u64,
    /// Recent start times (seconds), newest last.
    #[serde(default)]
    pub starts: Vec<i64>,
    /// The program's channel: `open` while it is connected, `closed` if the
    /// program closed it while still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The flintvmd client's daemon link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon: Option<DaemonHealth>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct DaemonHealth {
    /// `connected`, `waiting` (flintvmd not answering), `unavailable` (a
    /// request failed), `refused` (flintvmd refused the session).
    pub state: String,
    #[serde(default)]
    pub detail: Option<String>,
    pub at_ms: u64,
    /// Connections handed to the program since it started.
    #[serde(default)]
    pub connections: u64,
    /// When the cached session expires (it is renewed before then).
    #[serde(default)]
    pub session_expires_ms: Option<u64>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn read_health(layout: &Layout, service: &str) -> Option<Health> {
    let bytes = std::fs::read(layout.health_file(service)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_health(layout: &Layout, h: &Health) {
    let _ = crate::fsx::private_dir(&layout.health());
    let _ = crate::fsx::write_atomic(
        &layout.health_file(&h.service),
        &serde_json::to_vec_pretty(h).unwrap_or_default(),
        0o600,
    );
}

/// Replace every occurrence of each secret (and of each long line of a
/// multi-line secret, such as a PEM) with `[redacted]`.
pub fn redact(buf: &[u8], secrets: &[Vec<u8>]) -> Vec<u8> {
    let mut needles: Vec<&[u8]> = Vec::new();
    for s in secrets {
        if s.len() >= 4 {
            needles.push(s);
        }
        for line in s.split(|b| *b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.len() >= 16 {
                needles.push(line);
            }
        }
    }
    needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let mut out = buf.to_vec();
    for n in needles {
        let mut i = 0;
        let mut next = Vec::with_capacity(out.len());
        while i < out.len() {
            if out[i..].starts_with(n) {
                next.extend_from_slice(b"[redacted]");
                i += n.len();
            } else {
                next.push(out[i]);
                i += 1;
            }
        }
        out = next;
    }
    out
}

static CHILD: AtomicI32 = AtomicI32::new(0);
static STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: i32) {
    STOP.store(sig, Ordering::SeqCst);
    let pid = CHILD.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

fn install_signal_handlers() {
    // SAFETY: a plain handler that only touches atomics and calls kill.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

/// Run one service in the foreground. Returns the exit code for launchd.
pub fn launch(machine: &Machine, plugin: &str, release: u64, service: &str) -> i32 {
    let store = Store::new(&machine.data_dir);
    let layout = store.layout(plugin);
    // launchd appends our own messages here; keep it bounded too.
    crate::logs::rotate_if_large(&layout.logs().join("launcher.log"));
    let mut health = read_health(&layout, service).unwrap_or_default();
    health.service = service.to_string();
    health.release = release;
    // Say we're here before the (possibly slow) verification, so a waiting
    // installer can tell "verifying" from "never started".
    if layout.root.is_dir() {
        health.state = "launching".into();
        health.detail = None;
        health.pid = Some(std::process::id());
        health.at_ms = now_ms();
        health.since_ms = health.at_ms;
        write_health(&layout, &health);
    }
    let refuse = |health: &mut Health, state: &str, why: String| -> i32 {
        eprintln!("flintvm plugin launch {plugin}/{service}: {why}");
        health.state = state.to_string();
        health.detail = Some(why);
        health.pid = None;
        health.at_ms = now_ms();
        health.since_ms = health.at_ms;
        write_health(&layout, health);
        0
    };
    let receipt = match store.receipt(plugin) {
        Ok(Some(r)) => r,
        Ok(None) => return refuse(&mut health, "refused", "the plugin is not installed".into()),
        Err(e) => return refuse(&mut health, "refused", e.to_string()),
    };
    if receipt.release != release {
        return refuse(
            &mut health,
            "refused",
            format!(
                "stale job for release {release}; release {} is active",
                receipt.release
            ),
        );
    }
    if !matches!(receipt.state, InstallState::Active | InstallState::Starting) {
        return refuse(
            &mut health,
            "refused",
            format!("the plugin is {}", receipt.state.as_str()),
        );
    }
    let installed = match crate::lifecycle::load_installed(machine, &receipt) {
        Ok(x) => x,
        Err(e) => return refuse(&mut health, "refused", e.to_string()),
    };
    let Some(agent) = installed
        .plan
        .agents
        .iter()
        .find(|a| a.service == service)
        .cloned()
    else {
        return refuse(
            &mut health,
            "refused",
            format!("release {release} has no service {service}"),
        );
    };
    let artifact = installed
        .manifest
        .service(service)
        .and_then(|s| installed.manifest.artifact(&s.artifact))
        .map(|a| a.sha256.clone())
        .unwrap_or_default();
    match crate::fsx::sha256_file(Path::new(&agent.argv[0])) {
        Ok(h) if h == artifact => {}
        Ok(h) => {
            return refuse(
                &mut health,
                "refused",
                format!(
                    "{} has sha256 {h}, not the signed {artifact}; not starting it",
                    agent.argv[0]
                ),
            );
        }
        Err(e) => {
            return refuse(
                &mut health,
                "refused",
                format!("cannot read {}: {e}", agent.argv[0]),
            );
        }
    }

    let now = crate::fsx::now();
    health.starts.retain(|t| now - t < CRASH_WINDOW_SECS);
    health.starts.push(now);
    if health.starts.len() > CRASH_STARTS {
        let n = health.starts.len() - 1;
        return refuse(
            &mut health,
            "crash-loop",
            format!("started {n} times in {CRASH_WINDOW_SECS}s; not restarting"),
        );
    }

    // A reader whose credential is gone (logged out, revoked) can't do
    // anything useful; say so once instead of a restart loop.
    let mut secrets = Vec::new();
    for id in &agent.reads_credentials {
        let account = keychain::account(plugin, &receipt.installation, id);
        match machine.keychain.get(&account) {
            Ok(Some(v)) => secrets.push(v),
            Ok(None) => {
                return refuse(
                    &mut health,
                    "needs-auth",
                    format!(
                        "credential {id} is not in the Keychain; run `flintvm plugin auth {plugin} login`"
                    ),
                );
            }
            // Never a dialog nobody sees: fail at once and say how to fix it.
            Err(e) if e.code == crate::error::code::KEYCHAIN_NEEDS_APPROVAL => {
                return refuse(
                    &mut health,
                    "needs-approval",
                    format!(
                        "credential {id} needs approval: run `flintvm plugin approve {plugin}` in Terminal once"
                    ),
                );
            }
            Err(e) => return refuse(&mut health, "needs-auth", e.to_string()),
        }
    }
    let broker = crate::broker::Broker::for_program(
        &installed.manifest,
        service,
        &receipt.installation,
        plugin,
        machine.keychain.as_ref(),
        std::sync::Arc::new(Mutex::new(secrets)),
    );
    // The manifest's flintvmd client may ask for daemon connections.
    let link = match (&installed.plan.vms, agent.flintvmd_client) {
        (Some(v), true) => Some(crate::daemon::DaemonLink::new(
            crate::daemon::main_socket(),
            flint_api::PluginSessionRequest {
                installation: receipt.installation.clone(),
                plugin: plugin.to_string(),
                release,
                service: service.to_string(),
                grants: crate::daemon::grants_from_plan(v),
                ttl_secs: None,
            },
        )),
        _ => None,
    };
    install_signal_handlers();
    if let Some(l) = &link {
        match wait_for_daemon(&layout, l, &mut health) {
            Wait::Ready => {}
            Wait::Stopped => {
                return refuse(
                    &mut health,
                    "stopped",
                    "stopped while waiting for flintvmd".into(),
                );
            }
            Wait::Refused(why) => return refuse(&mut health, "refused", why),
        }
    }
    match run(&layout, &agent, &broker, link.as_ref(), &mut health) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("flintvm plugin launch {plugin}/{service}: {e}");
            health.state = "exited".into();
            health.detail = Some(e.to_string());
            health.at_ms = now_ms();
            write_health(&layout, &health);
            1
        }
    }
}

enum Wait {
    Ready,
    Stopped,
    Refused(String),
}

/// Wait until flintvmd accepts this service's session (it may start after
/// login, or be restarting). Backs off to 10 s; SIGTERM ends the wait.
fn wait_for_daemon(layout: &Layout, link: &crate::daemon::DaemonLink, health: &mut Health) -> Wait {
    let mut delay = Duration::from_millis(250);
    loop {
        match link.connect() {
            Ok(_) => {
                health.daemon = Some(DaemonHealth {
                    state: "connected".into(),
                    detail: None,
                    at_ms: now_ms(),
                    connections: 0,
                    session_expires_ms: link.session_expires_ms(),
                });
                return Wait::Ready;
            }
            Err(e) if e.code == "denied" => return Wait::Refused(e.message),
            Err(e) => {
                if health.state != "waiting" {
                    health.state = "waiting".into();
                    health.since_ms = now_ms();
                }
                health.detail = Some(e.message.clone());
                health.at_ms = now_ms();
                health.daemon = Some(DaemonHealth {
                    state: "waiting".into(),
                    detail: Some(e.message),
                    at_ms: now_ms(),
                    ..Default::default()
                });
                write_health(layout, health);
            }
        }
        let until = std::time::Instant::now() + delay;
        while std::time::Instant::now() < until {
            if STOP.load(Ordering::SeqCst) != 0 {
                return Wait::Stopped;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        delay = (delay * 2).min(Duration::from_secs(10));
    }
}

fn run(
    layout: &Layout,
    agent: &crate::plan::PlanAgent,
    broker: &crate::broker::Broker<'_>,
    link: Option<&crate::daemon::DaemonLink>,
    health: &mut Health,
) -> Result<i32> {
    let fail =
        |what: &str, e: std::io::Error| Error::new(code::LAUNCHD_FAILED, format!("{what}: {e}"));
    let _ = crate::fsx::private_dir(&layout.logs());
    let _ = crate::fsx::private_dir(&layout.run());
    let _ = crate::fsx::private_dir(&layout.state());
    let (sock, theirs) = crate::auth::channel_pair().map_err(|e| fail("plugin channel", e))?;

    let mut cmd = Command::new(&agent.argv[0]);
    cmd.args(&agent.argv[1..])
        .current_dir(layout.state())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::auth::clean_env(&mut cmd);
    cmd.envs(&agent.env);
    crate::auth::pass_channel(&mut cmd, &theirs);
    let mut child = cmd
        .spawn()
        .map_err(|e| fail(&format!("cannot start {}", agent.argv[0]), e))?;
    drop(theirs);
    CHILD.store(child.id() as i32, Ordering::SeqCst);

    health.state = "starting".into();
    health.detail = None;
    health.channel = Some("open".into());
    health.pid = Some(child.id());
    health.at_ms = now_ms();
    health.since_ms = health.at_ms;
    write_health(layout, health);
    let shared = Arc::new(Mutex::new(health.clone()));
    let secrets = broker.secrets.clone();

    std::thread::scope(|scope| -> Result<i32> {
        // The channel: broker requests answered in order; reports → health.
        let channel = {
            let shared = shared.clone();
            let mut reader = sock.try_clone().map_err(|e| fail("plugin channel", e))?;
            let mut writer = sock;
            scope.spawn(move || {
                let mut daemon_written = 0u64;
                while let Ok(v) = frame::read_frame(&mut reader) {
                    if frame::op(&v) == "daemon" {
                        let result = link.map(|l| (l, l.connect()));
                        if let Some((l, r)) = &result {
                            let mut h = shared.lock().unwrap();
                            let d = h.daemon.get_or_insert_with(Default::default);
                            let before = d.state.clone();
                            match r {
                                Ok(_) => {
                                    d.state = "connected".into();
                                    d.detail = None;
                                    d.connections += 1;
                                }
                                Err(e) => {
                                    d.state = if e.code == "denied" { "refused" } else { "unavailable" }.into();
                                    d.detail = Some(e.message.clone());
                                }
                            }
                            d.at_ms = now_ms();
                            d.session_expires_ms = l.session_expires_ms();
                            // Every state change, else at most every 5 s.
                            if before != d.state || d.at_ms.saturating_sub(daemon_written) > 5000 {
                                daemon_written = d.at_ms;
                                write_health(layout, &h);
                            }
                        }
                        let sent = match result {
                            Some((l, Ok(conn))) => {
                                use std::os::fd::AsRawFd;
                                crate::fdpass::send_frame_with_fd(&writer, &l.ok_frame(), conn.as_raw_fd())
                                    .is_ok()
                            }
                            Some((_, Err(e))) => frame::write_frame(
                                &mut writer,
                                &json!({"op": "error", "code": e.code, "message": e.message}),
                            )
                            .is_ok(),
                            None => frame::write_frame(
                                &mut writer,
                                &json!({"op": "error", "code": "denied", "message": "this service is not the plugin's flintvmd client"}),
                            )
                            .is_ok(),
                        };
                        if !sent {
                            break;
                        }
                        continue;
                    }
                    if let Some(reply) = broker.handle(&v) {
                        if frame::write_frame(&mut writer, &reply).is_err() {
                            break;
                        }
                        continue;
                    }
                    let (status, detail) = match frame::op(&v) {
                        "report" => (
                            v.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                            v.get("detail").and_then(Value::as_str).map(str::to_string),
                        ),
                        op => {
                            let _ = frame::write_frame(
                                &mut writer,
                                &json!({"op": "error", "code": "protocol", "message": format!("unknown op {op:?}")}),
                            );
                            continue;
                        }
                    };
                    let ok = !status.is_empty()
                        && status.len() <= 32
                        && status
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
                    if !ok {
                        continue;
                    }
                    let mut h = shared.lock().unwrap();
                    h.at_ms = now_ms();
                    if status != "heartbeat" {
                        h.state = status;
                        h.since_ms = h.at_ms;
                        h.detail = detail.map(|d| {
                            crate::text::escape(&d.chars().take(200).collect::<String>())
                        });
                    }
                    write_health(layout, &h);
                }
                // The program closed its channel (or exited).
                let mut h = shared.lock().unwrap();
                h.channel = Some("closed".into());
                h.at_ms = now_ms();
                write_health(layout, &h);
            })
        };

        // Output → redacted, bounded log.
        let log = Arc::new(Mutex::new(crate::logs::Log::open(
            &layout.log(&agent.service),
        )));
        let pumps: Vec<_> = [
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        .map(|r| {
            let (log, secrets) = (log.clone(), secrets.clone());
            scope.spawn(move || crate::logs::pump(r, &log, &secrets))
        })
        .collect();

        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {}
                Err(e) => return Err(fail("wait", e)),
            }
            if STOP.load(Ordering::SeqCst) != 0 {
                // Forwarded already; give it time, then insist.
                for _ in 0..100 {
                    if let Ok(Some(_)) = child.try_wait() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        for p in pumps {
            let _ = p.join();
        }
        let _ = channel.join();
        let mut h = shared.lock().unwrap().clone();
        h.state = if STOP.load(Ordering::SeqCst) != 0 {
            "stopped"
        } else {
            "exited"
        }
        .into();
        h.detail = Some(format!("{status}"));
        h.pid = None;
        h.channel = None;
        h.at_ms = now_ms();
        h.since_ms = h.at_ms;
        write_health(layout, &h);
        *health = h;
        use std::os::unix::process::ExitStatusExt;
        Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
    })
}

/// Remove health records (on removal or a fresh start of a generation).
pub fn clear_health(layout: &Layout) {
    let _ = crate::fsx::remove_tree(&layout.health());
}

/// For status output: every service's health record.
pub fn all_health(layout: &Layout, services: &[String]) -> BTreeMap<String, Health> {
    services
        .iter()
        .filter_map(|s| read_health(layout, s).map(|h| (s.clone(), h)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_whole_values_and_pem_lines() {
        let pem = b"-----BEGIN TEST SECRET-----\nMC4CAQAwBQYDK2VwBCIEIA0123456789abcdefghij\n-----END TEST SECRET-----\n".to_vec();
        let token = b"tok_9f8e7d6c5b4a".to_vec();
        let out = redact(
            b"login ok tok_9f8e7d6c5b4a\nkey MC4CAQAwBQYDK2VwBCIEIA0123456789abcdefghij\n",
            &[pem, token],
        );
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "login ok [redacted]\nkey [redacted]\n");
        assert_eq!(
            redact(b"abc", &[b"ab".to_vec()]),
            b"abc",
            "tiny values are not redacted"
        );
    }
}
