// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! Synchronous virtio-blk request processing (virtio 1.0 §5.2).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use super::guest_ram::GuestRam;
use super::mmio::VirtioDevice;
use super::queue::{Desc, DescChain, Virtqueue};

const SECTOR_SIZE: u64 = 512;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
/// `VIRTIO_BLK_F_FLUSH` (feature bit 9). MUST be advertised or the guest
/// never sends FLUSH: `sync`/fsync return without the host fsyncing, ext4
/// cannot order metadata after data, and a disk copied out of a stopped VM
/// (an imported image) can be torn.
const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const DEVICE_ID: &[u8] = b"ignition-vda";

/// Host buffer size for one I/O step. Descriptors can be much larger than this
/// (Linux virtio-blk routinely submits 4 MiB bios for large writes and reads,
/// and the guest controls the length up to u32::MAX), so data is copied in
/// bounded chunks instead of allocating the whole descriptor — and never
/// rejected for being large.
const IO_CHUNK: usize = 1 << 20;

pub struct VirtioBlk {
    file: File,
    capacity_sectors: u64,
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        // Guests rely on FLUSH for ordering, but a clean `flintvm stop` should not
        // leave the last writes only in the host page cache: fsync before the
        // device (and VMM process) goes away.
        let _ = self.file.sync_all();
    }
}

impl VirtioBlk {
    pub fn new(file: File) -> std::io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            capacity_sectors: len / SECTOR_SIZE,
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Process one request chain. Returns the number of bytes written into
    /// guest-writable buffers (used as the used-ring `len`). The chain is
    /// `[header(read, 16B), data..(read|write), status(write, 1B)]`.
    pub fn process(&mut self, chain: &DescChain, mem: &GuestRam) -> u32 {
        let descs = &chain.descriptors;
        if descs.len() < 2 {
            return 0;
        }
        let header = &descs[0];
        let status_desc = &descs[descs.len() - 1];
        let data = &descs[1..descs.len() - 1];

        let mut hdr = [0u8; 16];
        if header.len < 16 || !mem.read_slice(header.addr, &mut hdr) {
            self.set_status(mem, status_desc.addr, VIRTIO_BLK_S_IOERR);
            return 1;
        }
        let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let (status, written) = match req_type {
            VIRTIO_BLK_T_IN => self.read_to_guest(mem, data, sector),
            VIRTIO_BLK_T_OUT => (self.write_from_guest(mem, data, sector), 0),
            VIRTIO_BLK_T_FLUSH => {
                // sync_all() actually persists; Write::flush is a no-op on File.
                let s = if self.file.sync_all().is_ok() {
                    VIRTIO_BLK_S_OK
                } else {
                    VIRTIO_BLK_S_IOERR
                };
                (s, 0)
            }
            VIRTIO_BLK_T_GET_ID => self.get_id(mem, data),
            _ => (VIRTIO_BLK_S_UNSUPP, 0),
        };
        self.set_status(mem, status_desc.addr, status);
        written + 1 // include the status byte
    }

    fn read_to_guest(&mut self, mem: &GuestRam, data: &[Desc], sector: u64) -> (u8, u32) {
        let Some(mut off) = sector.checked_mul(SECTOR_SIZE) else {
            return (VIRTIO_BLK_S_IOERR, 0);
        };
        let mut written = 0u32;
        let mut buf = vec![0u8; IO_CHUNK];
        for d in data {
            let mut done = 0u64;
            let len = u64::from(d.len);
            while done < len {
                let n = (len - done).min(IO_CHUNK as u64) as usize;
                let Some(addr) = d.addr.checked_add(done) else {
                    return (VIRTIO_BLK_S_IOERR, written);
                };
                if self.file.seek(SeekFrom::Start(off)).is_err()
                    || self.file.read_exact(&mut buf[..n]).is_err()
                {
                    return (VIRTIO_BLK_S_IOERR, written);
                }
                if !mem.write_slice(addr, &buf[..n]) {
                    return (VIRTIO_BLK_S_IOERR, written);
                }
                off = off.saturating_add(n as u64);
                done += n as u64;
            }
            written = written.saturating_add(d.len);
        }
        (VIRTIO_BLK_S_OK, written)
    }

