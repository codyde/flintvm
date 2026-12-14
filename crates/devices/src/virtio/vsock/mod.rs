// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! virtio-vsock device (guest->host, E1). 3 queues: RX(0), TX(1), EVENT(2).

pub mod connection;
pub mod muxer;
pub mod packet;

use std::collections::VecDeque;
use std::path::PathBuf;

use super::guest_ram::GuestRam;
use super::mmio::VirtioDevice;
use super::queue::Virtqueue;
use muxer::{Muxer, RxPacket};
use packet::*;

const RXQ: usize = 0;
const TXQ: usize = 1;
const EVQ: usize = 2;

/// The only event defined by virtio-vsock: reset every connection of the
/// transport (sent after a snapshot restore, where host peers are gone).
pub const EVENT_TRANSPORT_RESET: u32 = 0;

pub struct VsockDevice {
    muxer: Muxer,
    /// Event IDs waiting for a guest-posted event buffer.
    pending_events: VecDeque<u32>,
}

impl VsockDevice {
    pub fn new(uds_base: PathBuf) -> VsockDevice {
        VsockDevice {
            muxer: Muxer::new(uds_base),
            pending_events: VecDeque::new(),
        }
    }

    /// Ask the device to report a transport reset to the guest.
    pub fn queue_transport_reset(&mut self) {
        self.pending_events.push_back(EVENT_TRANSPORT_RESET);
    }

    /// Complete one posted event buffer per pending event. Returns true when a
    /// used element was published. `struct virtio_vsock_event { __le32 id; }`.
    fn service_events(&mut self, evq: &mut Virtqueue, mem: &GuestRam) -> bool {
        let mut delivered = false;
        while !self.pending_events.is_empty() {
            let Some(chain) = evq.pop_avail(mem) else {
                break;
            };
            let cap: usize = chain
                .descriptors
                .iter()
                .filter(|d| d.writable)
                .map(|d| d.len as usize)
                .sum();
            if cap < 4 {
                // A guest buffer smaller than one event is unusable; return it
                // unused and stop rather than spin.
                evq.push_used(mem, chain.head, 0);
                break;
            }
            let id = self.pending_events.pop_front().unwrap();
            let bytes = id.to_le_bytes();
            let mut written = 0usize;
            for d in chain.descriptors.iter().filter(|d| d.writable) {
                if written == 4 {
                    break;
                }
                let take = std::cmp::min(d.len as usize, 4 - written);
                mem.write_slice(d.addr, &bytes[written..written + take]);
                written += take;
            }
            evq.push_used(mem, chain.head, 4);
            delivered = true;
        }
        delivered
    }

    fn handle_tx(&mut self, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        let mut serviced = false;
        while let Some(chain) = vq.pop_avail(mem) {
            match chain.read(mem, VSOCK_HDR_SIZE + connection::BUF_ALLOC as usize) {
                Some(bytes) => match VsockHeader::from_bytes(&bytes) {
                    Some(hdr) => self.muxer.handle_tx(&hdr, &bytes[VSOCK_HDR_SIZE..]),
                    None => log::warn!(
                        "vsock: dropped TX chain with a short header ({} bytes)",
                        bytes.len()
                    ),
                },
                None => log::warn!(
                    "vsock: dropped TX chain larger than {} bytes ({} descriptors)",
                    VSOCK_HDR_SIZE + connection::BUF_ALLOC as usize,
                    chain.descriptors.len()
                ),
            }
            vq.push_used(mem, chain.head, 0);
            serviced = true;
        }
        serviced
    }

    /// Lay the 44-byte header + payload across the chain's writable descriptors in
    /// order. The caller guarantees the packet fits the chain. Returns bytes written.
    fn write_rx(chain: &crate::virtio::queue::DescChain, mem: &GuestRam, pkt: &RxPacket) -> u32 {
        let mut buf = pkt.hdr.to_bytes().to_vec();
        buf.extend_from_slice(&pkt.data);
        let mut written = 0usize;
        for d in chain.descriptors.iter().filter(|d| d.writable) {
            if written >= buf.len() {
                break;
            }
            let take = std::cmp::min(d.len as usize, buf.len() - written);
            mem.write_slice(d.addr, &buf[written..written + take]);
            written += take;
        }
        written as u32
    }

    /// Total writable bytes in a chain (what one vsock packet may occupy).
    fn writable_capacity(chain: &crate::virtio::queue::DescChain) -> usize {
        chain
            .descriptors
            .iter()
            .filter(|d| d.writable)
            .map(|d| d.len as usize)
            .sum()
    }

