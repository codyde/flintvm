// Ported from libkrun (Apache-2.0) src/devices/src/virtio/fs/macos/fs_utils.rs; see NOTICE.
use std::io;

use super::super::linux_errno::linux_error;

pub fn ebadf() -> io::Error {
    linux_error(io::Error::from_raw_os_error(libc::EBADF))
}

pub fn einval() -> io::Error {
    linux_error(io::Error::from_raw_os_error(libc::EINVAL))
}
