//! Host-side client for the flint guest agent.
//!
//! Speaks the Firecracker hybrid-vsock UDS protocol: connect to the VMM's
//! vsock socket, write `CONNECT 5252\n`, read `OK <hostport>\n`, then exchange
//! [`flint_proto`] frames over the same stream.
//!
//! ```no_run
//! use flint_agent_client::AgentClient;
//! use flint_proto::ExecOptions;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut c = AgentClient::connect(std::path::Path::new("/tmp/v.sock"))?;
//! let pong = c.ping()?;
//! println!("agent {} up {} ms", pong.version, pong.uptime_ms);
//!
//! let out = c.run(vec!["uname".into(), "-a".into()], ExecOptions::default())?;
//! println!("{}", String::from_utf8_lossy(&out.stdout));
//! # Ok(()) }
//! ```
//!
//! `flint-agent-client` (same crate, binary) is the CLI used by the E2E script
//! and can be reused by the CLI lane for `flintvm exec` / `flintvm cp`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flint_proto::{
    AGENT_PORT, Event, ExecOptions, NetConfig, READY_PORT, Request, b64_decode, read_message,
    write_message,
};

/// Chunk size used by `write_file`.
pub const WRITE_CHUNK: usize = 64 * 1024;

/// Outcome of a completed `exec`.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub pid: u32,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecResult {
    /// Shell-style success check.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// A live `exec` conversation. Drop it (or [`ExecSession::collect`]) to finish.
pub struct ExecSession<'a> {
    client: &'a mut AgentClient,
    pub pid: u32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    exited: bool,
}

impl<'a> ExecSession<'a> {
    pub fn write_stdin(&mut self, data: &[u8]) -> io::Result<()> {
        self.client.send(&Request::stdin(data))
    }

    /// Tell the agent no more stdin is coming. Best-effort: a fast command can
    /// finish and close the connection before this frame lands (observed as
    /// `Broken pipe` on ~10% of `exec true`), which is not a command failure.
    pub fn close_stdin(&mut self) -> io::Result<()> {
        match self.client.send(&Request::StdinClose) {
            Err(e) if is_peer_gone(&e) => Ok(()),
            other => other,
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        self.client.send(&Request::Resize { rows, cols })
    }

    pub fn signal(&mut self, signal: i32) -> io::Result<()> {
        self.client.send(&Request::Signal { signal })
    }

    /// Receive the next event, accumulating output and exit status. Returns
    /// `Ok(None)` once the exec has exited.
    pub fn next_event(&mut self) -> io::Result<Option<Event>> {
        if self.exited {
            return Ok(None);
        }
        let ev = self.client.recv()?;
        match &ev {
            Event::Stdout { data } => self.stdout.extend(decode(data)?),
            Event::Stderr { data } => self.stderr.extend(decode(data)?),
            Event::Exit { code, signal } => {
                self.code = *code;
                self.signal = *signal;
                self.exited = true;
            }
            _ => {}
        }
        Ok(Some(ev))
    }

    /// Read events until exit, returning the accumulated result.
    pub fn collect(mut self) -> io::Result<ExecResult> {
        while self.next_event()?.is_some() {}
        Ok(ExecResult {
            pid: self.pid,
            code: self.code,
            signal: self.signal,
            stdout: std::mem::take(&mut self.stdout),
            stderr: std::mem::take(&mut self.stderr),
        })
    }

    /// The child's exit code, or 128+signal for a signal death.
    pub fn exit_code(&self) -> Option<i32> {
        self.code.or_else(|| self.signal.map(|s| 128 + s))
    }
}

/// The peer closed the stream. A fast command can finish (and the agent close)
/// before a terminal `stdin_close` frame lands; for that fire-and-forget frame
/// the closed peer is not an error.
fn is_peer_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected
    )
}

