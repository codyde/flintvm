//! Wire protocol for the flint guest agent (PROTOCOL.md §1).
//!
//! The agent listens on vsock port [`AGENT_PORT`]. One operation per
//! connection. Every message is a frame: a big-endian `u32` length followed by
//! that many bytes of UTF-8 JSON (max [`MAX_FRAME`]). Binary payloads travel
//! base64-encoded in a `data` field.
//!
//! This crate is deliberately OS-independent so the guest agent (static
//! aarch64-musl) and host-side clients share exactly one definition of the
//! protocol. Framing IO is generic over [`std::io::Read`]/[`std::io::Write`].

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Write};

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Guest vsock port the agent listens on.
pub const AGENT_PORT: u32 = 5252;

/// Guest -> host port the agent dials to report readiness (boot and after a
/// restore). The host listens on the VMM's `<vsock-uds>_5253` unix socket.
pub const READY_PORT: u32 = 5253;

/// Vsock CID of the host, from the guest's point of view.
pub const HOST_CID: u32 = 2;

/// Version reported by `ping`.
pub const AGENT_VERSION: &str = "0.3.11";

/// Features a current guest agent reports in `ping` and `ready` frames.
/// Older images omit the field, so the daemon treats them as unsupported.
pub const AGENT_FEATURES: &[&str] = &[
    "virtiofs-mounts",
    "secrets",
    "secrets-status",
    "image_exec",
    "files",
    "tcp_connect",
    // sync credits host entropy and forces RNDRESEEDCRNG; the reply is only
    // sent after the kernel accepts both ioctls.
    "rng-reseed",
    // sync can write /run/flint/env and run the post-restore hook before
    // replying `synced`.
    "fork-env",
    "on-fork",
    // As init, the agent grows the root ext4 to fill its disk
    // (EXT4_IOC_RESIZE_FS, for VMs created with `disk_gib`); `pong` carries
    // the resulting `root_bytes` (or `root_error`).
    "grow-root",
    // `spawn` starts a detached process and returns its pid.
    "exec-detach",
    "service",
];

/// Reserved guest vsock port for the VMM's raw post-restore entropy push
/// (PROTOCOL.md §1). Newer agents listen on it with a best-effort raw frame;
/// flintvmd's authoritative reseed still goes through `sync` on 5252.
pub const RESEED_PORT: u32 = 9000;

/// Largest allowed frame body, in bytes (1 MiB).
pub const MAX_FRAME: usize = 1 << 20;

/// Canonical error codes from the protocol.
pub mod codes {
    pub const ENOENT: &str = "ENOENT";
    pub const EACCES: &str = "EACCES";
    pub const EINVAL: &str = "EINVAL";
    pub const EIO: &str = "EIO";
    pub const UNSUPPORTED: &str = "UNSUPPORTED";
}

// ---------------------------------------------------------------------------
// base64 helpers
// ---------------------------------------------------------------------------

/// Encode bytes for a `data` field.
pub fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decode a `data` field.
pub fn b64_decode(data: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::STANDARD.decode(data)
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

/// Why a frame could not be read.
#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the stream cleanly before a new frame started.
    Eof,
    /// An IO error (including a cancelled or truncated stream).
    Io(io::Error),
    /// A frame announced more than [`MAX_FRAME`] bytes.
    TooLarge(usize),
    /// The body was not valid UTF-8 / JSON.
    Decode(serde_json::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Eof => write!(f, "connection closed"),
            FrameError::Io(e) => write!(f, "io error: {e}"),
            FrameError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds {MAX_FRAME}"),
            FrameError::Decode(e) => write!(f, "invalid frame body: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        FrameError::Io(e)
    }
}

/// Read one frame body. Returns `Ok(None)` on a clean EOF at a frame boundary.
pub fn read_frame<R: Read>(r: &mut R) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len = [0u8; 4];
    match read_exact_or_eof(r, &mut len) {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Read and deserialize one frame. `Ok(None)` on clean EOF.
pub fn read_message<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<Option<T>, FrameError> {
    match read_frame(r)? {
        None => Ok(None),
        Some(body) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(FrameError::Decode),
    }
}

/// Serialize and write one frame, then flush.
pub fn write_message<W: Write, T: ?Sized + Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    write_frame_body(w, &body)
}

/// Write one already-serialized frame body.
pub fn write_frame_body<W: Write>(w: &mut W, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {} bytes exceeds {MAX_FRAME}", body.len()),
        ));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(body);
    w.write_all(&frame)?;
    w.flush()
}

