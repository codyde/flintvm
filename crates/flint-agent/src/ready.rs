//! Readiness announcements over vsock (guest -> host, port 5253).
//!
//! The agent dials the host after init and again after every successful `sync`
//! (the host calls `sync` after a snapshot restore or fork, so that is the
//! authoritative restore signal). The host listens on the VMM's
//! `<vsock-uds>_5253` unix socket. Sending is best-effort: retries never block
//! init or a protocol reply.

use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use flint_proto::{Event, AGENT_FEATURES, AGENT_VERSION, HOST_CID, READY_PORT};

use crate::init;

/// Announce readiness in the background. Never blocks the caller.
pub fn announce(reason: &'static str) {
    // Only meaningful when running as the guest's init; in host tests there is
    // no vsock, and retrying would just add noise.
    if !init::is_init() {
        return;
    }
    let _ = thread::Builder::new().name("ready".into()).spawn(move || {
        if let Err(e) = announce_blocking(reason) {
            init::console(&format!("ready event ({reason}): {e}"));
        }
    });
}

/// Dial the host with a few retries and send one `ready` frame, then close.
pub fn announce_blocking(reason: &'static str) -> io::Result<()> {
    let boot_id = boot_id();
    let frame =
        Event::agent_ready_with_features(AGENT_VERSION, init::uptime_ms(), boot_id, AGENT_FEATURES);
    let frame = flint_proto::encode(&frame)?;

    let mut last = None;
    let mut delay = Duration::from_millis(100);
    for attempt in 0..5 {
        match try_send(&frame) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // The host may not be listening yet (boot) or the VMM may still
                // be wiring up the port after restore.
                last = Some(e);
                if attempt < 4 {
                    thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_millis(800));
                }
            }
        }
    }
    let _ = reason;
    Err(last.unwrap_or_else(|| io::Error::other("ready: no attempt made")))
}

/// One dial attempt: non-blocking connect bounded by poll, then one frame.
fn try_send(frame: &[u8]) -> io::Result<()> {
    let fd = connect_host()?;
    let mut stream = UnixStream::from(fd);

    // Bound the write: an unresponsive host listener must not wedge the retry
    // loop.
    let tv = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    stream.write_all(frame)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn connect_host() -> io::Result<OwnedFd> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Non-blocking connect + poll so a missing listener fails quickly
        // instead of hanging on the default vsock connect timeout.
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);

        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = HOST_CID;
        addr.svm_port = READY_PORT;
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        let rc = libc::connect(fd, &addr as *const _ as *const libc::sockaddr, len);
        if rc != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                libc::close(fd);
                return Err(e);
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let n = libc::poll(&mut pfd, 1, 1500);
            if n <= 0 {
                libc::close(fd);
                return Err(if n == 0 {
                    io::Error::new(io::ErrorKind::TimedOut, "ready: connect timed out")
                } else {
                    io::Error::last_os_error()
                });
            }
            let mut err: libc::c_int = 0;
            let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let ok = libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut err as *mut libc::c_int as *mut libc::c_void,
                &mut elen,
            );
            if ok != 0 || err != 0 {
                libc::close(fd);
                return Err(if ok != 0 {
                    io::Error::last_os_error()
                } else {
                    io::Error::from_raw_os_error(err)
                });
            }
        }
        // Back to blocking for the framed write (bounded by SO_SNDTIMEO).
        libc::fcntl(fd, libc::F_SETFL, flags);
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Boot identity: stable for one boot, changes when the VM cold-boots. (It does
/// not change across snapshot restore; the `sync` op is the restore signal.)
pub fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_frame_body_has_the_documented_fields() {
        let ev = Event::agent_ready_with_features("0.3.11", 42, "boot-id", AGENT_FEATURES);
        let frame = flint_proto::encode(&ev).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&frame[4..]).unwrap();
        assert_eq!(v["kind"], "ready");
        assert_eq!(v["version"], "0.3.11");
        assert_eq!(v["uptime_ms"], 42);
        assert_eq!(v["boot_id"], "boot-id");
        assert!(v["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "virtiofs-mounts"));
    }
}