fn decode(data: &str) -> io::Result<Vec<u8>> {
    b64_decode(data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// A connected agent control session. One connection = one operation (plus
/// any in-op frames).
pub struct AgentClient {
    wr: UnixStream,
    rd: BufReader<UnixStream>,
    uds: PathBuf,
    /// Port we connected to, for diagnostics.
    pub port: u32,
}

impl AgentClient {
    /// Connect to the agent through the VMM's vsock UDS (`CONNECT 5252`).
    pub fn connect(uds: &Path) -> io::Result<Self> {
        Self::connect_port(uds, AGENT_PORT)
    }

    /// Connect to an arbitrary guest port through the same UDS.
    pub fn connect_port(uds: &Path, port: u32) -> io::Result<Self> {
        Self::connect_port_timeout(uds, port, None)
    }

    /// Connect with a timeout covering the vsock handshake. A restored guest can
    /// take a moment to service its vsock listener; without this the handshake
    /// read can block forever.
    pub fn connect_port_timeout(
        uds: &Path,
        port: u32,
        timeout: Option<Duration>,
    ) -> io::Result<Self> {
        let mut wr = UnixStream::connect(uds)?;
        if let Some(t) = timeout {
            wr.set_read_timeout(Some(t))?;
            wr.set_write_timeout(Some(t))?;
        }
        // The VMM drops the connection when nothing listens on the guest
        // port; if that happens before this write, it fails (EPIPE on Linux,
        // ENOTCONN on macOS once the peer is gone) instead of the read below
        // seeing EOF. Same meaning, same error.
        let aborted = |e: io::Error| match e.kind() {
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected => io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!(
                    "vsock UDS closed during CONNECT {port}: {e} (is the guest agent listening?)"
                ),
            ),
            k => io::Error::new(k, format!("handshake write: {e}")),
        };
        writeln!(wr, "CONNECT {port}").map_err(aborted)?;
        wr.flush().map_err(aborted)?;
        let mut rd = BufReader::new(wr.try_clone()?);
        let mut line = String::new();
        let n = match rd.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("vsock CONNECT {port} failed: {e} (is the guest agent listening?)"),
                ));
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("vsock UDS closed during CONNECT {port} (is the guest agent listening?)"),
            ));
        }
        let line = line.trim_end();
        if !line.starts_with("OK") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected vsock handshake reply: {line:?}"),
            ));
        }
        if timeout.is_some() {
            let _ = wr.set_read_timeout(None);
            let _ = wr.set_write_timeout(None);
        }
        Ok(Self {
            wr,
            rd,
            uds: uds.to_path_buf(),
            port,
        })
    }

    /// [`AgentClient::connect`] with a bounded handshake.
    pub fn connect_timeout(uds: &Path, timeout: Duration) -> io::Result<Self> {
        Self::connect_port_timeout(uds, AGENT_PORT, Some(timeout))
    }

    /// The vsock UDS this client connected through.
    pub fn uds_path(&self) -> &Path {
        &self.uds
    }

    /// Attach to an already-connected stream (no vsock handshake).
    pub fn from_stream(stream: UnixStream) -> io::Result<Self> {
        let wr = stream.try_clone()?;
        Ok(Self {
            wr,
            rd: BufReader::new(stream),
            uds: PathBuf::new(),
            port: AGENT_PORT,
        })
    }

    /// Bound blocking reads (e.g. so a hung command cannot wedge a caller).
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.rd.get_ref().set_read_timeout(timeout)
    }

    /// Bound both directions of the stream (used by the CLI's `--timeout`).
    pub fn set_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.rd.get_ref().set_read_timeout(timeout)?;
        self.wr.set_write_timeout(timeout)
    }

    pub fn send(&mut self, req: &Request) -> io::Result<()> {
        write_message(&mut self.wr, req)
    }

    pub fn recv(&mut self) -> io::Result<Event> {
        match read_message::<_, Event>(&mut self.rd) {
            Ok(Some(ev)) => {
                if let Event::Error { message, code } = &ev {
                    return Err(io::Error::other(format!("agent error {code}: {message}")));
                }
                Ok(ev)
            }
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "agent closed the connection",
            )),
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }

    /// `ping`: returns `(version, uptime_ms)`.
    pub fn ping(&mut self) -> io::Result<Pong> {
        self.send(&Request::Ping)?;
        match self.recv()? {
            Event::Pong {
                version,
                uptime_ms,
                features,
                root_bytes,
                root_error,
            } => Ok(Pong {
                version,
                uptime_ms,
                features,
                root_bytes,
                root_error,
            }),
            other => Err(unexpected("pong", &other)),
        }
    }

    /// Start an exec; reads the `started` frame before returning.
    pub fn start_exec(
        &mut self,
        argv: Vec<String>,
        opts: ExecOptions,
    ) -> io::Result<ExecSession<'_>> {
        self.start_request(Request::exec(argv, opts))
    }

    /// Start the image's default command (OCI entrypoint + `args`, or its cmd
    /// when `args` is empty). Same event stream as `exec`.
    pub fn start_image(
        &mut self,
        args: Vec<String>,
        opts: ExecOptions,
    ) -> io::Result<ExecSession<'_>> {
        self.start_request(Request::image_exec(args, opts))
    }

    fn start_request(&mut self, request: Request) -> io::Result<ExecSession<'_>> {
        self.send(&request)?;
        match self.recv()? {
            Event::Started { pid } => Ok(ExecSession {
                client: self,
                pid,
                stdout: Vec::new(),
                stderr: Vec::new(),
                code: None,
                signal: None,
                exited: false,
            }),
            other => Err(unexpected("started", &other)),
        }
    }

    /// Run a command to completion, collecting output.
    pub fn run(&mut self, argv: Vec<String>, opts: ExecOptions) -> io::Result<ExecResult> {
        self.start_exec(argv, opts)?.collect()
    }

    /// Run the image's default command to completion.
    pub fn run_image(&mut self, args: Vec<String>, opts: ExecOptions) -> io::Result<ExecResult> {
        self.start_image(args, opts)?.collect()
    }

    /// Run a command with a fixed stdin payload, then collect.
    ///
    /// Sends all input before reading output; for interactive or very chatty
    /// pairs use [`Self::start_exec`] and interleave.
    pub fn run_with_input(
        &mut self,
        argv: Vec<String>,
        opts: ExecOptions,
        input: &[u8],
    ) -> io::Result<ExecResult> {
        let mut s = self.start_exec(argv, opts)?;
        s.write_stdin(input)?;
        s.close_stdin()?;
        s.collect()
    }

    /// Read a guest file: returns `(mode, contents)`.
    pub fn read_file(&mut self, path: &str) -> io::Result<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        let mode = self.read_file_to(path, &mut out)?;
        Ok((mode, out))
    }

    /// Stream a guest file into `sink`; returns its permission bits.
    pub fn read_file_to(&mut self, path: &str, sink: &mut impl Write) -> io::Result<u32> {
        self.send(&Request::read_file(path))?;
        let mode = match self.recv()? {
            Event::File { mode, .. } => mode,
            other => return Err(unexpected("file", &other)),
        };
        loop {
            match self.recv()? {
                Event::Chunk { data } => sink.write_all(&decode(&data)?)?,
                Event::Eof => break,
                other => return Err(unexpected("chunk/eof", &other)),
            }
        }
        Ok(mode)
    }

    /// Write a guest file from memory; returns the number of bytes written.
    pub fn write_file(
        &mut self,
        path: &str,
        mode: Option<u32>,
        mkdirs: bool,
        data: &[u8],
    ) -> io::Result<u64> {
        self.write_file_from(path, mode, mkdirs, &mut &data[..])
    }

    /// Stream a local reader into a guest file; returns bytes written.
    pub fn write_file_from(
        &mut self,
        path: &str,
        mode: Option<u32>,
        mkdirs: bool,
        src: &mut impl Read,
    ) -> io::Result<u64> {
        self.send(&Request::WriteFile {
            path: path.to_string(),
            mode,
            mkdirs: Some(mkdirs),
        })?;
        match self.recv()? {
            Event::Ready { .. } => {}
            other => return Err(unexpected("ready", &other)),
        }
        let mut buf = vec![0u8; WRITE_CHUNK];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if let Err(e) = self.send(&Request::chunk(&buf[..n])) {
                // The agent may have failed and closed the connection while we
                // were still sending: surface its error frame if there is one.
                return Err(self.explain_send_failure(e));
            }
        }
        if let Err(e) = self.send(&Request::Eof) {
            return Err(self.explain_send_failure(e));
        }
        match self.recv()? {
            Event::Written { size } => Ok(size),
            other => Err(unexpected("written", &other)),
        }
    }

    /// After a failed write, try to read the agent's error frame. Returns the
    /// original error if the peer sent nothing readable.
    fn explain_send_failure(&mut self, original: io::Error) -> io::Error {
        match self.recv() {
            Ok(_) => original,
            Err(e) if e.to_string().contains("agent error") => e,
            Err(_) => original,
        }
    }

    /// Ask the agent to pipe this connection to 127.0.0.1:<port> in the guest.
    /// After this returns, no more framed messages may be exchanged.
    pub fn connect_tcp(&mut self, port: u16) -> io::Result<()> {
        self.send(&Request::TcpConnect { port })?;
        match self.recv()? {
            Event::Connected => Ok(()),
            other => Err(unexpected("connected", &other)),
        }
    }

    /// Consume the client after `connect_tcp`: returns the raw stream plus any
    /// bytes the guest already sent (e.g. a server banner).
    pub fn into_pipe(self) -> AgentPipe {
        let pending = self.rd.buffer().to_vec();
        let stream = self.rd.into_inner();
        AgentPipe { stream, pending }
    }

    /// Set the guest clock and reseed its RNG.
    pub fn sync(&mut self) -> io::Result<()> {
        self.sync_with_hostname(None)
    }

    /// `sync`, optionally also setting the guest hostname in the same op.
    pub fn sync_with_hostname(&mut self, hostname: Option<String>) -> io::Result<()> {
        self.sync_with_hostname_secrets(hostname, None)
    }

    /// `sync` with hostname and an optional replacement secret map.
    pub fn sync_with_hostname_secrets(
        &mut self,
        hostname: Option<String>,
        secrets: Option<BTreeMap<String, String>>,
    ) -> io::Result<()> {
        self.sync_restore(hostname, secrets, None, None, None, None, None)
    }

    /// `sync` with all optional restore/fork fields (additive; older agents
    /// ignore the extra JSON fields and newer agents act on them).
    #[allow(clippy::too_many_arguments)]
    pub fn sync_restore(
        &mut self,
        hostname: Option<String>,
        secrets: Option<BTreeMap<String, String>>,
        on_fork: Option<String>,
        env: Option<BTreeMap<String, String>>,
        fork_index: Option<u32>,
        parent: Option<String>,
        fork_name: Option<String>,
    ) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut entropy = [0u8; 64];
        File::open("/dev/urandom")?.read_exact(&mut entropy)?;
        self.send(&Request::sync_for_fork(
            now.as_nanos() as i64,
            &entropy,
            hostname,
            secrets,
            on_fork,
            env,
            fork_index,
            parent,
            fork_name,
        ))?;
        match self.recv()? {
            Event::Synced => Ok(()),
            other => Err(unexpected("synced", &other)),
        }
    }

    /// Start argv detached and return its pid (`spawn` op).
    pub fn spawn_detached(&mut self, argv: Vec<String>, opts: ExecOptions) -> io::Result<u32> {
        let req = Request::Spawn {
            argv,
            env: opts.env,
            cwd: opts.cwd,
            user: opts.user,
        };
        self.send(&req)?;
        match self.recv()? {
            Event::Spawned { pid } => Ok(pid),
            other => Err(unexpected("spawned", &other)),
        }
    }

    /// Replace the agent-managed secrets (env defaults and /run/secrets).
    pub fn set_secrets(&mut self, secrets: BTreeMap<String, String>) -> io::Result<()> {
        self.send(&Request::secrets(secrets))?;
        match self.recv()? {
            Event::SecretsApplied => Ok(()),
            other => Err(unexpected("secrets_applied", &other)),
        }
    }

    /// Ask how many managed secrets and `/run/secrets` entries remain.
    pub fn secrets_status(&mut self) -> io::Result<SecretsStatus> {
        self.send(&Request::SecretsStatus)?;
        match self.recv()? {
            Event::SecretsStatus { count, files } => Ok(SecretsStatus { count, files }),
            other => Err(unexpected("secrets_status", &other)),
        }
    }

    /// Set hostname and/or network.
    pub fn configure(
        &mut self,
        hostname: Option<String>,
        net: Option<NetConfig>,
    ) -> io::Result<()> {
        self.send(&Request::Configure { hostname, net })?;
        match self.recv()? {
            Event::Configured => Ok(()),
            other => Err(unexpected("configured", &other)),
        }
    }

    /// Ask the guest to power off (or reboot).
    pub fn shutdown(&mut self, reboot: bool) -> io::Result<()> {
        self.send(&Request::Shutdown {
            reboot: Some(reboot),
        })?;
        match self.recv()? {
            Event::Ok => Ok(()),
            other => Err(unexpected("ok", &other)),
        }
    }
}