/// Encode one message as a complete frame (handy for tests and buffering).
pub fn encode<T: ?Sized + Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    let mut out = Vec::with_capacity(4 + body.len());
    write_frame_body(&mut out, &body)?;
    Ok(out)
}

/// `read_exact`, but distinguishes "nothing at all" (EOF) from a partial read.
fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed inside a frame header",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Requests (host -> agent)
// ---------------------------------------------------------------------------

/// A network configuration carried by `configure`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetConfig {
    /// Interface address in CIDR form, e.g. `192.168.127.2/24`.
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns: Vec<String>,
}

/// Optional knobs for an `exec` request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecOptions {
    /// Extra environment variables, merged over the agent's defaults.
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    /// Allocate a PTY and merge stdout/stderr onto it.
    pub tty: bool,
    /// Initial PTY size (default 24x80).
    pub rows: Option<u16>,
    pub cols: Option<u16>,
    /// User name (resolved via /etc/passwd) or numeric uid.
    pub user: Option<String>,
}

/// A request frame. `op` is the serde tag; unknown ops fail to parse, which the
/// agent reports as `UNSUPPORTED`.
///
/// The trailing variants are the frames a client may send *during* an `exec`
/// or `write_file` operation; they share the same tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Liveness and version probe.
    Ping,
    Exec {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        tty: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// Run the image's default command: the OCI entrypoint plus `args` when
    /// non-empty, else the OCI cmd (Docker semantics: provided args replace
    /// cmd, the entrypoint is kept). The reply stream is identical to `exec`.
    ImageExec {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        tty: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// Start and supervise the VM's main service (the image ENTRYPOINT+CMD).
    /// The agent drains its output to the guest console and keeps the
    /// supervision state in guest memory so snapshots/forks restore it running.
    ServiceStart {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        /// `no`, `on-failure` or `always`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        restart: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_signal: Option<String>,
    },
    /// Report the supervised service's current state.
    ServiceStatus,
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mkdirs: Option<bool>,
    },
    Sync {
        unix_time_ns: i64,
        /// At least 32 bytes of fresh entropy, base64.
        entropy: String,
        /// Optional: set the hostname in the same operation (restore/fork).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hostname: Option<String>,
        /// Optional: replace the agent-managed secrets in the same op (restore).
        /// `Some(empty)` clears them (default for forks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secrets: Option<BTreeMap<String, String>>,
        /// Optional: post-restore hook command for forks. Runs after the
        /// entropy reseed and env write, before the `synced` reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_fork: Option<String>,
        /// Optional: KEY=VALUE overrides written to `/run/flint/env` (replacing
        /// the file) before the hook runs. `Some(empty)` clears it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
        /// Per-clone index (0-based) exported to the hook as FLINTVM_FORK_INDEX.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_index: Option<u32>,
        /// Parent snapshot/VM label exported to the hook as FLINTVM_PARENT.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        /// Clone name exported to the hook as FLINTVM_VM_NAME (falls back to
        /// `hostname`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fork_name: Option<String>,
    },
    /// Replace the agent-managed secrets (env defaults + /run/secrets files).
    Secrets {
        secrets: BTreeMap<String, String>,
    },
    /// Report how many managed secrets and `/run/secrets` entries remain.
    /// Used by the daemon to confirm a scrub before snapshotting.
    SecretsStatus,
    Configure {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hostname: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<NetConfig>,
    },
    Shutdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reboot: Option<bool>,
    },
    /// Turn the connection into a raw pipe to 127.0.0.1:<port> in the guest.
    TcpConnect {
        port: u16,
    },
    /// Start argv detached (setsid, stdio to the VM console/log or /dev/null),
    /// reply `{"kind":"spawned","pid":N}` and close. No output stream follows.
    Spawn {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// Write data to a running exec's stdin.
    Stdin {
        data: String,
    },
    /// Close a running exec's stdin (EOF).
    StdinClose,
    /// Resize a running PTY exec.
    Resize {
        rows: u16,
        cols: u16,
    },
    /// Deliver a signal to a running exec's process group.
    Signal {
        signal: i32,
    },
    /// Write-file data chunk.
    Chunk {
        data: String,
    },
    /// End of a write-file stream.
    Eof,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Request {
    /// Build an `exec` request from argv plus options.
    pub fn exec(argv: Vec<String>, opts: ExecOptions) -> Self {
        Request::Exec {
            argv,
            env: opts.env,
            cwd: opts.cwd,
            tty: opts.tty,
            rows: opts.rows,
            cols: opts.cols,
            user: opts.user,
        }
    }

    /// Build an `image_exec` request: the image's entrypoint plus `args` (or
    /// its cmd when `args` is empty).
    pub fn image_exec(args: Vec<String>, opts: ExecOptions) -> Self {
        Request::ImageExec {
            args,
            env: opts.env,
            cwd: opts.cwd,
            tty: opts.tty,
            rows: opts.rows,
            cols: opts.cols,
            user: opts.user,
        }
    }

    pub fn read_file(path: impl Into<String>) -> Self {
        Request::ReadFile { path: path.into() }
    }

    pub fn write_file(path: impl Into<String>) -> Self {
        Request::WriteFile {
            path: path.into(),
            mode: None,
            mkdirs: None,
        }
    }

    pub fn sync(unix_time_ns: i64, entropy: &[u8]) -> Self {
        Request::Sync {
            unix_time_ns,
            entropy: b64_encode(entropy),
            hostname: None,
            secrets: None,
            on_fork: None,
            env: None,
            fork_index: None,
            parent: None,
            fork_name: None,
        }
    }

    /// `sync` that also sets the guest hostname (used after a fork restore).
    pub fn sync_with_hostname(unix_time_ns: i64, entropy: &[u8], hostname: Option<String>) -> Self {
        Request::Sync {
            unix_time_ns,
            entropy: b64_encode(entropy),
            hostname,
            secrets: None,
            on_fork: None,
            env: None,
            fork_index: None,
            parent: None,
            fork_name: None,
        }
    }

    /// `sync` with hostname and an optional replacement secret set.
    pub fn sync_with_hostname_secrets(
        unix_time_ns: i64,
        entropy: &[u8],
        hostname: Option<String>,
        secrets: Option<BTreeMap<String, String>>,
    ) -> Self {
        Request::Sync {
            unix_time_ns,
            entropy: b64_encode(entropy),
            hostname,
            secrets,
            on_fork: None,
            env: None,
            fork_index: None,
            parent: None,
            fork_name: None,
        }
    }

    /// `sync` for a fork restore: hostname, secrets, RNG reseed, optional
    /// post-restore hook and `/run/flint/env` overrides in one op.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_for_fork(
        unix_time_ns: i64,
        entropy: &[u8],
        hostname: Option<String>,
        secrets: Option<BTreeMap<String, String>>,
        on_fork: Option<String>,
        env: Option<BTreeMap<String, String>>,
        fork_index: Option<u32>,
        parent: Option<String>,
        fork_name: Option<String>,
    ) -> Self {
        Request::Sync {
            unix_time_ns,
            entropy: b64_encode(entropy),
            hostname,
            secrets,
            on_fork,
            env,
            fork_index,
            parent,
            fork_name,
        }
    }

    pub fn secrets(secrets: BTreeMap<String, String>) -> Self {
        Request::Secrets { secrets }
    }

    pub fn stdin(data: &[u8]) -> Self {
        Request::Stdin {
            data: b64_encode(data),
        }
    }

    pub fn chunk(data: &[u8]) -> Self {
        Request::Chunk {
            data: b64_encode(data),
        }
    }
}

