// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! A single guest<->host vsock stream. The host side is a non-blocking UnixStream;
//! credit accounting follows the virtio-vsock model so neither side overruns.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::num::Wrapping;
use std::os::unix::net::UnixStream;

/// Our advertised RX buffer capacity (bytes the guest may send us before waiting
/// for a credit update). Also bounds a single host->guest read.
pub const BUF_ALLOC: u32 = 64 * 1024;
/// Max payload read from the host in one go. The device splits this across as
/// many guest RX descriptor chains as needed (each chain has ~3776 bytes on
/// Linux/arm64), so the chunk is not tied to the descriptor size. Larger reads
/// amortise reactor wakeups and syscalls.
pub const READ_CHUNK: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ConnState {
    /// Host-initiated, awaiting the guest's RESPONSE. No payload moves yet.
    LocalInit,
    Established,
    Closed,
}

pub struct Connection {
    pub guest_port: u32,
    pub host_port: u32,
    host: UnixStream,
    state: ConnState,
    peer_buf_alloc: Wrapping<u32>,
    peer_fwd_cnt: Wrapping<u32>,
    rx_cnt: Wrapping<u32>,
    fwd_cnt: Wrapping<u32>,
    /// Guest->host bytes waiting for the host socket to accept them.
    txbuf: VecDeque<u8>,
    /// Raw control bytes (the `OK <port>\n` handshake line) waiting to be
    /// written to the host socket. Kept separate so they never advance
    /// `fwd_cnt` and are flushed before guest payload.
    raw_out: VecDeque<u8>,
    /// Host->guest bytes read while the connection was still LocalInit (or
    /// pipelined right after `CONNECT`), delivered once established.
    pending_host: VecDeque<u8>,
    /// The last `fwd_cnt` we advertised to the guest in any packet header.
    sent_fwd: u32,
    /// The guest sent OP_SHUTDOWN with the SEND bit: it will send no more.
    guest_send_closed: bool,
    /// The guest sent OP_SHUTDOWN with the RCV bit: it will read no more.
    guest_recv_closed: bool,
    /// The host application closed its write side: no more host->guest data.
    host_send_closed: bool,
    /// Latch so the service loop emits OP_SHUTDOWN to the guest once.
    host_shutdown_pending: bool,
}

impl Connection {
    /// Wrap an already-connected host stream (set non-blocking by the caller).
    pub fn new(
        guest_port: u32,
        host_port: u32,
        host: UnixStream,
        peer_buf_alloc: u32,
        peer_fwd_cnt: u32,
    ) -> Connection {
        Connection {
            guest_port,
            host_port,
            host,
            state: ConnState::Established,
            peer_buf_alloc: Wrapping(peer_buf_alloc),
            peer_fwd_cnt: Wrapping(peer_fwd_cnt),
            rx_cnt: Wrapping(0),
            fwd_cnt: Wrapping(0),
            txbuf: VecDeque::new(),
            raw_out: VecDeque::new(),
            pending_host: VecDeque::new(),
            sent_fwd: 0,
            guest_send_closed: false,
            guest_recv_closed: false,
            host_send_closed: false,
            host_shutdown_pending: false,
        }
    }

    /// A host-initiated connection awaiting the guest's RESPONSE. `host` is the
    /// accepted control stream (caller sets non-blocking), reused as the data
    /// stream once established. Credit fields fill in via `confirm_established`.
    /// `pending` holds bytes the control parser already read past the newline.
    pub fn new_local_init(
        guest_port: u32,
        host_port: u32,
        host: UnixStream,
        pending: &[u8],
    ) -> Connection {
        let mut pending_host = VecDeque::new();
        pending_host.extend(pending.iter().copied());
        Connection {
            guest_port,
            host_port,
            host,
            state: ConnState::LocalInit,
            peer_buf_alloc: Wrapping(0),
            peer_fwd_cnt: Wrapping(0),
            rx_cnt: Wrapping(0),
            fwd_cnt: Wrapping(0),
            txbuf: VecDeque::new(),
            raw_out: VecDeque::new(),
            pending_host,
            sent_fwd: 0,
            guest_send_closed: false,
            guest_recv_closed: false,
            host_send_closed: false,
            host_shutdown_pending: false,
        }
    }

