//! Line-JSON client for the per-VM VMM control socket (PROTOCOL.md §3).
//!
//! The VMM grows new ops over time, so requests are plain JSON values and callers
//! decide whether a refused/unknown reply is fatal or should fall back.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub async fn request(path: &Path, value: &Value, timeout: Duration) -> std::io::Result<Value> {
    let fut = async {
        let stream = UnixStream::connect(path).await?;
        let mut writer = stream;
        let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        line.push(b'\n');
        writer.write_all(&line).await?;
        writer.flush().await?;
        let mut reader = BufReader::new(writer);
        let mut reply = String::new();
        let n = reader.read_line(&mut reply).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "flintvm-vmm closed the control socket",
            ));
        }
        serde_json::from_str(reply.trim()).map_err(std::io::Error::other)
    };
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "control socket timed out")
    })?
}

/// Send a JSON request and return the reply, mapping transport errors to a
/// printable string.
pub async fn request_soft(path: &Path, value: &Value, timeout: Duration) -> Result<Value, String> {
    request(path, value, timeout)
        .await
        .map_err(|e| e.to_string())
}
