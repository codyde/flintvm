// Part of flint's virtio-fs port from libkrun (commit
// 5b6dc943c3534649b98721cbf9ce241280d817b0), Copyright the libkrun authors
// (Apache-2.0); underlying FUSE code from crosvm, Copyright 2019 The Chromium
// OS Authors (BSD-3-Clause, third_party/licenses/crosvm-LICENSE.txt).
// Modified by the flint authors, 2026-12-14 for flint's synchronous
// virtio-mmio transport and snapshot model. See NOTICE and THIRD_PARTY.md.
//! virtio-fs (VIRTIO_ID_FS = 26) over virtio-mmio, with a macOS passthrough
//! FUSE server.
//!
//! FUSE protocol, server dispatch, and the passthrough backend are ported from
//! libkrun (Apache-2.0, https://github.com/containers/libkrun),
//! `src/devices/src/virtio/fs/` including its macOS passthrough; see NOTICE.
//! Adapted to flint's synchronous virtio-mmio transport (requests are serviced
//! in `handle_notify`, no worker thread), plain FUSE reads/writes (no DAX/SHM),
//! and per-share configuration/snapshot state.

pub mod bindings;
mod buf;
pub mod filesystem;
pub mod fuse;
pub mod inode_alloc;
mod linux_errno;
pub mod macos;
pub mod multikey;
pub mod read_only;
pub mod server;
#[cfg(test)]
mod tests;

#[cfg(target_os = "macos")]
pub use macos::fs_utils;
#[cfg(target_os = "macos")]
pub use macos::passthrough;

use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use super::guest_ram::GuestRam;
use super::mmio::VirtioDevice;
use super::queue::Virtqueue;

pub use self::defs::uapi::VIRTIO_ID_FS as TYPE_FS;
pub use self::filesystem::ExportTable;

/// Guest file-data caching policy for a host-backed virtio-fs filesystem.
#[repr(u32)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    /// Forward file-data I/O to the server without caching it in the guest.
    Never = 0,
    /// Close-to-open consistency: cached contents are invalidated on open.
    #[default]
    Auto = 1,
    /// Keep cached file data across opens (exclusive-access shares only).
    Always = 2,
}

impl FromStr for CachePolicy {
    type Err = &'static str;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "never" | "Never" | "NEVER" => Ok(CachePolicy::Never),
            "auto" | "Auto" | "AUTO" => Ok(CachePolicy::Auto),
            "always" | "Always" | "ALWAYS" => Ok(CachePolicy::Always),
            _ => Err("invalid cache policy"),
        }
    }
}

/// Permission semantics for a host-backed share.
#[repr(u32)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PermissionSemantics {
    /// Emulate Linux ownership/mode via xattrs (libkrun default).
    #[default]
    LinuxComplete = 0,
    /// Report the requester's uid/gid and keep host modes.
    LinuxSimplified = 1,
    /// Report a fixed uid/gid (root by default) and keep host modes.
    LinuxSimplifiedFixedOwner = 2,
}

pub mod defs {
    pub const FS_DEV_ID: &str = "virtio-fs";
    pub const NUM_QUEUES: usize = 2;
    /// Queue 0: high-priority requests (forget); queue 1: FUSE request queue.
    pub const HPQ_INDEX: usize = 0;
    pub const REQ_INDEX: usize = 1;

    pub mod uapi {
        pub const VIRTIO_ID_FS: u32 = 26;
    }
}

use std::ffi::FromBytesWithNulError;
use std::ffi::FromVecWithNulError;
use std::result;

#[derive(Debug)]
pub enum FsError {
    UnsupportedPermissionSemantics,
    DecodeMessage(io::Error),
    EncodeMessage(io::Error),
    EventFd(io::Error),
    MissingExtension,
    MissingParameter,
    InvalidCString(FromBytesWithNulError),
    InvalidCString2(FromVecWithNulError),
    InvalidHeaderLength,
    InvalidXattrSize((u32, usize)),
    QueueReader(io::Error),
    QueueWriter(io::Error),
}

type Result<T> = result::Result<T, FsError>;

/// Device config space: `fuse_init_out`-free virtio-fs config (virtio spec
/// 5.10): a 36-byte NUL-padded tag followed by `num_request_queues`.
#[repr(C)]
#[derive(Clone, Copy)]
struct VirtioFsConfig {
    tag: [u8; 36],
    num_request_queues: u32,
}

enum ServerKind {
    Rw(server::Server<passthrough::PassthroughFs>),
    Ro(server::Server<read_only::PassthroughFsRo>),
}

/// virtio-fs device backed by one host directory (macOS passthrough).
pub struct VirtioFs {
    tag: String,
    host_path: String,
    read_only: bool,
    owner: (u32, u32),
    config: VirtioFsConfig,
    server: ServerKind,
    exit_code: Arc<AtomicI32>,
}

