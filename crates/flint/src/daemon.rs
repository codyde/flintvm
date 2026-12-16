//! Connecting to flintvmd, starting it when needed, and launchd integration.

use std::io::Write as _;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use flint_client::{Client, Error as ClientError};

use crate::error::CliError;

pub fn data_dir() -> PathBuf {
    flint_api::data_dir()
}

pub fn default_socket() -> PathBuf {
    flint_api::env::non_empty("SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(owned_socket)
}

/// The socket of the store this CLI owns: `<data dir>/flintvmd.sock`, where
/// the data dir is `FLINTVM_DATA_DIR` or `~/.flintvm`. The CLI starts (and
/// clears stale sockets for) a daemon only here; any other socket belongs to
/// a daemon someone else runs, with its own data dir.
pub fn owned_socket() -> PathBuf {
    data_dir().join(flint_api::SOCKET_NAME)
}

/// Is `socket` the owned socket (however it is spelled)?
pub fn is_owned(socket: &Path) -> bool {
    same_path(socket, &owned_socket())
}

fn same_path(a: &Path, b: &Path) -> bool {
    // The socket file may not exist: compare canonical parents and the name.
    let norm = |p: &Path| -> PathBuf {
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        };
        match (abs.parent(), abs.file_name()) {
            (Some(dir), Some(name)) => std::fs::canonicalize(dir)
                .unwrap_or_else(|_| dir.to_path_buf())
                .join(name),
            _ => abs,
        }
    };
    norm(a) == norm(b)
}

/// Nothing answers at a socket: is it safe to treat as gone?
#[derive(Debug, PartialEq, Eq)]
pub enum Silent {
    /// No socket file.
    Absent,
    /// A socket file nobody listens on (`ECONNREFUSED`): left by a crash.
    Stale,
}

/// Classify a socket that did not answer with a fresh connection attempt.
/// Only `ENOENT` and `ECONNREFUSED` mean no daemon; a connection that is
/// accepted, a timeout or any other error means a daemon may be alive, and
/// its socket must never be removed.
pub fn silent(socket: &Path) -> Result<Silent, std::io::Error> {
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => Err(std::io::Error::other(
            "it accepts connections but did not answer",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Silent::Absent),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            use std::os::unix::fs::FileTypeExt as _;
            // Linux refuses connections to a regular file too: only a socket
            // file is ever "stale".
            match std::fs::symlink_metadata(socket) {
                Ok(m) if m.file_type().is_socket() => Ok(Silent::Stale),
                _ => Err(std::io::Error::other("it is not a socket")),
            }
        }
        Err(e) => Err(e),
    }
}

/// `no flintvmd is answering at SOCKET`, for a socket this CLI doesn't own.
pub fn not_answering(socket: &Path) -> CliError {
    CliError::new(format!(
        "no flintvmd is answering at {}",
        socket.display()
    ))
    .code("daemon_unavailable")
    .hint(format!(
        "that socket belongs to another flintvmd (its own data dir and launchd job); start that daemon, \
         or drop --socket/FLINTVM_SOCKET to use your store ({})",
        owned_socket().display()
    ))
}

/// A daemon that accepts connections (or fails oddly) but doesn't answer.
fn unresponsive(socket: &Path, why: &std::io::Error) -> CliError {
    CliError::new(format!(
        "flintvmd at {} is not answering ({why})",
        socket.display()
    ))
    .code("daemon_unavailable")
    .hint("it may be busy or stuck; its socket was left alone. Try again, or check `flintvm daemon status`")
}

/// Before starting a daemon on the owned `socket`: refuse a foreign socket or
/// a live one, and remove the file only if it is stale.
pub fn prepare_spawn(socket: &Path) -> Result<(), CliError> {
    if !is_owned(socket) {
        return Err(not_answering(socket));
    }
    match silent(socket) {
        Ok(Silent::Absent) => Ok(()),
        Ok(Silent::Stale) => {
            let _ = std::fs::remove_file(socket);
            Ok(())
        }
        Err(e) => Err(unresponsive(socket, &e)),
    }
}

