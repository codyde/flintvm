//! Plugin channel framing, protocol 1: a big-endian `u32` length, then that
//! many bytes of JSON; at most 64 KiB per frame. Used for the auth hook
//! (stdin/stdout of the login/revoke program), credential delivery and
//! service status reports.

use std::io::{Read, Write};

use serde_json::Value;

pub const PROTOCOL: u32 = 1;
pub const MAX_FRAME: usize = 64 * 1024;

#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the channel before a frame started.
    Eof,
    Io(std::io::Error),
    TooLarge(usize),
    NotJson(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Eof => f.write_str("the channel closed"),
            FrameError::Io(e) => write!(f, "{e}"),
            FrameError::TooLarge(n) => {
                write!(f, "a {n}-byte frame is over the {MAX_FRAME}-byte limit")
            }
            FrameError::NotJson(e) => write!(f, "a frame is not JSON ({e})"),
        }
    }
}

pub fn read_frame(r: &mut dyn Read) -> Result<Value, FrameError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Err(FrameError::Eof),
            Ok(0) => return Err(FrameError::Io(std::io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).map_err(FrameError::Io)?;
    serde_json::from_slice(&buf).map_err(|e| FrameError::NotJson(e.to_string()))
}

pub fn write_frame(w: &mut dyn Write, v: &Value) -> Result<(), FrameError> {
    let buf = serde_json::to_vec(v).map_err(|e| FrameError::NotJson(e.to_string()))?;
    if buf.len() > MAX_FRAME {
        return Err(FrameError::TooLarge(buf.len()));
    }
    w.write_all(&(buf.len() as u32).to_be_bytes())
        .map_err(FrameError::Io)?;
    w.write_all(&buf).map_err(FrameError::Io)?;
    w.flush().map_err(FrameError::Io)
}

/// The `op` of a frame, or "".
pub fn op(v: &Value) -> &str {
    v.get("op").and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_and_limits() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"op":"login"})).unwrap();
        // Same bytes as the publisher's implementation (rungate plugin_auth.rs).
        assert_eq!(&buf[..4], &14u32.to_be_bytes());
        assert_eq!(
            read_frame(&mut buf.as_slice()).unwrap(),
            json!({"op":"login"})
        );
        assert!(matches!(
            read_frame(&mut [].as_slice()),
            Err(FrameError::Eof)
        ));
        let mut big = (MAX_FRAME as u32 + 1).to_be_bytes().to_vec();
        big.extend([b' '; 8]);
        assert!(matches!(
            read_frame(&mut big.as_slice()),
            Err(FrameError::TooLarge(_))
        ));
        assert!(write_frame(&mut Vec::new(), &json!("x".repeat(MAX_FRAME))).is_err());
        assert!(matches!(
            read_frame(&mut [0, 0, 0, 1, b'{'].as_slice()),
            Err(FrameError::NotJson(_))
        ));
    }
}
