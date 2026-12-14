//! Host side of the guest agent protocol (PROTOCOL.md §1): length-prefixed JSON
//! frames over the VMM's vsock UDS.
//!
//! The guest lane is adding `crates/flint-proto` with shared frame helpers; this
//! module is deliberately the only place that knows the framing so swapping it in
//! is a small, contained change.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use flint_api::{ExecEvent, ExecRequest};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const MAX_FRAME: usize = 1024 * 1024;

/// Anything that behaves like a bidirectional byte stream to the guest.
pub trait AgentStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> AgentStream for T {}
pub type BoxStream = Box<dyn AgentStream>;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>, std::io::Error> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad base64: {e}")))
}

pub async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, v: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).map_err(std::io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "agent frame over 1 MiB",
        ));
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// Read one frame. `Ok(None)` means the peer closed cleanly.
pub async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<Option<Value>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad agent frame length {n}"),
        ));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).await?;
    let v = serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("agent frame json: {e}")))?;
    Ok(Some(v))
}

pub struct AgentClient {
    io: BoxStream,
}

impl AgentClient {
    pub fn new(io: BoxStream) -> Self {
        Self { io }
    }

    /// Connect through a Firecracker-style vsock UDS (`CONNECT <port>\n`).
    pub async fn connect_vsock(base: &Path, port: u32) -> std::io::Result<Self> {
        let stream = connect_port(base, port).await?;
        Ok(Self { io: Box::new(stream) })
    }

    pub fn into_inner(self) -> BoxStream {
        self.io
    }

    pub async fn send(&mut self, v: &Value) -> std::io::Result<()> {
        write_frame(&mut self.io, v).await
    }

    pub async fn recv(&mut self) -> std::io::Result<Option<Value>> {
        read_frame(&mut self.io).await
    }

    /// Ping; returns the `pong` frame.
    pub async fn ping(&mut self) -> std::io::Result<Value> {
        self.send(&json!({"op": "ping"})).await?;
        match self.recv().await? {
            Some(v) if v.get("kind").and_then(|k| k.as_str()) == Some("pong") => Ok(v),
            Some(v) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected pong, got {v}"),
            )),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agent closed the connection before answering ping",
            )),
        }
    }
}

/// `CONNECT <port>\n` -> `OK <hostport>\n`, then a raw stream to the guest.
pub async fn connect_port(base: &Path, port: u32) -> std::io::Result<tokio::net::UnixStream> {
    let mut stream = tokio::net::UnixStream::connect(base).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    stream.flush().await?;
    // Read one byte at a time: guest payload may follow the OK line immediately.
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                format!("nothing is listening on guest vsock port {port}"),
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "vsock handshake line too long",
            ));
        }
    }
    let line = String::from_utf8_lossy(&line);
    let line = line.trim_end_matches('\r');
    if line.starts_with("OK") {
        Ok(stream)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("vsock handshake refused: {line}"),
        ))
    }
}

/// One-shot ping with a timeout.
pub async fn ping(base: &Path, port: u32, timeout: Duration) -> std::io::Result<Value> {
    let fut = async {
        let mut c = AgentClient::connect_vsock(base, port).await?;
        c.ping().await
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "agent ping timed out"))?
}

fn data_of(v: &Value) -> Result<Vec<u8>, std::io::Error> {
    unb64(v.get("data").and_then(|d| d.as_str()).unwrap_or_default())
}

fn agent_error(v: &Value) -> String {
    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("agent error");
    match v.get("code").and_then(|c| c.as_str()) {
        Some(code) => format!("{msg} ({code})"),
        None => msg.to_string(),
    }
}

/// Send the exec request, any stdin, and the stdin close. The caller then reads
/// events with [`next_exec_event`].
pub async fn start_exec(conn: &mut AgentClient, req: &ExecRequest) -> std::io::Result<()> {
    let mut frame = json!({
        "op": "exec",
        "argv": req.argv,
        "env": req.env,
        "tty": req.tty,
    });
    if let Some(cwd) = &req.cwd {
        frame["cwd"] = json!(cwd);
    }
    if let Some(rows) = req.rows {
        frame["rows"] = json!(rows);
    }
    if let Some(cols) = req.cols {
        frame["cols"] = json!(cols);
    }
    conn.send(&frame).await?;
    if req.tty {
        // An interactive session owns stdin: the caller forwards bytes and
        // closes it when the local terminal goes away.
        return Ok(());
    }
    if let Some(stdin) = &req.stdin {
        let bytes = unb64(stdin)?;
        for chunk in bytes.chunks(32 * 1024) {
            conn.send(&json!({"op": "stdin", "data": b64(chunk)})).await?;
        }
    }
    conn.send(&json!({"op": "stdin_close"})).await
}

