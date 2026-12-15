//! Image resolution for VMs.
//!
//! Production builds wrap [`flint_image::Store`]: OCI pull/resolve/list, a
//! read-only base disk per image and per-VM APFS clones. The fake backend keeps a
//! single local kernel/rootfs pair so daemon tests stay hermetic and offline.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use flint_api::{ImageConfigInfo, ImageInfo, ImageProgress, PullImageResponse};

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
    /// The OCI entrypoint and cmd separately, for `flintvm build` inheritance.
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    /// OCI `StopSignal` (used to stop the supervised main service).
    pub stop_signal: Option<String>,
    /// OCI `ExposedPorts` (informational; `flintvm run -d` hints `--publish`).
    pub exposed_ports: Vec<String>,
}

pub type ProgressFn = Arc<dyn Fn(ImageProgress) + Send + Sync>;

#[async_trait]
pub trait ImageStore: Send + Sync {
    /// Short backend name for `/v1/info` capabilities.
    fn kind(&self) -> &'static str;
    /// Register a prebuilt ext4 disk under `name`.
    async fn import(
        &self,
        name: &str,
        path: &std::path::Path,
        labels: BTreeMap<String, String>,
    ) -> Result<ImageInfo, DaemonError>;
    /// Root directory that holds image data (for `flintvm info` / doctor).
    fn root(&self) -> String;
    async fn list(&self) -> Result<Vec<ImageInfo>, DaemonError>;
    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError>;
    async fn pull(
        &self,
        reference: &str,
        progress: Option<ProgressFn>,
    ) -> Result<PullImageResponse, DaemonError>;
    async fn remove(&self, reference: &str) -> Result<(), DaemonError>;

    /// Import a disk with optional image defaults. The default implementation
    /// preserves the old import behaviour for stores that do not carry config.
    async fn import_with_config(
        &self,
        name: &str,
        path: &std::path::Path,
        labels: BTreeMap<String, String>,
        _config: Option<ImageConfigInfo>,
    ) -> Result<ImageInfo, DaemonError> {
        self.import(name, path, labels).await
    }