    /// Fit `pkt` into `cap` writable bytes: return the prefix that fits and the
    /// remainder (same header, shortened `len`) to send on the next chain. The
    /// guest driver treats one used buffer as one whole packet, so a truncated
    /// write would desynchronise the stream; splitting preserves it.
    fn split_packet(mut pkt: RxPacket, cap: usize) -> (RxPacket, Option<RxPacket>) {
        if VSOCK_HDR_SIZE + pkt.data.len() <= cap {
            return (pkt, None);
        }
        let take = cap - VSOCK_HDR_SIZE;
        let rest = pkt.data.split_off(take);
        pkt.hdr.len = take as u32;
        let mut tail_hdr = pkt.hdr;
        tail_hdr.len = rest.len() as u32;
        let tail = RxPacket {
            hdr: tail_hdr,
            data: rest,
        };
        (pkt, Some(tail))
    }

    #[cfg(test)]
    fn drain_controls_for_test(&mut self) {
        self.muxer.poll_controls();
    }
    #[cfg(test)]
    fn muxer_rx_pending_for_test(&self) -> bool {
        self.muxer.rx_pending()
    }

    fn fill_guest_rx(&mut self, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        let mut delivered = false;
        while self.muxer.rx_pending() {
            let Some(chain) = vq.pop_avail(mem) else {
                break;
            };
            let cap = Self::writable_capacity(&chain);
            if !chain.descriptors.iter().any(|d| d.writable) {
                vq.push_used(mem, chain.head, 0);
                continue;
            }
            if cap < VSOCK_HDR_SIZE {
                // Too small even for a header: leave the packet queued and stop.
                log::warn!("vsock: guest RX chain has only {cap} writable bytes; packet queued");
                vq.push_used(mem, chain.head, 0);
                break;
            }
            let pkt = self.muxer.pop_rx().unwrap();
            // The Linux driver treats one used buffer as one whole vsock packet,
            // so never truncate: if the payload does not fit this chain, send the
            // prefix and requeue the tail for the next chain (stream semantics).
            let (pkt, tail) = Self::split_packet(pkt, cap);
            let len = Self::write_rx(&chain, mem, &pkt);
            vq.push_used(mem, chain.head, len);
            if let Some(tail) = tail {
                self.muxer.push_front(tail);
            }
            delivered = true;
        }
        delivered
    }
}

