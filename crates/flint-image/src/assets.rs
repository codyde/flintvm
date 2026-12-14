//! Guest kernel assets.
//!
//! flint ships its own arm64 Linux kernel (see `images/kernel/`). The daemon
//! needs it on first run, so this module downloads a pinned asset by URL and
//! sha256 into `~/.flint/kernels/`, verifies it, and installs it atomically.
//!
//! Until release assets are published, `KERNEL_URL` is a placeholder. It can be
//! overridden with `FLINT_KERNEL_URL` (and `FLINT_KERNEL_SHA256`,
//! `FLINT_KERNEL_VERSION`, `FLINT_KERNEL_ASSET`), or a locally built kernel can
//! be installed with [`install_from_file`] / `flint-image kernel fetch --from`.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::registry::sha256_file;

pub const KERNEL_VERSION: &str = "6.18.67";
pub const KERNEL_ASSET: &str = "flint-kernel-6.18.67-arm64";
/// sha256 of the reference build (Ubuntu 24.04, clang 18.1.3) produced by
/// `images/kernel/build.sh`. A local rebuild with a different toolchain can
/// legitimately differ; the published asset must match this.
pub const KERNEL_SHA256: &str = "128a279a921cf965b9542b6ce9c84125687a837acc45b33163f9fd193dd9c073";
/// Placeholder until assets are published on a GitHub release.
pub const KERNEL_URL: &str = concat!(
    "https://github.com/flint-microvm/flint/releases/download/",
    "kernel-v6.18.67/flint-kernel-6.18.67-arm64"
);

/// A downloadable guest kernel image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelAsset {
    pub version: String,
    pub file_name: String,
    pub url: String,
    pub sha256: String,
}

impl Default for KernelAsset {
    fn default() -> Self {
        Self::pinned()
    }
}

impl KernelAsset {
    /// The kernel flint currently pins.
    pub fn pinned() -> Self {
        Self {
            version: KERNEL_VERSION.to_string(),
            file_name: KERNEL_ASSET.to_string(),
            url: KERNEL_URL.to_string(),
            sha256: KERNEL_SHA256.to_string(),
        }
    }

    /// Pinned asset with environment overrides applied. This is what the
    /// daemon should call so a release can be tested without a code change.
    pub fn from_env() -> Self {
        let mut asset = Self::pinned();
        if let Some(version) = std::env::var_os("FLINT_KERNEL_VERSION") {
            asset.version = version.to_string_lossy().into_owned();
            asset.file_name = format!("flint-kernel-{}-arm64", asset.version);
        }
        if let Some(name) = std::env::var_os("FLINT_KERNEL_ASSET") {
            asset.file_name = name.to_string_lossy().into_owned();
        }
        if let Some(url) = std::env::var_os("FLINT_KERNEL_URL") {
            asset.url = url.to_string_lossy().into_owned();
        }
        if let Some(sha) = std::env::var_os("FLINT_KERNEL_SHA256") {
            asset.sha256 = sha.to_string_lossy().trim().to_ascii_lowercase();
        }
        asset
    }

    fn validate(&self) -> Result<()> {
        if self.file_name.is_empty() || self.file_name.contains('/') {
            return Err(Error::Other(format!(
                "invalid kernel asset file name {:?}",
                self.file_name
            )));
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Other(format!(
                "kernel sha256 must be 64 hex characters, got {:?}",
                self.sha256
            )));
        }
        Ok(())
    }
}

/// `~/.flint/kernels`, or `$FLINT_KERNEL_DIR`.
pub fn default_kernel_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FLINT_KERNEL_DIR") {
        return PathBuf::from(dir);
    }
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(".flint").join("kernels"),
        None => PathBuf::from(".flint/kernels"),
    }
}

/// Where `asset` lives inside `dir`.
pub fn kernel_path(dir: &Path, asset: &KernelAsset) -> PathBuf {
    dir.join(&asset.file_name)
}