    /// Ensure an OCI base image's ext4 base has at least `min_bytes` for a
    /// build VM. Stores that cannot resize (imported/local) may no-op or error.
    async fn ensure_disk_size(&self, _reference: &str, _min_bytes: u64) -> Result<(), DaemonError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OCI images (production)
// ---------------------------------------------------------------------------

pub struct OciImageStore {
    root: PathBuf,
    cfg_kernel: Option<PathBuf>,
    agent: Option<PathBuf>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ImportedMeta {
    name: String,
    digest: String,
    size_bytes: u64,
    created_at_ms: i64,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    config: ImageConfigInfo,
}

/// Validate a name usable with `flintvm run NAME`.
pub fn validate_import_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 63 {
        return Err("image name must be 1-63 characters".into());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err("image name must start with a lowercase letter or digit".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    {
        return Err("image name may contain lowercase letters, digits, '.', '_' or '-'".into());
    }
    Ok(())
}

/// Check the ext4 superblock magic (0xEF53 at 1024 + 0x38) and a sane size.
pub fn validate_ext4(path: &std::path::Path) -> Result<u64, String> {
    use std::io::Read;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let size = meta.len();
    if size < 1024 * 1024 {
        return Err(format!(
            "{} is only {} bytes; an ext4 disk should be at least 1 MiB",
            path.display(),
            size
        ));
    }
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut head = vec![0u8; 2048];
    f.read_exact(&mut head)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let magic = u16::from_le_bytes([head[1024 + 0x38], head[1024 + 0x39]]);
    if magic != 0xEF53 {
        return Err(format!(
            "{} does not look like an ext4 filesystem (superblock magic {magic:#06x})",
            path.display()
        ));
    }
    Ok(size)
}

pub(crate) fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::Digest as _;
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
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
                "set FLINTVM_KERNEL or `flintvm daemon config set kernel /path/to/vmlinux`; `flintvm doctor` checks it",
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
                format!("could not prepare the flintvm kernel: {e}"),
                "set FLINTVM_KERNEL to an arm64 Linux Image, or make the kernel release reachable",
            )
        })
    }

    fn agent(&self) -> Result<PathBuf, DaemonError> {
        match &self.agent {
            Some(a) if a.is_file() => Ok(a.clone()),
            _ => Err(DaemonError::unavailable(
                "flint-agent is not built, so images cannot be prepared",
                "run `crates/flint-agent/scripts/build-agent.sh` and set FLINTVM_AGENT to dist/flint-agent-aarch64 (or copy it to ~/.flintvm/assets/flint-agent)",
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
                format!("run `flintvm pull {reference}` first"),
            ),
            flint_image::Error::NoArm64(msg) => DaemonError::unavailable(
                format!("no linux/arm64 image available: {msg}"),
                "flintvm only runs arm64 images; pick a multi-arch or arm64 tag",
            ),
            flint_image::Error::Reference { input, reason } => {
                DaemonError::bad_request(format!("invalid image reference {input:?}: {reason}"))
            }
            other => DaemonError::internal(format!("image error: {other}")),
        }
    }

    fn imported_dir(&self, name: &str) -> PathBuf {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.root.join("imported").join(safe)
    }

    fn imported_meta(&self, name: &str) -> Option<(ImportedMeta, PathBuf)> {
        let dir = self.imported_dir(name);
        let meta: ImportedMeta =
            serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()?;
        let disk = dir.join("disk.img");
        disk.is_file().then_some((meta, disk))
    }

    fn imported_info(&self, meta: &ImportedMeta, disk: &Path) -> ImageInfo {
        ImageInfo {
            reference: meta.name.clone(),
            id: short_id(&meta.digest),
            size_bytes: meta.size_bytes,
            kernel: self
                .cfg_kernel
                .as_ref()
                .map(|k| k.display().to_string())
                .unwrap_or_default(),
            rootfs: disk.display().to_string(),
            created_at_ms: meta.created_at_ms,
            labels: meta.labels.clone(),
            kind: "imported".into(),
        }
    }

    async fn ensure_current(&self, reference: &str) -> Result<(), DaemonError> {
        let store = self.open()?;
        let meta = store
            .load_meta(reference)
            .map_err(|e| Self::map_error(reference, e))?;
        if meta.schema >= flint_image::SCHEMA_VERSION {
            return Ok(());
        }
        tracing::info!(
            image = reference,
            schema = meta.schema,
            "image built by an older flintvm; rebuilding from cached layers"
        );
        let agent = self.agent()?;
        let opts = flint_image::BuildOptions {
            agent: Some(agent),
            keep_tar: false,
            ..flint_image::BuildOptions::default()
        };
        let root = self.root.clone();
        let reference = reference.to_string();
        tokio::task::spawn_blocking(move || {
            let store = flint_image::Store::open(&root)
                .map_err(|e| DaemonError::internal(format!("cannot open image store: {e}")))?;
            store
                .rebuild(&reference, &opts, None)
                .map_err(|e| OciImageStore::map_error(&reference, e))?;
            Ok::<(), DaemonError>(())
        })
        .await
        .map_err(|e| DaemonError::internal(format!("image rebuild task: {e}")))??;
        Ok(())
    }

    fn api_image(&self, img: &flint_image::Image) -> Result<ImageInfo, DaemonError> {
        let mut labels = img.meta.config.labels.clone();
        labels.insert("requested".into(), img.meta.requested.clone());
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
            kind: "oci".into(),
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
            entrypoint: meta.config.entrypoint.clone().unwrap_or_default(),
            cmd: meta.config.cmd.clone().unwrap_or_default(),
            env,
            workdir: meta.config.working_dir.clone(),
            user: meta.config.user.clone(),
            stop_signal: meta.config.stop_signal.clone(),
            exposed_ports: meta.config.exposed_ports.clone(),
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
        let mut out: Vec<ImageInfo> = store
            .list()
            .map_err(|e| Self::map_error("images", e))?
            .iter()
            .filter_map(|i| self.api_image(i).ok())
            .collect();
        if let Ok(entries) = std::fs::read_dir(self.root.join("imported")) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some((meta, disk)) = self.imported_meta(name)
                {
                    out.push(self.imported_info(&meta, &disk));
                }
            }
        }
        out.sort_by(|a, b| a.reference.cmp(&b.reference));
        Ok(out)
    }

    async fn resolve(&self, reference: &str) -> Result<ResolvedImage, DaemonError> {
        if let Some((meta, disk)) = self.imported_meta(reference) {
            let kernel = self.kernel()?;
            let info = self.imported_info(&meta, &disk);
            let mut env = dev_env();
            for entry in &meta.config.env {
                if let Some((k, v)) = entry.split_once('=') {
                    env.insert(k.to_string(), v.to_string());
                }
            }
            let mut command = meta.config.entrypoint.clone();
            command.extend(meta.config.cmd.clone());
            return Ok(ResolvedImage {
                info,
                kernel,
                disk,
                command,
                entrypoint: meta.config.entrypoint.clone(),
                cmd: meta.config.cmd.clone(),
                env,
                workdir: meta.config.working_dir.clone().or(Some("/".into())),
                user: meta.config.user.clone(),
                stop_signal: meta.config.stop_signal.clone(),
                exposed_ports: meta.config.exposed_ports.clone(),
            });
        }
        self.ensure_current(reference).await?;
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
                labels.insert("arch".into(), image.meta.architecture.clone());
                ImageInfo {
                    reference: image.meta.reference.clone(),
                    id: short_id(&image.meta.digest),
                    size_bytes: image.meta.disk_bytes,
                    kernel: String::new(),
                    rootfs: image.disk.display().to_string(),
                    created_at_ms: (image.meta.created_at as i64) * 1000,
                    labels,
                    kind: "oci".into(),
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

    async fn import(
        &self,
        name: &str,
        path: &std::path::Path,
        labels: BTreeMap<String, String>,
    ) -> Result<ImageInfo, DaemonError> {
        self.import_with_config(name, path, labels, None).await
    }

    async fn import_with_config(
        &self,
        name: &str,
        path: &std::path::Path,
        labels: BTreeMap<String, String>,
        config: Option<ImageConfigInfo>,
    ) -> Result<ImageInfo, DaemonError> {
        validate_import_name(name).map_err(DaemonError::bad_request)?;
        let size = validate_ext4(path).map_err(DaemonError::bad_request)?;
        let digest = sha256_file(path)
            .map_err(|e| DaemonError::internal(format!("cannot hash {}: {e}", path.display())))?;
        let dir = self.imported_dir(name);
        // Replacing an image: remove the old directory after a successful clone
        // would be ideal, but clone into a temp name first so a failed import
        // does not destroy the previous image.
        let old = self
            .root
            .join("imported")
            .join(format!(".old-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&old);
        if dir.is_dir() {
            std::fs::rename(&dir, &old)?;
        }
        let result = (|| -> Result<ImageInfo, DaemonError> {
            std::fs::create_dir_all(&dir)?;
            let disk = dir.join("disk.img");
            crate::fsutil::clone_file(path, &disk).map_err(|e| {
                DaemonError::internal(format!("cannot import {}: {e}", path.display()))
            })?;
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o444));
            let meta = ImportedMeta {
                name: name.to_string(),
                digest,
                size_bytes: size,
                created_at_ms: flint_api::now_ms(),
                labels,
                config: config.unwrap_or_default(),
            };
            let json = serde_json::to_vec_pretty(&meta).map_err(std::io::Error::other)?;
            std::fs::write(dir.join("meta.json"), json)?;
            Ok(self.imported_info(&meta, &disk))
        })();
        match result {
            Ok(info) => {
                let _ = std::fs::remove_dir_all(&old);
                Ok(info)
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                if old.is_dir() {
                    let _ = std::fs::rename(&old, &dir);
                }
                Err(e)
            }
        }
    }

    async fn ensure_disk_size(&self, reference: &str, min_bytes: u64) -> Result<(), DaemonError> {
        if let Some((meta, _)) = self.imported_meta(reference) {
            if meta.size_bytes >= min_bytes {
                return Ok(());
            }
            return Err(DaemonError::bad_request(format!(
                "base image {reference:?} is imported with a {} MiB disk; build needs {} MiB",
                meta.size_bytes / (1024 * 1024),
                min_bytes / (1024 * 1024)
            ))
            .with_hint("build FROM an OCI image so flintvm can grow the sparse disk"));
        }
        let store = self.open()?;
        let meta = store
            .load_meta(reference)
            .map_err(|e| Self::map_error(reference, e))?;
        if meta.disk_bytes >= min_bytes {
            return Ok(());
        }
        let agent = self.agent()?;
        let root = self.root.clone();
        let reference = reference.to_string();
        tokio::task::spawn_blocking(move || {
            let store = flint_image::Store::open(&root)
                .map_err(|e| DaemonError::internal(format!("cannot open image store: {e}")))?;
            let opts = flint_image::BuildOptions {
                agent: Some(agent),
                disk_size: Some(min_bytes),
                keep_tar: false,
                ..flint_image::BuildOptions::default()
            };
            store
                .rebuild(&reference, &opts, None)
                .map_err(|e| OciImageStore::map_error(&reference, e))?;
            Ok::<(), DaemonError>(())
        })
        .await
        .map_err(|e| DaemonError::internal(format!("image resize task: {e}")))??;
        Ok(())
    }

    async fn remove(&self, reference: &str) -> Result<(), DaemonError> {
        let imported = self.imported_dir(reference);
        if imported.is_dir() {
            std::fs::remove_dir_all(&imported)?;
            return Ok(());
        }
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
            kind: "local".into(),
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
                "put a kernel at ~/.flintvm/assets/vmlinux and a rootfs at ~/.flintvm/assets/alpine.ext4, or use the OCI image store",
            )
        })?;
        Ok(ResolvedImage {
            kernel: PathBuf::from(&info.kernel),
            disk: PathBuf::from(&info.rootfs),
            info,
            command: vec!["/bin/sh".into()],
            entrypoint: Vec::new(),
            cmd: vec!["/bin/sh".into()],
            env: dev_env(),
            workdir: Some("/".into()),
            user: None,
            stop_signal: None,
            exposed_ports: Vec::new(),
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

    async fn import(
        &self,
        _name: &str,
        _path: &std::path::Path,
        _labels: BTreeMap<String, String>,
    ) -> Result<ImageInfo, DaemonError> {
        Err(DaemonError::unavailable(
            "the dev image store cannot import disks",
            "use the OCI image store (do not set FLINTVM_FAKE_VMM) for imports",
        ))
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
    fn import_validation() {
        assert!(validate_import_name("my-image_1.0").is_ok());
        assert!(validate_import_name("Bad Name").is_err());
        assert!(validate_import_name("-lead").is_err());

        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("disk.ext4");
        let mut bytes = vec![0u8; 2 * 1024 * 1024];
        bytes[1024 + 0x38] = 0x53;
        bytes[1024 + 0x39] = 0xEF;
        std::fs::write(&good, &bytes).unwrap();
        assert_eq!(validate_ext4(&good).unwrap(), bytes.len() as u64);

        let bad = dir.path().join("bad.ext4");
        std::fs::write(&bad, vec![0u8; 2 * 1024 * 1024]).unwrap();
        assert!(validate_ext4(&bad).is_err());
    }

    #[test]
    fn short_digests() {
        assert_eq!(short_id("sha256:abcdef0123456789"), "abcdef012345");
        assert_eq!(short_id("abc"), "abc");
    }
}
