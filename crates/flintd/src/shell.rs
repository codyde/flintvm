//! Interactive shell plumbing: a raw agent connection split into independent
//! read/write halves, plus the client→server frame format used on the upgraded
//! HTTP stream.
//!
//! Upgraded-stream framing (client → daemon; server → client is raw output):
//! `tag: u8 | len: u32 be | payload`
//! tag 0 = stdin bytes, tag 1 = resize (`rows: u16 be, cols: u16 be`), 2 = close.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use flint_proto::{AGENT_PORT, Event, ExecOptions, Request, read_message, write_message};

pub const TAG_STDIN: u8 = 0;
pub const TAG_RESIZE: u8 = 1;
pub const TAG_CLOSE: u8 = 2;

pub struct RawAgent {
    pub wr: UnixStream,
    pub rd: BufReader<UnixStream>,
}

impl RawAgent {
    /// Connect through the VMM vsock UDS and perform the CONNECT handshake.
    pub fn connect(uds: &Path) -> std::io::Result<Self> {
        let mut wr = UnixStream::connect(uds)?;
        wr.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        wr.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
        writeln!(wr, "CONNECT {AGENT_PORT}")?;
        wr.flush()?;
        let mut rd = BufReader::new(wr.try_clone()?);
        let mut line = String::new();
        let n = rd.read_line(&mut line)?;
        if n == 0 || !line.trim_start().starts_with("OK") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                format!("vsock handshake refused: {:?}", line.trim_end()),
            ));
        }
        let _ = wr.set_read_timeout(None);
        let _ = wr.set_write_timeout(None);
        Ok(Self { wr, rd })
    }

    /// Send an exec request and consume the `started` reply.
    pub fn start_exec(&mut self, argv: Vec<String>, opts: ExecOptions) -> std::io::Result<u32> {
        write_message(&mut self.wr, &Request::exec(argv, opts))?;
        self.read_started()
    }

    /// Send an `image_exec` request (Docker semantics: entrypoint + args, or
    /// entrypoint + image cmd when `args` is empty).
    pub fn start_image(&mut self, args: Vec<String>, opts: ExecOptions) -> std::io::Result<u32> {
        write_message(&mut self.wr, &Request::image_exec(args, opts))?;
        self.read_started()
    }

    /// Start argv detached (`spawn` op) and return its pid.
    pub fn spawn_detached(&mut self, req: Request) -> std::io::Result<u32> {
        write_message(&mut self.wr, &req)?;
        match read_message::<_, Event>(&mut self.rd).map_err(std::io::Error::other)? {
            Some(Event::Spawned { pid }) => Ok(pid),
            Some(Event::Error { message, code }) => Err(std::io::Error::other(format!(
                "agent error {code}: {message}"
            ))),
            Some(other) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected spawned, got {other:?}"),
            )),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agent closed before spawned",
            )),
        }
    }

    fn read_started(&mut self) -> std::io::Result<u32> {
        match read_message::<_, Event>(&mut self.rd).map_err(std::io::Error::other)? {
            Some(Event::Started { pid }) => Ok(pid),
            Some(Event::Error { message, code }) => Err(std::io::Error::other(format!(
                "agent error {code}: {message}"
            ))),
            Some(other) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expected started, got {other:?}"),
            )),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "agent closed before started",
            )),
        }
    }

    pub fn into_parts(self) -> (UnixStream, BufReader<UnixStream>) {
        (self.wr, self.rd)
    }
}

/// One client→server shell message.
#[derive(Debug)]
pub enum ShellCmd {
    Stdin(Vec<u8>),
    Resize(u16, u16),
    Close,
}

/// Parse a framed shell message. Returns `Ok(None)` for a clean EOF.
pub fn parse_shell_frame(tag: u8, payload: &[u8]) -> Option<ShellCmd> {
    match tag {
        TAG_STDIN => Some(ShellCmd::Stdin(payload.to_vec())),
        TAG_RESIZE if payload.len() == 4 => Some(ShellCmd::Resize(
            u16::from_be_bytes([payload[0], payload[1]]),
            u16::from_be_bytes([payload[2], payload[3]]),
        )),
        TAG_CLOSE => Some(ShellCmd::Close),
        _ => None,
    }
}

pub fn encode_client_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(tag);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let f = encode_client_frame(TAG_RESIZE, &[0, 30, 0, 100]);
        assert_eq!(f[0], TAG_RESIZE);
        match parse_shell_frame(f[0], &f[5..]).unwrap() {
            ShellCmd::Resize(rows, cols) => {
                assert_eq!(rows, 30);
                assert_eq!(cols, 100);
            }
            other => panic!("{other:?}"),
        }
        let f = encode_client_frame(TAG_STDIN, b"ls\n");
        match parse_shell_frame(f[0], &f[5..]).unwrap() {
            ShellCmd::Stdin(d) => assert_eq!(d, b"ls\n"),
            other => panic!("{other:?}"),
        }
    }
}
