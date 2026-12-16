//! Frames with a file descriptor attached (`SCM_RIGHTS`): the launcher's
//! answer to a `daemon` request carries one connected socket to the
//! restricted flintvmd listener in the same `sendmsg` as the frame's bytes
//! (hatchway CONTRACT.md §5).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::frame::MAX_FRAME;

fn cmsg_space() -> usize {
    // SAFETY: CMSG_SPACE is a pure size computation.
    unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize }
}

/// Send one frame with `fd` attached to its first bytes.
pub fn send_frame_with_fd(sock: &UnixStream, v: &Value, fd: RawFd) -> io::Result<()> {
    let body = serde_json::to_vec(v).map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::other("frame too large"));
    }
    let mut buf = (body.len() as u32).to_be_bytes().to_vec();
    buf.extend_from_slice(&body);
    let mut control = vec![0u8; cmsg_space()];
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: msghdr points at live buffers for the duration of sendmsg; the
    // control buffer is CMSG_SPACE-sized for exactly one descriptor.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = control.len() as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut RawFd, fd);
        libc::sendmsg(sock.as_raw_fd(), &msg, 0)
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    // A short write: send the rest without the descriptor.
    let sent = sent as usize;
    if sent < buf.len() {
        use std::io::Write;
        (&*sock).write_all(&buf[sent..])?;
    }
    Ok(())
}

/// Connections passed to a plugin, kept open by the sender until the plugin
/// surely has them.
///
/// Closing the sender's copy right after `sendmsg` leaves the in-flight
/// message as the socket's only reference. On macOS the in-flight-descriptor
/// garbage collector (it runs whenever a Unix socket closes while
/// descriptors are in flight anywhere) can then take the socket for garbage
/// while the receiver is inside `recvmsg`, and flush it: the plugin gets a
/// socket that reads EOF at once, and flintvmd's answer fails with EPIPE.
/// So the sender keeps its copy until the plugin's next frame (a plugin
/// reads each answer before sending again, so it has the descriptor by
/// then) or `HOLD` has passed.
#[derive(Default)]
pub struct Held(Mutex<Vec<(Instant, UnixStream)>>);

/// The longest a passed connection is held without a next frame.
pub const HOLD: Duration = Duration::from_secs(5);

impl Held {
    pub fn keep(&self, conn: UnixStream) {
        self.0.lock().unwrap().push((Instant::now(), conn));
    }

    /// The plugin sent another frame: it has received everything before.
    pub fn release_all(&self) {
        self.0.lock().unwrap().clear();
    }

    pub fn release_older_than(&self, age: Duration) {
        self.0.lock().unwrap().retain(|(at, _)| at.elapsed() < age);
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Receive one frame and the descriptor that came with it, if any. Reads
/// exactly the frame's bytes, so the stream stays aligned for the next frame.
pub fn recv_frame_with_fd(sock: &UnixStream) -> io::Result<(Value, Option<OwnedFd>)> {
    let mut head = [0u8; 4];
    let mut control = vec![0u8; cmsg_space()];
    let mut got = 0usize;
    let mut fd = None;
    while got < 4 {
        let mut iov = libc::iovec {
            iov_base: head[got..].as_mut_ptr() as *mut libc::c_void,
            iov_len: 4 - got,
        };
        // SAFETY: as above; we only read the control data the kernel wrote.
        let n = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = control.len() as _;
            let n = libc::recvmsg(sock.as_raw_fd(), &mut msg, 0);
            if n > 0 {
                let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                while !cmsg.is_null() {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let raw = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const RawFd);
                        fd = Some(OwnedFd::from_raw_fd(raw));
                    }
                    cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                }
            }
            n
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        got += n as usize;
    }
    let len = u32::from_be_bytes(head) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other("frame too large"));
    }
    let mut body = vec![0u8; len];
    use std::io::Read;
    (&*sock).read_exact(&mut body)?;
    let v = serde_json::from_slice(&body).map_err(io::Error::other)?;
    Ok((v, fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_descriptor_rides_with_its_frame() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut x, y) = UnixStream::pair().unwrap();
        send_frame_with_fd(&a, &serde_json::json!({"op": "daemon_ok"}), y.as_raw_fd()).unwrap();
        crate::frame::write_frame(&mut &a, &serde_json::json!({"op": "next"})).unwrap();
        let (v, fd) = recv_frame_with_fd(&b).unwrap();
        assert_eq!(v["op"], "daemon_ok");
        let mut passed = UnixStream::from(fd.unwrap());
        use std::io::{Read, Write};
        x.write_all(b"hi").unwrap();
        let mut buf = [0u8; 2];
        passed.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");
        let (v, fd) = recv_frame_with_fd(&b).unwrap();
        assert_eq!((v["op"].as_str(), fd.is_none()), (Some("next"), true));
    }

    /// The sender's copy stays open (the receiver's peer sees no EOF) until
    /// released, by a next frame or by age.
    #[test]
    fn held_connections_stay_open_until_released() {
        use std::io::Read;
        let held = Held::default();
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let passed = ours.try_clone().unwrap();
        held.keep(ours);
        drop(passed); // the receiver closed its copy
        peer.set_nonblocking(true).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(
            peer.read(&mut b).unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "still open: held"
        );
        held.release_older_than(Duration::from_secs(60));
        assert_eq!(held.len(), 1, "not old enough");
        held.release_older_than(Duration::ZERO);
        assert!(held.is_empty());
        assert_eq!(peer.read(&mut b).unwrap(), 0, "closed once released");
        let (ours, _peer) = UnixStream::pair().unwrap();
        held.keep(ours);
        held.release_all();
        assert!(held.is_empty());
    }
}
