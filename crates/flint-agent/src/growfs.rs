//! Grow the root ext4 to fill its disk (`grow-root`).
//!
//! flintvmd extends a VM's disk file when it is created with `disk_gib`;
//! the guest still sees the image's smaller filesystem. As init, right after
//! the basic mounts, the agent compares the root block device's size with the
//! ext4 superblock and, if the device is larger, asks the kernel to grow the
//! mounted filesystem online (`EXT4_IOC_RESIZE_FS`, the ioctl `resize2fs`
//! uses; no tool needed in the image). The result is reported in `pong`
//! (`root_bytes` / `root_error`) so the host can refuse a VM whose disk did
//! not grow. Harmless on every boot: a filesystem that already fills its
//! disk is left alone.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

/// `_IOW('f', 16, __u64)`.
const EXT4_IOC_RESIZE_FS: u64 = 0x4008_6610;
const EXT4_SUPER_MAGIC: u16 = 0xEF53;
const INCOMPAT_64BIT: u32 = 0x80;
/// Ignore differences smaller than this (block rounding, partition slack).
const MIN_GROWTH: u64 = 16 << 20;

/// (root filesystem bytes, error) for `pong`.
static STATE: Mutex<(Option<u64>, Option<String>)> = Mutex::new((None, None));

pub fn report() -> (Option<u64>, Option<String>) {
    STATE.lock().map(|s| s.clone()).unwrap_or((None, None))
}

pub fn grow_root() {
    let r = try_grow();
    match &r {
        Ok((before, after)) if after > before => crate::init::console(&format!(
            "grew / from {} MiB to {} MiB",
            before >> 20,
            after >> 20
        )),
        Ok(_) => {}
        Err(e) => crate::init::console(&format!("could not grow /: {e}")),
    }
    if let Ok(mut s) = STATE.lock() {
        *s = match r {
            Ok((_, after)) => (Some(after), None),
            Err(e) => (None, Some(e)),
        };
    }
}

/// The parts of an ext4 superblock that size the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Super {
    pub blocks: u64,
    pub block_size: u64,
    pub is_64bit: bool,
}

/// Parse the 1024-byte superblock (read from offset 1024 of the device).
pub fn parse_super(sb: &[u8]) -> Result<Super, String> {
    if sb.len() < 0x158 {
        return Err("short superblock".into());
    }
    let u32_at = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);
    let magic = u16::from_le_bytes([sb[0x38], sb[0x39]]);
    if magic != EXT4_SUPER_MAGIC {
        return Err("the root filesystem is not ext2/3/4".into());
    }
    let log = u32_at(0x18);
    if log > 6 {
        return Err(format!("unexpected block size (log {log})"));
    }
    let is_64bit = u32_at(0x60) & INCOMPAT_64BIT != 0;
    let hi = if is_64bit { u32_at(0x150) as u64 } else { 0 };
    Ok(Super {
        blocks: (hi << 32) | u32_at(0x04) as u64,
        block_size: 1024 << log,
        is_64bit,
    })
}

/// How many blocks to grow to for a device of `dev_bytes`, if any.
pub fn target_blocks(s: &Super, dev_bytes: u64) -> Option<u64> {
    let mut want = dev_bytes / s.block_size;
    if !s.is_64bit {
        want = want.min(u32::MAX as u64);
    }
    (want > s.blocks && (want - s.blocks) * s.block_size >= MIN_GROWTH).then_some(want)
}

/// Returns (bytes before, bytes after).
fn try_grow() -> Result<(u64, u64), String> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a stat buffer.
    if unsafe { libc::stat(c"/".as_ptr(), &mut st) } != 0 {
        return Err(format!("stat /: {}", std::io::Error::last_os_error()));
    }
    let (maj, min) = (libc::major(st.st_dev), libc::minor(st.st_dev));
    let sys = format!("/sys/dev/block/{maj}:{min}");
    let sectors: u64 = std::fs::read_to_string(format!("{sys}/size"))
        .map_err(|e| format!("{sys}/size: {e}"))?
        .trim()
        .parse()
        .map_err(|_| format!("{sys}/size is not a number"))?;
    let dev_bytes = sectors * 512;
    let uevent = std::fs::read_to_string(format!("{sys}/uevent")).unwrap_or_default();
    let devname = uevent
        .lines()
        .find_map(|l| l.strip_prefix("DEVNAME="))
        .ok_or_else(|| format!("no device node for {maj}:{min}"))?;
    let node = format!("/dev/{devname}");
    let mut f = std::fs::File::open(&node).map_err(|e| format!("{node}: {e}"))?;
    let mut sb = vec![0u8; 1024];
    f.seek(SeekFrom::Start(1024))
        .and_then(|_| f.read_exact(&mut sb))
        .map_err(|e| format!("{node}: reading the superblock: {e}"))?;
    let s = parse_super(&sb)?;
    let before = s.blocks * s.block_size;
    let Some(want) = target_blocks(&s, dev_bytes) else {
        return Ok((before, before));
    };
    let root = std::fs::File::open("/").map_err(|e| format!("open /: {e}"))?;
    let n: u64 = want;
    use std::os::fd::AsRawFd;
    // SAFETY: the ioctl reads one u64 (the new block count) from `n`.
    let rc = unsafe { libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &n as *const u64) };
    if rc != 0 {
        return Err(format!(
            "EXT4_IOC_RESIZE_FS to {} MiB: {}",
            (want * s.block_size) >> 20,
            std::io::Error::last_os_error()
        ));
    }
    Ok((before, want * s.block_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb(blocks: u64, log: u32, is_64bit: bool) -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        b[0x04..0x08].copy_from_slice(&(blocks as u32).to_le_bytes());
        b[0x18..0x1c].copy_from_slice(&log.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&EXT4_SUPER_MAGIC.to_le_bytes());
        if is_64bit {
            b[0x60..0x64].copy_from_slice(&INCOMPAT_64BIT.to_le_bytes());
            b[0x150..0x154].copy_from_slice(&((blocks >> 32) as u32).to_le_bytes());
        }
        b
    }

    #[test]
    fn reads_the_superblock() {
        let s = parse_super(&sb(17_920, 2, true)).unwrap();
        assert_eq!((s.blocks, s.block_size, s.is_64bit), (17_920, 4096, true));
        let big = parse_super(&sb(5 << 32, 2, true)).unwrap();
        assert_eq!(big.blocks, 5 << 32);
        let mut bad = sb(1, 2, false);
        bad[0x38] = 0;
        assert!(parse_super(&bad).is_err());
    }

    #[test]
    fn grows_only_when_the_disk_is_meaningfully_larger() {
        let s = parse_super(&sb(17_920, 2, true)).unwrap(); // 70 MiB
        assert_eq!(target_blocks(&s, 8 << 30), Some((8 << 30) / 4096));
        assert_eq!(target_blocks(&s, 17_920 * 4096), None, "already full");
        assert_eq!(target_blocks(&s, 17_920 * 4096 + (1 << 20)), None, "slack");
        assert_eq!(target_blocks(&s, 1 << 20), None, "never shrinks");
        let small = parse_super(&sb(1000, 2, false)).unwrap();
        assert_eq!(
            target_blocks(&small, 32 << 40),
            Some(u32::MAX as u64),
            "32-bit cap"
        );
    }
}