// ---------------------------------------------------------------------------
// Events (agent -> host)
// ---------------------------------------------------------------------------

/// An event frame from the agent. `kind` is the serde tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// Reply to `ping`.
    Pong {
        version: String,
        uptime_ms: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        /// Size of the root filesystem after boot-time growing (`grow-root`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_bytes: Option<u64>,
        /// Why growing the root filesystem failed, if it did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_error: Option<String>,
    },
    /// Reply to `exec` once the child exists.
    Started { pid: u32 },
    /// Reply to `spawn` (detached exec) with the new session leader's pid.
    Spawned { pid: u32 },
    /// Child stdout (or the PTY master in tty mode).
    Stdout { data: String },
    /// Child stderr; never sent in tty mode.
    Stderr { data: String },
    /// Child exited. Exactly one of `code`/`signal` is set.
    Exit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
    /// Reply to `read_file`, before the chunks.
    File { mode: u32, size: u64 },
    /// File data chunk (read_file and write_file framing share the name).
    Chunk { data: String },
    /// End of a read_file stream.
    Eof,
    /// Reply to `write_file`, ready for chunks. On the readiness port the same
    /// kind carries `version`/`uptime_ms`/`boot_id` (see PROTOCOL.md §1).
    Ready {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uptime_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot_id: Option<String>,
        /// Capability names, e.g. `["virtiofs-mounts","secrets"]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// Reply to the write_file `eof` frame.
    Written { size: u64 },
    /// Reply to `service_start`.
    ServiceStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    /// Reply to `service_status`. `state` is `none`, `running` or `exited`;
    /// a signal death also fills in `exit_code` as `128 + signal`.
    ServiceStatus {
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        #[serde(default)]
        restarts: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Reply to `sync`.
    Synced,
    /// Reply to `secrets`.
    SecretsApplied,
    /// Reply to `secrets_status`: entries in the agent map and in `/run/secrets`.
    SecretsStatus { count: usize, files: usize },
    /// Reply to `configure`.
    Configured,
    /// Reply to `tcp_connect`: the stream is now a raw byte pipe to the guest's
    /// 127.0.0.1:<port>.
    Connected,
    /// Reply to `shutdown`.
    Ok,
    /// Any failure; the agent closes the connection after this.
    Error { message: String, code: String },
}

impl Event {
    pub fn stdout(data: &[u8]) -> Self {
        Event::Stdout {
            data: b64_encode(data),
        }
    }

    pub fn stderr(data: &[u8]) -> Self {
        Event::Stderr {
            data: b64_encode(data),
        }
    }

    pub fn chunk(data: &[u8]) -> Self {
        Event::Chunk {
            data: b64_encode(data),
        }
    }

    pub fn exit_code(code: i32) -> Self {
        Event::Exit {
            code: Some(code),
            signal: None,
        }
    }

    pub fn exit_signal(signal: i32) -> Self {
        Event::Exit {
            code: None,
            signal: Some(signal),
        }
    }

    pub fn error(message: impl Into<String>, code: impl Into<String>) -> Self {
        Event::Error {
            message: message.into(),
            code: code.into(),
        }
    }

    /// The plain `write_file` acknowledgement: `{"kind":"ready"}`.
    pub fn ready() -> Self {
        Event::Ready {
            version: None,
            uptime_ms: None,
            boot_id: None,
            features: Vec::new(),
        }
    }

    /// One readiness announcement for the host (PROTOCOL.md §1).
    pub fn agent_ready(
        version: impl Into<String>,
        uptime_ms: u64,
        boot_id: impl Into<String>,
    ) -> Self {
        Event::Ready {
            version: Some(version.into()),
            uptime_ms: Some(uptime_ms),
            boot_id: Some(boot_id.into()),
            features: Vec::new(),
        }
    }

    /// Readiness announcement including the agent capability list.
    pub fn agent_ready_with_features(
        version: impl Into<String>,
        uptime_ms: u64,
        boot_id: impl Into<String>,
        features: &[&str],
    ) -> Self {
        Event::Ready {
            version: Some(version.into()),
            uptime_ms: Some(uptime_ms),
            boot_id: Some(boot_id.into()),
            features: features.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Decode a `data` field; errors if this event has none.
    pub fn data(&self) -> Option<Result<Vec<u8>, base64::DecodeError>> {
        match self {
            Event::Stdout { data } | Event::Stderr { data } | Event::Chunk { data } => {
                Some(b64_decode(data))
            }
            _ => None,
        }
    }
}

/// Map an OS error to one of the protocol's error codes.
pub fn error_code(e: &io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(2) => codes::ENOENT, // ENOENT
        Some(13) => codes::EACCES,
        Some(22) => codes::EINVAL,
        Some(_) => codes::EIO,
        None => match e.kind() {
            io::ErrorKind::NotFound => codes::ENOENT,
            io::ErrorKind::PermissionDenied => codes::EACCES,
            io::ErrorKind::InvalidInput => codes::EINVAL,
            _ => codes::EIO,
        },
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    fn roundtrip_request(raw: &str) -> Request {
        let req: Request = serde_json::from_str(raw).unwrap();
        // Re-serializing must once again parse to the same value.
        let back: Request = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req, back);
        req
    }

    #[test]
    fn parses_every_documented_request() {
        assert_eq!(roundtrip_request(r#"{"op":"ping"}"#), Request::Ping);

        let exec = roundtrip_request(
            r#"{"op":"exec","argv":["sh","-c","echo hi"],"env":{"A":"b"},"cwd":"/tmp","tty":true,"rows":40,"cols":100,"user":"root"}"#,
        );
        match exec {
            Request::Exec {
                argv,
                env,
                cwd,
                tty,
                rows,
                cols,
                user,
            } => {
                assert_eq!(argv, ["sh", "-c", "echo hi"]);
                assert_eq!(env.get("A").map(String::as_str), Some("b"));
                assert_eq!(cwd.as_deref(), Some("/tmp"));
                assert!(tty);
                assert_eq!(rows, Some(40));
                assert_eq!(cols, Some(100));
                assert_eq!(user.as_deref(), Some("root"));
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // Omitted optional exec fields default cleanly.
        match roundtrip_request(r#"{"op":"exec","argv":["true"]}"#) {
            Request::Exec { tty, env, rows, .. } => {
                assert!(!tty);
                assert!(env.is_empty());
                assert_eq!(rows, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        assert_eq!(
            roundtrip_request(r#"{"op":"read_file","path":"/etc/hostname"}"#),
            Request::read_file("/etc/hostname")
        );
        match roundtrip_request(r#"{"op":"image_exec","args":["-c","echo hi"],"tty":true}"#) {
            Request::ImageExec { args, tty, env, .. } => {
                assert_eq!(args, ["-c", "echo hi"]);
                assert!(tty);
                assert!(env.is_empty());
            }
            other => panic!("wrong variant: {other:?}"),
        }
        match roundtrip_request(
            r#"{"op":"service_start","argv":["postgres"],"env":{"A":"b"},"cwd":"/","user":"postgres","restart":"on-failure","stop_signal":"SIGTERM"}"#,
        ) {
            Request::ServiceStart {
                argv,
                env,
                cwd,
                user,
                restart,
                stop_signal,
            } => {
                assert_eq!(argv, ["postgres"]);
                assert_eq!(env.get("A").map(String::as_str), Some("b"));
                assert_eq!(cwd.as_deref(), Some("/"));
                assert_eq!(user.as_deref(), Some("postgres"));
                assert_eq!(restart, "on-failure");
                assert_eq!(stop_signal.as_deref(), Some("SIGTERM"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(
            roundtrip_request(r#"{"op":"service_status"}"#),
            Request::ServiceStatus
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"image_exec"}"#),
            Request::ImageExec {
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                tty: false,
                rows: None,
                cols: None,
                user: None,
            }
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"write_file","path":"/tmp/x","mode":420,"mkdirs":true}"#),
            Request::WriteFile {
                path: "/tmp/x".into(),
                mode: Some(420),
                mkdirs: Some(true)
            }
        );
        assert!(matches!(
            roundtrip_request(
                r#"{"op":"sync","unix_time_ns":1700000000000000000,"entropy":"AAAA"}"#
            ),
            Request::Sync {
                unix_time_ns: 1_700_000_000_000_000_000,
                ..
            }
        ));
        match roundtrip_request(r#"{"op":"secrets","secrets":{"TOKEN":"s3cret"}}"#) {
            Request::Secrets { secrets } => assert_eq!(secrets["TOKEN"], "s3cret"),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            roundtrip_request(r#"{"op":"secrets_status"}"#),
            Request::SecretsStatus
        );
        match roundtrip_request(r#"{"op":"sync","unix_time_ns":1,"entropy":"AAAA","secrets":{}}"#) {
            Request::Sync { secrets, .. } => assert_eq!(secrets, Some(BTreeMap::new())),
            other => panic!("unexpected: {other:?}"),
        }
        match roundtrip_request(
            r#"{"op":"sync","unix_time_ns":1,"entropy":"AAAA","on_fork":"echo hi","env":{"A":"b"},"fork_index":3,"parent":"base/snap","fork_name":"clone-3"}"#,
        ) {
            Request::Sync {
                on_fork,
                env,
                fork_index,
                parent,
                fork_name,
                ..
            } => {
                assert_eq!(on_fork.as_deref(), Some("echo hi"));
                assert_eq!(env.unwrap()["A"], "b");
                assert_eq!(fork_index, Some(3));
                assert_eq!(parent.as_deref(), Some("base/snap"));
                assert_eq!(fork_name.as_deref(), Some("clone-3"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match roundtrip_request(r#"{"op":"spawn","argv":["sleep","9"],"cwd":"/tmp"}"#) {
            Request::Spawn { argv, cwd, .. } => {
                assert_eq!(argv, ["sleep", "9"]);
                assert_eq!(cwd.as_deref(), Some("/tmp"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match roundtrip_request(
            r#"{"op":"configure","hostname":"demo","net":{"ip":"10.0.0.2/24","gateway":"10.0.0.1","dns":["1.1.1.1"]}}"#,
        ) {
            Request::Configure { hostname, net } => {
                assert_eq!(hostname.as_deref(), Some("demo"));
                let net = net.unwrap();
                assert_eq!(net.ip, "10.0.0.2/24");
                assert_eq!(net.gateway.as_deref(), Some("10.0.0.1"));
                assert_eq!(net.dns, ["1.1.1.1"]);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(
            roundtrip_request(r#"{"op":"shutdown","reboot":true}"#),
            Request::Shutdown { reboot: Some(true) }
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"tcp_connect","port":8080}"#),
            Request::TcpConnect { port: 8080 }
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"shutdown"}"#),
            Request::Shutdown { reboot: None }
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"stdin","data":"aGk="}"#),
            Request::stdin(b"hi")
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"stdin_close"}"#),
            Request::StdinClose
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"resize","rows":24,"cols":80}"#),
            Request::Resize { rows: 24, cols: 80 }
        );
        assert_eq!(
            roundtrip_request(r#"{"op":"signal","signal":15}"#),
            Request::Signal { signal: 15 }
        );
        assert_eq!(roundtrip_request(r#"{"op":"eof"}"#), Request::Eof);
    }

    #[test]
    fn rejects_unknown_and_malformed_ops() {
        assert!(serde_json::from_str::<Request>(r#"{"op":"frobnicate"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"op":"exec"}"#).is_err()); // argv missing
        assert!(serde_json::from_str::<Request>(r#"{}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"op":"exec","argv":"nope"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"op":"image_exec","args":"nope"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"op":"service_start"}"#).is_err());
    }

    #[test]
    fn events_serialize_to_the_documented_shapes() {
        assert_eq!(
            json(
                &serde_json::to_string(&Event::Pong {
                    version: AGENT_VERSION.into(),
                    uptime_ms: 42,
                    features: Vec::new(),
                    root_bytes: None,
                    root_error: None,
                })
                .unwrap()
            ),
            json(r#"{"kind":"pong","version":"0.3.11","uptime_ms":42}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::exit_code(3)).unwrap()),
            json(r#"{"kind":"exit","code":3}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::exit_signal(9)).unwrap()),
            json(r#"{"kind":"exit","signal":9}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::stdout(b"hi")).unwrap()),
            json(r#"{"kind":"stdout","data":"aGk="}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::error("nope", codes::ENOENT)).unwrap()),
            json(r#"{"kind":"error","message":"nope","code":"ENOENT"}"#)
        );
        assert_eq!(
            json(
                &serde_json::to_string(&Event::File {
                    mode: 0o644,
                    size: 5
                })
                .unwrap()
            ),
            json(r#"{"kind":"file","mode":420,"size":5}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Eof).unwrap()),
            json(r#"{"kind":"eof"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::SecretsStatus { count: 2, files: 1 }).unwrap()),
            json(r#"{"kind":"secrets_status","count":2,"files":1}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::ready()).unwrap()),
            json(r#"{"kind":"ready"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::agent_ready("0.3.11", 175, "boot-1")).unwrap()),
            json(r#"{"kind":"ready","version":"0.3.11","uptime_ms":175,"boot_id":"boot-1"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Connected).unwrap()),
            json(r#"{"kind":"connected"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Spawned { pid: 99 }).unwrap()),
            json(r#"{"kind":"spawned","pid":99}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Written { size: 9 }).unwrap()),
            json(r#"{"kind":"written","size":9}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Synced).unwrap()),
            json(r#"{"kind":"synced"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::ServiceStarted { pid: Some(42) }).unwrap()),
            json(r#"{"kind":"service_started","pid":42}"#)
        );
        assert_eq!(
            json(
                &serde_json::to_string(&Event::ServiceStatus {
                    state: "exited".into(),
                    pid: None,
                    exit_code: Some(1),
                    signal: None,
                    restarts: 0,
                    error: None,
                })
                .unwrap()
            ),
            json(r#"{"kind":"service_status","state":"exited","exit_code":1,"restarts":0}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Configured).unwrap()),
            json(r#"{"kind":"configured"}"#)
        );
        assert_eq!(
            json(&serde_json::to_string(&Event::Ok).unwrap()),
            json(r#"{"kind":"ok"}"#)
        );

        // And they parse back.
        for raw in [
            r#"{"kind":"pong","version":"0.3.11","uptime_ms":1}"#,
            r#"{"kind":"started","pid":7}"#,
            r#"{"kind":"stdout","data":"aGk="}"#,
            r#"{"kind":"stderr","data":"aGk="}"#,
            r#"{"kind":"exit","code":0}"#,
            r#"{"kind":"exit","signal":9}"#,
            r#"{"kind":"file","mode":420,"size":1}"#,
            r#"{"kind":"chunk","data":"aGk="}"#,
            r#"{"kind":"eof"}"#,
            r#"{"kind":"ready"}"#,
            r#"{"kind":"ready","version":"0.3.11","uptime_ms":1,"boot_id":"b"}"#,
            r#"{"kind":"connected"}"#,
            r#"{"kind":"written","size":1}"#,
            r#"{"kind":"synced"}"#,
            r#"{"kind":"service_started","pid":7}"#,
            r#"{"kind":"service_status","state":"running","pid":7,"restarts":0}"#,
            r#"{"kind":"service_status","state":"exited","exit_code":1,"restarts":2}"#,
            r#"{"kind":"configured"}"#,
            r#"{"kind":"ok"}"#,
            r#"{"kind":"error","message":"x","code":"EIO"}"#,
        ] {
            serde_json::from_str::<Event>(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        }
    }

    #[test]
    fn base64_roundtrip() {
        let data: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        let enc = b64_encode(&data);
        assert_eq!(b64_decode(&enc).unwrap(), data);
        assert!(b64_decode("!!not base64!!").is_err());
    }

    #[test]
    fn frame_roundtrip_multiple_messages() {
        let mut buf = Vec::new();
        write_message(&mut buf, &Request::Ping).unwrap();
        write_message(&mut buf, &Request::read_file("/x")).unwrap();
        let mut rd = &buf[..];
        assert_eq!(
            read_message::<_, Request>(&mut rd).unwrap(),
            Some(Request::Ping)
        );
        assert_eq!(
            read_message::<_, Request>(&mut rd).unwrap(),
            Some(Request::read_file("/x"))
        );
        assert_eq!(read_message::<_, Request>(&mut rd).unwrap(), None); // clean EOF
    }

    #[test]
    fn frame_header_is_big_endian_length() {
        let frame = encode(&Request::Ping).unwrap();
        let body = br#"{"op":"ping"}"#;
        assert_eq!(&frame[..4], &(body.len() as u32).to_be_bytes());
        assert_eq!(&frame[4..], body);
    }

    #[test]
    fn oversized_frame_is_rejected_without_allocating() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_FRAME + 1) as u32).to_be_bytes());
        // No body needed: the length is rejected before reading it.
        assert!(
            matches!(read_frame(&mut &buf[..]), Err(FrameError::TooLarge(n)) if n == MAX_FRAME + 1)
        );

        assert!(write_frame_body(&mut Vec::new(), &vec![0u8; MAX_FRAME + 1]).is_err());
    }

    #[test]
    fn max_size_frame_is_accepted() {
        let body = vec![b' '; MAX_FRAME];
        let mut framed = Vec::new();
        write_frame_body(&mut framed, &body).unwrap();
        let got = read_frame(&mut &framed[..]).unwrap().unwrap();
        assert_eq!(got.len(), MAX_FRAME);
    }

    #[test]
    fn truncated_frame_is_an_error_not_eof() {
        // Length says 10 bytes, only 4 arrive.
        let mut buf = 10u32.to_be_bytes().to_vec();
        buf.extend_from_slice(b"abcd");
        assert!(matches!(read_frame(&mut &buf[..]), Err(FrameError::Io(_))));
    }

    #[test]
    fn invalid_json_body_is_a_decode_error() {
        let mut buf = 3u32.to_be_bytes().to_vec();
        buf.extend_from_slice(b"\xff\xfe\xfd");
        assert!(matches!(read_frame(&mut &buf[..]), Ok(Some(_))));
        assert!(matches!(
            read_message::<_, Request>(&mut &buf[..]),
            Err(FrameError::Decode(_))
        ));
    }

    #[test]
    fn error_code_mapping_covers_protocol_codes() {
        for (errno, want) in [(2, codes::ENOENT), (13, codes::EACCES), (22, codes::EINVAL)] {
            let e = io::Error::from_raw_os_error(errno);
            assert_eq!(error_code(&e), want);
        }
        assert_eq!(error_code(&io::Error::other("x")), codes::EIO);
    }
}