    /// Guest accepted: absorb its advertised credit and go Established.
    pub fn confirm_established(&mut self, peer_buf_alloc: u32, peer_fwd_cnt: u32) {
        self.peer_buf_alloc = Wrapping(peer_buf_alloc);
        self.peer_fwd_cnt = Wrapping(peer_fwd_cnt);
        self.state = ConnState::Established;
        self.flush_tx();
    }

    /// Queue a raw control line (e.g. `OK <port>\n`) for the host stream.
    /// Non-blocking: partial writes are kept in `raw_out` and flushed by the
    /// reactor; payload cannot overtake it.
    pub fn write_host_raw(&mut self, data: &[u8]) {
        self.raw_out.extend(data.iter().copied());
        self.flush_raw();
    }

    fn flush_raw(&mut self) {
        while !self.raw_out.is_empty() {
            self.raw_out.make_contiguous();
            let (front, _) = self.raw_out.as_slices();
            match self.host.write(front) {
                Ok(0) => {
                    self.state = ConnState::Closed;
                    return;
                }
                Ok(n) => {
                    self.raw_out.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.state = ConnState::Closed;
                    return;
                }
            }
        }
    }

    pub fn state(&self) -> ConnState {
        self.state
    }
    pub fn fwd_cnt(&self) -> u32 {
        self.fwd_cnt.0
    }

    /// Record that `fwd` was advertised to the guest in a packet header.
    pub fn mark_fwd_sent(&mut self, fwd: u32) {
        self.sent_fwd = fwd;
    }

    /// Some `fwd_cnt` not yet advertised: the guest may be credit-starved and
    /// needs a CREDIT_UPDATE even though it has no packet in flight.
    pub fn credit_due(&self) -> Option<u32> {
        (self.fwd_cnt.0 != self.sent_fwd).then_some(self.fwd_cnt.0)
    }

