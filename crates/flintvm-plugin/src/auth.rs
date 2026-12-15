//! The delegated login hook, protocol 1. flintvm runs the publisher's
//! verified login (or revoke) program with a clean environment and one
//! inherited, connected Unix socket named by `FLINTVM_PLUGIN_FD`
//! (hatchway's `CONTRACT.md` §1-2). The program's stdout and stderr go to
//! `logs/auth.log`, redacted.
//!
//! ```text
//! login:  → {"op":"login","protocol":1,"installation":"i_…","config":{…}}
//!         ← {"op":"get","credential":"<id>"}           (resume check)  → value | error not_found
//!         ← {"op":"verify","uri":"https://…","code":"ABCD-EFGH","expires_in":600}
//!         ← {"op":"put","credential":"<id>","value":"<secret>"}        → put_ok
//!         ← {"op":"enrolled","outputs":{"label":"…","pins":["sha256:…"]}}
//! revoke: → {"op":"revoke","protocol":1,"installation":"i_…","outputs":{…}}
//!         ← {"op":"get","credential":"<id>"}                           → value
//!         ← {"op":"revoked","label":"…","already":false}
//! any:    ← {"op":"error","code":"…","message":"…","hint":"…"}  (then exit 1)
//! ```
//!
//! flintvm alone shows the code and opens the URL, and only if it is on the
//! manifest's declared login origin. Credential frames go to the
//! [`crate::broker`] with the login program's grants (`writer = "auth"`).

use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::broker::{Broker, Secrets};
use crate::error::{Error, Result, code};
use crate::frame::{self, FrameError};
use crate::keychain::SecretStore;
use crate::manifest::Manifest;
use crate::text;
use crate::url::HttpsUrl;

/// The descriptor number programs find their channel on.
pub const CHANNEL_FD: i32 = 3;
pub const CHANNEL_ENV: &str = "FLINTVM_PLUGIN_FD";

pub struct Session<'a> {
    pub manifest: &'a Manifest,
    /// The verified login program (`releases/<n>/<artifact>`).
    pub program: &'a Path,
    pub installation: &'a str,
    pub keychain: &'a dyn SecretStore,
    /// Where the program's stdout/stderr go (redacted).
    pub log: &'a Path,
    /// Called once with a verification URL (already checked against the
    /// declared origin) and code.
    pub on_verify: &'a mut dyn FnMut(&str, &str, u64),
}

/// The environment a plugin program gets: nothing inherited except `HOME`,
/// `PATH` fixed, no tokens or flintvm variables.
pub fn clean_env(cmd: &mut Command) {
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    cmd.env("LANG", "C.UTF-8");
}