/// The raw byte stream of a `tcp_connect` operation.
pub struct AgentPipe {
    pub stream: UnixStream,
    /// Bytes the agent sent before the client started reading.
    pub pending: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pong {
    pub version: String,
    pub uptime_ms: u64,
    /// Capability names reported by the agent (empty for older agents).
    pub features: Vec<String>,
    /// Root filesystem size after boot-time growing (`grow-root` agents).
    pub root_bytes: Option<u64>,
    pub root_error: Option<String>,
}

/// Residual managed-secret state reported by the agent (`secrets_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretsStatus {
    /// Entries in the agent's in-memory secret map.
    pub count: usize,
    /// Entries in `/run/secrets` (files or anything else left there).
    pub files: usize,
}

impl SecretsStatus {
    pub fn is_empty(&self) -> bool {
        self.count == 0 && self.files == 0
    }
}

fn unexpected(want: &str, got: &Event) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("expected {want} frame, got {}", describe(got)),
    )
}

fn describe(ev: &Event) -> String {
    match ev {
        Event::Pong { .. } => "pong".into(),
        Event::Started { .. } => "started".into(),
        Event::Spawned { .. } => "spawned".into(),
        Event::Stdout { .. } => "stdout".into(),
        Event::Stderr { .. } => "stderr".into(),
        Event::Exit { .. } => "exit".into(),
        Event::File { .. } => "file".into(),
        Event::Chunk { .. } => "chunk".into(),
        Event::Eof => "eof".into(),
        Event::Ready { .. } => "ready".into(),
        Event::Connected => "connected".into(),
        Event::Written { .. } => "written".into(),
        Event::ServiceStarted { .. } => "service_started".into(),
        Event::ServiceStatus { .. } => "service_status".into(),
        Event::Synced => "synced".into(),
        Event::SecretsApplied => "secrets_applied".into(),
        Event::SecretsStatus { .. } => "secrets_status".into(),
        Event::Configured => "configured".into(),
        Event::Ok => "ok".into(),
        Event::Error { .. } => "error".into(),
    }
}