    /// Guest->host (or raw control) bytes still waiting for the host socket.
    pub fn has_tx_pending(&self) -> bool {
        !self.txbuf.is_empty() || !self.raw_out.is_empty()
    }
    pub fn raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsRawFd;
        self.host.as_raw_fd()
    }

    /// Absorb the guest's advertised credit (absolute values) from an inbound header.
    pub fn update_peer_credit(&mut self, buf_alloc: u32, fwd_cnt: u32) {
        self.peer_buf_alloc = Wrapping(buf_alloc);
        self.peer_fwd_cnt = Wrapping(fwd_cnt);
    }

    /// Bytes we may still send to the guest right now.
    pub fn peer_free(&self) -> u32 {
        (self.peer_buf_alloc - (self.rx_cnt - self.peer_fwd_cnt)).0
    }

    /// Queue guest->host payload and flush as much as the non-blocking socket takes.
    pub fn enqueue_tx(&mut self, data: &[u8]) {
        if self.state == ConnState::Closed || self.guest_send_closed {
            return;
        }
        self.txbuf.extend(data.iter().copied());
        self.flush_tx();
    }

    /// Flush buffered guest->host bytes to the host stream (non-blocking). Advances
    /// fwd_cnt by what was written. Stops on WouldBlock; marks Closed on hard error.
    pub fn flush_tx(&mut self) {
        if self.state == ConnState::Closed {
            return;
        }
        self.flush_raw();
        if self.state == ConnState::Closed || self.state != ConnState::Established {
            return;
        }
        while !self.txbuf.is_empty() {
            self.txbuf.make_contiguous();
            let (front, _) = self.txbuf.as_slices();
            match self.host.write(front) {
                Ok(0) => {
                    self.state = ConnState::Closed;
                    return;
                }
                Ok(n) => {
                    self.txbuf.drain(..n);
                    self.fwd_cnt += Wrapping(n as u32);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    log::warn!(
                        "vsock: host write failed, closing {}/{}: {e}",
                        self.guest_port,
                        self.host_port
                    );
                    self.state = ConnState::Closed;
                    return;
                }
            }
        }
        if self.guest_send_closed {
            // Deliver EOF to the host application without discarding any
            // unread host->guest data (which lives in the other direction).
            let _ = self.host.shutdown(Shutdown::Write);
        }
        if self.txbuf.is_empty()
            && self.raw_out.is_empty()
            && self.guest_send_closed
            && (self.guest_recv_closed || self.host_send_closed)
        {
            self.state = ConnState::Closed;
        }
    }

    /// The guest closed its end (OP_SHUTDOWN). `flags` is the virtio-vsock
    /// shutdown bitmask: bit 0 = RCV, bit 1 = SEND (0 is treated as both for
    /// older peers). Flush whatever is queued for the host before closing.
    pub fn shutdown_from_guest(&mut self, flags: u32) {
        let flags = if flags == 0 { 3 } else { flags };
        if flags & 1 != 0 {
            self.guest_recv_closed = true;
        }
        if flags & 2 != 0 {
            self.guest_send_closed = true;
        }
        if self.state == ConnState::LocalInit {
            self.state = ConnState::Closed;
            return;
        }
        self.flush_tx();
    }

    /// True once the host closed its write side and we still owe the guest an
    /// OP_SHUTDOWN(SEND) packet.
    pub fn take_host_shutdown(&mut self) -> bool {
        std::mem::take(&mut self.host_shutdown_pending)
    }

    /// Read up to `min(peer_free, READ_CHUNK)` bytes of host->guest data.
    /// Returns `Some(bytes)` (advancing rx_cnt) or `None` when nothing is
    /// available / closed. While LocalInit this buffers early host bytes for
    /// delivery after the guest accepts; host EOF is latched for the service
    /// loop (which sends OP_SHUTDOWN instead of tearing the connection down).
    pub fn poll_host(&mut self) -> Option<Vec<u8>> {
        if self.state == ConnState::Closed {
            return None;
        }
        if self.state == ConnState::LocalInit {
            let mut buf = [0u8; 4096];
            loop {
                match self.host.read(&mut buf) {
                    Ok(0) => {
                        // Host vanished before the guest accepted: cancel.
                        self.state = ConnState::Closed;
                        return None;
                    }
                    Ok(n) => self.pending_host.extend(buf[..n].iter().copied()),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return None,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        self.state = ConnState::Closed;
                        return None;
                    }
                }
            }
        }
        if self.guest_recv_closed || self.host_send_closed {
            return None;
        }
        let budget = std::cmp::min(self.peer_free() as usize, READ_CHUNK);
        if budget == 0 {
            return None;
        }
        if !self.pending_host.is_empty() {
            let n = budget.min(self.pending_host.len());
            let data: Vec<u8> = self.pending_host.drain(..n).collect();
            self.rx_cnt += Wrapping(n as u32);
            return Some(data);
        }
        let mut buf = vec![0u8; budget];
        match self.host.read(&mut buf) {
            Ok(0) => {
                self.host_send_closed = true;
                self.host_shutdown_pending = true;
                self.flush_tx();
                None
            }
            Ok(n) => {
                buf.truncate(n);
                self.rx_cnt += Wrapping(n as u32);
                Some(buf)
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => None,
            Err(_) => {
                self.state = ConnState::Closed;
                None
            }
        }
    }

    pub fn close(&mut self) {
        self.state = ConnState::Closed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn pair() -> (Connection, UnixStream) {
        let (dev, app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        (Connection::new(1024, 5555, dev, BUF_ALLOC, 0), app)
    }

    #[test]
    fn guest_to_host_write_reaches_app() {
        let (mut conn, mut app) = pair();
        conn.enqueue_tx(b"hello");
        assert_eq!(conn.fwd_cnt(), 5);
        let mut buf = [0u8; 5];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn host_to_guest_read_returns_bytes() {
        let (mut conn, mut app) = pair();
        app.write_all(b"world").unwrap();
        let got = conn.poll_host().unwrap();
        assert_eq!(got, b"world");
    }

    #[test]
    fn peer_free_caps_at_credit() {
        let (dev, _app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new(1, 2, dev, 4, 0);
        assert_eq!(conn.peer_free(), 4);
        conn.rx_cnt = Wrapping(4);
        assert_eq!(conn.peer_free(), 0);
    }

    #[test]
    fn eof_half_closes_and_latches_shutdown() {
        let (mut conn, app) = pair();
        app.shutdown(Shutdown::Write).unwrap();
        assert!(conn.poll_host().is_none());
        assert_eq!(conn.state(), ConnState::Established);
        assert!(conn.take_host_shutdown(), "service must send OP_SHUTDOWN");
        assert!(!conn.take_host_shutdown());
        // Guest can still send the other direction.
        conn.enqueue_tx(b"tail");
        assert_eq!(conn.fwd_cnt(), 4);
    }

    #[test]
    fn local_init_buffers_early_host_bytes_until_established() {
        let (dev, mut app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new_local_init(1024, 1100, dev, b"early");
        assert_eq!(conn.state(), ConnState::LocalInit);
        app.write_all(b"-more").unwrap();
        assert!(conn.poll_host().is_none(), "no delivery while LocalInit");
        app.set_nonblocking(true).unwrap();
        conn.confirm_established(64 * 1024, 0);
        assert_eq!(conn.state(), ConnState::Established);
        let mut got = Vec::new();
        while got.len() < b"early-more".len() {
            got.extend(conn.poll_host().unwrap());
        }
        assert_eq!(got, b"early-more");
    }

    #[test]
    fn local_init_host_eof_cancels_stale_connection() {
        let (dev, app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new_local_init(1024, 1100, dev, b"");
        drop(app);
        // Give the kernel a moment to mark the peer closed, then poll.
        for _ in 0..50 {
            conn.poll_host();
            if conn.state() == ConnState::Closed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(conn.state(), ConnState::Closed);
    }

    #[test]
    fn write_host_raw_sends_control_line() {
        let (dev, mut app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new_local_init(1024, 1100, dev, b"");
        conn.write_host_raw(b"OK 1100\n");
        let mut buf = [0u8; 8];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"OK 1100\n");
    }

    #[test]
    fn guest_full_shutdown_flushes_before_closing() {
        let (mut conn, mut app) = pair();
        conn.enqueue_tx(b"tail");
        assert_eq!(conn.state(), ConnState::Established);
        conn.shutdown_from_guest(3);
        assert_eq!(conn.state(), ConnState::Closed);
        let mut buf = [0u8; 4];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"tail");
    }

    #[test]
    fn guest_send_half_close_keeps_host_to_guest_open() {
        let (mut conn, mut app) = pair();
        conn.enqueue_tx(b"bye");
        conn.shutdown_from_guest(2); // SEND only
        assert_eq!(conn.state(), ConnState::Established);
        let mut buf = [0u8; 3];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"bye");
        // App sees EOF on read, but can still write to the guest direction.
        let mut eof = [0u8; 1];
        assert_eq!(app.read(&mut eof).unwrap(), 0);
        app.write_all(b"still-open").unwrap();
        let mut got = Vec::new();
        while got.len() < b"still-open".len() {
            got.extend(conn.poll_host().unwrap_or_default());
        }
        assert_eq!(got, b"still-open");
    }

    #[test]
    fn credit_update_is_due_after_a_late_flush() {
        let (mut conn, _app) = pair();
        conn.mark_fwd_sent(0);
        conn.enqueue_tx(b"hello"); // socket accepts it immediately
        assert_eq!(conn.fwd_cnt(), 5);
        assert_eq!(conn.credit_due(), Some(5), "new fwd_cnt must be advertised");
        conn.mark_fwd_sent(5);
        assert_eq!(conn.credit_due(), None);
        assert!(!conn.has_tx_pending());
    }

    #[test]
    fn buffered_tx_backs_up_and_reports_credit() {
        let (dev, _app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new(1024, 5555, dev, BUF_ALLOC, 0);
        // The peer never reads, so a 1 MiB write cannot fit the socket buffer.
        conn.enqueue_tx(&vec![0x5A; 1024 * 1024]);
        assert!(conn.has_tx_pending(), "socket buffer must fill");
        assert!(conn.fwd_cnt() > 0);
        assert_eq!(conn.credit_due(), Some(conn.fwd_cnt()));
    }
}