/// A connected socket pair: (ours, theirs). Theirs is moved to a high
/// close-on-exec descriptor so it can't collide with fds 0-3 in the child.
pub fn channel_pair() -> std::io::Result<(UnixStream, OwnedFd)> {
    let (ours, theirs) = UnixStream::pair()?;
    // SAFETY: duplicating a descriptor we own; the original is dropped below.
    let high = unsafe { libc::fcntl(theirs.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if high < 0 {
        return Err(std::io::Error::last_os_error());
    }
    drop(theirs);
    // SAFETY: `high` is a fresh descriptor we own.
    Ok((ours, unsafe { OwnedFd::from_raw_fd(high) }))
}

/// Make `cmd` receive `fd` as [`CHANNEL_FD`] and name it in [`CHANNEL_ENV`].
pub fn pass_channel(cmd: &mut Command, fd: &OwnedFd) {
    let raw = fd.as_raw_fd();
    cmd.env(CHANNEL_ENV, CHANNEL_FD.to_string());
    // SAFETY: only dup2 between fork and exec (async-signal-safe); dup2 also
    // clears close-on-exec on the target.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(raw, CHANNEL_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn auth_err(msg: impl Into<String>) -> Error {
    Error::new(code::AUTH_FAILED, msg)
}

fn protocol(msg: impl Into<String>) -> Error {
    Error::new(code::AUTH_PROTOCOL, msg)
}

struct Running {
    child: std::process::Child,
    sock: UnixStream,
    frames: mpsc::Receiver<std::result::Result<Value, String>>,
    deadline: Instant,
    secrets: Secrets,
    output: Vec<std::thread::JoinHandle<Vec<u8>>>,
}

impl Running {
    fn start(s: &Session<'_>, args: &[String], secrets: Secrets) -> Result<Self> {
        let (sock, theirs) = channel_pair()
            .map_err(|e| auth_err(format!("cannot create the plugin channel: {e}")))?;
        let mut cmd = Command::new(s.program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        clean_env(&mut cmd);
        pass_channel(&mut cmd, &theirs);
        let mut child = cmd.spawn().map_err(|e| {
            auth_err(format!(
                "cannot start the login program {}: {e}",
                s.program.display()
            ))
        })?;
        drop(theirs);
        let output = [
            child
                .stdout
                .take()
                .map(|o| Box::new(o) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|o| Box::new(o) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        .map(|mut r| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = std::io::Read::read_to_end(
                    &mut std::io::Read::take(&mut r, 256 * 1024),
                    &mut buf,
                );
                buf
            })
        })
        .collect();
        let mut reader = sock
            .try_clone()
            .map_err(|e| auth_err(format!("plugin channel: {e}")))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            loop {
                match frame::read_frame(&mut reader) {
                    Ok(v) => {
                        if tx.send(Ok(v)).is_err() {
                            break;
                        }
                    }
                    Err(FrameError::Eof) => break,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });
        let timeout = s
            .manifest
            .auth
            .as_ref()
            .map(|a| a.timeout_seconds)
            .unwrap_or(600);
        Ok(Self {
            child,
            sock,
            frames: rx,
            deadline: Instant::now() + Duration::from_secs(timeout as u64),
            secrets,
            output,
        })
    }

    fn send(&mut self, v: &Value) -> Result<()> {
        frame::write_frame(&mut self.sock, v)
            .map_err(|e| protocol(format!("cannot write to the login program: {e}")))
    }

    fn recv(&mut self) -> Result<Option<Value>> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.frames.recv_timeout(left) {
            Ok(Ok(v)) => Ok(Some(v)),
            Ok(Err(e)) => Err(protocol(format!("the login program sent a bad frame: {e}"))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(auth_err(
                "the login did not finish before its deadline (auth.timeout_seconds)",
            )
            .hint("approve the request in your browser sooner, or retry")),
        }
    }

    /// Close the channel, reap the program (killing it after 5 s), and save
    /// its redacted output.
    fn finish(self, log: &Path) -> Option<std::process::ExitStatus> {
        let Running {
            mut child,
            sock,
            secrets,
            output,
            ..
        } = self;
        let _ = sock.shutdown(std::net::Shutdown::Both);
        drop(sock);
        let until = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Ok(Some(st)) = child.try_wait() {
                break Some(st);
            }
            if Instant::now() > until {
                let _ = child.kill();
                break child.wait().ok();
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut all = Vec::new();
        for h in output {
            if let Ok(buf) = h.join() {
                all.extend(buf);
            }
        }
        if !all.is_empty() {
            let known = secrets.lock().map(|s| s.clone()).unwrap_or_default();
            let redacted = crate::launcher::redact(&all, &known);
            if let Some(dir) = log.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
            {
                let _ = f.write_all(&redacted);
            }
        }
        status
    }
}

fn helper_error(v: &Value) -> Error {
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(|s| text::escape(&s.chars().take(300).collect::<String>()))
    };
    let code_ = field("code").unwrap_or_else(|| "unknown".into());
    let mut e = auth_err(format!(
        "the login program failed: [{code_}] {}",
        field("message").unwrap_or_else(|| "no message".into())
    ));
    e.hint = field("hint");
    e
}

/// Route a credential request to the broker; true if it was one.
fn broker(run: &mut Running, b: &Broker<'_>, v: &Value) -> Result<bool> {
    match b.handle(v) {
        Some(reply) => {
            let was_put = frame::op(v) == "put" && frame::op(&reply) == "put_ok";
            run.send(&reply)?;
            if was_put {
                crate::hooks::crash_at("login-put");
            }
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Whether a verification URL is on the declared login origin. Test hooks
/// may also accept plain http on loopback for a declared `https://127.0.0.1:P`
/// origin (hatchway's mock hub).
fn on_origin(uri: &str, origin: &HttpsUrl) -> std::result::Result<String, String> {
    match HttpsUrl::parse(uri) {
        Ok(url) if url.host() == origin.host() && url.port() == origin.port() => {
            Ok(url.to_string())
        }
        Ok(_) => Err("is not on the declared login origin".into()),
        Err(e) => {
            if crate::hooks::loopback_http()
                && let Some(rest) = uri.strip_prefix("http://")
                && origin.host() == "127.0.0.1"
                && rest.starts_with(&format!("127.0.0.1:{}/", origin.port()))
            {
                return Ok(uri.to_string());
            }
            Err(e)
        }
    }
}

fn check_exit(status: Option<std::process::ExitStatus>) -> Result<()> {
    match status {
        Some(st) if st.success() => Ok(()),
        Some(st) => Err(auth_err(format!(
            "the login program reported success but exited with {st}"
        ))),
        None => Err(auth_err("the login program did not exit")),
    }
}

fn ended_early(what: &str, status: Option<std::process::ExitStatus>) -> Error {
    auth_err(format!(
        "the {what} program exited ({}) without finishing",
        status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "killed".into())
    ))
    .hint("its output is in: flintvm plugin logs NAME --service auth")
}

/// Run a login. Returns the validated public outputs.
pub fn login(
    s: &mut Session<'_>,
    config: serde_json::Map<String, Value>,
) -> Result<BTreeMap<String, Value>> {
    let a = s
        .manifest
        .auth
        .as_ref()
        .ok_or_else(|| auth_err("this plugin has no login"))?;
    let origin = HttpsUrl::parse(&a.origin).map_err(auth_err)?;
    let secrets = Secrets::default();
    let b = Broker::for_program(
        s.manifest,
        "auth",
        s.installation,
        &s.manifest.name,
        s.keychain,
        secrets.clone(),
    );
    let mut run = Running::start(s, &a.login_args, secrets)?;
    let result = (|| {
        run.send(&json!({
            "op": "login",
            "protocol": frame::PROTOCOL,
            "installation": s.installation,
            "config": config,
        }))?;
        let mut verified = false;
        while let Some(v) = run.recv()? {
            match frame::op(&v) {
                "verify" => {
                    if verified {
                        return Err(protocol(
                            "the login program asked for a second verification",
                        ));
                    }
                    verified = true;
                    let uri = v.get("uri").and_then(Value::as_str).unwrap_or_default();
                    let shown = on_origin(uri, &origin).map_err(|e| {
                        protocol(format!(
                            "the verification URL {} {e} ({})",
                            text::escape(uri),
                            a.origin
                        ))
                    })?;
                    let code_ = v.get("code").and_then(Value::as_str).unwrap_or_default();
                    if code_.is_empty()
                        || code_.len() > 32
                        || !code_
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    {
                        return Err(protocol(
                            "the verification code is not a short code like ABCD-EFGH",
                        ));
                    }
                    let expires = v.get("expires_in").and_then(Value::as_u64).unwrap_or(0);
                    (s.on_verify)(&shown, code_, expires);
                    crate::hooks::crash_at("login-verify");
                }
                "enrolled" => {
                    let outputs = v
                        .get("outputs")
                        .and_then(Value::as_object)
                        .ok_or_else(|| protocol("enrolled has no outputs"))?;
                    return crate::plan::validate_outputs(s.manifest, outputs).map(Some);
                }
                "error" => return Err(helper_error(&v)),
                _ => {
                    if !broker(&mut run, &b, &v)? {
                        return Err(protocol(format!(
                            "unexpected frame {:?} during login",
                            text::escape(frame::op(&v))
                        )));
                    }
                }
            }
        }
        Ok(None)
    })();
    let status = run.finish(s.log);
    match result? {
        Some(outputs) => {
            check_exit(status)?;
            Ok(outputs)
        }
        None => Err(ended_early("login", status)),
    }
}

/// Run a revoke. Returns whether the remote side said it was already gone.
pub fn revoke(s: &mut Session<'_>, outputs: &BTreeMap<String, Value>) -> Result<bool> {
    let a = s
        .manifest
        .auth
        .as_ref()
        .ok_or_else(|| auth_err("this plugin has no login"))?;
    if a.revoke_args.is_empty() {
        return Err(auth_err("this plugin declares no revoke program"));
    }
    let secrets = Secrets::default();
    let b = Broker::for_program(
        s.manifest,
        "auth",
        s.installation,
        &s.manifest.name,
        s.keychain,
        secrets.clone(),
    );
    let mut run = Running::start(s, &a.revoke_args, secrets)?;
    let result = (|| {
        run.send(&json!({
            "op": "revoke",
            "protocol": frame::PROTOCOL,
            "installation": s.installation,
            "outputs": outputs,
        }))?;
        while let Some(v) = run.recv()? {
            match frame::op(&v) {
                "revoked" => {
                    return Ok(Some(
                        v.get("already").and_then(Value::as_bool).unwrap_or(false),
                    ));
                }
                "error" => return Err(helper_error(&v)),
                "put" | "delete" => return Err(protocol("revoke may only read credentials")),
                _ => {
                    if !broker(&mut run, &b, &v)? {
                        return Err(protocol(format!(
                            "unexpected frame {:?} during revoke",
                            text::escape(frame::op(&v))
                        )));
                    }
                }
            }
        }
        Ok(None)
    })();
    let status = run.finish(s.log);
    match result? {
        Some(already) => {
            check_exit(status)?;
            Ok(already)
        }
        None => Err(ended_early("revoke", status)),
    }
}