/// Find the flintvmd binary: $FLINTVMD (or the legacy $FLINTD), next to this
/// executable, then PATH.
pub fn find_daemon() -> Result<PathBuf, CliError> {
    if let Some(p) = std::env::var("FLINTVMD")
        .ok()
        .or_else(|| std::env::var("FLINTD").ok())
        .filter(|p| !p.is_empty())
    {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }
    for dir in flint_api::exe_dirs() {
        let candidate = dir.join("flintvmd");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("flintvmd");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(CliError::new("flintvmd was not found")
        .hint("build it with `cargo build --release -p flintd`, or set FLINTVMD=/path/to/flintvmd"))
}

pub fn log_path() -> PathBuf {
    data_dir().join("logs/flintvmd.log")
}

/// Spawn flintvmd detached (new session) for the owned store, logging to
/// <data dir>/logs/flintvmd.log. It inherits this environment, and gets
/// `--data-dir` too when `FLINTVM_DATA_DIR` names a non-default store.
pub fn spawn_detached(socket: &Path) -> Result<u32, CliError> {
    if !is_owned(socket) {
        return Err(not_answering(socket));
    }
    let bin = find_daemon()?;
    let log = log_path();
    if let Some(parent) = log.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| CliError::new(format!("cannot open {}: {e}", log.display())))?;
    let err = out
        .try_clone()
        .map_err(|e| CliError::new(format!("cannot open log: {e}")))?;
    let mut cmd = Command::new(&bin);
    cmd.arg("serve").arg("--socket").arg(socket);
    if flint_api::env::is_set("DATA_DIR") {
        cmd.arg("--data-dir").arg(data_dir());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    // Detach from the terminal session so the daemon outlives the CLI.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| {
        CliError::new(format!("could not start {}: {e}", bin.display()))
            .hint(format!("check {} for details", log.display()))
    })?;
    Ok(child.id())
}

/// How long a liveness probe waits for `/v1/info` before calling the daemon
/// unresponsive (a stuck daemon used to hang the CLI forever).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A client for liveness probes: its reads time out after `PROBE_TIMEOUT`.
fn probe(socket: &Path) -> Client {
    let path = socket.to_path_buf();
    Client::with_connector(std::sync::Arc::new(move || {
        let s = std::os::unix::net::UnixStream::connect(&path)?;
        s.set_read_timeout(Some(PROBE_TIMEOUT))?;
        Ok(s)
    }))
}

/// A connected client, auto-starting flintvmd if the owned socket is not
/// answering.
pub fn connect(socket: &Path, ui: &crate::ui::Ui) -> Result<Client, CliError> {
    let client = Client::new(socket);
    match probe(socket).info() {
        Ok(_) => return Ok(client),
        Err(ClientError::Io(_)) => {}
        Err(e) => return Err(CliError::from_client(e)),
    }
    // Never start a daemon on another store's socket, or remove a socket
    // anything may still be listening on.
    prepare_spawn(socket)?;
    let spinner = crate::ui::Spinner::start("starting flintvmd", ui);
    let pid = spawn_detached(socket)?;
    match flint_client::wait_for_daemon(socket, Duration::from_secs(10)) {
        Ok(_) => {
            spinner.stop();
            Ok(client)
        }
        Err(e) => {
            spinner.stop();
            let tail = std::fs::read_to_string(log_path()).unwrap_or_default();
            let tail = tail
                .lines()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            Err(CliError::new(format!(
                "flintvmd started (pid {pid}) but did not answer on {}",
                socket.display()
            ))
            .hint(format!(
                "{}\nlast daemon log:\n{tail}",
                e.hint().unwrap_or("run `flintvm doctor`")
            )))
        }
    }
}

/// A client only if the daemon is already up.
pub fn connect_if_running(socket: &Path) -> Option<Client> {
    probe(socket).info().ok().map(|_| Client::new(socket))
}

pub fn wait_down(socket: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        if probe(socket).info().is_err() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// launchd
// ---------------------------------------------------------------------------

pub fn launch_agent_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/LaunchAgents/com.flintvm.flintvmd.plist")
}

/// Does our installed launchd agent serve `socket`?
pub fn agent_serves(socket: &Path) -> bool {
    std::fs::read_to_string(launch_agent_path()).is_ok_and(|plist| {
        plist.contains(&format!(
            "<string>{}</string>",
            xml_escape(&socket.display().to_string())
        ))
    })
}

pub fn plist(bin: &Path, socket: &Path, log: &Path) -> String {
    let args = [
        bin.display().to_string(),
        "serve".to_string(),
        "--socket".to_string(),
        socket.display().to_string(),
    ];
    let args_xml = args
        .iter()
        .map(|a| format!("        <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.flintvm.flintvmd</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        args_xml = args_xml,
        log = xml_escape(&log.display().to_string()),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn install_agent(socket: &Path, ui: &crate::ui::Ui) -> Result<PathBuf, CliError> {
    let bin = find_daemon()?;
    let log = log_path();
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::new(format!("{}: {e}", parent.display())))?;
    }
    let path = launch_agent_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::new(format!("cannot create {}: {e}", parent.display())))?;
    }
    let body = plist(&bin, socket, &log);
    std::fs::write(&path, body)
        .map_err(|e| CliError::new(format!("cannot write {}: {e}", path.display())))?;

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    // The pre-0.2 `com.flint.flintd` job would start a second daemon.
    let legacy = flint_api::legacy::launch_agent_path();
    if legacy.exists() {
        let _ = Command::new("launchctl")
            .args(["bootout", &domain, legacy.to_str().unwrap_or_default()])
            .output();
        let _ = std::fs::remove_file(&legacy);
    }
    // `bootstrap` fails if the job is already loaded; boot it out first.
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, path.to_str().unwrap_or_default()])
        .output();
    let out = Command::new("launchctl")
        .args(["bootstrap", &domain, path.to_str().unwrap_or_default()])
        .output()
        .map_err(|e| CliError::new(format!("launchctl: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(CliError::new(format!("launchctl bootstrap failed: {stderr}"))
            .hint("check `launchctl print gui/$UID/com.flintvm.flintvmd`; the plist is written and can be loaded manually"));
    }
    let _ = ui;
    Ok(path)
}

