//! Image resolution for VMs.
//!
//! Production builds wrap [`flint_image::Store`]: OCI pull/resolve/list, a
//! read-only base disk per image and per-VM APFS clones. The fake backend keeps a
//! single local kernel/rootfs pair so daemon tests stay hermetic and offline.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use flint_api::{ImageInfo, ImageProgress, PullImageResponse};

use crate::config::Config;
use crate::error::DaemonError;

#[derive(Debug, Clone)]
pub struct ResolvedImage {
    pub info: ImageInfo,
    pub kernel: PathBuf,
    /// Read-only base disk. Callers must clone, never write to it.
    pub disk: PathBuf,
    /// Entrypoint + Cmd from the image config.
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
}

pub type ProgressFn = Arc<dyn Fn(ImageProgress) + Send + Sync>;

#[async_trait]
pub trait ImageStore: Send + Sync {
    /// Short backend name for `/v1/info` capabilities.
    fn kind(&self) -> &'static str;
    /// Root directory that holds image data (for `flint info` / doctor).
    fn root(&self) -> String;
    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError>;
    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError>;
    async fn pull(
        &self,
        reference: &str,
        progress: Option<ProgressFn>,
    ) -> Result<PullImageResponse, DaemonError>;
    async fn remove(&self, reference: &str) -> Result<(), DaemonError>;
}

// ---------------------------------------------------------------------------
// OCI images (production)
// ---------------------------------------------------------------------------

pub struct OciImageStore {
    root: PathBuf,
    cfg_kernel: Option<PathBuf>,
    agent: Option<PathBuf>,
}

impl OciImageStore {
    pub fn new(cfg: &Config) -> Self {
        Self {
            root: cfg.image_store.clone(),
            cfg_kernel: cfg.kernel.clone(),
            agent: cfg.agent.clone(),
        }
    }

    fn kernel(&self) -> Result<PathBuf, DaemonError> {
        if let Some(k) = &self.cfg_kernel {
            if k.is_file() {
                return Ok(k.clone());
            }
            return Err(DaemonError::unavailable(
                format!("guest kernel not found at {}", k.display()),
                "set FLINT_KERNEL or `flint daemon config set kernel /path/to/vmlinux`; `flint doctor` checks it",
            ));
        }
        // No explicit kernel: prefer an already installed pinned kernel (even if
        // its digest differs from the release manifest), else fetch it.
        let asset = flint_image::assets::KernelAsset::from_env();
        let installed = flint_image::assets::default_kernel_dir().join(&asset.file_name);
        if installed.is_file() {
            return Ok(installed);
        }
        flint_image::assets::ensure_default_kernel().map_err(|e| {
            DaemonError::unavailable(
                format!("could not prepare the flint kernel: {e}"),
                "set FLINT_KERNEL to an arm64 Linux Image, or make the kernel release reachable",
            )
        })
    }

    fn agent(&self) -> Result<PathBuf, DaemonError> {
        match &self.agent {
            Some(a) if a.is_file() => Ok(a.clone()),
            _ => Err(DaemonError::unavailable(
                "flint-agent is not built, so images cannot be prepared",
                "run `crates/flint-agent/scripts/build-agent.sh` and set FLINT_AGENT to dist/flint-agent-aarch64 (or copy it to ~/.flint/assets/flint-agent)",
            )),
        }
    }

    fn open(&self) -> Result<flint_image::Store, DaemonError> {
        flint_image::Store::open(&self.root).map_err(|e| {
            DaemonError::internal(format!(
                "cannot open image store {}: {e}",
                self.root.display()
            ))
        })
    }

    fn map_error(reference: &str, e: flint_image::Error) -> DaemonError {
        match e {
            flint_image::Error::NotFound(_) => DaemonError::not_found(
                format!("image {reference:?} is not pulled yet"),
                format!("run `flint pull {reference}` first"),
            ),
            flint_image::Error::NoArm64(msg) => DaemonError::unavailable(
                format!("no linux/arm64 image available: {msg}"),
                "flint only runs arm64 images; pick a multi-arch or arm64 tag",
            ),
            flint_image::Error::Reference { input, reason } => {
                DaemonError::bad_request(format!("invalid image reference {input:?}: {reason}"))
            }
            other => DaemonError::internal(format!("image error: {other}")),
        }
    }

