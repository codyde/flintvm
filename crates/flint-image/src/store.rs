//! Image store: resolve, pull, flatten, build, list and remove.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ImageConfig, OciImageConfig};
use crate::error::{Error, Result};
use crate::ext4::{self, ToolPaths};
use crate::flatten::{DataSource, FsTree, MetaEntry, MetaKind, materialize_layer, scan_layer};
use crate::manifest::{
    AgentInfo, Descriptor, ImageIndex, ImageManifest, ImageMeta, LayerInfo, ResolvedImage,
    SCHEMA_VERSION, Timings,
};
use crate::progress::{Phase, Progress, ProgressSink};
use crate::reference::Reference;
use crate::registry::{RegistryClient, sha256_file};

/// Default content-addressed store: `~/.flint/images`.
pub fn default_store_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FLINT_IMAGE_STORE") {
        return PathBuf::from(dir);
    }
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(".flint").join("images"),
        None => PathBuf::from(".flint/images"),
    }
}

#[derive(Clone, Debug)]
pub struct BuildOptions {
    /// Agent binary injected at `/sbin/flint-agent`. When `None`, $FLINT_AGENT
    /// or `~/.flint/assets/flint-agent` is used.
    pub agent: Option<PathBuf>,
    /// Destination path inside the image.
    pub agent_dest: PathBuf,
    /// Explicit disk size in bytes; otherwise the default/headroom rules apply.
    pub disk_size: Option<u64>,
    /// Minimum headroom over the image content (default 256 MiB).
    pub headroom: u64,
    /// Default sparse disk size when the content fits (default 2 GiB).
    pub default_disk_size: u64,
    /// Keep the flattened tar next to the ext4 image.
    pub keep_tar: bool,
    /// Parallel layer downloads.
    pub layer_threads: usize,
    /// How long a cached tag resolution stays valid (default 10 minutes;
    /// `FLINT_MANIFEST_TTL_SECS` overrides). 0 disables the cache.
    pub manifest_ttl_secs: u64,
    /// Ignore cached resolutions and contact the registry.
    pub refresh: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            agent: None,
            agent_dest: PathBuf::from("/sbin/flint-agent"),
            disk_size: None,
            headroom: 256 * 1024 * 1024,
            default_disk_size: 2 * 1024 * 1024 * 1024,
            keep_tar: true,
            layer_threads: 4,
            manifest_ttl_secs: default_manifest_ttl_secs(),
            refresh: false,
        }
    }
}