/// Default vsock UDS path for a VM, given its store/name convention.
pub fn default_vsock_uds(dir: impl AsRef<Path>, name: &str) -> PathBuf {
    dir.as_ref().join(format!("{name}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_proto::read_frame;
    use std::thread;

    /// Spin up a fake agent on a UDS that validates the CONNECT line, then
    /// answers ping and a tiny exec.
    #[test]
    fn connect_and_ping_over_fake_agent() {
        let dir =
            std::env::temp_dir().join(format!("flint-agent-client-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "CONNECT 5252\n");
            s.write_all(b"OK 1100\n").unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            // ping
            let req: Request = read_message(&mut rd).unwrap().unwrap();
            assert_eq!(req, Request::Ping);
            write_message(
                &mut s,
                &Event::Pong {
                    version: "0.3.11".into(),
                    uptime_ms: 7,
                    features: Vec::new(),
                    root_bytes: Some(8 << 30),
                    root_error: None,
                },
            )
            .unwrap();
            // exec
            let req: Request = read_message(&mut rd).unwrap().unwrap();
            assert!(matches!(req, Request::Exec { .. }));
            write_message(&mut s, &Event::Started { pid: 42 }).unwrap();
            write_message(&mut s, &Event::stdout(b"hello\n")).unwrap();
            write_message(&mut s, &Event::stderr(b"oops\n")).unwrap();
            write_message(&mut s, &Event::exit_code(3)).unwrap();
            // The client is expected to close.
            assert_eq!(read_frame(&mut rd).unwrap(), None);
        });

        let mut c = AgentClient::connect(&path).unwrap();
        assert_eq!(
            c.ping().unwrap(),
            Pong {
                version: "0.3.11".into(),
                uptime_ms: 7,
                features: Vec::new(),
                root_bytes: Some(8 << 30),
                root_error: None,
            }
        );
        let out = c.run(vec!["x".into()], ExecOptions::default()).unwrap();
        assert_eq!(out.pid, 42);
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout, b"hello\n");
        assert_eq!(out.stderr, b"oops\n");
        drop(c);
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_handshake_is_reported() {
        let dir =
            std::env::temp_dir().join(format!("flint-agent-client-test2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let handle = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            drop(s); // VMM behaviour when no guest listener exists
        });
        // The close may land before or after the handshake write; both are
        // reported the same way (this flaked as NotConnected on macOS).
        let err = match AgentClient::connect(&path) {
            Ok(_) => panic!("expected the handshake to fail"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}

// ---------------------------------------------------------------------------
// Port forwarding (host 127.0.0.1:<local> -> guest 127.0.0.1:<guest>)
// ---------------------------------------------------------------------------

/// A socket that can be cloned and shut down; implemented for the two stream
/// types the bridge copies between.
pub trait PipeEnd: Read + Write + Send + Sized + 'static {
    fn try_clone_self(&self) -> io::Result<Self>;
    /// Half-close: deliver EOF to the peer without discarding unread input
    /// (a full shutdown with unread data can make the peer see ECONNRESET).
    fn shutdown_write(&self);
}

impl PipeEnd for UnixStream {
    fn try_clone_self(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl PipeEnd for TcpStream {
    fn try_clone_self(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

/// Copy bytes both ways until either side closes, then shut both down.
pub fn bridge<A: PipeEnd, B: PipeEnd>(a: A, b: B) -> io::Result<()> {
    let mut a_read = a.try_clone_self()?;
    let mut a_write = a.try_clone_self()?;
    let mut b_read = b.try_clone_self()?;
    let mut b_write = b.try_clone_self()?;

    let ab = thread::spawn(move || {
        let _ = copy_until_eof(&mut a_read, &mut b_write);
        b_write.shutdown_write();
    });
    let ba = thread::spawn(move || {
        let _ = copy_until_eof(&mut b_read, &mut a_write);
        a_write.shutdown_write();
    });
    let _ = ab.join();
    let _ = ba.join();
    Ok(())
}

fn copy_until_eof<R: Read, W: Write>(r: &mut R, w: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        w.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// Listens on a local TCP port and forwards each connection to the guest's
/// 127.0.0.1:<guest_port> through a fresh vsock connection.
/// Called when a forwarded connection starts and ends (used by flintvmd for
/// workspace activity tracking and transparent resume).
pub type ForwardHook = Arc<dyn Fn() + Send + Sync>;

pub struct Forwarder {
    listener: TcpListener,
    uds: PathBuf,
    guest_port: u16,
    on_open: Option<ForwardHook>,
    on_close: Option<ForwardHook>,
}

impl Forwarder {
    pub fn bind(
        local: SocketAddr,
        vsock_uds: impl AsRef<Path>,
        guest_port: u16,
    ) -> io::Result<Self> {
        Self::bind_with_hooks(local, vsock_uds, guest_port, None, None)
    }

    pub fn bind_with_hooks(
        local: SocketAddr,
        vsock_uds: impl AsRef<Path>,
        guest_port: u16,
        on_open: Option<ForwardHook>,
        on_close: Option<ForwardHook>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(local)?;
        Ok(Self {
            listener,
            uds: vsock_uds.as_ref().to_path_buf(),
            guest_port,
            on_open,
            on_close,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accept and forward forever.
    pub fn run(&self) -> io::Result<()> {
        for conn in self.listener.incoming() {
            match conn {
                Ok(conn) => self.spawn(conn),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Accept and forward until `timeout` elapses (tests and one-shot tools).
    pub fn run_for(&self, timeout: Duration) -> io::Result<()> {
        self.listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match self.listener.accept() {
                Ok((conn, _)) => self.spawn(conn),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn spawn(&self, conn: TcpStream) {
        // BSD/macOS accepted sockets inherit O_NONBLOCK from a nonblocking
        // listener (run_for sets it); the bridge needs blocking IO.
        let _ = conn.set_nonblocking(false);
        let uds = self.uds.clone();
        let guest_port = self.guest_port;
        let on_open = self.on_open.clone();
        let on_close = self.on_close.clone();
        let _ = thread::Builder::new()
            .name("forward".into())
            .spawn(move || forward_one(conn, &uds, guest_port, on_open, on_close));
    }
}

fn forward_one(
    local: TcpStream,
    uds: &Path,
    guest_port: u16,
    on_open: Option<ForwardHook>,
    on_close: Option<ForwardHook>,
) {
    struct CloseHook(Option<ForwardHook>);
    impl Drop for CloseHook {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                h();
            }
        }
    }
    if let Some(h) = &on_open {
        h();
    }
    let _close = CloseHook(on_close);
    let _ = local.set_nodelay(true);
    let mut client = match AgentClient::connect(uds) {
        Ok(c) => c,
        Err(_) => return,
    };
    if client.connect_tcp(guest_port).is_err() {
        return;
    }
    let pipe = client.into_pipe();
    if !pipe.pending.is_empty()
        && let Ok(mut w) = local.try_clone()
    {
        let _ = w.write_all(&pipe.pending);
    }
    let _ = bridge(pipe.stream, local);
}

// ---------------------------------------------------------------------------
// Readiness events (host side of vsock port 5253)
// ---------------------------------------------------------------------------

/// One readiness announcement received from the guest agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyInfo {
    pub version: String,
    pub uptime_ms: u64,
    pub boot_id: String,
    /// Capability names reported by the agent (empty for older agents).
    pub features: Vec<String>,
}

/// The unix socket the VMM dials for guest -> host port 5253.
pub fn ready_socket_path(vsock_uds: &Path) -> PathBuf {
    let mut s = vsock_uds.as_os_str().to_os_string();
    s.push(format!("_{READY_PORT}"));
    PathBuf::from(s)
}

/// Read one frame body from a nonblocking socket, bounded by `timeout`.
fn read_frame_deadline(stream: &mut UnixStream, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let mut need: Option<usize> = None;
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if need.is_none() && buf.len() >= 4 {
                    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    if len > flint_proto::MAX_FRAME {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("frame of {len} bytes exceeds the limit"),
                        ));
                    }
                    need = Some(4 + len);
                }
                if let Some(total) = need
                    && buf.len() >= total
                {
                    // Include the length prefix: read_message expects a frame.
                    return Ok(Some(buf[..total].to_vec()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading a readiness frame",
                    ));
                }
                let ms = (deadline - now).as_millis().min(50) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: std::os::fd::AsRawFd::as_raw_fd(stream),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, ms) };
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// A bound guest→host readiness listener for `<vsock_uds>_5253`.
///
/// Bind this **before** spawning the VMM so the agent's first announce cannot
/// race the listener, then [`ReadyListener::wait`] for the frame.
pub struct ReadyListener {
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
}

impl ReadyListener {
    pub fn bind(vsock_uds: &Path) -> io::Result<Self> {
        use std::os::unix::net::UnixListener;

        let path = ready_socket_path(vsock_uds);
        // sun_path is 104 bytes on macOS, 108 on Linux; bind() reports EINVAL /
        // ENAMETOOLONG with no hint, so check up front.
        let max = if cfg!(target_os = "macos") { 104 } else { 108 };
        if path.as_os_str().len() >= max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "ready socket path {} is {} bytes (max {max} for AF_UNIX); use a shorter --vsock-uds",
                    path.display(),
                    path.as_os_str().len()
                ),
            ));
        }
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("bind {}: {e}", path.display())))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| io::Error::new(e.kind(), format!("set_nonblocking(listener): {e}")))?;
        Ok(Self { listener, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wait until `expected` readiness frames arrive or `timeout` expires.
    pub fn wait(&self, expected: usize, timeout: Duration) -> io::Result<Vec<ReadyInfo>> {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();

        while events.len() < expected {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    // SO_RCVTIMEO is unreliable on accepted AF_UNIX sockets on
                    // macOS, so bound the read with poll instead.
                    match read_frame_deadline(&mut stream, Duration::from_secs(5)) {
                        Ok(Some(body)) => match read_message::<_, Event>(&mut &body[..]) {
                            Ok(Some(Event::Ready {
                                version: Some(version),
                                uptime_ms: Some(uptime_ms),
                                boot_id: Some(boot_id),
                                features,
                            })) => events.push(ReadyInfo {
                                version,
                                uptime_ms,
                                boot_id,
                                features,
                            }),
                            Ok(Some(other)) => {
                                eprintln!("ready-listen: ignoring {}", describe(&other));
                            }
                            Ok(None) => {}
                            Err(e) => eprintln!("ready-listen: bad frame: {e}"),
                        },
                        Ok(None) => {}
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                            eprintln!("ready-listen: peer stalled mid-frame")
                        }
                        Err(e) => eprintln!("ready-listen: read: {e}"),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "ready-listen: got {} of {expected} events in {}s",
                                events.len(),
                                timeout.as_secs()
                            ),
                        ));
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(events)
    }
}

impl Drop for ReadyListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bind and wait in one call (older convenience API).
pub fn listen_ready(
    vsock_uds: &Path,
    expected: usize,
    timeout: Duration,
) -> io::Result<Vec<ReadyInfo>> {
    ReadyListener::bind(vsock_uds)?.wait(expected, timeout)
}

#[cfg(test)]
mod round2_tests {
    use super::*;
    use flint_proto::{AGENT_VERSION, write_message};

    fn temp_dir(tag: &str) -> PathBuf {
        // Short on purpose: AF_UNIX paths on macOS are limited to 104 bytes.
        let dir = PathBuf::from(format!("/tmp/flint-r2-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn peer_gone_is_recognised() {
        // A fast command can close the connection before the stdin_close frame
        // lands; that must not be reported as a command failure.
        let (mut a, b) = UnixStream::pair().unwrap();
        drop(b);
        let err = a.write_all(b"x").unwrap_err();
        assert!(is_peer_gone(&err), "got {err:?}");
        assert!(!is_peer_gone(&io::Error::from(io::ErrorKind::WouldBlock)));
    }

    #[test]
    fn ready_listen_receives_and_validates_frames() {
        let dir = temp_dir("ready");
        let uds = dir.join("v.sock");
        let path = ready_socket_path(&uds);
        let uds_for_thread = uds.clone();
        let handle =
            thread::spawn(move || listen_ready(&uds_for_thread, 1, Duration::from_secs(5)));

        // The socket file appears at bind(), but connects are refused until
        // listen(); retry the connect itself, not just the file check.
        let mut s = None;
        for _ in 0..500 {
            if let Ok(c) = UnixStream::connect(&path) {
                s = Some(c);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let mut s = s.expect("ready socket never accepted a connection");
        write_message(&mut s, &Event::agent_ready(AGENT_VERSION, 17, "boot-abc")).unwrap();
        drop(s);

        let events = match handle.join().unwrap() {
            Ok(ev) => ev,
            Err(e) => panic!("listen_ready failed: {e}"),
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].version, AGENT_VERSION);
        assert_eq!(events[0].uptime_ms, 17);
        assert_eq!(events[0].boot_id, "boot-abc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forwarder_pipes_a_local_connection_to_the_guest() {
        let dir = temp_dir("fwd");
        let uds = dir.join("v.sock");

        // The "guest service": a TCP echo server.
        let echo = TcpListener::bind("127.0.0.1:0").unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut conn, _)) = echo.accept() {
                let mut buf = [0u8; 64];
                if let Ok(n) = conn.read(&mut buf) {
                    let _ = conn.write_all(&buf[..n]);
                }
            }
        });

        // A fake agent: CONNECT handshake, tcp_connect reply, then bridge.
        let listener = std::os::unix::net::UnixListener::bind(&uds).unwrap();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "CONNECT 5252\n");
            s.write_all(b"OK 1100\n").unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let req: Request = read_message(&mut rd).unwrap().unwrap();
            assert_eq!(req, Request::TcpConnect { port: echo_port });
            write_message(&mut s, &Event::Connected).unwrap();
            let tcp = TcpStream::connect(("127.0.0.1", echo_port)).unwrap();
            let _ = bridge(s, tcp);
        });

        let fwd = Forwarder::bind("127.0.0.1:0".parse().unwrap(), &uds, echo_port).unwrap();
        let local = fwd.local_addr().unwrap();
        thread::spawn(move || {
            let _ = fwd.run_for(Duration::from_secs(5));
        });

        let mut c = TcpStream::connect(local).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"hello through vsock").unwrap();
        let mut buf = [0u8; 32];
        let mut got = Vec::new();
        while got.len() < b"hello through vsock".len() {
            let n = c.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"hello through vsock");
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
