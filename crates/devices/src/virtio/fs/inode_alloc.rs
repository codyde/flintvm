// Part of flint's virtio-fs port from libkrun (commit
// 5b6dc943c3534649b98721cbf9ce241280d817b0), Copyright the libkrun authors
// (Apache-2.0); underlying FUSE code from crosvm, Copyright 2019 The Chromium
// OS Authors (BSD-3-Clause, third_party/licenses/crosvm-LICENSE.txt).
// Modified by the flint authors, 2026-12-14 for flint's synchronous
// virtio-mmio transport and snapshot model. See NOTICE and THIRD_PARTY.md.

use std::sync::atomic::{AtomicU64, Ordering};

use super::fuse;

/// Allocates unique FUSE inode numbers.
///
/// FUSE inode numbers are opaque identifiers with two reserved values:
///   - `0` — invalid / negative-entry cache sentinel (never allocated)
///   - `1` (`ROOT_ID`) — the root directory of the filesystem
///
/// All other numbers are allocated sequentially starting from `ROOT_ID + 1`.
/// The allocator is `Send + Sync` and safe to share across threads.
pub struct InodeAllocator {
    next: AtomicU64,
}

impl InodeAllocator {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(fuse::ROOT_ID + 1),
        }
    }

    /// Allocate the next inode number. Each call returns a unique value.
    pub fn next(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Ensure future allocations are greater than `min` (used after restoring
    /// a saved inode table).
    pub fn bump_past(&self, min: u64) {
        self.next
            .fetch_max(min.saturating_add(1), Ordering::Relaxed);
    }
}