    fn write_from_guest(&mut self, mem: &GuestRam, data: &[Desc], sector: u64) -> u8 {
        let Some(mut off) = sector.checked_mul(SECTOR_SIZE) else {
            return VIRTIO_BLK_S_IOERR;
        };
        let mut buf = vec![0u8; IO_CHUNK];
        for d in data {
            let mut done = 0u64;
            let len = u64::from(d.len);
            while done < len {
                let n = (len - done).min(IO_CHUNK as u64) as usize;
                let Some(addr) = d.addr.checked_add(done) else {
                    return VIRTIO_BLK_S_IOERR;
                };
                if !mem.read_slice(addr, &mut buf[..n]) {
                    return VIRTIO_BLK_S_IOERR;
                }
                if self.file.seek(SeekFrom::Start(off)).is_err()
                    || self.file.write_all(&buf[..n]).is_err()
                {
                    return VIRTIO_BLK_S_IOERR;
                }
                off = off.saturating_add(n as u64);
                done += n as u64;
            }
        }
        VIRTIO_BLK_S_OK
    }

    fn get_id(&self, mem: &GuestRam, data: &[Desc]) -> (u8, u32) {
        if let Some(d) = data.first() {
            // The ID is a fixed 20-byte string; never allocate the guest's
            // descriptor length (which can be huge). Zero-fill the rest.
            let n = (d.len as usize).min(DEVICE_ID.len());
            let mut buf = vec![0u8; n];
            buf[..n].copy_from_slice(&DEVICE_ID[..n]);
            if d.len as usize > n {
                let zeros = vec![0u8; (d.len as usize - n).min(256)];
                if mem.write_slice(d.addr, &buf) && mem.write_slice(d.addr + n as u64, &zeros) {
                    return (VIRTIO_BLK_S_OK, d.len);
                }
                return (VIRTIO_BLK_S_IOERR, 0);
            }
            if mem.write_slice(d.addr, &buf) {
                return (VIRTIO_BLK_S_OK, d.len);
            }
        }
        (VIRTIO_BLK_S_IOERR, 0)
    }

    fn set_status(&self, mem: &GuestRam, addr: u64, status: u8) {
        mem.write_slice(addr, &[status]);
    }
}

