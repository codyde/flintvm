//! Developer CLI for the image store.
//!
//! `flint-image pull alpine:3.21` downloads, flattens and builds a bootable
//! arm64 ext4 root disk, printing progress on stderr. The daemon uses the same
//! library API, so this binary doubles as a debugging tool.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use flint_image::registry::sha256_file;
use flint_image::{
    BuildOptions, DEFAULT_IMAGE, Image, KernelAsset, Phase, Progress, Store, default_kernel_dir,
    default_manifest_ttl_secs, default_store_dir, fetch_kernel, human_bytes, install_from_file,
};

fn main() {
    if let Err(error) = run() {
        eprintln!("flint-image: {error}");
        std::process::exit(1);
    }
}

fn usage() -> &'static str {
    "flint-image: OCI images to bootable arm64 ext4 root disks

USAGE:
  flint-image [--store DIR] <COMMAND> [ARGS]

COMMANDS:
  pull <REFERENCE>     Resolve, download layers, flatten and build the ext4 disk
  build <REFERENCE>    Rebuild the disk from cached layers (no registry calls
                       unless a blob is missing)
  ls                   List built images
  info <REFERENCE>     Print an image's metadata
  resolve <REFERENCE>  Resolve a reference and print its arm64 manifest/layers
  rm <REFERENCE>       Remove a built image (layer blobs are kept)
  prune                Remove layer blobs no built image references
  clone <REFERENCE> <DEST>
                       Clone the base disk to a writable per-VM disk
  path <REFERENCE>     Print the image's root disk path

  kernel fetch        Download/install the pinned guest kernel
  kernel path         Print the cached kernel path
  kernel ls           List cached kernels

OPTIONS:
  --store DIR          Image store root (default ~/.flintvm/images, $FLINTVM_IMAGE_STORE)
  --agent PATH         Agent binary to inject (default $FLINTVM_AGENT or
                       ~/.flintvm/assets/flint-agent)
  --size SIZE          Explicit sparse disk size, e.g. 2G, 1536M
  --no-tar             Do not keep the flattened rootfs.tar
  --threads N          Parallel layer downloads (default 4)
  --refresh            Ignore cached tag/manifest resolutions
  --manifest-ttl SECS  Resolution cache lifetime (default 600; 0 disables)
  --kernel-dir DIR     Kernel cache (default ~/.flintvm/kernels, $FLINTVM_KERNEL_DIR)
  --from PATH          kernel fetch: install a locally built Image
  --kernel-url URL     Override the pinned kernel URL
  --kernel-sha256 HEX  Override the pinned kernel sha256
  --dry-run            prune: report what would be removed
  --json               Machine-readable output

EXAMPLES:
  flint-image pull alpine:3.21 --agent ~/flint/assets/flint-init-spike
  flint-image pull python:3.12-slim --size 4G
  flint-image ls
  flint-image clone docker.io/library/alpine:3.21 /tmp/vm-alpine.ext4
  flint-image kernel fetch --from images/kernel/out/flint-kernel-6.18.67-arm64
  flint-image kernel fetch          # download the pinned release asset
"
}

#[derive(Default)]
struct Cli {
    store: Option<PathBuf>,
    command: Option<String>,
    positional: Vec<String>,
    agent: Option<PathBuf>,
    size: Option<u64>,
    keep_tar: bool,
    threads: Option<usize>,
    from: Option<PathBuf>,
    kernel_dir: Option<PathBuf>,
    kernel_url: Option<String>,
    kernel_sha256: Option<String>,
    dry_run: bool,
    refresh: bool,
    manifest_ttl: Option<u64>,
    json: bool,
}