/// Default tag-resolution cache lifetime: 10 minutes, or
/// `$FLINT_MANIFEST_TTL_SECS`. 0 disables caching.
pub fn default_manifest_ttl_secs() -> u64 {
    std::env::var("FLINT_MANIFEST_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600)
}

/// The image `flint-image pull` uses when no reference is given. It is the
/// smallest common base and makes `flint run alpine` fast on the second run.
pub const DEFAULT_IMAGE: &str = "alpine";

/// A built image: metadata plus the base disk and flattened tar paths.
#[derive(Clone, Debug)]
pub struct Image {
    pub meta: ImageMeta,
    pub dir: PathBuf,
    pub disk: PathBuf,
    pub tar: Option<PathBuf>,
}

impl Image {
    /// Clone the immutable base disk to a writable per-VM disk.
    pub fn clone_to(&self, dst: &Path) -> Result<()> {
        ext4::clone_disk(&self.disk, dst)
    }

    pub fn command(&self) -> Vec<String> {
        self.meta.config.command()
    }
}

#[derive(Serialize, Deserialize)]
struct CachedResolve {
    cached_at: u64,
    resolved: ResolvedImage,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PruneStats {
    pub removed_blobs: usize,
    pub removed_bytes: u64,
    pub kept_blobs: usize,
    pub kept_bytes: u64,
}

pub struct Store {
    root: PathBuf,
    client: RegistryClient,
}

impl Store {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blobs/sha256"))?;
        fs::create_dir_all(root.join("images"))?;
        fs::create_dir_all(root.join("manifests"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self {
            root,
            client: RegistryClient::new()?,
        })
    }

    pub fn open_default() -> Result<Self> {
        Self::open(default_store_dir())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn image_dir(&self, reference: &str) -> Result<PathBuf> {
        let reference = Reference::parse(reference)?;
        Ok(self.root.join("images").join(reference.cache_key()))
    }

    /// Resolve a reference to its arm64 manifest, config and layer list.
    pub fn resolve(&self, reference: &str) -> Result<ResolvedImage> {
        self.resolve_with(reference, default_manifest_ttl_secs(), false)
    }

    /// Resolve with an explicit cache lifetime and refresh flag.
    ///
    /// Tags are mutable, so resolutions are cached for `ttl_secs` (default 10
    /// minutes). Digest references and tags use the same policy; `refresh`
    /// bypasses the cache and overwrites it. `ttl_secs == 0` disables the cache.
    pub fn resolve_with(
        &self,
        reference: &str,
        ttl_secs: u64,
        refresh: bool,
    ) -> Result<ResolvedImage> {
        let reference = Reference::parse(reference)?;
        let cache_path = self.resolve_cache_path(&reference);
        if !refresh && let Some(resolved) = read_resolve_cache(&cache_path, ttl_secs) {
            return Ok(resolved);
        }
        let (manifest, manifest_digest) =
            self.fetch_platform_manifest(&reference, reference.manifest_ref(), 0)?;
        let config_bytes = self.client.fetch_blob_bytes(&reference, &manifest.config)?;
        let oci: OciImageConfig = serde_json::from_slice(&config_bytes).map_err(|e| {
            Error::Registry(format!(
                "malformed image config {}: {e}",
                manifest.config.digest
            ))
        })?;
        let resolved = ResolvedImage::from_parts(
            reference.canonical(),
            manifest_digest,
            manifest.config.digest.clone(),
            manifest,
            oci,
        )?;
        if ttl_secs > 0 {
            let _ = write_resolve_cache(&cache_path, &resolved);
        }
        Ok(resolved)
    }

    fn resolve_cache_path(&self, reference: &Reference) -> PathBuf {
        self.root
            .join("manifests")
            .join(format!("{}.json", reference.cache_key()))
    }

    fn fetch_platform_manifest(
        &self,
        reference: &Reference,
        tag_or_digest: &str,
        depth: usize,
    ) -> Result<(ImageManifest, String)> {
        if depth > 2 {
            return Err(Error::Registry(format!(
                "manifest index nesting too deep for {}",
                reference.canonical()
            )));
        }
        let (bytes, media_type, digest) = self.client.fetch_manifest(reference, tag_or_digest)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            Error::Registry(format!(
                "manifest {} is not JSON: {e}",
                reference.canonical()
            ))
        })?;
        let is_index = value.get("manifests").is_some()
            || media_type.contains("image.index")
            || media_type.contains("manifest.list");
        if is_index {
            let index: ImageIndex = serde_json::from_value(value)
                .map_err(|e| Error::Registry(format!("malformed manifest index: {e}")))?;
            let descriptor = select_arm64(&index.manifests, reference)?;
            return self.fetch_platform_manifest(reference, &descriptor.digest, depth + 1);
        }
        let manifest: ImageManifest = serde_json::from_value(value)
            .map_err(|e| Error::Registry(format!("malformed image manifest: {e}")))?;
        if manifest.layers.is_empty() {
            return Err(Error::Registry(format!(
                "manifest {} has no layers",
                reference.canonical()
            )));
        }
        Ok((manifest, digest))
    }

    /// Full pipeline: resolve, download layers, flatten, inject, build ext4.
    pub fn pull(
        &self,
        reference: &str,
        opts: &BuildOptions,
        progress: Option<&(dyn Fn(Progress) + Send + Sync)>,
    ) -> Result<Image> {
        let sink = ProgressSink::new(progress);
        let started = Instant::now();
        let mut timings = Timings::default();
        sink.emit(Progress {
            phase: Phase::Resolving,
            layer_index: 0,
            layer_count: 0,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: 0,
            overall_total: 0,
            message: Some(format!("resolving {reference}")),
        });
        let resolve_start = Instant::now();
        let resolved = self.resolve_with(reference, opts.manifest_ttl_secs, opts.refresh)?;
        timings.resolve_ms = resolve_start.elapsed().as_millis() as u64;
        sink.emit(Progress {
            phase: Phase::Resolving,
            layer_index: 0,
            layer_count: resolved.layers.len(),
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: 0,
            overall_total: resolved.total_layer_bytes(),
            message: Some(format!(
                "{} {} ({} layers, {})",
                resolved.reference,
                resolved.manifest_digest,
                resolved.layers.len(),
                human_bytes(resolved.total_layer_bytes())
            )),
        });

        let download_start = Instant::now();
        self.ensure_layers(&resolved, opts, &sink)?;
        timings.download_ms = download_start.elapsed().as_millis() as u64;

        self.assemble(&resolved, reference, opts, &sink, &mut timings, started)
    }

    /// Rebuild the disk from already-downloaded layers (no registry contact
    /// unless a layer blob is missing).
    pub fn rebuild(
        &self,
        reference: &str,
        opts: &BuildOptions,
        progress: Option<&(dyn Fn(Progress) + Send + Sync)>,
    ) -> Result<Image> {
        let sink = ProgressSink::new(progress);
        let started = Instant::now();
        let mut timings = Timings::default();
        let meta = self.load_meta(reference)?;
        let resolved = ResolvedImage {
            reference: meta.reference.clone(),
            manifest_digest: meta.digest.clone(),
            config_digest: meta.config_digest.clone(),
            layers: meta
                .layers
                .iter()
                .map(|layer| Descriptor {
                    media_type: layer.media_type.clone(),
                    digest: layer.digest.clone(),
                    size: layer.size,
                    platform: None,
                    annotations: None,
                    urls: None,
                })
                .collect(),
            config: meta.config.clone(),
            architecture: meta.architecture.clone(),
            os: meta.os.clone(),
            variant: meta.variant.clone(),
        };
        let download_start = Instant::now();
        self.ensure_layers(&resolved, opts, &sink)?;
        timings.download_ms = download_start.elapsed().as_millis() as u64;
        let image = self.assemble(&resolved, reference, opts, &sink, &mut timings, started)?;
        Ok(image)
    }

    fn ensure_layers(
        &self,
        resolved: &ResolvedImage,
        opts: &BuildOptions,
        sink: &ProgressSink<'_>,
    ) -> Result<()> {
        let reference = Reference::parse(&resolved.reference)?;
        let blob_dir = self.root.join("blobs/sha256");
        fs::create_dir_all(&blob_dir)?;

        let count = resolved.layers.len();
        let total = resolved.total_layer_bytes();
        let done: std::sync::Arc<Vec<AtomicU64>> =
            std::sync::Arc::new((0..count).map(|_| AtomicU64::new(0)).collect());
        let mut todo = Vec::new();
        for (index, layer) in resolved.layers.iter().enumerate() {
            let path = blob_path(&blob_dir, &layer.digest)?;
            if blob_ready(&path, layer.size) {
                done[index].store(layer.size, Ordering::SeqCst);
            } else {
                todo.push(index);
            }
        }

        let overall =
            |done: &[AtomicU64]| -> u64 { done.iter().map(|d| d.load(Ordering::SeqCst)).sum() };
        sink.emit(Progress {
            phase: Phase::Downloading,
            layer_index: 0,
            layer_count: count,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: overall(&done),
            overall_total: total,
            message: Some(if todo.is_empty() {
                "all layers cached".to_string()
            } else {
                format!("{} of {count} layers need download", todo.len())
            }),
        });

        if !todo.is_empty() {
            let threads = opts.layer_threads.clamp(1, 8).min(todo.len());
            let next = AtomicUsize::new(0);
            let errors: Mutex<Option<(usize, Error)>> = Mutex::new(None);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    let done = std::sync::Arc::clone(&done);
                    let todo = &todo;
                    let next = &next;
                    let errors = &errors;
                    let client = &self.client;
                    let reference = &reference;
                    let blob_dir = &blob_dir;
                    scope.spawn(move || {
                        loop {
                            if errors.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                                break;
                            }
                            let slot = next.fetch_add(1, Ordering::SeqCst);
                            if slot >= todo.len() {
                                break;
                            }
                            let index = todo[slot];
                            let layer = &resolved.layers[index];
                            let path = match blob_path(blob_dir, &layer.digest) {
                                Ok(p) => p,
                                Err(e) => {
                                    *errors.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((index, e));
                                    break;
                                }
                            };
                            let short = short_digest(&layer.digest);
                            sink.emit(Progress {
                                phase: Phase::Downloading,
                                layer_index: index,
                                layer_count: count,
                                layer_digest: Some(short.clone()),
                                layer_done: 0,
                                layer_total: layer.size,
                                overall_done: overall(&done),
                                overall_total: total,
                                message: Some(format!(
                                    "layer {}/{} {short} ({} bytes)",
                                    index + 1,
                                    count,
                                    layer.size
                                )),
                            });
                            let mut last_emit = Instant::now() - Duration::from_secs(1);
                            let mut on_bytes = |bytes: u64| {
                                done[index].store(bytes, Ordering::SeqCst);
                                if last_emit.elapsed() >= Duration::from_millis(100) {
                                    last_emit = Instant::now();
                                    sink.emit(Progress {
                                        phase: Phase::Downloading,
                                        layer_index: index,
                                        layer_count: count,
                                        layer_digest: Some(short.clone()),
                                        layer_done: bytes,
                                        layer_total: layer.size,
                                        overall_done: overall(&done),
                                        overall_total: total,
                                        message: None,
                                    });
                                }
                            };
                            match client.download_blob(reference, layer, &path, &mut on_bytes) {
                                Ok(()) => {
                                    if let Err(e) = mark_blob_ready(&path) {
                                        *errors.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some((index, e));
                                        break;
                                    }
                                    done[index].store(layer.size, Ordering::SeqCst);
                                    sink.emit(Progress {
                                        phase: Phase::Verifying,
                                        layer_index: index,
                                        layer_count: count,
                                        layer_digest: Some(short.clone()),
                                        layer_done: layer.size,
                                        layer_total: layer.size,
                                        overall_done: overall(&done),
                                        overall_total: total,
                                        message: Some(format!("verified {short}")),
                                    });
                                }
                                Err(e) => {
                                    *errors.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((index, e));
                                    break;
                                }
                            }
                        }
                    });
                }
            });
            if let Some((_, error)) = errors.into_inner().unwrap_or_else(|e| e.into_inner()) {
                return Err(error);
            }
        }

        for (index, layer) in resolved.layers.iter().enumerate() {
            done[index].store(layer.size, Ordering::SeqCst);
        }
        sink.emit(Progress {
            phase: Phase::Verifying,
            layer_index: count.saturating_sub(1),
            layer_count: count,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: total,
            overall_total: total,
            message: Some(if count == 1 {
                "1 layer verified".to_string()
            } else {
                format!("{count} layers verified")
            }),
        });
        Ok(())
    }

    fn assemble(
        &self,
        resolved: &ResolvedImage,
        requested: &str,
        opts: &BuildOptions,
        sink: &ProgressSink<'_>,
        timings: &mut Timings,
        started: Instant,
    ) -> Result<Image> {
        let reference = Reference::parse(&resolved.reference)?;
        let key = reference.cache_key();
        let image_dir = self.root.join("images").join(&key);
        fs::create_dir_all(&image_dir)?;

        let tmp_root = self.root.join("tmp");
        fs::create_dir_all(&tmp_root)?;
        let tmp = tempfile::Builder::new()
            .prefix("build-")
            .tempdir_in(&tmp_root)?;

        let agent_path = resolve_agent(opts)?;
        let agent_size = fs::metadata(&agent_path)?.len();
        let agent_sha = sha256_file(&agent_path)?;

        let layer_count = resolved.layers.len();
        let total_layers_bytes = resolved.total_layer_bytes();
        let layer_dir = tmp.path().join("layers");
        fs::create_dir_all(&layer_dir)?;
        let flat_start = Instant::now();
        let mut tree = FsTree::new();
        for (index, layer) in resolved.layers.iter().enumerate() {
            sink.emit(Progress {
                phase: Phase::Flattening,
                layer_index: index,
                layer_count,
                layer_digest: Some(short_digest(&layer.digest)),
                layer_done: 0,
                layer_total: layer.size,
                overall_done: 0,
                overall_total: total_layers_bytes,
                message: Some(format!("layer {}/{}", index + 1, layer_count)),
            });
            let blob = blob_path(&self.root.join("blobs/sha256"), &layer.digest)?;
            let materialized = layer_dir.join(format!("{index}.tar"));
            materialize_layer(&blob, &materialized)?;
            let entries = scan_layer(&materialized, &layer_dir, index)?;
            tree.apply_layer(index + 1, entries)?;
        }

        let generation = layer_count + 1;
        inject_flint_bits(
            &mut tree,
            generation,
            &agent_path,
            &opts.agent_dest,
            &resolved.config,
        )?;

        let tar_part = image_dir.join("rootfs.tar.part");
        let flat = tree.write_tar(&tar_part)?;
        timings.flatten_ms = flat_start.elapsed().as_millis() as u64;

        let disk_size = ext4::choose_disk_size(
            flat.content_bytes,
            opts.disk_size,
            opts.headroom,
            opts.default_disk_size,
        )?;
        let tools = ToolPaths::discover()?;

        sink.emit(Progress {
            phase: Phase::Extracting,
            layer_index: layer_count,
            layer_count,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: 0,
            overall_total: 0,
            message: Some(format!(
                "{} entries, {} content, {} disk",
                flat.entries,
                human_bytes(flat.content_bytes),
                human_bytes(disk_size)
            )),
        });

        let staging = tmp.path().join("staging");
        let xattr_dir = tmp.path().join("xattrs");
        let disk_part = image_dir.join("rootfs.ext4.part");
        let build = ext4::build_ext4(
            &tar_part, &disk_part, &staging, &xattr_dir, disk_size, &tools,
        )?;
        timings.mke2fs_ms = build.mke2fs_ms;
        timings.fixup_ms = build.fixup_ms;

        sink.emit(Progress {
            phase: Phase::FixingMetadata,
            layer_index: layer_count,
            layer_count,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: 0,
            overall_total: 0,
            message: Some(format!(
                "restored ownership/xattrs for {} entries",
                build.entries
            )),
        });

        let disk_final = image_dir.join("rootfs.ext4");
        if disk_final.exists() {
            let _ = fs::remove_file(&disk_final);
        }
        fs::rename(&disk_part, &disk_final)?;

        let tar_final = image_dir.join("rootfs.tar");
        let tar_rel = if opts.keep_tar {
            if tar_final.exists() {
                let _ = fs::remove_file(&tar_final);
            }
            fs::rename(&tar_part, &tar_final)?;
            Some("rootfs.tar".to_string())
        } else {
            let _ = fs::remove_file(&tar_part);
            None
        };

        let disk_alloc_bytes = fs::metadata(&disk_final)?.blocks() * 512;
        timings.total_ms = started.elapsed().as_millis() as u64;

        let meta = ImageMeta {
            schema: SCHEMA_VERSION,
            reference: resolved.reference.clone(),
            requested: requested.to_string(),
            digest: resolved.manifest_digest.clone(),
            config_digest: resolved.config_digest.clone(),
            architecture: resolved.architecture.clone(),
            os: resolved.os.clone(),
            variant: resolved.variant.clone(),
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            content_bytes: flat.content_bytes,
            disk_bytes: disk_size,
            disk_alloc_bytes,
            disk: "rootfs.ext4".to_string(),
            tar: tar_rel,
            config: resolved.config.clone(),
            layers: resolved.layers.iter().map(LayerInfo::from).collect(),
            agent: Some(AgentInfo {
                dest: opts.agent_dest.to_string_lossy().into_owned(),
                sha256: agent_sha,
                size: agent_size,
            }),
            timings: timings.clone(),
        };
        let meta_tmp = image_dir.join("meta.json.tmp");
        fs::write(&meta_tmp, serde_json::to_vec_pretty(&meta)?)?;
        fs::rename(&meta_tmp, image_dir.join("meta.json"))?;

        let image = Image {
            disk: disk_final,
            tar: meta.tar.as_ref().map(|t| image_dir.join(t)),
            meta,
            dir: image_dir,
        };
        sink.emit(Progress {
            phase: Phase::Done,
            layer_index: layer_count,
            layer_count,
            layer_digest: None,
            layer_done: 0,
            layer_total: 0,
            overall_done: 1,
            overall_total: 1,
            message: Some(format!("image ready in {} ms", image.meta.timings.total_ms)),
        });
        Ok(image)
    }

    /// Delete cached layer blobs that no built image references.
    ///
    /// `dry_run` reports what would be removed. Incomplete `.part` downloads
    /// are removed too; do not run prune concurrently with a pull.
    pub fn prune(&self, dry_run: bool) -> Result<PruneStats> {
        let mut referenced: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for image in self.list()? {
            for layer in &image.meta.layers {
                referenced.insert(layer.digest.clone());
            }
        }
        let blob_dir = self.root.join("blobs/sha256");
        let mut stats = PruneStats::default();
        let entries = match fs::read_dir(&blob_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let name = entry.file_name().to_string_lossy().into_owned();

            if name.ends_with(".part") {
                // An interrupted download. Only the partial file goes; a
                // completed blob and its marker are handled separately.
                stats.removed_bytes += size;
                stats.removed_blobs += 1;
                if !dry_run {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if let Some(base) = name.strip_suffix(".ok") {
                let digest = format!("sha256:{base}");
                if !referenced.contains(&digest) && !dry_run {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let digest = format!("sha256:{name}");
                if referenced.contains(&digest) {
                    stats.kept_blobs += 1;
                    stats.kept_bytes += size;
                } else {
                    stats.removed_blobs += 1;
                    stats.removed_bytes += size;
                    if !dry_run {
                        let _ = fs::remove_file(&path);
                        let mut marker = path.as_os_str().to_os_string();
                        marker.push(".ok");
                        let _ = fs::remove_file(PathBuf::from(marker));
                    }
                }
            }
        }
        Ok(stats)
    }

    pub fn load_meta(&self, reference: &str) -> Result<ImageMeta> {
        let dir = self.image_dir(reference)?;
        let path = dir.join("meta.json");
        let bytes = fs::read(&path).map_err(|_| Error::NotFound(reference.to_string()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn get(&self, reference: &str) -> Result<Image> {
        let meta = self.load_meta(reference)?;
        let dir = self.image_dir(reference)?;
        let disk = dir.join(&meta.disk);
        if !disk.is_file() {
            return Err(Error::NotFound(format!(
                "{reference} (disk missing at {})",
                disk.display()
            )));
        }
        let tar = meta.tar.as_ref().map(|t| dir.join(t));
        Ok(Image {
            meta,
            dir,
            disk,
            tar,
        })
    }

    pub fn list(&self) -> Result<Vec<Image>> {
        let images_dir = self.root.join("images");
        let mut out = Vec::new();
        let entries = match fs::read_dir(&images_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let dir = entry.path();
            let meta_path = dir.join("meta.json");
            if !meta_path.is_file() {
                continue;
            }
            let Ok(bytes) = fs::read(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<ImageMeta>(&bytes) else {
                continue;
            };
            let disk = dir.join(&meta.disk);
            if !disk.is_file() {
                continue;
            }
            let tar = meta.tar.as_ref().map(|t| dir.join(t));
            out.push(Image {
                meta,
                dir,
                disk,
                tar,
            });
        }
        out.sort_by(|a, b| a.meta.reference.cmp(&b.meta.reference));
        Ok(out)
    }

    pub fn remove(&self, reference: &str) -> Result<()> {
        let dir = self.image_dir(reference)?;
        if !dir.exists() {
            return Err(Error::NotFound(reference.to_string()));
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            // Base disk is 0444; unlink still works if the directory is writable.
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
        fs::remove_dir(&dir)?;
        Ok(())
    }
}

fn select_arm64<'a>(manifests: &'a [Descriptor], reference: &Reference) -> Result<&'a Descriptor> {
    let arm: Vec<&Descriptor> = manifests
        .iter()
        .filter(|d| {
            d.platform
                .as_ref()
                .map(|p| p.is_linux_arm64())
                .unwrap_or(false)
        })
        .collect();
    if let Some(v8) = arm
        .iter()
        .find(|d| d.platform.as_ref().map(|p| p.is_v8()).unwrap_or(true))
    {
        return Ok(v8);
    }
    if let Some(first) = arm.first() {
        return Ok(first);
    }
    let mut available: Vec<String> = manifests
        .iter()
        .filter_map(|d| {
            d.platform.as_ref().and_then(|p| {
                if p.architecture.is_empty() || p.architecture == "unknown" {
                    return None;
                }
                Some(match p.variant.as_deref() {
                    Some(v) if !v.is_empty() => format!("{}/{}", p.architecture, v),
                    _ => p.architecture.clone(),
                })
            })
        })
        .collect();
    available.sort();
    available.dedup();
    Err(Error::NoArm64Variant {
        reference: reference.canonical(),
        available: if available.is_empty() {
            "unknown".to_string()
        } else {
            available.join(", ")
        },
    })
}

fn resolve_agent(opts: &BuildOptions) -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = if let Some(path) = &opts.agent {
        vec![path.clone()]
    } else {
        let mut candidates = Vec::new();
        if let Some(env) = std::env::var_os("FLINT_AGENT") {
            candidates.push(PathBuf::from(env));
        }
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join(".flint/assets/flint-agent"));
        }
        candidates
    };
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    Err(Error::Other(format!(
        "flint agent binary not found (looked at {}). Build it, or pass --agent PATH (the Agent lane's binary; ~/flint/assets/flint-init-spike works for testing)",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

fn inject_flint_bits(
    tree: &mut FsTree,
    generation: usize,
    agent: &Path,
    agent_dest: &Path,
    config: &ImageConfig,
) -> Result<()> {
    const INJECT_MTIME: u64 = 1_700_000_000; // deterministic, not 1970

    // Mount points (do not disturb existing directory metadata).
    for (dir, mode) in [
        ("proc", 0o755u32),
        ("sys", 0o755),
        ("dev", 0o755),
        ("run", 0o755),
        ("tmp", 0o1777),
    ] {
        // Leave an existing directory or symlink alone: merged-usr images make
        // /sbin, /lib and friends symlinks, and replacing one with a directory
        // breaks the image (e.g. Ubuntu's /sbin/ldconfig.real).
        if !tree.is_dir(dir) && !tree.is_symlink(dir) {
            tree.apply_layer(
                generation,
                vec![MetaEntry {
                    path: dir.to_string(),
                    kind: MetaKind::Dir,
                    mode,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                }],
            )?;
        }
    }

    // Agent binary, plus /sbin/flint-init as a relative symlink for the
    // documented `init=/sbin/flint-init` boot path.
    let raw_dest = agent_dest
        .to_string_lossy()
        .trim_start_matches('/')
        .to_string();
    if raw_dest.is_empty() {
        return Err(Error::Other("agent destination path is empty".into()));
    }
    let dest = resolve_injection_path(tree, &raw_dest);
    let size = fs::metadata(agent)?.len();
    tree.apply_layer(
        generation,
        vec![MetaEntry {
            path: dest.clone(),
            kind: MetaKind::Regular(DataSource::HostFile {
                path: agent.to_path_buf(),
                size,
            }),
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: INJECT_MTIME,
            xattrs: Vec::new(),
        }],
    )?;
    if let Some((parent, basename)) = dest.rsplit_once('/') {
        tree.apply_layer(
            generation,
            vec![MetaEntry {
                path: format!("{parent}/flint-init"),
                kind: MetaKind::Symlink(basename.to_string()),
                mode: 0o777,
                uid: 0,
                gid: 0,
                mtime: 0,
                xattrs: Vec::new(),
            }],
        )?;
    }

    // Placeholders; flint-agent rewrites both at boot from the kernel cmdline.
    tree.apply_layer(
        generation,
        vec![MetaEntry {
            path: resolve_injection_path(tree, "etc/resolv.conf"),
            kind: MetaKind::Regular(DataSource::Bytes(
                b"# flint: rewritten by flint-agent at boot\nnameserver 1.1.1.1\n".to_vec(),
            )),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: INJECT_MTIME,
            xattrs: Vec::new(),
        }],
    )?;
    tree.apply_layer(
        generation,
        vec![MetaEntry {
            path: resolve_injection_path(tree, "etc/hostname"),
            kind: MetaKind::Regular(DataSource::Bytes(b"flint\n".to_vec())),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: INJECT_MTIME,
            xattrs: Vec::new(),
        }],
    )?;

    // Image config for the agent's exec defaults. These live under
    // /etc/flint so they never collide with the image's own files, and are
    // written through any parent symlink (merged-usr rules).
    for (path, bytes) in flint_config_files(config) {
        let path = resolve_injection_path(tree, &path);
        tree.apply_layer(
            generation,
            vec![MetaEntry {
                path,
                kind: MetaKind::Regular(DataSource::Bytes(bytes)),
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: INJECT_MTIME,
                xattrs: Vec::new(),
            }],
        )?;
    }
    // The flint namespace is reserved: if a lower layer carried a workdir/user
    // file but this image config does not set one, remove the stale default.
    for (name, set) in [
        (
            "workdir",
            config.working_dir.as_deref().is_some_and(|s| !s.is_empty()),
        ),
        (
            "user",
            config.user.as_deref().is_some_and(|s| !s.is_empty()),
        ),
    ] {
        if !set {
            tree.apply_layer(
                generation,
                vec![MetaEntry {
                    path: "etc/flint".to_string(),
                    kind: MetaKind::Whiteout(name.to_string()),
                    mode: 0,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                }],
            )?;
        }
    }
    Ok(())
}

/// Public view of the files flint writes under `/etc/flint` (used by the
/// daemon's `flint build` to write the same bytes into a built image).
pub fn config_files(config: &ImageConfig) -> Vec<(String, Vec<u8>)> {
    flint_config_files(config)
}

/// Files the agent reads for exec defaults. Kept pure so their format is easy
/// to test: `env` is one KEY=VALUE per line, `cmd.json` is the OCI config's
/// entrypoint/cmd, and workdir/user only exist when the image sets them.
fn flint_config_files(config: &ImageConfig) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut env = String::new();
    for entry in &config.env {
        env.push_str(entry);
        env.push('\n');
    }
    files.push(("etc/flint/env".to_string(), env.into_bytes()));
    files.push((
        "etc/flint/version".to_string(),
        format!("{SCHEMA_VERSION}\n").into_bytes(),
    ));

    let cmd = serde_json::json!({
        "entrypoint": config.entrypoint.clone().unwrap_or_default(),
        "cmd": config.cmd.clone().unwrap_or_default(),
    });
    files.push((
        "etc/flint/cmd.json".to_string(),
        format!("{cmd}\n").into_bytes(),
    ));

    if let Some(workdir) = config.working_dir.as_deref()
        && !workdir.is_empty()
    {
        files.push((
            "etc/flint/workdir".to_string(),
            format!("{workdir}\n").into_bytes(),
        ));
    }
    if let Some(user) = config.user.as_deref()
        && !user.is_empty()
    {
        files.push((
            "etc/flint/user".to_string(),
            format!("{user}\n").into_bytes(),
        ));
    }
    files
}

/// Resolve symlinked parent directories for an injected path, so writing
/// `sbin/flint-agent` follows a merged-usr `/sbin -> usr/sbin` symlink.
fn resolve_injection_path(tree: &FsTree, path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, base)) => {
            let parent = tree.resolve_path(parent);
            if parent.is_empty() {
                base.to_string()
            } else {
                format!("{parent}/{base}")
            }
        }
        None => tree.resolve_path(path),
    }
}

fn blob_path(blob_dir: &Path, digest: &str) -> Result<PathBuf> {
    let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
        Error::Unsupported(format!(
            "layer digest {digest:?} is not sha256 (only sha256 is supported)"
        ))
    })?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Registry(format!("malformed digest {digest:?}")));
    }
    Ok(blob_dir.join(hex))
}

