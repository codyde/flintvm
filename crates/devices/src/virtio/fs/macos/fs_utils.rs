// Part of flint's virtio-fs port from libkrun (commit
// 5b6dc943c3534649b98721cbf9ce241280d817b0), Copyright the libkrun authors
// (Apache-2.0); underlying FUSE code from crosvm, Copyright 2019 The Chromium
// OS Authors (BSD-3-Clause, third_party/licenses/crosvm-LICENSE.txt).
// Modified by the flint authors, 2026-12-14 for flint's synchronous
// virtio-mmio transport and snapshot model. See NOTICE and THIRD_PARTY.md.

// Ported from libkrun (Apache-2.0) src/devices/src/virtio/fs/macos/fs_utils.rs; see NOTICE.
use std::io;

use super::super::linux_errno::linux_error;

pub fn ebadf() -> io::Error {
    linux_error(io::Error::from_raw_os_error(libc::EBADF))
}

pub fn einval() -> io::Error {
    linux_error(io::Error::from_raw_os_error(libc::EINVAL))
}
