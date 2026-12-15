// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! Routes guest TX packets to per-(guest_port,host_port) connections, connects host
//! Unix sockets ({uds}_{port}) for guest-initiated REQUESTs, and queues packets bound
//! for the guest (RESPONSE/RST/RW/CREDIT_UPDATE) in `rxq`.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use super::connection::{BUF_ALLOC, ConnState, Connection};
use super::packet::*;

/// A packet bound for the guest: header + optional payload.
pub struct RxPacket {
    pub hdr: VsockHeader,
    pub data: Vec<u8>,
}

/// A host control client whose `CONNECT <port>\n` line may arrive in pieces.
struct ControlStream {
    stream: UnixStream,
    buf: Vec<u8>,
}

pub struct Muxer {
    uds_base: PathBuf,
    conns: HashMap<(u32, u32), Connection>, // (guest_port, host_port)
    rxq: VecDeque<RxPacket>,
    /// Connection keys carried over a snapshot; RST'd to the guest on the first service() after restore (host UDS peers no longer exist).
    pending_rst: Vec<(u32, u32)>,
    /// Host control clients mid-CONNECT, keyed by fd.
    ctrl_streams: HashMap<RawFd, ControlStream>,
    /// Ephemeral host-port allocator for host-initiated connections.
    next_host_port: u32,
}

impl Muxer {
    pub fn new(uds_base: PathBuf) -> Muxer {
        Muxer {
            uds_base,
            conns: HashMap::new(),
            rxq: VecDeque::new(),
            pending_rst: Vec::new(),
            ctrl_streams: HashMap::new(),
            next_host_port: 1024,
        }
    }

    /// Open connection keys for the snapshot (guest_port, host_port). Sorted so
    /// snapshots are reproducible (HashMap iteration order is nondeterministic).
    pub fn save_conns(&self) -> Vec<(u32, u32)> {
        let mut keys: Vec<(u32, u32)> = self.conns.keys().copied().collect();
        keys.sort_unstable();
        keys
    }

    /// Seed connections that existed at snapshot time; service() will RST each.
    /// Host-port allocation moves above every saved port so a fresh host-initiated
    /// connection cannot reuse a key the guest still has open (a late packet for
    /// the old connection would otherwise hit the new one).
    pub fn seed_rst(&mut self, conns: Vec<(u32, u32)>) {
        if let Some(max) = conns.iter().map(|&(_, h)| h).max() {
            self.next_host_port = self.next_host_port.max(max.saturating_add(1));
        }
        self.pending_rst = conns;
    }

    fn ctrl_hdr(op: u16, guest_port: u32, host_port: u32, fwd_cnt: u32) -> VsockHeader {
        Self::ctrl_hdr_flags(op, guest_port, host_port, fwd_cnt, 0)
    }