fn ready_marker(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".ok");
    PathBuf::from(s)
}

fn blob_ready(path: &Path, size: u64) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    (size == 0 || meta.len() == size) && ready_marker(path).is_file()
}

fn mark_blob_ready(path: &Path) -> Result<()> {
    fs::write(ready_marker(path), b"ok\n")?;
    Ok(())
}

fn short_digest(digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex[..hex.len().min(12)].to_string()
}

fn cache_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_resolve_cache(path: &Path, ttl_secs: u64) -> Option<ResolvedImage> {
    if ttl_secs == 0 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let cached: CachedResolve = serde_json::from_slice(&bytes).ok()?;
    let age = cache_now().saturating_sub(cached.cached_at);
    (age <= ttl_secs).then_some(cached.resolved)
}

fn write_resolve_cache(path: &Path, resolved: &ResolvedImage) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let cached = CachedResolve {
        cached_at: cache_now(),
        resolved: resolved.clone(),
    };
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec(&cached)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_blob(dir: &Path, hex: &str, bytes: &[u8]) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(hex);
        fs::write(&path, bytes).unwrap();
        fs::write(dir.join(format!("{hex}.ok")), b"ok\n").unwrap();
        path
    }

    fn fake_resolved(digest: &str) -> ResolvedImage {
        ResolvedImage {
            reference: "docker.io/library/alpine:latest".into(),
            manifest_digest: format!("sha256:{digest}"),
            config_digest: format!("sha256:{}", "c".repeat(64)),
            layers: Vec::new(),
            config: ImageConfig::default(),
            architecture: "arm64".into(),
            os: "linux".into(),
            variant: Some("v8".into()),
        }
    }

    #[test]
    fn flint_config_files_follow_image_config() {
        let cfg = ImageConfig {
            entrypoint: Some(vec!["/bin/sh".into()]),
            cmd: Some(vec!["-c".into(), "echo hi".into()]),
            env: vec!["A=1".into(), "B=two".into()],
            working_dir: Some("/work".into()),
            user: Some("1000:1000".into()),
            ..ImageConfig::default()
        };
        let files: std::collections::BTreeMap<_, _> =
            flint_config_files(&cfg).into_iter().collect();
        assert_eq!(files["etc/flint/env"], b"A=1\nB=two\n");
        assert_eq!(
            files["etc/flint/version"],
            format!("{SCHEMA_VERSION}\n").as_bytes()
        );
        let cmd: serde_json::Value = serde_json::from_slice(&files["etc/flint/cmd.json"]).unwrap();
        assert_eq!(cmd["entrypoint"], serde_json::json!(["/bin/sh"]));
        assert_eq!(cmd["cmd"], serde_json::json!(["-c", "echo hi"]));
        assert_eq!(files["etc/flint/workdir"], b"/work\n");
        assert_eq!(files["etc/flint/user"], b"1000:1000\n");

        let empty = flint_config_files(&ImageConfig::default());
        let paths: Vec<&str> = empty.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["etc/flint/env", "etc/flint/version", "etc/flint/cmd.json"]
        );
        let cmd: serde_json::Value = serde_json::from_slice(&empty[2].1).unwrap();
        assert_eq!(cmd["entrypoint"], serde_json::json!([]));
        assert_eq!(cmd["cmd"], serde_json::json!([]));
    }

    #[test]
    fn inject_removes_stale_workdir_and_user() {
        use crate::flatten::{DataSource, MetaEntry, MetaKind};

        let tmp = tempfile::tempdir().unwrap();
        let agent = tmp.path().join("flint-agent");
        fs::write(&agent, b"agent").unwrap();
        let mut tree = FsTree::new();
        let old = |path: &str| MetaEntry {
            path: path.to_string(),
            kind: MetaKind::Regular(DataSource::Bytes(b"stale\n".to_vec())),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        };
        tree.apply_layer(1, vec![old("etc/flint/workdir"), old("etc/flint/user")])
            .unwrap();
        let config = ImageConfig {
            env: vec!["A=1".into()],
            working_dir: Some("/work".into()),
            user: None,
            ..ImageConfig::default()
        };
        inject_flint_bits(
            &mut tree,
            2,
            &agent,
            Path::new("/sbin/flint-agent"),
            &config,
        )
        .unwrap();
        assert_eq!(
            tree.file_bytes("etc/flint/workdir").as_deref(),
            Some(b"/work\n".as_slice())
        );
        assert!(!tree.is_present("etc/flint/user"));
        assert!(tree.is_present("etc/flint/env"));
    }

    #[test]
    fn resolve_cache_roundtrip_and_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let reference = Reference::parse("alpine").unwrap();
        let cache = store.resolve_cache_path(&reference);
        assert!(read_resolve_cache(&cache, 600).is_none());

        let resolved = fake_resolved(&"a".repeat(64));
        write_resolve_cache(&cache, &resolved).unwrap();
        let got = store.resolve_with("alpine", 600, false).unwrap();
        assert_eq!(got.manifest_digest, resolved.manifest_digest);
        assert_eq!(got.reference, resolved.reference);
        // ttl=0 disables reading.
        assert!(read_resolve_cache(&cache, 0).is_none());

        let expired = CachedResolve {
            cached_at: cache_now().saturating_sub(1000),
            resolved: fake_resolved(&"b".repeat(64)),
        };
        fs::write(&cache, serde_json::to_vec(&expired).unwrap()).unwrap();
        assert!(read_resolve_cache(&cache, 60).is_none());
        assert!(read_resolve_cache(&cache, 2000).is_some());
    }

    fn write_image(store: &Store, layer_hex: &str) {
        let dir = store.root().join("images/example");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rootfs.ext4"), b"disk").unwrap();
        let meta = serde_json::json!({
            "schema": 1,
            "reference": "docker.io/library/example:1",
            "requested": "example:1",
            "digest": format!("sha256:{}", "d".repeat(64)),
            "config_digest": format!("sha256:{}", "c".repeat(64)),
            "architecture": "arm64",
            "os": "linux",
            "created_at": 0,
            "content_bytes": 0,
            "disk_bytes": 0,
            "disk": "rootfs.ext4",
            "config": {},
            "layers": [{
                "digest": format!("sha256:{layer_hex}"),
                "size": 4,
                "media_type": "application/vnd.oci.image.layer.v1.tar+gzip"
            }]
        });
        fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    }

    #[test]
    fn prune_removes_unreferenced_blobs_and_partials() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let dir = tmp.path().join("blobs/sha256");
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        write_blob(&dir, &a, b"aaaa");
        write_blob(&dir, &b, b"bbbb");
        fs::write(dir.join(format!("{a}.part")), b"partial").unwrap();

        let stats = store.prune(false).unwrap();
        assert_eq!(stats.removed_blobs, 3, "{stats:?}");
        assert_eq!(stats.removed_bytes, 4 + 4 + 7);
        assert!(!dir.join(&a).exists());
        assert!(!dir.join(&b).exists());
        assert!(!dir.join(format!("{a}.part")).exists());
    }

    #[test]
    fn prune_keeps_layers_of_built_images() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let dir = tmp.path().join("blobs/sha256");
        let kept = "1".repeat(64);
        let gone = "2".repeat(64);
        write_blob(&dir, &kept, b"keep");
        write_blob(&dir, &gone, b"gone");
        write_image(&store, &kept);

        let stats = store.prune(false).unwrap();
        assert_eq!(stats.kept_blobs, 1);
        assert_eq!(stats.kept_bytes, 4);
        assert_eq!(stats.removed_blobs, 1);
        assert!(dir.join(&kept).exists());
        assert!(dir.join(format!("{kept}.ok")).exists());
        assert!(!dir.join(&gone).exists());
        assert!(!dir.join(format!("{gone}.ok")).exists());
    }
}