fn run() -> Result<(), String> {
    let mut cli = Cli {
        keep_tar: true,
        ..Cli::default()
    };
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" => {
                print!("{}", usage());
                return Ok(());
            }
            "--store" => {
                cli.store = Some(PathBuf::from(
                    args.next().ok_or("--store needs a directory")?,
                ));
            }
            "--agent" => {
                cli.agent = Some(PathBuf::from(args.next().ok_or("--agent needs a path")?));
            }
            "--size" => {
                let value = args.next().ok_or("--size needs a value")?;
                cli.size = Some(parse_size(&value)?);
            }
            "--threads" => {
                let value = args.next().ok_or("--threads needs a number")?;
                cli.threads = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid --threads value {value:?}"))?,
                );
            }
            "--no-tar" => cli.keep_tar = false,
            "--from" => {
                cli.from = Some(PathBuf::from(args.next().ok_or("--from needs a path")?));
            }
            "--kernel-dir" => {
                cli.kernel_dir = Some(PathBuf::from(
                    args.next().ok_or("--kernel-dir needs a directory")?,
                ));
            }
            "--kernel-url" => {
                cli.kernel_url = Some(args.next().ok_or("--kernel-url needs a URL")?);
            }
            "--kernel-sha256" => {
                cli.kernel_sha256 = Some(args.next().ok_or("--kernel-sha256 needs a digest")?);
            }
            "--dry-run" => cli.dry_run = true,
            "--refresh" => cli.refresh = true,
            "--manifest-ttl" => {
                cli.manifest_ttl = Some(
                    args.next()
                        .ok_or("--manifest-ttl needs seconds")?
                        .parse()
                        .map_err(|_| "--manifest-ttl must be a number of seconds")?,
                );
            }
            "--json" => cli.json = true,
            "-V" | "--version" => {
                println!("flint-image {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other:?}\n\n{}", usage()));
            }
            other => {
                if cli.command.is_none() {
                    cli.command = Some(other.to_string());
                } else {
                    cli.positional.push(other.to_string());
                }
            }
        }
    }

    let command = cli
        .command
        .clone()
        .ok_or_else(|| format!("missing command\n\n{}", usage()))?;
    let store_dir = cli.store.clone().unwrap_or_else(default_store_dir);
    let store = Store::open(&store_dir).map_err(|e| e.to_string())?;

    match command.as_str() {
        "kernel" => {
            let sub = cli.positional.first().ok_or_else(|| {
                format!("kernel needs a subcommand (fetch|path|ls)\n\n{}", usage())
            })?;
            let mut asset = KernelAsset::from_env();
            if let Some(url) = &cli.kernel_url {
                asset.url = url.clone();
            }
            if let Some(sha) = &cli.kernel_sha256 {
                asset.sha256 = sha.trim().to_ascii_lowercase();
            }
            let dir = cli.kernel_dir.clone().unwrap_or_else(default_kernel_dir);
            match sub.as_str() {
                "fetch" => {
                    let path = if let Some(from) = &cli.from {
                        install_from_file(&asset, from, &dir)
                    } else {
                        let last = Mutex::new(-1i32);
                        let callback = |done: u64, total: u64| {
                            if cli.json {
                                return;
                            }
                            let percent =
                                done.saturating_mul(100).checked_div(total).unwrap_or(0) as i32;
                            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                            if percent >= *last + 10 {
                                *last = percent;
                                eprintln!(
                                    "kernel  {:>3}%  {}/{}",
                                    percent,
                                    human_bytes(done),
                                    if total == 0 {
                                        "?".to_string()
                                    } else {
                                        human_bytes(total)
                                    }
                                );
                            }
                        };
                        let cb: Option<&(dyn Fn(u64, u64) + Send + Sync)> =
                            if cli.json { None } else { Some(&callback) };
                        fetch_kernel(&asset, &dir, cb)
                    }
                    .map_err(|e| e.to_string())?;
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "version": asset.version,
                                "path": path,
                                "sha256": asset.sha256,
                            })
                        );
                    } else {
                        println!("kernel {} -> {}", asset.version, display_path(&path));
                        println!("sha256 {}", asset.sha256);
                    }
                }
                "path" => {
                    let path = dir.join(&asset.file_name);
                    if path.is_file() {
                        println!("{}", display_path(&path));
                    } else {
                        return Err(format!(
                            "kernel {} is not cached; run `flint-image kernel fetch`",
                            asset.version
                        ));
                    }
                }
                "ls" => {
                    let entries = match std::fs::read_dir(&dir) {
                        Ok(entries) => entries,
                        Err(_) => {
                            println!("no kernels in {}", display_path(&dir));
                            return Ok(());
                        }
                    };
                    let mut files: Vec<PathBuf> = entries
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.is_file())
                        .collect();
                    files.sort();
                    if files.is_empty() {
                        println!("no kernels in {}", display_path(&dir));
                        return Ok(());
                    }
                    println!("{:<44} {:>10}  {:<14}  SHA256", "FILE", "SIZE", "STATE");
                    for file in files {
                        let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                        let name = file
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let digest = sha256_file(&file).unwrap_or_default();
                        let state = if name == asset.file_name {
                            if digest == format!("sha256:{}", asset.sha256) {
                                "pinned"
                            } else {
                                "sha-mismatch"
                            }
                        } else {
                            "other"
                        };
                        println!(
                            "{:<44} {:>10}  {:<14}  {}",
                            name,
                            human_bytes(size),
                            state,
                            digest.strip_prefix("sha256:").unwrap_or(&digest)
                        );
                    }
                }
                other => {
                    return Err(format!(
                        "unknown kernel subcommand {other:?} (fetch|path|ls)"
                    ));
                }
            }
        }
        "pull" | "build" => {
            let reference = cli
                .positional
                .first()
                .map(String::as_str)
                .unwrap_or(DEFAULT_IMAGE);
            if cli.positional.is_empty() && !cli.json {
                eprintln!("using default image {DEFAULT_IMAGE}");
            }
            let opts = BuildOptions {
                agent: cli.agent.clone(),
                disk_size: cli.size,
                keep_tar: cli.keep_tar,
                layer_threads: cli.threads.unwrap_or(4),
                manifest_ttl_secs: cli.manifest_ttl.unwrap_or_else(default_manifest_ttl_secs),
                refresh: cli.refresh,
                ..BuildOptions::default()
            };
            let printer = Mutex::new(Printer::new());
            let callback = |progress: Progress| {
                printer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .render(&progress);
            };
            let image = if command == "pull" {
                store.pull(reference, &opts, Some(&callback))
            } else {
                store.rebuild(reference, &opts, Some(&callback))
            }
            .map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&image.meta).map_err(|e| e.to_string())?
                );
            } else {
                print_image(&image);
            }
        }
        "ls" | "list" => {
            let images = store.list().map_err(|e| e.to_string())?;
            if cli.json {
                let metas: Vec<_> = images.iter().map(|i| &i.meta).collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&metas).map_err(|e| e.to_string())?
                );
            } else {
                print_list(&images);
            }
        }
        "info" => {
            let reference = cli
                .positional
                .first()
                .ok_or("info needs an image reference")?;
            let image = store.get(reference).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&image.meta).map_err(|e| e.to_string())?
                );
            } else {
                print_image(&image);
            }
        }
        "resolve" => {
            let reference = cli
                .positional
                .first()
                .ok_or("resolve needs an image reference")?;
            let resolved = store
                .resolve_with(
                    reference,
                    cli.manifest_ttl.unwrap_or_else(default_manifest_ttl_secs),
                    cli.refresh,
                )
                .map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resolved).map_err(|e| e.to_string())?
                );
            } else {
                println!("reference   {}", resolved.reference);
                println!("manifest    {}", resolved.manifest_digest);
                println!("config      {}", resolved.config_digest);
                println!(
                    "platform    {}/{}",
                    resolved.os,
                    match &resolved.variant {
                        Some(v) => format!("{}/{v}", resolved.architecture),
                        None => resolved.architecture.clone(),
                    }
                );
                println!("layers      {}", resolved.layers.len());
                for (index, layer) in resolved.layers.iter().enumerate() {
                    println!(
                        "  {:2}. {}  {:>10}  {}",
                        index + 1,
                        layer.digest,
                        human_bytes(layer.size),
                        layer.media_type
                    );
                }
                let command = resolved.config.command();
                if !command.is_empty() {
                    println!("command     {}", command.join(" "));
                }
                if let Some(dir) = &resolved.config.working_dir {
                    println!("workdir     {dir}");
                }
                if let Some(user) = &resolved.config.user {
                    println!("user        {user}");
                }
                if !resolved.config.env.is_empty() {
                    println!("env         {}", resolved.config.env.join(" "));
                }
            }
        }
        "prune" => {
            let stats = store.prune(cli.dry_run).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&stats).map_err(|e| e.to_string())?
                );
            } else if cli.dry_run {
                println!(
                    "would remove {} blobs ({}) and keep {} ({})",
                    stats.removed_blobs,
                    human_bytes(stats.removed_bytes),
                    stats.kept_blobs,
                    human_bytes(stats.kept_bytes)
                );
            } else {
                println!(
                    "removed {} blobs ({}), kept {} ({})",
                    stats.removed_blobs,
                    human_bytes(stats.removed_bytes),
                    stats.kept_blobs,
                    human_bytes(stats.kept_bytes)
                );
            }
        }
        "rm" | "remove" => {
            let reference = cli
                .positional
                .first()
                .ok_or("rm needs an image reference")?;
            store.remove(reference).map_err(|e| e.to_string())?;
            if !cli.json {
                println!("removed {reference}");
            }
        }
        "clone" => {
            let reference = cli
                .positional
                .first()
                .ok_or("clone needs an image reference")?;
            let dest = cli
                .positional
                .get(1)
                .ok_or("clone needs a destination path")?;
            let image = store.get(reference).map_err(|e| e.to_string())?;
            image.clone_to(Path::new(dest)).map_err(|e| e.to_string())?;
            if !cli.json {
                println!("cloned {reference} -> {dest}");
            }
        }
        "path" => {
            let reference = cli
                .positional
                .first()
                .ok_or("path needs an image reference")?;
            let image = store.get(reference).map_err(|e| e.to_string())?;
            println!("{}", display_path(&image.disk));
        }
        other => return Err(format!("unknown command {other:?}\n\n{}", usage())),
    }
    Ok(())
}