/// Return the cached kernel if it is present and matches the pinned digest.
pub fn cached_kernel(dir: &Path, asset: &KernelAsset) -> Result<Option<PathBuf>> {
    asset.validate()?;
    let path = kernel_path(dir, asset);
    if !path.is_file() {
        return Ok(None);
    }
    if sha256_file(&path)? == format!("sha256:{}", asset.sha256) {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

/// Ensure the pinned kernel is in `dir`, downloading it if needed.
pub fn fetch_kernel(
    asset: &KernelAsset,
    dir: &Path,
    progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> Result<PathBuf> {
    asset.validate()?;
    fs::create_dir_all(dir)?;
    if let Some(path) = cached_kernel(dir, asset)? {
        return Ok(path);
    }
    let dest = kernel_path(dir, asset);
    let part = part_path(&dest);

    if asset.url.starts_with("file://") {
        let src = PathBuf::from(asset.url.trim_start_matches("file://"));
        return install_from_file(asset, &src, dir);
    }
    if !asset.url.starts_with("http://") && !asset.url.starts_with("https://") {
        return Err(Error::Other(format!(
            "kernel URL {:?} is not http(s) or file://; use --from to install a local build",
            asset.url
        )));
    }

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_resolve(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .user_agent(concat!("flint-image/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();

    let mut resp = agent
        .get(&asset.url)
        .call()
        .map_err(|e| Error::Registry(format!("kernel download {}: {e}", asset.url)))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(Error::Registry(format!(
            "kernel download {} returned {status}",
            asset.url
        )));
    }
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let mut file = File::create(&part)?;
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut done = 0u64;
    let mut last = Instant::now() - Duration::from_secs(1);
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| Error::Registry(format!("kernel download read: {e}")))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        done += n as u64;
        if let Some(cb) = progress
            && last.elapsed() >= Duration::from_millis(100)
        {
            cb(done, total);
            last = Instant::now();
        }
    }
    file.flush()?;
    file.sync_all().ok();
    drop(file);
    if let Some(cb) = progress {
        cb(done, total);
    }

    let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
    let expected = format!("sha256:{}", asset.sha256);
    if actual != expected {
        let _ = fs::remove_file(&part);
        return Err(Error::Digest {
            what: format!("kernel {}", asset.file_name),
            expected,
            actual,
        });
    }
    fs::rename(&part, &dest)?;
    Ok(dest)
}

/// Install an already-built kernel from a local path after verifying its sha256.
pub fn install_from_file(asset: &KernelAsset, src: &Path, dir: &Path) -> Result<PathBuf> {
    asset.validate()?;
    fs::create_dir_all(dir)?;
    let dest = kernel_path(dir, asset);
    let actual = sha256_file(src)?;
    let expected = format!("sha256:{}", asset.sha256);
    if actual != expected {
        return Err(Error::Digest {
            what: format!("kernel {}", src.display()),
            expected,
            actual,
        });
    }
    if src == dest {
        return Ok(dest);
    }
    let part = part_path(&dest);
    fs::copy(src, &part)?;
    fs::rename(&part, &dest)?;
    Ok(dest)
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

/// Convenience for the daemon: ensure the pinned kernel is available.
pub fn ensure_default_kernel() -> Result<PathBuf> {
    fetch_kernel(&KernelAsset::from_env(), &default_kernel_dir(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn asset_for(bytes: &[u8], url: &str) -> KernelAsset {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        KernelAsset {
            version: "test".into(),
            file_name: "test-kernel".into(),
            url: url.into(),
            sha256: hex::encode(hasher.finalize()),
        }
    }

    #[test]
    fn pinned_asset_is_well_formed() {
        let asset = KernelAsset::pinned();
        assert_eq!(asset.version, "6.18.67");
        assert_eq!(asset.file_name, "flint-kernel-6.18.67-arm64");
        assert_eq!(asset.sha256.len(), 64);
        asset.validate().unwrap();
    }

    #[test]
    fn installs_local_kernel_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = vec![7u8; 4096];
        let src = tmp.path().join("built-Image");
        fs::write(&src, &bytes).unwrap();
        let asset = asset_for(&bytes, "file:///nonexistent");
        let installed = install_from_file(&asset, &src, &tmp.path().join("kernels")).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        assert!(
            cached_kernel(&tmp.path().join("kernels"), &asset)
                .unwrap()
                .is_some()
        );
        // Installing again is fine.
        install_from_file(&asset, &src, &tmp.path().join("kernels")).unwrap();
    }

    #[test]
    fn dotted_asset_names_do_not_collide_in_part_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bytes = b"dotted kernel".to_vec();
        let src = tmp.path().join("Image");
        fs::write(&src, &bytes).unwrap();
        let mut asset = asset_for(&bytes, "file:///nonexistent");
        asset.file_name = "flint-kernel-1.2.3-arm64".into();
        let dir = tmp.path().join("kernels");
        let installed = install_from_file(&asset, &src, &dir).unwrap();
        assert_eq!(installed.file_name().unwrap(), "flint-kernel-1.2.3-arm64");
        assert!(!dir.join("flint-kernel-1.2.part").exists());
    }

    #[test]
    fn rejects_wrong_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("built-Image");
        fs::write(&src, b"not the kernel").unwrap();
        let mut asset = asset_for(b"other", "file:///nonexistent");
        asset.sha256 = "0".repeat(64);
        let err = install_from_file(&asset, &src, &tmp.path().join("kernels")).unwrap_err();
        assert!(matches!(err, Error::Digest { .. }), "{err}");
    }

    #[test]
    fn fetches_over_http_and_verifies() {
        let body = b"kernel bytes over http".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = body.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let url = format!("http://{addr}/kernel");
        let asset = asset_for(&body, &url);
        let path = fetch_kernel(&asset, &tmp.path().join("kernels"), None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
        server.join().unwrap();
    }
}
