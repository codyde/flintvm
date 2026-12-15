//! Host-entropy RNG reseeding.
//!
//! Two paths feed fresh host entropy into the restored guest CRNG:
//!
//! 1. `sync` (vsock port 5252, JSON framed) — used by flintvmd after every
//!    snapshot restore/fork. `RNDADDENTROPY` mixes the bytes into the kernel
//!    input pool, then `RNDRESEEDCRNG` forces an immediate CRNG reseed. Both
//!    ioctls must succeed before the agent replies `synced`; otherwise the
//!    request errors and flintvmd fails the fork/restore closed.
//! 2. The VMM's raw push (vsock port [`RESEED_PORT`]) — a 37-byte `VMID`
//!    frame sent directly by `flintvm-vmm` right after restore, before/alongside
//!    the agent sync. The agent credits the entropy, forces a CRNG reseed and
//!    replies `OK\n`; the VMM only logs a successful push after the ack.
//!    Older images have no listener on this port, which is why flintvmd's
//!    feature-gated `sync` (plus the VMGenID interrupt) is the authoritative
//!    path.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use flint_proto::RESEED_PORT;

use crate::init;

/// `_IOW('R', 3, int[2])`, from linux/random.h. libc does not expose it.
pub const RNDADDENTROPY: libc::c_ulong = 0x4008_5203;
/// `_IO('R', 7)`, from linux/random.h: force an immediate CRNG reseed.
pub const RNDRESEEDCRNG: libc::c_ulong = 0x0000_5207;

/// VMID frame: magic "VMID" | version 0x01 | 32-byte seed.
pub const VMID_FRAME_LEN: usize = 37;

/// Mix `bytes` into the kernel RNG and force the CRNG to reseed from it.
///
/// `RNDADDENTROPY` alone only credits the input pool while the CRNG is not yet
/// ready; once `crng_init == CRNG_READY` `credit_init_bits()` is a no-op and
/// the new bytes are not used until the periodic reseed (up to minutes later).
/// `RNDRESEEDCRNG` is therefore required for the bytes to take effect
/// immediately after a restore.
pub fn add_entropy(bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() < 32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "reseed needs at least 32 bytes of entropy",
        ));
    }
    // struct rand_pool_info { int entropy_count; int buf_size; __u8 buf[]; }
    let mut info = vec![0u8; 8 + bytes.len()];
    let credit = (bytes.len() as i32).saturating_mul(8);
    info[0..4].copy_from_slice(&credit.to_ne_bytes());
    info[4..8].copy_from_slice(&(bytes.len() as i32).to_ne_bytes());
    info[8..].copy_from_slice(bytes);

    let mut last: Option<std::io::Error> = None;
    for dev in ["/dev/urandom", "/dev/random"] {
        match std::fs::OpenOptions::new().read(true).write(true).open(dev) {
            Ok(f) => {
                let fd = f.as_raw_fd();
                let rc = unsafe {
                    libc::ioctl(fd, RNDADDENTROPY as _, info.as_ptr() as *const libc::c_void)
                };
                if rc != 0 {
                    last = Some(std::io::Error::last_os_error());
                    continue;
                }
                let rc = unsafe { libc::ioctl(fd, RNDRESEEDCRNG as _) };
                if rc == 0 {
                    return Ok(());
                }
                // ENODATA means the CRNG is not ready yet (very early boot),
                // which cannot happen for a restored VM; treat it as a failure
                // so callers fail closed rather than assuming a reseed.
                last = Some(std::io::Error::last_os_error());
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::EIO)))
}

/// Validate one VMID frame and return its 32-byte seed.
pub fn parse_vmid_frame(frame: &[u8]) -> std::io::Result<&[u8]> {
    if frame.len() != VMID_FRAME_LEN || &frame[..4] != b"VMID" || frame[4] != 0x01 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad VMID reseed frame",
        ));
    }
    Ok(&frame[5..])
}

/// Parse and apply one VMID frame.
pub fn apply_vmid_frame(frame: &[u8]) -> std::io::Result<()> {
    add_entropy(parse_vmid_frame(frame)?)
}

/// Apply the VMID frame read from `reader` and write `OK\n` back on success.
fn serve_reseed_stream(mut stream: UnixStream) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut frame = [0u8; VMID_FRAME_LEN];
    let mut have = 0;
    while have < frame.len() {
        match stream.read(&mut frame[have..]) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if have != frame.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "short VMID reseed frame",
        ));
    }
    apply_vmid_frame(&frame[..have])?;
    stream.write_all(b"OK\n")?;
    stream.flush()
}

fn listen_reseed(port: u32) -> std::io::Result<OwnedFd> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, len) != 0
            || libc::listen(fd, 16) != 0
        {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Start the best-effort raw VMID listener on [`RESEED_PORT`]. Runs on a
/// thread so it never blocks init; the socket is bound once at boot and
/// survives snapshot restore with the rest of the process.
pub fn spawn_listener() {
    if !init::is_init() {
        return;
    }
    let listener = match listen_reseed(RESEED_PORT) {
        Ok(l) => l,
        Err(e) => {
            init::console(&format!("vsock listen on {RESEED_PORT} failed: {e}"));
            return;
        }
    };
    let _ = std::thread::Builder::new()
        .name("reseed".into())
        .spawn(move || loop {
            let fd = unsafe {
                libc::accept4(
                    listener.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            // SAFETY: accept4 returned a fresh descriptor owned by this thread.
            let stream = unsafe { UnixStream::from_raw_fd(fd) };
            let _ = std::thread::Builder::new()
                .name("reseed-conn".into())
                .spawn(move || {
                    if let Err(e) = serve_reseed_stream(stream) {
                        init::console(&format!("vmid reseed: {e}"));
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use flint_proto::b64_encode;

    #[test]
    fn rnd_ioctl_numbers_match_linux() {
        assert_eq!(RNDADDENTROPY, 0x4008_5203);
        assert_eq!(RNDRESEEDCRNG, 0x0000_5207);
    }

    #[test]
    fn rejects_short_entropy() {
        let e = add_entropy(&[0u8; 16]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn vmid_framing_and_handler() {
        let mut frame = [0u8; VMID_FRAME_LEN];
        frame[..4].copy_from_slice(b"VMID");
        frame[4] = 1;
        frame[5..].copy_from_slice(&[7u8; 32]);
        assert_eq!(parse_vmid_frame(&frame).unwrap(), &[7u8; 32]);
        // Applying needs CAP_SYS_ADMIN on a test host; accept EPERM (the
        // failure path is still fail-closed), but reject malformed frames
        // before touching the kernel.
        match apply_vmid_frame(&frame) {
            Ok(()) => {}
            Err(e) => assert!(
                matches!(
                    e.raw_os_error(),
                    Some(libc::EPERM) | Some(libc::EACCES) | Some(libc::EIO)
                ),
                "unexpected apply error: {e}"
            ),
        }
        // Bad magic/version/length are errors, not silent no-ops.
        let mut bad = frame;
        bad[0] = b'X';
        assert!(parse_vmid_frame(&bad).is_err());
        assert!(parse_vmid_frame(&frame[..10]).is_err());
        let _ = b64_encode(b"unused");
    }
}
