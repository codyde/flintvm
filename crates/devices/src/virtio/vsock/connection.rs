// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! A single guest<->host vsock stream. The host side is a non-blocking UnixStream;
//! credit accounting follows the virtio-vsock model so neither side overruns.

use std::collections::VecDeque;
use std::io::{Read, Write};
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
    txbuf: VecDeque<u8>,
    /// The last `fwd_cnt` we advertised to the guest in any packet header. When
    /// `fwd_cnt` advances past this (because a later flush reached the host), a
    /// CREDIT_UPDATE must be sent or the guest can sleep forever waiting for
    /// credit even though we consumed its bytes.
    sent_fwd: u32,
    /// The guest sent OP_SHUTDOWN: stop accepting data, finish flushing
    /// guest->host bytes, then close (never discard buffered payload).
    peer_shutdown: bool,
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
            sent_fwd: 0,
            peer_shutdown: false,
        }
    }

    /// A host-initiated connection awaiting the guest's RESPONSE. `host` is the
    /// accepted control stream (caller sets non-blocking), reused as the data
    /// stream once established. Credit fields fill in via `confirm_established`.
    pub fn new_local_init(guest_port: u32, host_port: u32, host: UnixStream) -> Connection {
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
            sent_fwd: 0,
            peer_shutdown: false,
        }
    }

    /// Guest accepted: absorb its advertised credit and go Established.
    pub fn confirm_established(&mut self, peer_buf_alloc: u32, peer_fwd_cnt: u32) {
        self.peer_buf_alloc = Wrapping(peer_buf_alloc);
        self.peer_fwd_cnt = Wrapping(peer_fwd_cnt);
        self.state = ConnState::Established;
    }

    /// Write a raw control line (e.g. `OK <port>\n`) straight to the host stream.
    /// Not payload: does not touch txbuf or fwd_cnt. Best-effort; the line is tiny.
    pub fn write_host_raw(&mut self, data: &[u8]) {
        let _ = self.host.write_all(data);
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

    /// Guest->host bytes still waiting for the host socket to accept them.
    pub fn has_tx_pending(&self) -> bool {
        !self.txbuf.is_empty()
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
        self.txbuf.extend(data.iter().copied());
        self.flush_tx();
    }

    /// Flush buffered guest->host bytes to the host stream (non-blocking). Advances
    /// fwd_cnt by what was written. Stops on WouldBlock; marks Closed on hard error.
    pub fn flush_tx(&mut self) {
        if self.state != ConnState::Established {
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
        // Access to the guest is over, but the host may not have read all of
        // the last burst yet: only now is it safe to close the host socket.
        if self.peer_shutdown {
            self.state = ConnState::Closed;
        }
    }

    /// The guest closed its end (OP_SHUTDOWN). Flush whatever is still queued
    /// for the host before the connection goes away, otherwise the tail of a
    /// large response is lost and the host sees a truncated stream.
    pub fn shutdown_from_guest(&mut self) {
        if self.state != ConnState::Established {
            self.state = ConnState::Closed;
            return;
        }
        self.peer_shutdown = true;
        self.flush_tx();
    }

    /// Read up to `min(peer_free, READ_CHUNK)` bytes of host->guest data. Returns
    /// `Some(bytes)` (advancing rx_cnt), `None` if nothing available right now, or
    /// transitions to Closed on EOF/error (returns None).
    pub fn read_host(&mut self) -> Option<Vec<u8>> {
        if self.state != ConnState::Established {
            return None;
        }
        let budget = std::cmp::min(self.peer_free() as usize, READ_CHUNK);
        if budget == 0 {
            return None;
        }
        let mut buf = vec![0u8; budget];
        match self.host.read(&mut buf) {
            Ok(0) => {
                self.state = ConnState::Closed;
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
        let got = conn.read_host().unwrap();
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
    fn eof_marks_closed() {
        let (mut conn, app) = pair();
        drop(app);
        assert!(conn.read_host().is_none());
        assert_eq!(conn.state(), ConnState::Closed);
    }

    #[test]
    fn local_init_does_not_move_bytes_until_established() {
        let (dev, mut app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new_local_init(1024, 1100, dev);
        assert_eq!(conn.state(), ConnState::LocalInit);

        // While LocalInit: queued tx is held, host reads yield nothing.
        conn.enqueue_tx(b"early");
        let mut buf = [0u8; 5];
        app.set_nonblocking(true).unwrap();
        assert!(
            app.read(&mut buf).is_err(),
            "no bytes forwarded while LocalInit"
        );
        app.write_all(b"hi").unwrap();
        assert!(
            conn.read_host().is_none(),
            "no host->guest read while LocalInit"
        );

        // After confirmation the buffered tx flushes and reads work.
        conn.confirm_established(64 * 1024, 0);
        assert_eq!(conn.state(), ConnState::Established);
        conn.flush_tx();
        let n = app.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"early");
    }

    #[test]
    fn write_host_raw_sends_control_line() {
        let (dev, mut app) = UnixStream::pair().unwrap();
        dev.set_nonblocking(true).unwrap();
        let mut conn = Connection::new_local_init(1024, 1100, dev);
        conn.write_host_raw(b"OK 1100\n");
        let mut buf = [0u8; 8];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"OK 1100\n");
    }

    #[test]
    fn guest_shutdown_flushes_before_closing() {
        let (mut conn, mut app) = pair();
        conn.enqueue_tx(b"tail");
        assert_eq!(conn.state(), ConnState::Established);
        conn.shutdown_from_guest();
        assert_eq!(conn.state(), ConnState::Closed);
        let mut buf = [0u8; 4];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"tail");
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