fn parse_size(value: &str) -> Result<u64, String> {
    let text = value.trim().to_ascii_lowercase();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(split);
    let multiplier: u64 = match suffix {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024u64.pow(4),
        other => return Err(format!("unknown size suffix {other:?}")),
    };
    let number: f64 = number
        .parse()
        .map_err(|_| format!("invalid size {value:?}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err(format!("invalid size {value:?}"));
    }
    let bytes = (number * multiplier as f64).round() as u64;
    if bytes == 0 {
        return Err(format!("size {value:?} is too small"));
    }
    Ok(bytes)
}

struct Printer {
    tty: bool,
    last_phase: Option<Phase>,
    last_percent: i64,
    last_message: Option<String>,
    line_open: bool,
}

impl Printer {
    fn new() -> Self {
        Self {
            tty: std::io::stderr().is_terminal(),
            last_phase: None,
            last_percent: -1,
            last_message: None,
            line_open: false,
        }
    }

    fn render(&mut self, progress: &Progress) {
        let mut err = std::io::stderr().lock();
        if !self.tty {
            let percent = (progress.overall_fraction() * 100.0) as i64;
            let phase_changed = self.last_phase != Some(progress.phase);
            let noteworthy =
                progress.phase == Phase::Downloading && percent >= self.last_percent + 10;
            let message_changed = progress
                .message
                .as_ref()
                .map(|m| self.last_message.as_deref() != Some(m.as_str()))
                .unwrap_or(false);
            if phase_changed || noteworthy || message_changed || progress.phase == Phase::Done {
                let _ = writeln!(
                    err,
                    "[{}] {}{}",
                    progress.phase,
                    describe(progress),
                    if progress.layer_count > 0
                        && progress.phase == Phase::Downloading
                        && progress.message.is_none()
                    {
                        format!(
                            "  (layer {}/{})",
                            (progress.layer_index + 1).min(progress.layer_count),
                            progress.layer_count
                        )
                    } else {
                        String::new()
                    }
                );
                self.last_percent = percent;
            }
            if let Some(message) = &progress.message {
                self.last_message = Some(message.clone());
            }
            self.last_phase = Some(progress.phase);
            return;
        }

        match progress.phase {
            Phase::Downloading | Phase::Verifying => {
                let width = 26;
                let fraction = progress.overall_fraction();
                let filled = (fraction * width as f32).round() as usize;
                let bar = format!(
                    "{}{}",
                    "#".repeat(filled.min(width)),
                    "-".repeat(width - filled.min(width))
                );
                let layer = if progress.layer_count == 0 {
                    String::new()
                } else {
                    format!(
                        "  layer {}/{}",
                        (progress.layer_index + 1).min(progress.layer_count),
                        progress.layer_count
                    )
                };
                let digest = progress
                    .layer_digest
                    .as_ref()
                    .map(|d| format!("  {d}"))
                    .unwrap_or_default();
                let _ = write!(
                    err,
                    "\r\x1b[2K{} [{}] {:3.0}%  {:>9}/{:<9}{}{}",
                    progress.phase,
                    bar,
                    fraction * 100.0,
                    human_bytes(progress.overall_done),
                    human_bytes(progress.overall_total),
                    layer,
                    digest
                );
                let _ = err.flush();
                self.line_open = true;
            }
            _ => {
                if self.line_open {
                    let _ = write!(err, "\r\x1b[2K");
                    self.line_open = false;
                }
                let _ = writeln!(err, "[{}] {}", progress.phase, describe(progress));
            }
        }
        if let Some(message) = &progress.message {
            self.last_message = Some(message.clone());
        }
        self.last_phase = Some(progress.phase);
        if progress.phase == Phase::Done && self.line_open {
            let _ = write!(err, "\r\x1b[2K");
            self.line_open = false;
        }
    }
}

fn describe(progress: &Progress) -> String {
    if let Some(message) = &progress.message {
        return message.clone();
    }
    if let Some(digest) = &progress.layer_digest {
        format!(
            "{digest} {}/{} ({}%)",
            human_bytes(progress.layer_done),
            human_bytes(progress.layer_total),
            (progress.layer_fraction() * 100.0) as u32
        )
    } else {
        format!(
            "{} of {}",
            human_bytes(progress.overall_done),
            human_bytes(progress.overall_total)
        )
    }
}

fn print_image(image: &Image) {
    let meta = &image.meta;
    println!("image       {}", meta.reference);
    println!("digest      {}", meta.digest);
    println!(
        "platform    {}/{}",
        meta.os,
        match &meta.variant {
            Some(v) => format!("{}/{}", meta.architecture, v),
            None => meta.architecture.clone(),
        }
    );
    let command = meta.config.command();
    if !command.is_empty() {
        println!("command     {}", command.join(" "));
    }
    if let Some(dir) = &meta.config.working_dir {
        println!("workdir     {dir}");
    }
    if let Some(user) = &meta.config.user {
        println!("user        {user}");
    }
    if !meta.config.env.is_empty() {
        println!("env         {}", meta.config.env.join(" "));
    }
    println!(
        "disk        {}  {} sparse, {} allocated",
        display_path(&image.disk),
        human_bytes(meta.disk_bytes),
        human_bytes(meta.disk_alloc_bytes)
    );
    if let Some(tar) = &image.tar {
        let size = std::fs::metadata(tar).map(|m| m.len()).unwrap_or(0);
        println!("tar         {}  {}", display_path(tar), human_bytes(size));
    }
    println!(
        "content     {} in {} layers",
        human_bytes(meta.content_bytes),
        meta.layers.len()
    );
    println!(
        "timings     resolve {} ms, download {} ms, flatten {} ms, mke2fs {} ms, metadata {} ms, total {} ms",
        meta.timings.resolve_ms,
        meta.timings.download_ms,
        meta.timings.flatten_ms,
        meta.timings.mke2fs_ms,
        meta.timings.fixup_ms,
        meta.timings.total_ms
    );
}

fn print_list(images: &[Image]) {
    if images.is_empty() {
        println!("no images (try: flint-image pull alpine:3.21)");
        return;
    }
    println!(
        "{:<48} {:>10} {:>10} {:>8}  AGE",
        "REFERENCE", "DISK", "ALLOC", "LAYERS"
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for image in images {
        let meta = &image.meta;
        let age = now.saturating_sub(meta.created_at);
        println!(
            "{:<48} {:>10} {:>10} {:>8}  {}",
            truncate(&meta.reference, 48),
            human_bytes(meta.disk_bytes),
            human_bytes(meta.disk_alloc_bytes),
            meta.layers.len(),
            duration(age)
        );
    }
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86400)
    }
}

fn display_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if let Ok(stripped) = path.strip_prefix(&home) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}
