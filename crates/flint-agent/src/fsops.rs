//! `read_file` / `write_file`: chunked, base64 in `data` frames, no path
//! restrictions (the agent is root in a disposable VM), exact modes on write.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

use flint_proto::{b64_decode, read_message, Event, Request};

use crate::Out;

const CHUNK: usize = 64 * 1024;

/// Stream a file: `file` + `chunk`... + `eof`.
pub fn read_file(out: &Out, path: &str) -> std::io::Result<()> {
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    if meta.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !out.send(&Event::File {
        mode: (meta.mode() & 0o7777) as u32,
        size: meta.len(),
    }) {
        return Ok(());
    }
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if !out.send(&Event::chunk(&buf[..n])) {
            return Ok(()); // client went away; nothing to report to
        }
    }
    out.send(&Event::Eof);
    Ok(())
}

/// Receive `ready`, then `chunk`... and `eof`; reply `written`.
pub fn write_file(
    out: &Out,
    rd: &mut BufReader<UnixStream>,
    path: &str,
    mode: Option<u32>,
    mkdirs: bool,
) -> std::io::Result<()> {
    if mkdirs {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
    }
    let mode = mode.unwrap_or(0o644) & 0o7777;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    // OpenOptions::mode is filtered through umask; set the exact bits after.
    let _ = f.set_permissions(PermissionsExt::from_mode(mode));

    if !out.send(&Event::ready()) {
        return Ok(());
    }

    let mut written: u64 = 0;
    loop {
        let frame = match read_message::<_, Request>(rd) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "client closed during write_file",
                ));
            }
            Err(e) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("bad write_file frame: {e}"),
                ));
            }
        };
        match frame {
            Request::Chunk { data } => {
                let bytes = b64_decode(&data)
                    .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
                f.write_all(&bytes)?;
                written += bytes.len() as u64;
            }
            Request::Eof => break,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unexpected frame in write_file (want chunk or eof)",
                ));
            }
        }
    }

    f.flush()?;
    f.sync_all()?;
    out.send(&Event::Written { size: written });
    Ok(())
}
