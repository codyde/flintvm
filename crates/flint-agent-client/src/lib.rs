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
//! and can be reused by the CLI lane for `flint exec` / `flint cp`.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flint_proto::{
    AGENT_PORT, Event, ExecOptions, NetConfig, Request, b64_decode, read_message, write_message,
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

    pub fn close_stdin(&mut self) -> io::Result<()> {
        self.client.send(&Request::StdinClose)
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
        let mut wr = UnixStream::connect(uds)?;
        write!(wr, "CONNECT {port}\n")?;
        wr.flush()?;
        let mut rd = BufReader::new(wr.try_clone()?);
        let mut line = String::new();
        let n = match rd.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!(
                        "vsock CONNECT {port} failed: {e} (is the guest agent listening?)"
                    ),
                ));
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!(
                    "vsock UDS closed during CONNECT {port} (is the guest agent listening?)"
                ),
            ));
        }
        let line = line.trim_end();
        if !line.starts_with("OK") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected vsock handshake reply: {line:?}"),
            ));
        }
        Ok(Self { wr, rd, uds: uds.to_path_buf(), port })
    }

    /// The vsock UDS this client connected through.
    pub fn uds_path(&self) -> &Path {
        &self.uds
    }

    /// Attach to an already-connected stream (no vsock handshake).
    pub fn from_stream(stream: UnixStream) -> io::Result<Self> {
        let wr = stream.try_clone()?;
        Ok(Self { wr, rd: BufReader::new(stream), uds: PathBuf::new(), port: AGENT_PORT })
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
            Event::Pong { version, uptime_ms } => Ok(Pong { version, uptime_ms }),
            other => Err(unexpected("pong", &other)),
        }
    }

    /// Start an exec; reads the `started` frame before returning.
    pub fn start_exec(
        &mut self,
        argv: Vec<String>,
        opts: ExecOptions,
    ) -> io::Result<ExecSession<'_>> {
        self.send(&Request::exec(argv, opts))?;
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
        self.send(&Request::WriteFile { path: path.to_string(), mode, mkdirs: Some(mkdirs) })?;
        match self.recv()? {
            Event::Ready => {}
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

    /// Set the guest clock and reseed its RNG.
    pub fn sync(&mut self) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut entropy = [0u8; 64];
        File::open("/dev/urandom")?.read_exact(&mut entropy)?;
        self.send(&Request::sync(now.as_nanos() as i64, &entropy))?;
        match self.recv()? {
            Event::Synced => Ok(()),
            other => Err(unexpected("synced", &other)),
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
        self.send(&Request::Shutdown { reboot: Some(reboot) })?;
        match self.recv()? {
            Event::Ok => Ok(()),
            other => Err(unexpected("ok", &other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pong {
    pub version: String,
    pub uptime_ms: u64,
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
        Event::Stdout { .. } => "stdout".into(),
        Event::Stderr { .. } => "stderr".into(),
        Event::Exit { .. } => "exit".into(),
        Event::File { .. } => "file".into(),
        Event::Chunk { .. } => "chunk".into(),
        Event::Eof => "eof".into(),
        Event::Ready => "ready".into(),
        Event::Written { .. } => "written".into(),
        Event::Synced => "synced".into(),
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
        let dir = std::env::temp_dir().join(format!("flint-agent-client-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line, "CONNECT 5252\n");
            s.write_all(b"OK 1100\n").unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            // ping
            let req: Request = read_message(&mut rd).unwrap().unwrap();
            assert_eq!(req, Request::Ping);
            write_message(&mut s, &Event::Pong { version: "0.1.0".into(), uptime_ms: 7 }).unwrap();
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
        assert_eq!(c.ping().unwrap(), Pong { version: "0.1.0".into(), uptime_ms: 7 });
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
        let err = match AgentClient::connect(&path) {
            Ok(_) => panic!("expected the handshake to fail"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