impl VirtioDevice for VsockDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_VSOCK
    }
    fn device_features(&self, _sel: u32) -> u32 {
        0
    }
    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let cfg = VSOCK_GUEST_CID.to_le_bytes();
        for (i, b) in data.iter_mut().enumerate() {
            let o = offset as usize + i;
            *b = if o < cfg.len() { cfg[o] } else { 0 };
        }
    }
    fn queue_count(&self) -> usize {
        3
    }
    fn handle_notify(&mut self, queue_idx: usize, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        match queue_idx {
            TXQ => self.handle_tx(vq, mem),
            RXQ => self.fill_guest_rx(vq, mem),
            EVQ => {
                // Event-queue buffers are DEVICE-owned until the device has a real
                // event to report. Completing them with len=0 the moment the guest
                // posts them makes Linux read event id 0 (TRANSPORT_RESET), refill
                // and kick again: a 100%-CPU interrupt storm (~130k IRQs/s) that
                // only stops when the vsock device is absent. Only an actual event
                // completes exactly one buffer (`fill_events`).
                self.service_events(vq, mem)
            }
            _ => false,
        }
    }
    fn fill_rx(&mut self, rx_vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        self.muxer.poll_controls();
        self.muxer.service();
        self.fill_guest_rx(rx_vq, mem)
    }
    fn fill_events(&mut self, ev_vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        self.service_events(ev_vq, mem)
    }
    fn vsock_poll_set(&self) -> Vec<std::os::unix::io::RawFd> {
        self.muxer.poll_set()
    }
    fn vsock_poll_interest(&self) -> Vec<(std::os::unix::io::RawFd, bool)> {
        self.muxer.poll_interest()
    }
    fn vsock_accept_control(&mut self, stream: std::os::unix::net::UnixStream) {
        self.muxer.accept_control(stream);
    }
    fn save(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "conns": self.muxer.save_conns() });
        if !self.pending_events.is_empty() {
            v["events"] =
                serde_json::json!(self.pending_events.iter().copied().collect::<Vec<u32>>());
        }
        v
    }
    fn restore(&mut self, v: &serde_json::Value) -> Result<(), String> {
        let conns = v
            .get("conns")
            .and_then(|c| c.as_array())
            .ok_or("vsock: missing conns array")?;
        let keys = conns
            .iter()
            .map(|pair| {
                let a = pair.as_array().ok_or("vsock: conn not a pair")?;
                if a.len() != 2 {
                    return Err("vsock: conn not a pair".to_string());
                }
                let g = a
                    .first()
                    .and_then(|x| x.as_u64())
                    .ok_or("vsock: bad guest_port")? as u32;
                let h = a
                    .get(1)
                    .and_then(|x| x.as_u64())
                    .ok_or("vsock: bad host_port")? as u32;
                Ok::<(u32, u32), String>((g, h))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let had_connections = !keys.is_empty();
        self.muxer.seed_rst(keys);
        // Tell the guest to reset every vsock connection only when the snapshot
        // actually had connections with host peers that no longer exist. Sending
        // it unconditionally resets a client that reconnects in the first
        // milliseconds after restore, which shows up as a spurious first-connect
        // EOF (and made soaks report ~20-30 ms instead of ~19 ms p99).
        if had_connections {
            self.queue_transport_reset();
        }
        // Any events saved with the snapshot are re-queued too.
        if let Some(events) = v.get("events").and_then(|e| e.as_array()) {
            for id in events.iter().filter_map(|x| x.as_u64()) {
                self.pending_events.push_back(id as u32);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_tx_is_dropped_and_completed() {
        let mut backing = vec![0; 0x4000];
        let mem = GuestRam::new(backing.as_mut_ptr(), backing.len(), 0);
        mem.write_slice(0x1000, &0x100u64.to_le_bytes());
        mem.write_u32(0x1008, u32::MAX);
        mem.write_u16(0x2002, 1);
        let mut queue = Virtqueue::new(8, 0x1000, 0x2000, 0x3000);
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-oversized-vsock"));
        assert!(dev.handle_notify(TXQ, &mut queue, &mem));
        assert_eq!(mem.read_u16(0x3002), Some(1));
        assert_eq!(mem.read_u32(0x3008), Some(0));
        assert!(!dev.muxer_rx_pending_for_test());
    }

    #[test]
    fn event_queue_buffers_are_not_completed_without_an_event() {
        // Regression: completing every posted event buffer with len 0 made the
        // Linux driver refill + kick immediately, burning a full core per guest
        // (~130k IRQs/s). The handler must leave the buffers posted.
        let mut backing = vec![0u8; 0x4000];
        let mem = GuestRam::new(backing.as_mut_ptr(), backing.len(), 0);
        mem.write_slice(0x1000, &0x100u64.to_le_bytes()); // one writable buffer
        mem.write_u32(0x1008, 64);
        mem.write_u16(0x2002, 1); // avail.idx = 1
        let mut queue = Virtqueue::new(8, 0x1000, 0x2000, 0x3000);
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-evq/vsock"));
        assert!(
            !dev.handle_notify(EVQ, &mut queue, &mem),
            "no event -> no used buffer"
        );
        assert_eq!(mem.read_u16(0x3002), Some(0), "used ring must stay empty");
        assert_eq!(mem.read_u16(0x2002), Some(1), "avail.idx must be untouched");
    }

    fn evq_with_one_buffer(backing: &mut [u8]) -> (GuestRam, Virtqueue) {
        let mem = GuestRam::new(backing.as_mut_ptr(), backing.len(), 0);
        // desc[0]: writable 64-byte buffer at 0x200
        mem.write_slice(0x1000, &0x200u64.to_le_bytes());
        mem.write_u32(0x1008, 64);
        mem.write_u16(0x100c, 2); // VIRTQ_DESC_F_WRITE
        mem.write_u16(0x100e, 0);
        mem.write_u16(0x2002, 1); // avail.idx = 1
        mem.write_u16(0x2004, 0); // ring[0] = desc 0
        (mem, Virtqueue::new(8, 0x1000, 0x2000, 0x3000))
    }

    #[test]
    fn transport_reset_event_completes_exactly_one_buffer() {
        let mut backing = vec![0u8; 0x4000];
        let (mem, mut queue) = evq_with_one_buffer(&mut backing);
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-evq-reset/vsock"));
        dev.queue_transport_reset();
        assert!(dev.handle_notify(EVQ, &mut queue, &mem));
        assert_eq!(mem.read_u16(0x3002), Some(1), "one used element");
        assert_eq!(mem.read_u32(0x3004), Some(0), "used id = chain head");
        assert_eq!(mem.read_u32(0x3008), Some(4), "event payload length");
        assert_eq!(mem.read_u32(0x200), Some(EVENT_TRANSPORT_RESET));
    }

    #[test]
    fn restore_queues_a_transport_reset_for_the_guest() {
        let mut backing = vec![0u8; 0x4000];
        let (mem, mut queue) = evq_with_one_buffer(&mut backing);
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-evq-restore/vsock"));
        dev.restore(&serde_json::json!({"conns": [[5252, 1024]]}))
            .unwrap();
        assert!(dev.handle_notify(EVQ, &mut queue, &mem));
        assert_eq!(mem.read_u32(0x200), Some(EVENT_TRANSPORT_RESET));
    }

    #[test]
    fn restore_without_connections_does_not_reset_new_clients() {
        let mut backing = vec![0u8; 0x4000];
        let (mem, mut queue) = evq_with_one_buffer(&mut backing);
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-evq-noconn/vsock"));
        dev.restore(&serde_json::json!({"conns": []})).unwrap();
        assert!(
            !dev.handle_notify(EVQ, &mut queue, &mem),
            "no saved connections -> no transport reset"
        );
        assert_eq!(mem.read_u16(0x3002), Some(0));
    }

    #[test]
    fn identity_and_config() {
        let dev = VsockDevice::new(PathBuf::from("/tmp/x/vsock"));
        assert_eq!(dev.device_id(), 19);
        assert_eq!(dev.queue_count(), 3);
        let mut c = [0u8; 8];
        dev.config_read(0, &mut c);
        assert_eq!(u64::from_le_bytes(c), 3);
    }

    #[test]
    fn fill_rx_drains_control_connect_into_request() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        // A control client sends CONNECT; fill_rx (the reactor's per-tick entry)
        // must parse it and queue a REQUEST for the guest, even with no RX chain.
        let mut dev = VsockDevice::new(PathBuf::from("/tmp/ign-e2-fillrx/vsock"));
        let (host, mut client) = UnixStream::pair().unwrap();
        host.set_nonblocking(true).unwrap();
        dev.vsock_accept_control(host);
        client.write_all(b"CONNECT 4321\n").unwrap();

        dev.drain_controls_for_test();
        assert!(
            dev.muxer_rx_pending_for_test(),
            "REQUEST queued from CONNECT"
        );
    }

    #[test]
    fn oversized_packet_is_split_to_fit_the_chain() {
        let hdr = VsockHeader {
            src_cid: VSOCK_CID_HOST,
            dst_cid: VSOCK_GUEST_CID,
            src_port: 1100,
            dst_port: 5252,
            len: 10_000,
            type_: VSOCK_TYPE_STREAM,
            op: OP_RW,
            flags: 0,
            buf_alloc: connection::BUF_ALLOC,
            fwd_cnt: 7,
        };
        let data: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        // Linux/arm64 posts 3776 writable bytes per RX buffer (header + payload).
        let cap = 3776;
        let (head, tail) = VsockDevice::split_packet(
            RxPacket {
                hdr,
                data: data.clone(),
            },
            cap,
        );
        assert_eq!(head.data.len(), cap - VSOCK_HDR_SIZE);
        assert_eq!(head.hdr.len as usize, head.data.len());
        let tail = tail.expect("packet must be split");
        assert_eq!(tail.data.len(), data.len() - head.data.len());
        assert_eq!(tail.hdr.len as usize, tail.data.len());
        assert_eq!(tail.hdr.op, OP_RW);
        let mut joined = head.data;
        joined.extend(tail.data);
        assert_eq!(joined, data, "split must preserve the byte stream");
    }

    #[test]
    fn packet_that_fits_is_not_split() {
        let hdr = VsockHeader {
            src_cid: VSOCK_CID_HOST,
            dst_cid: VSOCK_GUEST_CID,
            src_port: 1100,
            dst_port: 5252,
            len: 100,
            type_: VSOCK_TYPE_STREAM,
            op: OP_RW,
            flags: 0,
            buf_alloc: connection::BUF_ALLOC,
            fwd_cnt: 0,
        };
        let pkt = RxPacket {
            hdr,
            data: vec![1u8; 100],
        };
        let (head, tail) = VsockDevice::split_packet(pkt, VSOCK_HDR_SIZE + 100);
        assert_eq!(head.data.len(), 100);
        assert!(tail.is_none());
    }

    #[test]
    fn vsock_save_restore_seeds_rst() {
        // A device with no live conns saves an empty list and restores cleanly.
        let dev = VsockDevice::new(PathBuf::from("/tmp/ign-x/vsock"));
        let saved = dev.save();
        assert_eq!(saved, serde_json::json!({ "conns": [] }));

        // Restoring a saved conn list seeds the muxer's pending RSTs.
        let mut dev2 = VsockDevice::new(PathBuf::from("/tmp/ign-x/vsock"));
        dev2.restore(&serde_json::json!({ "conns": [[1024, 5000]] }))
            .expect("restore ok");
        // The seeded RST surfaces on the next service()/RST drain.
        dev2.muxer.service();
        let pkt = dev2.muxer.pop_rx().expect("RST queued for restored conn");
        assert_eq!((pkt.hdr.dst_port, pkt.hdr.src_port), (1024, 5000));
    }
}
