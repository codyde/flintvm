// Copyright 2019 The Chromium OS Authors. All rights reserved.
// Ported from libkrun src/devices/src/virtio/fs/ (Apache-2.0,
// https://github.com/containers/libkrun), adapted to flint's synchronous
// virtio queue model and GuestRam.

use std::cmp;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::ptr;

use crate::virtio::guest_ram::GuestRam;
use crate::virtio::queue::DescChain;

unsafe impl ByteValued for u8 {}

/// Plain-old-data type that can be read from / written to a byte buffer.
///
/// SAFETY: implementors must be `#[repr(C)]` (or packed) POD types for which
/// every bit pattern is valid.
pub unsafe trait ByteValued: Copy + Sized {
    fn as_slice(&self) -> &[u8] {
        // SAFETY: POD type; all bytes are initialized.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
    fn from_slice(data: &[u8]) -> Option<Self> {
        if data.len() < size_of::<Self>() {
            return None;
        }
        // SAFETY: caller checked length; unaligned read handles arbitrary offsets.
        Some(unsafe { ptr::read_unaligned(data.as_ptr() as *const Self) })
    }
}

/// Reader over the device-readable descriptors of a FUSE request.
pub struct Reader {
    data: Vec<u8>,
    pos: usize,
}

impl Reader {
    pub fn new(mem: &GuestRam, chain: &DescChain) -> io::Result<Reader> {
        let mut total = 0usize;
        for d in chain.descriptors.iter().filter(|d| !d.writable) {
            total = total
                .checked_add(d.len as usize)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chain overflow"))?;
        }
        // FUSE requests are bounded by the guest kernel's max_write (~1 MiB);
        // refuse absurd chains rather than allocating unbounded memory.
        if total > (4 << 20) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        let mut data = vec![0u8; total];
        let mut off = 0usize;
        for d in chain.descriptors.iter().filter(|d| !d.writable) {
            let end = off + d.len as usize;
            if !mem.read_slice(d.addr, &mut data[off..end]) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "descriptor outside guest RAM",
                ));
            }
            off = end;
        }
        Ok(Reader { data, pos: 0 })
    }

    pub fn read_obj<T: ByteValued>(&mut self) -> io::Result<T> {
        let n = size_of::<T>();
        if self.data.len() - self.pos < n {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short fuse object",
            ));
        }
        let v = T::from_slice(&self.data[self.pos..self.pos + n])
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "short fuse object"))?;
        self.pos += n;
        Ok(v)
    }

    pub fn available_bytes(&self) -> usize {
        self.data.len() - self.pos
    }

    /// Copy at most `count` remaining bytes into `f` at offset `off`.
    pub fn read_to_at(&mut self, f: &File, count: usize, off: u64) -> io::Result<usize> {
        let n = cmp::min(count, self.available_bytes());
        if n == 0 {
            return Ok(0);
        }
        let written = f.write_at(&self.data[self.pos..self.pos + n], off)?;
        self.pos += written;
        Ok(written)
    }

    /// Append at most `count` remaining bytes to `f` (honours O_APPEND via write(2)).
    pub fn append_to(&mut self, f: &File, count: usize) -> io::Result<usize> {
        let n = cmp::min(count, self.available_bytes());
        if n == 0 {
            return Ok(0);
        }
        let ret = unsafe {
            libc::write(
                f.as_raw_fd(),
                self.data[self.pos..].as_ptr() as *const libc::c_void,
                n,
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            self.pos += ret as usize;
            Ok(ret as usize)
        }
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = cmp::min(buf.len(), self.available_bytes());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Writer over the device-writable descriptors of a FUSE request.
#[derive(Clone)]
pub struct Writer {
    mem: GuestRam,
    /// (gpa, len) writable segments, in chain order.
    bufs: Vec<(u64, usize)>,
    /// Segment cursor + offset inside the current segment, and logical bytes written.
    seg: usize,
    seg_off: usize,
    written: usize,
}

impl Writer {
    pub fn new(mem: &GuestRam, chain: &DescChain) -> io::Result<Writer> {
        let mut bufs = Vec::new();
        let mut total = 0usize;
        for d in chain.descriptors.iter().filter(|d| d.writable) {
            total = total
                .checked_add(d.len as usize)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chain overflow"))?;
            bufs.push((d.addr, d.len as usize));
        }
        if total > (4 << 20) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reply too large",
            ));
        }
        Ok(Writer {
            mem: mem.clone(),
            bufs,
            seg: 0,
            seg_off: 0,
            written: 0,
        })
    }

    pub fn available_bytes(&self) -> usize {
        let mut rem = 0usize;
        for (i, (_, len)) in self.bufs.iter().enumerate() {
            let start = if i == self.seg { self.seg_off } else { 0 };
            rem += len.saturating_sub(start);
        }
        rem
    }

    pub fn bytes_written(&self) -> usize {
        self.written
    }

    pub fn write_obj<T: ByteValued>(&mut self, v: T) -> io::Result<()> {
        self.write_all(v.as_slice())
    }

    /// Copy at most `count` bytes from `f` at offset `off` into the writer.
    pub fn write_from_at(&mut self, f: &File, count: usize, off: u64) -> io::Result<usize> {
        let want = cmp::min(count, self.available_bytes());
        if want == 0 {
            return Ok(0);
        }
        // Read into a temporary buffer; FUSE requests are capped at 1 MiB.
        let mut tmp = vec![0u8; want];
        let n = f.read_at(&mut tmp, off)?;
        if n == 0 {
            return Ok(0);
        }
        self.write(&tmp[..n])
    }

    /// Split off the tail after `offset` bytes. `self` keeps the first `offset`
    /// bytes of capacity; the returned writer writes to the rest, with its own
    /// `bytes_written` starting at zero.
    pub fn split_at(&mut self, offset: usize) -> io::Result<Writer> {
        if offset > self.available_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "split out of bounds",
            ));
        }
        let mut other_bufs = Vec::new();
        let mut rem = offset;
        let mut i = self.seg;
        let mut off = self.seg_off;
        let mut split_seg = self.bufs.len();
        let mut split_off = 0usize;
        while i < self.bufs.len() {
            let len = self.bufs[i].1;
            let avail = len.saturating_sub(off);
            if rem < avail {
                split_seg = i;
                split_off = off + rem;
                break;
            }
            rem -= avail;
            i += 1;
            off = 0;
        }
        if split_seg < self.bufs.len() {
            let (addr, len) = self.bufs[split_seg];
            other_bufs.push((addr + split_off as u64, len - split_off));
            for &b in &self.bufs[split_seg + 1..] {
                other_bufs.push(b);
            }
            // Restrict self to the bytes before the split.
            self.bufs.truncate(split_seg + 1);
            self.bufs[split_seg].1 = split_off;
        } else {
            // Split at the very end: self keeps everything, other is empty.
        }
        Ok(Writer {
            mem: self.mem.clone(),
            bufs: other_bufs,
            seg: 0,
            seg_off: 0,
            written: 0,
        })
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rem = buf;
        let mut total = 0usize;
        while !rem.is_empty() && self.seg < self.bufs.len() {
            let (addr, len) = self.bufs[self.seg];
            if self.seg_off >= len {
                self.seg += 1;
                self.seg_off = 0;
                continue;
            }
            let take = cmp::min(rem.len(), len - self.seg_off);
            if !self.mem.write_slice(addr + self.seg_off as u64, &rem[..take]) {
                break;
            }
            self.seg_off += take;
            self.written += take;
            total += take;
            rem = &rem[take..];
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