const DEVICE_ID_BLK: u32 = 2;

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u32 {
        DEVICE_ID_BLK
    }
    fn device_features(&self, sel: u32) -> u32 {
        if sel == 0 { VIRTIO_BLK_F_FLUSH } else { 0 }
    }
    fn config_read(&self, offset: u64, data: &mut [u8]) {
        // virtio-blk config: bytes 0..8 = capacity in sectors (u64 LE).
        let cfg = self.capacity_sectors().to_le_bytes();
        let off = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(off + i).copied().unwrap_or(0);
        }
    }
    fn queue_count(&self) -> usize {
        1
    }
    fn handle_notify(&mut self, _queue_idx: usize, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        let mut serviced = false;
        while let Some(chain) = vq.pop_avail(mem) {
            let len = self.process(&chain, mem);
            vq.push_used(mem, chain.head, len);
            serviced = true;
        }
        serviced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::virtio::guest_ram::GuestRam;
    use crate::virtio::queue::{Desc, DescChain};

    const BASE: u64 = 0x4000_0000;
    const HDR: u64 = BASE + 0x100;
    const DATA: u64 = BASE + 0x200;
    const STATUS: u64 = BASE + 0x800;

    fn mem(backing: &mut Vec<u8>) -> GuestRam {
        GuestRam::new(backing.as_mut_ptr(), backing.len(), BASE)
    }

    #[test]
    fn flush_feature_is_advertised_so_sync_reaches_the_host() {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&[0u8; 1024]).unwrap();
        let dev = VirtioBlk::new(f).unwrap();
        assert_ne!(dev.device_features(0) & VIRTIO_BLK_F_FLUSH, 0);
        assert_eq!(dev.device_features(1), 0);
    }

    /// A two-sector file: sector 0 all 0xAA, sector 1 all 0xBB.
    fn disk() -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&[0xAAu8; 512]).unwrap();
        f.write_all(&[0xBBu8; 512]).unwrap();
        f
    }

    fn header(m: &GuestRam, req_type: u32, sector: u64) {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(&req_type.to_le_bytes());
        h[8..16].copy_from_slice(&sector.to_le_bytes());
        m.write_slice(HDR, &h);
    }

    fn chain(data_len: u32, data_writable: bool) -> DescChain {
        DescChain {
            head: 0,
            descriptors: vec![
                Desc {
                    addr: HDR,
                    len: 16,
                    writable: false,
                },
                Desc {
                    addr: DATA,
                    len: data_len,
                    writable: data_writable,
                },
                Desc {
                    addr: STATUS,
                    len: 1,
                    writable: true,
                },
            ],
        }
    }

    #[test]
    fn read_copies_sector_into_guest() {
        let mut backing = vec![0u8; 0x1000];
        let m = mem(&mut backing);
        header(&m, VIRTIO_BLK_T_IN, 1); // sector 1 = 0xBB
        let mut blk = VirtioBlk::new(disk()).unwrap();
        let written = blk.process(&chain(512, true), &m);
        assert_eq!(written, 513); // 512 data + 1 status
        let mut out = [0u8; 512];
        m.read_slice(DATA, &mut out);
        assert!(out.iter().all(|&b| b == 0xBB));
        assert_eq!(m.read_u16(STATUS).unwrap() & 0xff, VIRTIO_BLK_S_OK as u16);
    }

    #[test]
    fn write_persists_guest_buffer_to_disk() {
        let mut backing = vec![0u8; 0x1000];
        let m = mem(&mut backing);
        header(&m, VIRTIO_BLK_T_OUT, 0);
        m.write_slice(DATA, &[0xCDu8; 512]);
        let mut blk = VirtioBlk::new(disk()).unwrap();
        blk.process(&chain(512, false), &m);
        // Read sector 0 back out of the file.
        let mut buf = [0u8; 512];
        blk.file.seek(SeekFrom::Start(0)).unwrap();
        blk.file.read_exact(&mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0xCD));
    }

    #[test]
    fn unknown_type_is_unsupported() {
        let mut backing = vec![0u8; 0x1000];
        let m = mem(&mut backing);
        header(&m, 0x99, 0);
        let mut blk = VirtioBlk::new(disk()).unwrap();
        blk.process(&chain(16, true), &m);
        let mut s = [0u8; 1];
        m.read_slice(STATUS, &mut s);
        assert_eq!(s[0], VIRTIO_BLK_S_UNSUPP);
    }

    #[test]
    fn capacity_is_file_len_over_512() {
        let blk = VirtioBlk::new(disk()).unwrap();
        assert_eq!(blk.capacity_sectors(), 2);
    }

    #[test]
    fn overflowing_sector_is_ioerr_not_panic() {
        let mut backing = vec![0u8; 0x1000];
        let m = mem(&mut backing);
        header(&m, VIRTIO_BLK_T_IN, 0x0080_0000_0000_0000); // sector*512 overflows u64
        let mut blk = VirtioBlk::new(disk()).unwrap();
        blk.process(&chain(512, true), &m);
        let mut s = [0u8; 1];
        m.read_slice(STATUS, &mut s);
        assert_eq!(s[0], VIRTIO_BLK_S_IOERR);
    }

    #[test]
    fn large_descriptor_4mib_writes_and_reads_round_trip() {
        // Linux virtio-blk submits 4 MiB descriptors for large bios. The device
        // must not reject them (the old 1 MiB cap returned IOERR, which made
        // ext4 drop file data: python3/debs torn after stop + import).
        const LEN: usize = 4 << 20;
        const BIG_DATA: u64 = BASE + 0x1000;
        const BIG_STATUS: u64 = BIG_DATA + LEN as u64;
        let mut backing = vec![0u8; 0x1000 + LEN + 0x1000];
        let m = mem(&mut backing);
        // 8 MiB disk file.
        let mut f = tempfile::tempfile().unwrap();
        f.set_len(8 << 20).unwrap();
        let mut blk = VirtioBlk::new(f).unwrap();
        let pattern: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
        m.write_slice(BIG_DATA, &pattern);
        header(&m, VIRTIO_BLK_T_OUT, 512); // 256 KiB offset
        let chain_big = DescChain {
            head: 0,
            descriptors: vec![
                Desc {
                    addr: HDR,
                    len: 16,
                    writable: false,
                },
                Desc {
                    addr: BIG_DATA,
                    len: LEN as u32,
                    writable: false,
                },
                Desc {
                    addr: BIG_STATUS,
                    len: 1,
                    writable: true,
                },
            ],
        };
        blk.process(&chain_big, &m);
        let mut st = [0u8; 1];
        m.read_slice(BIG_STATUS, &mut st);
        assert_eq!(st[0], VIRTIO_BLK_S_OK, "4 MiB write must succeed");
        // Read it back into a cleared guest buffer.
        m.write_slice(BIG_DATA, &vec![0u8; LEN]);
        header(&m, VIRTIO_BLK_T_IN, 512);
        let chain_read = DescChain {
            head: 0,
            descriptors: vec![
                Desc {
                    addr: HDR,
                    len: 16,
                    writable: false,
                },
                Desc {
                    addr: BIG_DATA,
                    len: LEN as u32,
                    writable: true,
                },
                Desc {
                    addr: BIG_STATUS,
                    len: 1,
                    writable: true,
                },
            ],
        };
        let written = blk.process(&chain_read, &m);
        assert_eq!(written as usize, LEN + 1);
        let mut back = vec![0u8; LEN];
        m.read_slice(BIG_DATA, &mut back);
        assert!(back == pattern, "read-back of 4 MiB descriptor differs");
    }
}