impl VirtioFs {
    /// Create a share. `tag` is the mount tag exposed to the guest; `host_path`
    /// must be an existing directory. `owner` is the (uid, gid) the guest sees
    /// for every host file.
    pub fn new(
        tag: &str,
        host_path: &str,
        read_only: bool,
        owner: (u32, u32),
        cache_policy: CachePolicy,
    ) -> io::Result<VirtioFs> {
        if tag.is_empty() || tag.len() > 36 || tag.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("virtio-fs tag {tag:?} must be 1..=36 bytes without NUL"),
            ));
        }
        let root = std::fs::canonicalize(host_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("share {tag}: cannot resolve {host_path}: {e}"),
            )
        })?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("share {tag}: {host_path} is not a directory"),
            ));
        }
        let root_str = root.to_string_lossy().to_string();
        let cfg = passthrough::Config {
            root_dir: root_str.clone(),
            entry_timeout: Duration::from_secs(1),
            attr_timeout: Duration::from_secs(1),
            cache_policy,
            writeback: false,
            xattr: true,
            semantics: PermissionSemantics::LinuxSimplifiedFixedOwner,
            fixed_owner: Some(owner),
            ..Default::default()
        };
        // Verify the root is traversable (same check libkrun does at startup).
        let croot = CString::new(root_str.as_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in share path"))?;
        let fd = unsafe {
            libc::openat(
                libc::AT_FDCWD,
                croot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { libc::close(fd) };

        let inode_alloc = Arc::new(inode_alloc::InodeAllocator::new());
        let server = if read_only {
            let fs = read_only::PassthroughFsRo::new(cfg, inode_alloc)?;
            ServerKind::Ro(server::Server::new(fs))
        } else {
            let fs = passthrough::PassthroughFs::new(cfg, inode_alloc)?;
            ServerKind::Rw(server::Server::new(fs))
        };
        let mut config = VirtioFsConfig {
            tag: [0u8; 36],
            num_request_queues: 1,
        };
        config.tag[..tag.len()].copy_from_slice(tag.as_bytes());
        Ok(VirtioFs {
            tag: tag.to_string(),
            host_path: root_str,
            read_only,
            owner,
            config,
            server,
            exit_code: Arc::new(AtomicI32::new(0)),
        })
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }
    pub fn host_path(&self) -> &str {
        &self.host_path
    }
    pub fn read_only(&self) -> bool {
        self.read_only
    }
    pub fn owner(&self) -> (u32, u32) {
        self.owner
    }

    fn service_queue(&mut self, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        let mut serviced = false;
        while let Some(chain) = vq.pop_avail(mem) {
            let len = match (buf::Reader::new(mem, &chain), buf::Writer::new(mem, &chain)) {
                (Ok(r), Ok(w)) => match &self.server {
                    ServerKind::Rw(s) => s
                        .handle_message(r, w, false, &self.exit_code)
                        .unwrap_or_else(|e| {
                            log::error!("virtio-fs: request error: {e:?}");
                            0
                        }),
                    ServerKind::Ro(s) => s
                        .handle_message(r, w, false, &self.exit_code)
                        .unwrap_or_else(|e| {
                            log::error!("virtio-fs: request error: {e:?}");
                            0
                        }),
                },
                (Err(e), _) | (_, Err(e)) => {
                    log::warn!("virtio-fs: bad descriptor chain: {e}");
                    0
                }
            };
            vq.push_used(mem, chain.head, len as u32);
            serviced = true;
        }
        serviced
    }

    /// Serialize FUSE server tables (inodes/handles) so a restored VM's mounted
    /// filesystem keeps working with the same nodeids and file handles.
    pub fn export_state(&self) -> serde_json::Value {
        match &self.server {
            ServerKind::Rw(s) => s.fs().export_state(),
            ServerKind::Ro(s) => s.fs().inner().export_state(),
        }
    }

    pub fn import_state(&self, v: &serde_json::Value) -> std::result::Result<(), String> {
        match &self.server {
            ServerKind::Rw(s) => s.fs().import_state(v, false),
            ServerKind::Ro(s) => s.fs().inner().import_state(v, true),
        }
    }
}

impl VirtioDevice for VirtioFs {
    fn device_id(&self) -> u32 {
        defs::uapi::VIRTIO_ID_FS
    }
    fn device_features(&self, _sel: u32) -> u32 {
        0
    }
    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let cfg = unsafe {
            std::slice::from_raw_parts(
                &self.config as *const VirtioFsConfig as *const u8,
                size_of::<VirtioFsConfig>(),
            )
        };
        for (i, b) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *b = cfg.get(idx).copied().unwrap_or(0);
        }
    }
    fn queue_count(&self) -> usize {
        defs::NUM_QUEUES
    }
    fn handle_notify(&mut self, _queue_idx: usize, vq: &mut Virtqueue, mem: &GuestRam) -> bool {
        self.service_queue(vq, mem)
    }
    fn save(&self) -> serde_json::Value {
        serde_json::json!({
            "tag": self.tag,
            "host_path": self.host_path,
            "read_only": self.read_only,
            "owner_uid": self.owner.0,
            "owner_gid": self.owner.1,
            "fuse": self.export_state(),
        })
    }
    fn restore(&mut self, v: &serde_json::Value) -> std::result::Result<(), String> {
        if v.is_null() {
            // Old snapshot without state: keep the freshly built share.
            return Ok(());
        }
        let tag = v.get("tag").and_then(|x| x.as_str()).unwrap_or("");
        if tag != self.tag {
            return Err(format!(
                "snapshot share tag {tag:?} != configured {:?}",
                self.tag
            ));
        }
        let path = v.get("host_path").and_then(|x| x.as_str()).unwrap_or("");
        if path != self.host_path {
            return Err(format!(
                "snapshot share {tag:?} pointed at {path:?}, now configured at {:?}",
                self.host_path
            ));
        }
        let ro = v
            .get("read_only")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if ro != self.read_only {
            return Err(format!(
                "snapshot share {tag:?} was {}{}; reconfigure with the same mode",
                if ro { "read-only" } else { "writable" },
                if self.read_only {
                    " (configured read-only)"
                } else {
                    " (configured writable)"
                }
            ));
        }
        if let Some(fuse) = v.get("fuse") {
            self.import_state(fuse)?;
        }
        Ok(())
    }
}
