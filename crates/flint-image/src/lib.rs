//! flint-image: OCI images to bootable arm64 ext4 root disks.
//!
//! The pipeline is:
//!
//! 1. resolve an image reference against a distribution-spec registry
//!    (Docker Hub, GHCR, ...), picking the `linux/arm64/v8` manifest;
//! 2. download every layer blob into a content-addressed cache, verifying
//!    sha256 digests and resuming partial downloads;
//! 3. flatten the layers in order into a single tar, applying OCI whiteouts
//!    (`.wh.<name>` and `.wh..wh..opq`) and preserving uid/gid/mode/xattrs;
//! 4. inject flint's own bits (`/sbin/flint-agent`, mount points, resolv.conf,
//!    hostname) as a final overlay;
//! 5. populate a sparse ext4 image from that tar. We run unprivileged, so the
//!    tar is extracted to a staging directory and file ownership is restored
//!    afterwards with `debugfs` (`sif`/`ea_set`/`mknod`) before the base image
//!    is marked read-only. Per-VM writable disks are APFS clones of the base.
//!
//! [`Store`] is the high-level entry point used by `flintvmd`; the `flint-image`
//! binary is a thin developer CLI over the same API.

pub mod assets;
pub mod config;
pub mod error;
pub mod ext4;
pub mod flatten;
pub mod manifest;
pub mod progress;
pub mod recipe;
pub mod reference;
pub mod registry;
pub mod store;
pub mod tarwrite;

pub use assets::{
    KernelAsset, default_kernel_dir, ensure_default_kernel, fetch_kernel, install_from_file,
};
pub use config::ImageConfig;
pub use error::{Error, Result};
pub use ext4::{ToolPaths, clone_disk};
pub use manifest::{ImageMeta, ResolvedImage, SCHEMA_VERSION, Timings};
pub use progress::{Phase, Progress, ProgressSink};
pub use recipe::{Recipe, Step, parse_recipe};
pub use reference::Reference;
pub use store::{
    BuildOptions, DEFAULT_IMAGE, Image, PruneStats, Store, config_files, default_manifest_ttl_secs,
    default_store_dir, human_bytes,
};