    fn api_image(&self, img: &flint_image::Image) -> Result<ImageInfo, DaemonError> {
        let mut labels = img.meta.config.labels.clone();
        labels.insert("requested".into(), img.meta.requested.clone());
        labels.insert("digest".into(), img.meta.digest.clone());
        labels.insert("arch".into(), img.meta.architecture.clone());
        if let Some(a) = &img.meta.agent {
            labels.insert("agent".into(), short_id(&a.sha256));
        }
        Ok(ImageInfo {
            reference: img.meta.reference.clone(),
            id: short_id(&img.meta.digest),
            size_bytes: img.meta.disk_bytes,
            kernel: self
                .cfg_kernel
                .as_ref()
                .map(|k| k.display().to_string())
                .unwrap_or_default(),
            rootfs: img.disk.display().to_string(),
            created_at_ms: (img.meta.created_at as i64) * 1000,
            labels,
        })
    }

    fn resolved(&self, img: &flint_image::Image) -> Result<ResolvedImage, DaemonError> {
        let kernel = self.kernel()?;
        let meta = &img.meta;
        let env = meta.config.env_map();
        Ok(ResolvedImage {
            info: self.api_image(img)?,
            kernel,
            disk: img.disk.clone(),
            command: meta.config.command(),
            env,
            workdir: meta.config.working_dir.clone(),
            user: meta.config.user.clone(),
        })
    }
}

fn short_id(digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex.chars().take(12).collect()
}

#[async_trait]
impl ImageStore for OciImageStore {
    fn kind(&self) -> &'static str {
        "oci"
    }

    fn root(&self) -> String {
        self.root.display().to_string()
    }

    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError> {
        let store = self.open()?;
        let images = store.list().map_err(|e| Self::map_error("images", e))?;
        images.iter().map(|i| self.api_image(i)).collect()
    }

    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError> {
        let store = self.open()?;
        let img = store
            .get(reference)
            .map_err(|e| Self::map_error(reference, e))?;
        self.resolved(&img)
    }

    async fn pull(
        &self,
        reference: &str,
        progress: Option<ProgressFn>,
    ) -> Result<PullImageResponse, DaemonError> {
        let agent = self.agent()?;
        let _ = self.kernel()?;
        let root = self.root.clone();
        let reference = reference.to_string();
        let opts = flint_image::BuildOptions {
            agent: Some(agent),
            keep_tar: false,
            ..flint_image::BuildOptions::default()
        };
        let result = tokio::task::spawn_blocking(move || {
            let store = flint_image::Store::open(&root)
                .map_err(|e| DaemonError::internal(format!("cannot open image store: {e}")))?;
            let cb = progress.map(|p| {
                move |ev: flint_image::Progress| {
                    p(ImageProgress {
                        phase: ev.phase.to_string(),
                        layer_index: ev.layer_index,
                        layer_count: ev.layer_count,
                        layer_done: ev.layer_done,
                        layer_total: ev.layer_total,
                        overall_done: ev.overall_done,
                        overall_total: ev.overall_total,
                        message: ev.message,
                    });
                }
            });
            let cb_ref = cb
                .as_ref()
                .map(|c| c as &(dyn Fn(flint_image::Progress) + Send + Sync));
            let image = store
                .pull(&reference, &opts, cb_ref)
                .map_err(|e| OciImageStore::map_error(&reference, e))?;
            let info = {
                let mut labels = image.meta.config.labels.clone();
                labels.insert("requested".into(), image.meta.requested.clone());
                labels.insert("digest".into(), image.meta.digest.clone());
                labels.insert("arch".into(), image.meta.architecture.clone());
                ImageInfo {
                    reference: image.meta.reference.clone(),
                    id: short_id(&image.meta.digest),
                    size_bytes: image.meta.disk_bytes,
                    kernel: String::new(),
                    rootfs: image.disk.display().to_string(),
                    created_at_ms: (image.meta.created_at as i64) * 1000,
                    labels,
                }
            };
            Ok::<_, DaemonError>(info)
        })
        .await
        .map_err(|e| DaemonError::internal(format!("pull task failed: {e}")))??;
        Ok(PullImageResponse {
            image: result,
            pulled: true,
        })
    }

    async fn remove(&self, reference: &str) -> Result<(), DaemonError> {
        let store = self.open()?;
        store
            .remove(reference)
            .map_err(|e| Self::map_error(reference, e))
    }
}

// ---------------------------------------------------------------------------
// Local dev image (fake backend, tests)
// ---------------------------------------------------------------------------

pub struct LocalImageStore {
    reference: String,
    kernel: Option<PathBuf>,
    rootfs: Option<PathBuf>,
}

