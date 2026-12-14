//! Image resolution. The real implementation will wrap the `flint-image` library
//! (pull/resolve/list, ext4 + metadata); for now a dev store serves one local
//! kernel + rootfs pair from config so every other layer can be exercised.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use flint_api::{ImageInfo, PullImageResponse};

use crate::config::Config;
use crate::error::DaemonError;

#[derive(Debug)]
pub struct ResolvedImage {
    pub info: ImageInfo,
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
}

#[async_trait]
pub trait ImageStore: Send + Sync {
    /// Short backend name for `/v1/info` capabilities.
    fn kind(&self) -> &'static str;
    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError>;
    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError>;
    async fn pull(&self, reference: &str) -> Result<PullImageResponse, DaemonError>;
    async fn remove(&self, reference: &str) -> Result<(), DaemonError>;
}

pub struct LocalImageStore {
    reference: String,
    kernel: Option<PathBuf>,
    rootfs: Option<PathBuf>,
    images: Mutex<BTreeMap<String, ImageInfo>>,
}

fn file_id(path: &std::path::Path) -> (u64, String) {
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
        ^ path.to_string_lossy().bytes().fold(0u64, |a, b| a.wrapping_mul(131) ^ b as u64);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 31;
    (size, format!("{:012x}", z & 0xffff_ffff_ffff))
}

impl LocalImageStore {
    pub fn new(cfg: &Config) -> Self {
        let mut images = BTreeMap::new();
        if let (Some(rootfs), Some(kernel)) = (&cfg.rootfs, &cfg.kernel) {
            let (size, id) = file_id(rootfs);
            images.insert(
                cfg.image.clone(),
                ImageInfo {
                    reference: cfg.image.clone(),
                    id,
                    size_bytes: size,
                    kernel: kernel.display().to_string(),
                    rootfs: rootfs.display().to_string(),
                    created_at_ms: flint_api::now_ms(),
                    labels: [("source".to_string(), "local".to_string())].into(),
                },
            );
        }
        Self {
            reference: cfg.image.clone(),
            kernel: cfg.kernel.clone(),
            rootfs: cfg.rootfs.clone(),
            images: Mutex::new(images),
        }
    }

    fn matches(&self, reference: &str) -> bool {
        reference == self.reference
            || reference == "default"
            || reference == format!("{}:latest", self.reference)
    }

    fn missing_asset(name: &str, path: Option<&PathBuf>) -> DaemonError {
        let shown = path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("<unset {name}>"));
        DaemonError::unavailable(
            format!("no {name} available for the local image (looked for {shown})"),
            format!(
                "put a kernel at ~/.flint/assets/vmlinux and a rootfs at ~/.flint/assets/alpine.ext4, or set FLINT_KERNEL and FLINT_ROOTFS"
            ),
        )
    }
}

#[async_trait]
impl ImageStore for LocalImageStore {
    fn kind(&self) -> &'static str {
        "local"
    }

    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError> {
        Ok(self.images.lock().unwrap().values().cloned().collect())
    }

    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError> {
        if !self.matches(reference) {
            return Err(DaemonError::not_found(
                format!("image {reference:?} is not available (this build serves the local image {:?} only)", self.reference),
                "the OCI image store comes with flint-image; for now use `alpine` or point FLINT_KERNEL/FLINT_ROOTFS at a kernel and ext4 rootfs",
            ));
        }
        let kernel = self
            .kernel
            .clone()
            .filter(|p| p.exists())
            .ok_or_else(|| Self::missing_asset("kernel", self.kernel.as_ref()))?;
        let rootfs = self
            .rootfs
            .clone()
            .filter(|p| p.exists())
            .ok_or_else(|| Self::missing_asset("rootfs", self.rootfs.as_ref()))?;
        let (size, id) = file_id(&rootfs);
        let info = ImageInfo {
            reference: self.reference.clone(),
            id,
            size_bytes: size,
            kernel: kernel.display().to_string(),
            rootfs: rootfs.display().to_string(),
            created_at_ms: flint_api::now_ms(),
            labels: [("source".to_string(), "local".to_string())].into(),
        };
        self.images
            .lock()
            .unwrap()
            .insert(self.reference.clone(), info.clone());
        Ok(ResolvedImage { info, kernel, rootfs })
    }

    async fn pull(&self, reference: &str) -> Result<PullImageResponse, DaemonError> {
        let resolved = self.resolve(reference).await?;
        Ok(PullImageResponse { image: resolved.info, pulled: false })
    }

    async fn remove(&self, reference: &str) -> Result<(), DaemonError> {
        if self.matches(reference) {
            return Err(DaemonError::conflict(
                "the local dev image cannot be removed; it is served from config",
            ));
        }
        self.images.lock().unwrap().remove(reference);
        Ok(())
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
    async fn resolves_local_aliases() {
        let (_d, cfg) = cfg_with_assets();
        let store = LocalImageStore::new(&cfg);
        for r in ["alpine", "alpine:latest", "default"] {
            let img = store.resolve(r).await.unwrap();
            assert_eq!(img.info.reference, "alpine");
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
        assert!(err.body.hint.unwrap().contains("flint-image"));
    }
}