pub fn uninstall_agent() -> Result<bool, CliError> {
    let path = launch_agent_path();
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, path.to_str().unwrap_or_default()])
        .output();
    let existed = path.exists();
    if existed {
        std::fs::remove_file(&path)
            .map_err(|e| CliError::new(format!("{}: {e}", path.display())))?;
    }
    Ok(existed)
}

/// Write a config key (`vm_budget`, `kernel`, `rootfs`, `image`, `vmm_bin`).
pub fn set_config(key: &str, value: &str) -> Result<String, CliError> {
    let dir = data_dir();
    let path = dir.join("config.json");
    let mut cfg: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let normalized = key.replace('-', "_");
    let rendered = match normalized.as_str() {
        "vm_budget" | "vm_budget_mib" => {
            let mib = flint_api::parse_size_mib(value)
                .map_err(|e| CliError::new(e).hint("examples: 8g, 6000m"))?;
            cfg["vm_budget_mib"] = serde_json::json!(mib);
            format!("{} ({mib} MiB)", flint_api::format_mib(mib))
        }
        "idle_pause" | "idle_pause_secs" => {
            let secs = parse_seconds(value)?;
            cfg["idle_pause_secs"] = serde_json::json!(secs);
            if secs == 0 {
                "off (0)".to_string()
            } else {
                format!("{secs}s")
            }
        }
        "kernel" | "rootfs" | "vmm_bin" | "image" => {
            cfg[&normalized] = serde_json::json!(value);
            value.to_string()
        }
        other => {
            return Err(CliError::new(format!("unknown config key {other:?}"))
                .hint("keys: vm_budget, kernel, rootfs, image, vmm_bin, idle_pause"));
        }
    };
    std::fs::create_dir_all(&dir).map_err(|e| CliError::new(format!("{}: {e}", dir.display())))?;
    let mut f = std::fs::File::create(&path)
        .map_err(|e| CliError::new(format!("{}: {e}", path.display())))?;
    f.write_all(serde_json::to_string_pretty(&cfg).unwrap().as_bytes())
        .map_err(|e| CliError::new(format!("{}: {e}", path.display())))?;
    Ok(rendered)
}

/// Parse `1800`, `30m`, `1h`, `off` or `0` into seconds.
fn parse_seconds(value: &str) -> Result<u64, CliError> {
    let v = value.trim();
    let lower = v.to_ascii_lowercase();
    if lower == "off" || lower == "none" || lower == "0" {
        return Ok(0);
    }
    let (num, mult) = if let Some(n) = lower.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = lower.strip_suffix('h') {
        (n, 3600)
    } else {
        (lower.as_str(), 1)
    };
    let n: u64 = num.trim().parse().map_err(|_| {
        CliError::new(format!("bad duration {value:?}")).hint("examples: 30m, 1h, 1800, off")
    })?;
    Ok(n.saturating_mul(mult))
}

pub fn get_config() -> serde_json::Value {
    let path = data_dir().join("config.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_compare_by_location_not_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("flintvmd.sock");
        std::fs::create_dir(dir.path().join("x")).unwrap();
        assert!(same_path(&sock, &dir.path().join("x/../flintvmd.sock")));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(same_path(&link.join("flintvmd.sock"), &sock));
        assert!(!same_path(&dir.path().join("flintd.sock"), &sock));
    }

    #[test]
    fn only_refused_or_missing_sockets_count_as_gone() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        assert_eq!(silent(&sock).unwrap(), Silent::Absent);
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert_eq!(silent(&sock).unwrap(), Silent::Stale);
        std::fs::remove_file(&sock).unwrap();
        let _live = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(
            silent(&sock).is_err(),
            "a listener is alive, answering or not"
        );
        // Not a socket at all: an error, never "stale".
        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        assert!(silent(&file).is_err());
    }

    #[test]
    fn plist_mentions_binary_socket_and_label() {
        let p = plist(
            Path::new("/usr/local/bin/flintvmd"),
            Path::new("/tmp/f.sock"),
            Path::new("/tmp/log"),
        );
        assert!(p.contains("com.flintvm.flintvmd"));
        assert!(p.contains("<string>/usr/local/bin/flintvmd</string>"));
        assert!(p.contains("<string>/tmp/f.sock</string>"));
        assert!(p.contains("RunAtLoad"));
    }
}