/// Read one meaningful exec event. `started` acknowledgements are skipped.
pub async fn next_exec_event(conn: &mut AgentClient) -> std::io::Result<ExecEvent> {
    loop {
        let Some(v) = conn.recv().await? else {
            return Ok(ExecEvent::Error("guest agent closed the connection".into()));
        };
        match v.get("kind").and_then(|k| k.as_str()).unwrap_or("") {
            "started" => continue,
            "stdout" => return Ok(ExecEvent::Stdout(data_of(&v)?)),
            "stderr" => return Ok(ExecEvent::Stderr(data_of(&v)?)),
            "exit" => {
                return Ok(ExecEvent::Exit {
                    code: v.get("code").and_then(|c| c.as_i64()).map(|c| c as i32),
                    signal: v.get("signal").and_then(|s| s.as_i64()).map(|s| s as i32),
                });
            }
            "error" => return Ok(ExecEvent::Error(agent_error(&v))),
            other => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unexpected agent frame {other:?}"),
                ));
            }
        }
    }
}

/// Run `req` through an open agent connection, streaming to `on_event`.
///
/// Returns Ok when the guest reports an exit; agent-level errors are delivered
/// as `ExecEvent::Error` and returned as an error too.
pub async fn exec(
    mut conn: AgentClient,
    req: &ExecRequest,
    mut on_event: impl FnMut(ExecEvent),
) -> std::io::Result<()> {
    start_exec(&mut conn, req).await?;
    loop {
        match next_exec_event(&mut conn).await? {
            ev @ ExecEvent::Exit { .. } => {
                on_event(ev);
                return Ok(());
            }
            ev @ ExecEvent::Error(_) => {
                let msg = match &ev {
                    ExecEvent::Error(m) => m.clone(),
                    _ => unreachable!(),
                };
                on_event(ev);
                return Err(std::io::Error::other(msg));
            }
            ev => on_event(ev),
        }
    }
}

/// Read a whole file through the agent.
pub async fn read_file(mut conn: AgentClient, path: &str) -> std::io::Result<Vec<u8>> {
    conn.send(&json!({"op": "read_file", "path": path})).await?;
    let mut out = Vec::new();
    loop {
        let Some(v) = conn.recv().await? else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agent closed the connection during read_file",
            ));
        };
        match v.get("kind").and_then(|k| k.as_str()).unwrap_or("") {
            "file" => {}
            "chunk" => out.extend_from_slice(&data_of(&v)?),
            "eof" => return Ok(out),
            "error" => return Err(std::io::Error::other(agent_error(&v))),
            other => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unexpected frame {other:?} during read_file"),
                ));
            }
        }
    }
}

/// Write a whole file through the agent.
pub async fn write_file(
    mut conn: AgentClient,
    path: &str,
    mode: u32,
    data: &[u8],
) -> std::io::Result<()> {
    conn.send(&json!({
        "op": "write_file",
        "path": path,
        "mode": mode,
        "mkdirs": true,
    }))
    .await?;
    match conn.recv().await? {
        Some(v) if v.get("kind").and_then(|k| k.as_str()) == Some("ready") => {}
        Some(v) if v.get("kind").and_then(|k| k.as_str()) == Some("error") => {
            return Err(std::io::Error::other(agent_error(&v)));
        }
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected ready, got {other:?}"),
            ));
        }
    }
    for chunk in data.chunks(64 * 1024) {
        conn.send(&json!({"op": "chunk", "data": b64(chunk)})).await?;
    }
    conn.send(&json!({"op": "eof"})).await?;
    match conn.recv().await? {
        Some(v) if v.get("kind").and_then(|k| k.as_str()) == Some("written") => Ok(()),
        Some(v) if v.get("kind").and_then(|k| k.as_str()) == Some("error") => {
            Err(std::io::Error::other(agent_error(&v)))
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected written, got {other:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame(&mut a, &json!({"op":"ping"})).await.unwrap();
        let got = read_frame(&mut b).await.unwrap().unwrap();
        assert_eq!(got["op"], "ping");
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let fut = async move {
            let mut len = [0u8; 4];
            len.copy_from_slice(&(MAX_FRAME as u32 + 1).to_be_bytes());
            let _ = a.write_all(&len).await;
        };
        let (_, got) = tokio::join!(fut, read_frame(&mut b));
        assert!(got.is_err());
    }
}
