//! `tcp_connect`: turn a vsock connection into a raw byte pipe to
//! 127.0.0.1:<port> inside the guest. This is what `flintvm run -p 8080:80`
//! will use for inbound traffic, independent of guest networking.

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use flint_proto::Event;

use crate::Out;

const COPY_BUF: usize = 32 * 1024;

/// Serve one `tcp_connect` request: connect, reply `connected`, then pipe bytes
/// both ways until either side closes.
pub fn serve(out: &Arc<Out>, rd: &mut BufReader<UnixStream>, port: u16) -> io::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let tcp = match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
        Ok(tcp) => tcp,
        Err(e) => {
            out.send(&Event::error(
                format!("tcp_connect 127.0.0.1:{port}: {e}"),
                flint_proto::codes::EIO,
            ));
            return Ok(());
        }
    };
    let _ = tcp.set_nodelay(true);

    // Bytes the client pipelined after the request frame (BufReader consumed
    // them from the socket already).
    let pending = rd.buffer().to_vec();

    if !out.send(&Event::Connected) {
        return Ok(());
    }

    let vsock = out.raw_clone()?;
    if !pending.is_empty() {
        let mut tcp_w = tcp.try_clone()?;
        if tcp_w.write_all(&pending).is_err() {
            return Ok(());
        }
    }
    bridge(vsock, tcp);
    Ok(())
}

/// Copy bytes in both directions until either side closes, then shut both
/// sockets down so the peer thread wakes up.
fn bridge(vsock: UnixStream, tcp: TcpStream) {
    let Ok(mut v_read) = vsock.try_clone() else {
        return;
    };
    let Ok(mut v_write) = vsock.try_clone() else {
        return;
    };
    let Ok(mut t_read) = tcp.try_clone() else {
        return;
    };
    let Ok(mut t_write) = tcp.try_clone() else {
        return;
    };

    // Half-close only: a full shutdown while the peer still has unread data
    // makes it see ECONNRESET instead of a clean EOF.
    let up = thread::Builder::new().name("tcp-up".into()).spawn(move || {
        let _ = copy_until_eof(&mut v_read, &mut t_write);
        let _ = t_write.shutdown(Shutdown::Write);
    });
    let down = thread::Builder::new()
        .name("tcp-down".into())
        .spawn(move || {
            let _ = copy_until_eof(&mut t_read, &mut v_write);
            let _ = v_write.shutdown(Shutdown::Write);
        });
    if let Ok(h) = up {
        let _ = h.join();
    }
    if let Ok(h) = down {
        let _ = h.join();
    }
}

fn copy_until_eof<R: Read, W: Write>(r: &mut R, w: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; COPY_BUF];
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