fn file_id(path: &Path) -> (u64, String) {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut z = size
        ^ mtime.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ path
            .to_string_lossy()
            .bytes()
            .fold(0u64, |a, b| a.wrapping_mul(131) ^ b as u64);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 31;
    (size, format!("{:012x}", z & 0xffff_ffff_ffff))
}

fn dev_env() -> BTreeMap<String, String> {
    [
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
        ("HOME".to_string(), "/root".to_string()),
        ("TERM".to_string(), "xterm-256color".to_string()),
    ]
    .into()
}

impl LocalImageStore {
    pub fn new(cfg: &Config) -> Self {
        Self {
            reference: cfg.image.clone(),
            kernel: cfg.kernel.clone(),
            rootfs: cfg.rootfs.clone(),
        }
    }

    fn matches(&self, reference: &str) -> bool {
        reference == self.reference
            || reference == "default"
            || reference == format!("{}:latest", self.reference)
    }

    fn info(&self) -> Option<ImageInfo> {
        let rootfs = self.rootfs.as_ref()?;
        let kernel = self.kernel.as_ref()?;
        let (size, id) = file_id(rootfs);
        Some(ImageInfo {
            reference: self.reference.clone(),
            id,
            size_bytes: size,
            kernel: kernel.display().to_string(),
            rootfs: rootfs.display().to_string(),
            created_at_ms: flint_api::now_ms(),
            labels: [("source".to_string(), "local-dev".to_string())].into(),
        })
    }
}

#[async_trait]
impl ImageStore for LocalImageStore {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn root(&self) -> String {
        self.rootfs
            .as_ref()
            .map(|p| p.parent().unwrap_or(p).display().to_string())
            .unwrap_or_default()
    }

    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError> {
        Ok(self.info().into_iter().collect())
    }

    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError> {
        if !self.matches(reference) {
            return Err(DaemonError::not_found(
                format!("image {reference:?} is not available"),
                format!(
                    "this daemon serves the local dev image {:?} only",
                    self.reference
                ),
            ));
        }
        let info = self.info().ok_or_else(|| {
            DaemonError::unavailable(
                "local dev image assets are missing",
                "put a kernel at ~/.flint/assets/vmlinux and a rootfs at ~/.flint/assets/alpine.ext4, or use the OCI image store",
            )
        })?;
        Ok(ResolvedImage {
            kernel: PathBuf::from(&info.kernel),
            disk: PathBuf::from(&info.rootfs),
            info,
            command: vec!["/bin/sh".into()],
            env: dev_env(),
            workdir: Some("/".into()),
            user: None,
        })
    }

    async fn pull(
        &self,
        reference: &str,
        _progress: Option<ProgressFn>,
    ) -> Result<PullImageResponse, DaemonError> {
        let resolved = self.resolve(reference).await?;
        Ok(PullImageResponse {
            image: resolved.info,
            pulled: false,
        })
    }

    async fn remove(&self, _reference: &str) -> Result<(), DaemonError> {
        Err(DaemonError::conflict(
            "the local dev image cannot be removed; it is served from config",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_assets() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let kernel = dir.path().join("vmlinux");
        let rootfs = dir.path().join("rootfs.ext4");
        std::fs::write(&kernel, b"kernel").unwrap();
        std::fs::write(&rootfs, vec![0u8; 4096]).unwrap();
        let mut cfg = Config::resolve(true, Some(dir.path().to_path_buf()));
        cfg.kernel = Some(kernel);
        cfg.rootfs = Some(rootfs);
        (dir, cfg)
    }

    #[tokio::test]
    async fn dev_store_resolves_local_aliases() {
        let (_d, cfg) = cfg_with_assets();
        let store = LocalImageStore::new(&cfg);
        for r in ["alpine", "alpine:latest", "default"] {
            let img = store.resolve(r).await.unwrap();
            assert_eq!(img.info.reference, "alpine");
            assert_eq!(img.command, vec!["/bin/sh"]);
            assert!(img.kernel.exists());
        }
        assert_eq!(store.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unknown_image_has_hint() {
        let (_d, cfg) = cfg_with_assets();
        let store = LocalImageStore::new(&cfg);
        let err = store.resolve("debian").await.unwrap_err();
        assert_eq!(err.status, axum::http::StatusCode::NOT_FOUND);
        assert!(err.body.hint.unwrap().contains("local dev image"));
    }

    #[test]
    fn short_digests() {
        assert_eq!(short_id("sha256:abcdef0123456789"), "abcdef012345");
        assert_eq!(short_id("abc"), "abc");
    }
}