    fn ctrl_hdr_flags(
        op: u16,
        guest_port: u32,
        host_port: u32,
        fwd_cnt: u32,
        flags: u32,
    ) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_CID_HOST,
            dst_cid: VSOCK_GUEST_CID,
            src_port: host_port,
            dst_port: guest_port,
            len: 0,
            type_: VSOCK_TYPE_STREAM,
            op,
            flags,
            buf_alloc: BUF_ALLOC,
            fwd_cnt,
        }
    }

    fn queue(&mut self, op: u16, guest_port: u32, host_port: u32, fwd_cnt: u32) {
        // Any packet we send carries our current fwd_cnt, which is how the guest
        // learns that we consumed its bytes and may send more.
        if let Some(conn) = self.conns.get_mut(&(guest_port, host_port)) {
            conn.mark_fwd_sent(fwd_cnt);
        }
        self.rxq.push_back(RxPacket {
            hdr: Self::ctrl_hdr(op, guest_port, host_port, fwd_cnt),
            data: Vec::new(),
        });
    }

    /// Per-port host socket path: {uds_base}_{host_port} (same dir as uds_base).
    fn port_path(&self, host_port: u32) -> PathBuf {
        let name = self
            .uds_base
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("vsock");
        self.uds_base.with_file_name(format!("{name}_{host_port}"))
    }

    /// Pick the next free ephemeral host port. Monotonic: a removed connection's
    /// port is NOT reused until the counter wraps. Reusing it immediately races a
    /// late OP_SHUTDOWN/OP_RST from the old connection, whose key
    /// (guest_port, host_port) would match the new one and tear it down (observed
    /// as an intermittent `Broken pipe` on the host, ~10% of short execs).
    fn alloc_host_port(&mut self) -> u32 {
        loop {
            let p = self.next_host_port;
            self.next_host_port = p.wrapping_add(1);
            if p >= 1024
                && !self.conns.keys().any(|&(_, h)| h == p)
                && !self.pending_rst.iter().any(|&(_, h)| h == p)
            {
                return p;
            }
        }
    }

    /// Register an accepted host control client (caller set it non-blocking).
    pub fn accept_control(&mut self, stream: UnixStream) {
        let fd = stream.as_raw_fd();
        self.ctrl_streams.insert(
            fd,
            ControlStream {
                stream,
                buf: Vec::new(),
            },
        );
    }

    /// Read all pending control clients (non-blocking). On a complete
    /// `CONNECT <port>\n`: allocate a host port, insert a LocalInit conn, queue a
    /// REQUEST to the guest. Malformed lines or EOF drop the client silently.
    pub fn poll_controls(&mut self) {
        let fds: Vec<RawFd> = self.ctrl_streams.keys().copied().collect();
        for fd in fds {
            let mut done = false; // remove this client after the loop?
            let mut promote: Option<(u32, Vec<u8>)> = None; // guest_port + pipelined bytes
            {
                let cs = self.ctrl_streams.get_mut(&fd).unwrap();
                let mut tmp = [0u8; 4096];
                loop {
                    match cs.stream.read(&mut tmp) {
                        Ok(0) => {
                            done = true;
                            break;
                        }
                        Ok(n) => cs.buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                    if cs.buf.len() > 4096 {
                        done = true;
                        break;
                    } // runaway line guard
                }
                if !done && let Some(pos) = cs.buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&cs.buf[..pos]).trim().to_string();
                    done = true; // the stream moves into a conn or is dropped
                    if let Some(port_str) = line.strip_prefix("CONNECT ")
                        && let Ok(guest_port) = port_str.trim().parse::<u32>()
                    {
                        // Preserve anything already pipelined after the CONNECT
                        // line: dropping it made short-lived clients lose the
                        // first request bytes (and broke Postgres-style handshakes).
                        let rest = cs.buf[pos + 1..].to_vec();
                        promote = Some((guest_port, rest));
                    }
                }
            }
            if done {
                // Take the client out of the map; on a parsed CONNECT, move its
                // stream straight into the new conn (no dup), else drop it.
                let removed = self.ctrl_streams.remove(&fd);
                if let (Some((guest_port, pending)), Some(cs)) = (promote, removed) {
                    let host_port = self.alloc_host_port();
                    cs.stream.set_nonblocking(true).ok();
                    let conn =
                        Connection::new_local_init(guest_port, host_port, cs.stream, &pending);
                    // A stale connection with the same key must not swallow the
                    // new one (or leak its host fd).
                    if let Some(mut old) = self.conns.insert((guest_port, host_port), conn) {
                        old.close();
                    }
                    // ctrl_hdr already sets src_cid=HOST, dst_cid=GUEST for the REQUEST.
                    let hdr = Self::ctrl_hdr(OP_REQUEST, guest_port, host_port, 0);
                    self.rxq.push_back(RxPacket {
                        hdr,
                        data: Vec::new(),
                    });
                }
            }
        }
    }

    /// Drive one guest->host TX packet. `payload` is the RW data (empty otherwise).
    pub fn handle_tx(&mut self, hdr: &VsockHeader, payload: &[u8]) {
        let guest_port = hdr.src_port;
        let host_port = hdr.dst_port;
        let key = (guest_port, host_port);
        match hdr.op {
            OP_REQUEST => {
                let path = self.port_path(host_port);
                match UnixStream::connect(&path).and_then(|s| {
                    s.set_nonblocking(true)?;
                    Ok(s)
                }) {
                    Ok(stream) => {
                        let conn = Connection::new(
                            guest_port,
                            host_port,
                            stream,
                            hdr.buf_alloc,
                            hdr.fwd_cnt,
                        );
                        let fwd = conn.fwd_cnt();
                        if let Some(mut old) = self.conns.insert(key, conn) {
                            old.close();
                        }
                        self.queue(OP_RESPONSE, guest_port, host_port, fwd);
                    }
                    Err(_) => self.queue(OP_RST, guest_port, host_port, 0),
                }
            }
            OP_RW => {
                if let Some(conn) = self.conns.get_mut(&key) {
                    conn.update_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                    conn.enqueue_tx(payload);
                    let fwd = conn.fwd_cnt();
                    self.queue(OP_CREDIT_UPDATE, guest_port, host_port, fwd);
                } else {
                    self.queue(OP_RST, guest_port, host_port, 0);
                }
            }
            OP_CREDIT_REQUEST => {
                if let Some(conn) = self.conns.get_mut(&key) {
                    conn.update_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                    let fwd = conn.fwd_cnt();
                    self.queue(OP_CREDIT_UPDATE, guest_port, host_port, fwd);
                }
            }
            OP_CREDIT_UPDATE => {
                if let Some(conn) = self.conns.get_mut(&key) {
                    conn.update_peer_credit(hdr.buf_alloc, hdr.fwd_cnt);
                }
            }
            OP_SHUTDOWN => {
                // Graceful close (possibly half-close): flush buffered
                // guest->host bytes before the connection is removed; abrupt
                // truncation is a protocol bug.
                if let Some(conn) = self.conns.get_mut(&key) {
                    conn.shutdown_from_guest(hdr.flags);
                }
            }
            OP_RST => {
                if let Some(mut conn) = self.conns.remove(&key) {
                    conn.close();
                    self.queue(OP_RST, guest_port, host_port, 0);
                }
            }
            OP_RESPONSE => {
                if let Some(conn) = self.conns.get_mut(&key)
                    && conn.state() == ConnState::LocalInit
                {
                    conn.confirm_established(hdr.buf_alloc, hdr.fwd_cnt);
                    conn.write_host_raw(format!("OK {host_port}\n").as_bytes());
                }
            }
            _ => {
                if self.conns.contains_key(&key) {
                    self.queue(OP_RST, guest_port, host_port, 0);
                }
            }
        }
    }

    /// Reactor pass: flush pending guest->host data and read host->guest data into rxq.
    /// Removes connections that reached Closed (queuing a final RST).
    pub fn service(&mut self) {
        // Post-restore: RST every connection that existed at snapshot time, once.
        for (guest_port, host_port) in self.pending_rst.drain(..) {
            self.rxq.push_back(RxPacket {
                hdr: Self::ctrl_hdr(OP_RST, guest_port, host_port, 0),
                data: Vec::new(),
            });
        }
        let mut new_rx: Vec<RxPacket> = Vec::new();
        let mut closed: Vec<(u32, u32)> = Vec::new();
        let mut credit_due: Vec<(u32, u32, u32)> = Vec::new();
        let mut shutdowns: Vec<(u32, u32, u32)> = Vec::new();
        for (key, conn) in self.conns.iter_mut() {
            conn.flush_tx();
            while let Some(data) = conn.poll_host() {
                let fwd = conn.fwd_cnt();
                conn.mark_fwd_sent(fwd);
                let mut hdr = Self::ctrl_hdr(OP_RW, conn.guest_port, conn.host_port, fwd);
                hdr.len = data.len() as u32;
                new_rx.push(RxPacket { hdr, data });
            }
            if conn.take_host_shutdown() {
                // Host closed its write side: tell the guest (SEND shutdown)
                // instead of resetting the whole stream; the guest can still
                // send its response until it closes its own side.
                shutdowns.push((conn.guest_port, conn.host_port, conn.fwd_cnt()));
            }
            // A flush that made progress after the guest ran out of credit must be
            // advertised, or the guest sleeps in vsock_stream_sendmsg forever
            // (it has no packet in flight to carry the new fwd_cnt). If the read
            // above already produced an RW packet it carried fwd_cnt, so nothing
            // is due.
            if let Some(fwd) = conn.credit_due() {
                credit_due.push((conn.guest_port, conn.host_port, fwd));
            }
            if conn.state() == ConnState::Closed {
                closed.push(*key);
            }
        }
        for pkt in new_rx {
            self.rxq.push_back(pkt);
        }
        for (guest_port, host_port, fwd) in shutdowns {
            let n = self.rxq.len();
            self.rxq.push_back(RxPacket {
                hdr: Self::ctrl_hdr_flags(
                    OP_SHUTDOWN,
                    guest_port,
                    host_port,
                    fwd,
                    VSOCK_SHUTDOWN_SEND,
                ),
                data: Vec::new(),
            });
            if let Some(conn) = self.conns.get_mut(&(guest_port, host_port)) {
                conn.mark_fwd_sent(fwd);
            }
            let _ = n;
        }
        for (guest_port, host_port, fwd) in credit_due {
            self.queue(OP_CREDIT_UPDATE, guest_port, host_port, fwd);
        }
        for key in closed {
            if let Some(conn) = self.conns.remove(&key) {
                self.queue(OP_RST, conn.guest_port, conn.host_port, 0);
            }
        }
    }

    /// Re-queue a packet at the head of rxq (used when a guest RX chain was too
    /// small for the whole packet and the tail must go out next).
    pub fn push_front(&mut self, pkt: RxPacket) {
        self.rxq.push_front(pkt);
    }

    /// Host fds to poll (POLLIN): live connection streams plus control clients
    /// still parsing their CONNECT line. Buffered guest->host tx flushes each
    /// service() tick, so POLLOUT is not needed.
    pub fn poll_set(&self) -> Vec<RawFd> {
        self.conns
            .values()
            .map(|c| c.raw_fd())
            .chain(self.ctrl_streams.keys().copied())
            .collect()
    }

    /// fds plus whether the reactor should also wait for writability (the
    /// connection has guest->host bytes the socket did not accept yet).
    pub fn poll_interest(&self) -> Vec<(RawFd, bool)> {
        self.conns
            .values()
            .map(|c| (c.raw_fd(), c.has_tx_pending()))
            .chain(self.ctrl_streams.keys().map(|&fd| (fd, false)))
            .collect()
    }

    pub fn pop_rx(&mut self) -> Option<RxPacket> {
        self.rxq.pop_front()
    }
    pub fn rx_pending(&self) -> bool {
        !self.rxq.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    fn req(guest: u32, host: u32) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_GUEST_CID,
            dst_cid: VSOCK_CID_HOST,
            src_port: guest,
            dst_port: host,
            len: 0,
            type_: VSOCK_TYPE_STREAM,
            op: OP_REQUEST,
            flags: 0,
            buf_alloc: 64 * 1024,
            fwd_cnt: 0,
        }
    }

    #[test]
    fn request_to_listening_host_yields_response() {
        let dir = std::env::temp_dir().join(format!("ign-vsock-{}", std::process::id()));
        let base = dir.join("vsock");
        std::fs::create_dir_all(&dir).unwrap();
        let _l = UnixListener::bind(base.with_file_name("vsock_5000")).unwrap();

        let mut mux = Muxer::new(base);
        mux.handle_tx(&req(1024, 5000), &[]);
        let pkt = mux.pop_rx().expect("a packet queued");
        assert_eq!(pkt.hdr.op, OP_RESPONSE);
        assert_eq!(pkt.hdr.dst_port, 1024);
        assert_eq!(pkt.hdr.src_port, 5000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_to_missing_host_yields_rst() {
        let base = std::env::temp_dir().join("ign-vsock-none/vsock");
        let mut mux = Muxer::new(base);
        mux.handle_tx(&req(1024, 6001), &[]);
        let pkt = mux.pop_rx().unwrap();
        assert_eq!(pkt.hdr.op, OP_RST);
    }

    #[test]
    fn rw_forwards_payload_to_host() {
        let dir = std::env::temp_dir().join(format!("ign-vsock-rw-{}", std::process::id()));
        let base = dir.join("vsock");
        std::fs::create_dir_all(&dir).unwrap();
        let l = UnixListener::bind(base.with_file_name("vsock_5001")).unwrap();

        let mut mux = Muxer::new(base);
        mux.handle_tx(&req(2048, 5001), &[]);
        let (mut app, _addr) = l.accept().unwrap();
        let _ = mux.pop_rx(); // RESPONSE

        let mut rw = req(2048, 5001);
        rw.op = OP_RW;
        mux.handle_tx(&rw, b"ping");
        let mut buf = [0u8; 4];
        app.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_rst_emits_one_rst_per_conn_on_service() {
        let base = std::env::temp_dir().join("ign-vsock-rst/vsock");
        let mut mux = Muxer::new(base);
        mux.seed_rst(vec![(1024, 5000), (2048, 6000)]);
        mux.service();
        let mut ops = Vec::new();
        while let Some(pkt) = mux.pop_rx() {
            ops.push((pkt.hdr.op, pkt.hdr.dst_port, pkt.hdr.src_port));
        }
        assert_eq!(ops.len(), 2, "one RST per seeded connection");
        assert!(ops.iter().all(|&(op, _, _)| op == OP_RST));
        assert!(ops.contains(&(OP_RST, 1024, 5000)));
        assert!(ops.contains(&(OP_RST, 2048, 6000)));
        // Idempotent: a second service() pass emits nothing further.
        mux.service();
        assert!(mux.pop_rx().is_none());
    }

    #[test]
    fn save_conns_lists_open_connection_keys() {
        let dir = std::env::temp_dir().join(format!("ign-vsock-save-{}", std::process::id()));
        let base = dir.join("vsock");
        std::fs::create_dir_all(&dir).unwrap();
        let _l = UnixListener::bind(base.with_file_name("vsock_5000")).unwrap();
        let mut mux = Muxer::new(base);
        mux.handle_tx(&req(1024, 5000), &[]);
        assert_eq!(mux.save_conns(), vec![(1024, 5000)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_line_queues_request_and_localinit_conn() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-e2-connect/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"CONNECT 1234\n").unwrap();
        mux.poll_controls();

        let pkt = mux.pop_rx().expect("REQUEST queued");
        assert_eq!(pkt.hdr.op, OP_REQUEST);
        assert_eq!(pkt.hdr.dst_port, 1234);
        assert!(pkt.hdr.src_port >= 1024, "ephemeral host port allocated");
        assert_eq!(mux.save_conns().len(), 1, "one LocalInit conn inserted");
    }

    #[test]
    fn partial_connect_line_waits_for_newline() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-e2-partial/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);

        client.write_all(b"CONN").unwrap();
        mux.poll_controls();
        assert!(mux.pop_rx().is_none(), "no packet before newline");

        client.write_all(b"ECT 1234\n").unwrap();
        mux.poll_controls();
        let pkt = mux.pop_rx().expect("REQUEST after newline");
        assert_eq!(pkt.hdr.op, OP_REQUEST);
        assert_eq!(pkt.hdr.dst_port, 1234);
        assert!(mux.pop_rx().is_none(), "exactly one REQUEST");
    }

    #[test]
    fn malformed_control_line_drops_stream_no_packet() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-e2-bad/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"HELLO\n").unwrap();
        mux.poll_controls();
        assert!(mux.pop_rx().is_none(), "no packet for malformed line");
        assert_eq!(mux.save_conns().len(), 0, "no conn created");
    }

    #[test]
    fn two_connects_get_distinct_host_ports() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-e2-two/vsock");
        let mut mux = Muxer::new(base);
        let (h1, mut c1) = UnixStream::pair().unwrap();
        let (h2, mut c2) = UnixStream::pair().unwrap();
        h1.set_nonblocking(true).unwrap();
        h2.set_nonblocking(true).unwrap();
        mux.accept_control(h1);
        mux.accept_control(h2);
        c1.write_all(b"CONNECT 10\n").unwrap();
        c2.write_all(b"CONNECT 20\n").unwrap();
        mux.poll_controls();
        let p1 = mux.pop_rx().unwrap();
        let p2 = mux.pop_rx().unwrap();
        assert_ne!(
            p1.hdr.src_port, p2.hdr.src_port,
            "distinct ephemeral host ports"
        );
    }

    #[test]
    fn late_flush_sends_credit_update_so_guest_cannot_stall() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("ign-vsock-credit-{}", std::process::id()));
        let base = dir.join("vsock");
        std::fs::create_dir_all(&dir).unwrap();
        let l = UnixListener::bind(base.with_file_name("vsock_5003")).unwrap();

        let mut mux = Muxer::new(base);
        mux.handle_tx(&req(2048, 5003), &[]);
        let (mut app, _) = l.accept().unwrap();
        let _ = mux.pop_rx(); // RESPONSE
        while mux.pop_rx().is_some() {}

        // The guest writes 1 MiB; the host app is not reading yet, so the socket
        // buffer fills and the muxer keeps a backlog. The guest would run out of
        // credit at this point.
        let payload = vec![0xABu8; 1024 * 1024];
        let mut rw = req(2048, 5003);
        rw.op = OP_RW;
        rw.len = payload.len() as u32;
        mux.handle_tx(&rw, &payload);
        while mux.pop_rx().is_some() {}

        app.set_nonblocking(true).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut advertised = None;
        while Instant::now() < deadline {
            loop {
                match app.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            mux.service();
            while let Some(pkt) = mux.pop_rx() {
                if pkt.hdr.op == OP_CREDIT_UPDATE {
                    advertised = Some(pkt.hdr.fwd_cnt);
                }
            }
            if advertised == Some(payload.len() as u32) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            advertised,
            Some(payload.len() as u32),
            "a flush that finishes after the guest stalls must be advertised"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_ports_are_not_reused_immediately_after_close() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-portreuse/vsock");
        let mut mux = Muxer::new(base);
        let mut ports = Vec::new();
        for _ in 0..2 {
            let (host, mut client) = UnixStream::pair().unwrap();
            host.set_nonblocking(true).unwrap();
            mux.accept_control(host);
            client.write_all(b"CONNECT 7777\n").unwrap();
            mux.poll_controls();
            let pkt = mux.pop_rx().unwrap();
            let port = pkt.hdr.src_port;
            ports.push(port);
            // The guest closes the connection: a late OP_SHUTDOWN/RST must never
            // be able to target a subsequently accepted connection.
            let mut rst = req(7777, port);
            rst.op = OP_RST;
            mux.handle_tx(&rst, &[]);
            while mux.pop_rx().is_some() {}
        }
        assert_ne!(ports[0], ports[1], "host port was reused: {ports:?}");
    }

    #[test]
    fn seed_rst_moves_allocator_past_saved_ports() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-seedbump/vsock");
        let mut mux = Muxer::new(base);
        mux.seed_rst(vec![(1024, 1024), (1024, 1030)]);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"CONNECT 1234\n").unwrap();
        mux.poll_controls();
        let pkt = mux.pop_rx().unwrap();
        assert!(
            pkt.hdr.src_port > 1030,
            "allocator must start above saved ports, got {}",
            pkt.hdr.src_port
        );
    }

    fn resp(guest: u32, host: u32) -> VsockHeader {
        VsockHeader {
            src_cid: VSOCK_GUEST_CID,
            dst_cid: VSOCK_CID_HOST,
            src_port: guest,
            dst_port: host,
            len: 0,
            type_: VSOCK_TYPE_STREAM,
            op: OP_RESPONSE,
            flags: 0,
            buf_alloc: 64 * 1024,
            fwd_cnt: 0,
        }
    }

    #[test]
    fn response_establishes_conn_and_writes_ok() {
        use std::io::{Read, Write};
        let base = std::env::temp_dir().join("ign-vsock-e2-ok/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"CONNECT 1234\n").unwrap();
        mux.poll_controls();
        let req = mux.pop_rx().unwrap();
        let host_port = req.hdr.src_port;

        // Guest accepts.
        mux.handle_tx(&resp(1234, host_port), &[]);

        let mut buf = [0u8; 32];
        client.set_nonblocking(true).unwrap();
        let n = client.read(&mut buf).unwrap();
        let line = std::str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(line, format!("OK {host_port}\n"));
    }

    #[test]
    fn pipelined_bytes_after_connect_are_not_dropped() {
        use std::io::{Read, Write};
        let base = std::env::temp_dir().join("ign-vsock-pipeline/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"CONNECT 4321\nPIPE-DATA").unwrap();
        mux.poll_controls();
        let req = mux.pop_rx().expect("REQUEST");
        let host_port = req.hdr.src_port;
        // Confirm from the guest, which writes OK and then releases pipelined data.
        mux.handle_tx(&resp(4321, host_port), &[]);
        let mut ok = [0u8; 16];
        client.set_nonblocking(true).unwrap();
        // service()/read_host delivers the buffered bytes as an OP_RW packet.
        mux.service();
        let pkt = mux.pop_rx().expect("OP_RW for pipelined bytes");
        assert_eq!(pkt.hdr.op, OP_RW);
        assert_eq!(pkt.data, b"PIPE-DATA");
        let _ = client.read(&mut ok);
    }

    #[test]
    fn host_eof_sends_shutdown_not_rst_and_keeps_reply_direction() {
        use std::io::Write;
        let base = std::env::temp_dir().join("ign-vsock-halfclose/vsock");
        let mut mux = Muxer::new(base);
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        client.write_all(b"CONNECT 4321\n").unwrap();
        mux.poll_controls();
        let req = mux.pop_rx().unwrap();
        let host_port = req.hdr.src_port;
        mux.handle_tx(&resp(4321, host_port), &[]);
        // Host closes its write side (stdin EOF), guest has not replied yet.
        client.shutdown(std::net::Shutdown::Write).unwrap();
        for _ in 0..50 {
            mux.service();
            if let Some(pkt) = mux.pop_rx() {
                assert_eq!(pkt.hdr.op, OP_SHUTDOWN);
                assert_eq!(pkt.hdr.flags, VSOCK_SHUTDOWN_SEND);
                assert!(mux.conns.contains_key(&(4321, host_port)));
                // Guest can still send its response bytes, then closes both sides.
                let mut rw = resp(4321, host_port);
                rw.op = OP_RW;
                mux.handle_tx(&rw, b"reply");
                let mut sd = resp(4321, host_port);
                sd.op = OP_SHUTDOWN;
                sd.flags = 3;
                mux.handle_tx(&sd, &[]);
                mux.service();
                assert!(!mux.conns.contains_key(&(4321, host_port)));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("no OP_SHUTDOWN queued for host EOF");
    }

    #[test]
    fn poll_set_includes_control_fds() {
        let base = std::env::temp_dir().join("ign-vsock-e2-pollset/vsock");
        let mut mux = Muxer::new(base);
        let (host, _client) = UnixStream::pair().unwrap();
        let fd = {
            use std::os::unix::io::AsRawFd;
            host.as_raw_fd()
        };
        host.set_nonblocking(true).unwrap();
        mux.accept_control(host);
        assert!(mux.poll_set().contains(&fd), "control fd is polled");
    }
}
