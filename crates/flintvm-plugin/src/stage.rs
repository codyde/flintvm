//! Download pinned artifacts into a private staging directory and verify them:
//! exact size (when declared), SHA-256, then file type and architecture.
//! File names come from validated artifact IDs, never from URLs; files are
//! created exclusively with `O_NOFOLLOW`, so a planted symlink or existing
//! file in the staging directory fails the download instead of being followed.
//!
//! * A compressed artifact (`compression = "zstd"`) is downloaded and its
//!   compressed bytes verified first; only then is it decompressed (so the
//!   decompressor never sees unverified input), to the declared size at most,
//!   and the result verified again.
//! * Downloads go through a cache keyed by their sha256: an interrupted one
//!   resumes where it stopped (HTTP range request) the next time, and one
//!   `install --plan` verified is not fetched again by the install.
//! * An artifact identical to one in an earlier release (same sha256) is
//!   taken from there, not downloaded.
//! * Guest images and other files are written sparse: runs of zeros become
//!   holes, so a mostly empty 5 GiB ext4 image takes little disk. (APFS only
//!   keeps holes of about 16 MiB or more, and only inside a file that already
//!   has its final size: decompression sizes the file first. ext4's free
//!   space comes in long runs, so images still shrink to about their data.)

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result, code};
use crate::fetch::Fetch;
use crate::manifest::{Artifact, ArtifactKind, Compression};
use crate::url::HttpsUrl;

/// Upper bounds when a manifest does not declare `size`.
pub const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_GUEST_IMAGE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verified {
    pub id: String,
    /// Installed size (after decompression).
    pub bytes: u64,
    pub sha256: String,
    /// What the bytes are, e.g. `Mach-O arm64 executable`.
    pub detected: String,
    /// Where it came from: `download`, `resumed download`, `download cache`
    /// or `release N`.
    pub source: String,
    /// Bytes fetched over the network for it.
    pub downloaded: u64,
}

/// Something to report while staging, for progress output.
pub enum Progress<'a> {
    Downloading {
        artifact: &'a Artifact,
        index: usize,
        total: usize,
    },
    /// Bytes so far, for a live display; sent for every chunk.
    Bytes {
        artifact: &'a Artifact,
        phase: Phase,
        done: u64,
        total: Option<u64>,
    },
    Verified(&'a Verified),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Download,
    Unpack,
}

/// Receives `(phase, bytes so far, total when known)`.
type Tick<'a> = &'a dyn Fn(Phase, u64, Option<u64>);

/// Where staging may find bytes it already has.
#[derive(Default)]
pub struct Sources<'a> {
    /// The download cache (`~/.flintvm/plugins/.downloads`).
    pub cache: Option<&'a Path>,
    /// A plugin's `releases/` directory: earlier releases' identical
    /// artifacts are reused.
    pub releases: Option<&'a Path>,
}

fn staging_error(what: &str, e: impl std::fmt::Display) -> Error {
    Error::new(code::STAGING_FAILED, format!("{what}: {e}"))
}

/// Create a file that must not exist yet, refusing to follow symlinks.
fn create_exclusive(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .read(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| staging_error(&format!("cannot create {}", path.display()), e))
}

/// Hashes everything written and writes it at increasing offsets, leaving
/// 4 KiB blocks of zeros as holes when `sparse`. Refuses to go past `limit`.
struct Sink<'a> {
    file: &'a File,
    pos: u64,
    limit: u64,
    sparse: bool,
    hasher: Sha256,
    over: bool,
    tick: &'a dyn Fn(u64),
}

const BLOCK: u64 = 4096;

impl<'a> Sink<'a> {
    fn new(file: &'a File, limit: u64, sparse: bool, tick: &'a dyn Fn(u64)) -> Self {
        Self {
            file,
            pos: 0,
            limit,
            sparse,
            hasher: Sha256::new(),
            over: false,
            tick,
        }
    }

    /// Continue after the `pos` bytes already in the file (hashing them).
    fn resume(&mut self, pos: u64) -> std::io::Result<()> {
        let mut r = std::io::BufReader::with_capacity(1 << 20, self.file).take(pos);
        let n = std::io::copy(&mut r, &mut self.hasher)?;
        if n != pos {
            return Err(std::io::Error::other(
                "the partial download is shorter than expected",
            ));
        }
        self.pos = pos;
        Ok(())
    }

    /// The file ends at `pos` (a trailing hole included).
    fn finish(self) -> std::io::Result<(u64, String)> {
        self.file.set_len(self.pos)?;
        Ok((self.pos, hex::encode(self.hasher.finalize())))
    }
}

impl Write for Sink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.pos + buf.len() as u64 > self.limit {
            self.over = true;
            return Err(std::io::Error::other("more bytes than declared"));
        }
        self.hasher.update(buf);
        let mut done = 0usize;
        while done < buf.len() {
            let at = self.pos + done as u64;
            let room = (BLOCK - at % BLOCK) as usize;
            let piece = &buf[done..(done + room).min(buf.len())];
            if !(self.sparse && piece.iter().all(|&b| b == 0)) {
                self.file.write_all_at(piece, at)?;
            }
            done += piece.len();
        }
        self.pos += buf.len() as u64;
        (self.tick)(self.pos);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Download and verify every artifact into `dir`, which must be a private
/// directory the caller created (and will remove). Stops at the first
/// failure; partial files stay inside `dir` (or, resumable, in the cache).
pub fn stage_all(
    artifacts: &[Artifact],
    fetcher: &dyn Fetch,
    dir: &Path,
    sources: &Sources<'_>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Vec<Verified>> {
    let mut out = Vec::new();
    let progress = std::cell::RefCell::new(progress);
    for (i, a) in artifacts.iter().enumerate() {
        (progress.borrow_mut())(Progress::Downloading {
            artifact: a,
            index: i + 1,
            total: artifacts.len(),
        });
        let v = stage_with(a, fetcher, dir, sources, &|phase, done, total| {
            (progress.borrow_mut())(Progress::Bytes {
                artifact: a,
                phase,
                done,
                total,
            })
        })?;
        (progress.borrow_mut())(Progress::Verified(&v));
        out.push(v);
    }
    Ok(out)
}

/// The cap for an artifact's download when no size is pinned.
fn default_cap(kind: ArtifactKind) -> u64 {
    match kind {
        ArtifactKind::Executable => MAX_EXECUTABLE_BYTES,
        ArtifactKind::GuestExt4 => MAX_GUEST_IMAGE_BYTES,
        ArtifactKind::File => MAX_FILE_BYTES,
    }
}

pub fn stage_one(
    a: &Artifact,
    fetcher: &dyn Fetch,
    dir: &Path,
    sources: &Sources<'_>,
) -> Result<Verified> {
    stage_with(a, fetcher, dir, sources, &|_, _, _| {})
}

fn stage_with(
    a: &Artifact,
    fetcher: &dyn Fetch,
    dir: &Path,
    sources: &Sources<'_>,
    tick: Tick<'_>,
) -> Result<Verified> {
    let final_path = dir.join(&a.id);
    if let Some(v) = reuse(a, &final_path, sources)? {
        return Ok(v);
    }
    let (download, source, downloaded) = fetch_verified(a, fetcher, dir, sources, tick)?;
    let partial: PathBuf = dir.join(format!("{}.partial", a.id));
    let (bytes, digest, file) = match a.compression {
        Some(Compression::Zstd) => {
            let size = a
                .size
                .expect("validated: compressed artifacts pin their size");
            let file = create_exclusive(&partial)?;
            let (bytes, digest) = decompress(a, &download, &file, size, tick)?;
            (bytes, digest, file)
        }
        None => {
            // The verified download is the artifact.
            place(&download, &partial, sources.cache.is_some())?;
            let file =
                File::open(&partial).map_err(|e| staging_error("cannot read download", e))?;
            let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
            (bytes, a.sha256.clone(), file)
        }
    };
    if sources.cache.is_none() {
        let _ = std::fs::remove_file(&download);
    }
    if let Some(size) = a.size
        && bytes != size
    {
        return Err(Error::new(
            code::ARTIFACT_SIZE_MISMATCH,
            format!(
                "artifact {} decompresses to {bytes} bytes; the manifest pins {size}",
                a.id
            ),
        )
        .hint("the publisher's compressed file does not match the signed manifest; nothing was installed"));
    }
    if digest != a.sha256 {
        return Err(Error::new(
            code::ARTIFACT_HASH_MISMATCH,
            format!(
                "artifact {} decompresses to sha256 {digest}; the signed manifest pins {}",
                a.id, a.sha256
            ),
        )
        .hint("the publisher's compressed file does not match the signed manifest; nothing was installed"));
    }
    file.sync_all()
        .map_err(|e| staging_error("cannot sync download", e))?;
    let mut file = file;
    let detected = detect(a, &mut file, bytes)?;
    std::fs::rename(&partial, &final_path)
        .map_err(|e| staging_error("cannot finish download", e))?;
    Ok(Verified {
        id: a.id.clone(),
        bytes,
        sha256: digest,
        detected,
        source,
        downloaded,
    })
}

/// Earlier releases' copies of `a` (same sha256): `(release, path)`.
pub fn earlier_copies(releases: &Path, a: &Artifact) -> Vec<(u64, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(releases) else {
        return out;
    };
    for e in rd.flatten() {
        let Some(r) = e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        // Only ids and hashes are needed (and a release from a newer
        // flintvm may have fields this one doesn't know).
        let Some(table) = std::fs::read_to_string(e.path().join("manifest.toml"))
            .ok()
            .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        else {
            continue;
        };
        let olds = table
            .get("artifacts")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten();
        for old in olds {
            let field = |k: &str| old.get(k).and_then(toml::Value::as_str);
            if field("sha256") == Some(a.sha256.as_str())
                && let Some(id) = field("id").filter(|id| crate::text::is_id(id))
            {
                out.push((r, e.path().join(id)));
            }
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out
}

/// Take `a` from an earlier release when an identical copy (re-hashed) is
/// there: a hard link when the mode matches, else a copy (APFS clones it).
fn reuse(a: &Artifact, to: &Path, sources: &Sources<'_>) -> Result<Option<Verified>> {
    let Some(releases) = sources.releases else {
        return Ok(None);
    };
    use std::os::unix::fs::PermissionsExt;
    for (release, path) in earlier_copies(releases, a) {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || a.size.is_some_and(|s| s != meta.len()) {
            continue;
        }
        if crate::fsx::sha256_file(&path).ok().as_deref() != Some(a.sha256.as_str()) {
            continue;
        }
        let linked = meta.permissions().mode() & 0o777 == a.file_mode()
            && std::fs::hard_link(&path, to).is_ok();
        if !linked {
            std::fs::copy(&path, to)
                .map_err(|e| staging_error(&format!("cannot copy {}", path.display()), e))?;
        }
        let mut file =
            File::open(to).map_err(|e| staging_error("cannot read reused artifact", e))?;
        let detected = detect(a, &mut file, meta.len())?;
        return Ok(Some(Verified {
            id: a.id.clone(),
            bytes: meta.len(),
            sha256: a.sha256.clone(),
            detected,
            source: format!("release {release}"),
            downloaded: 0,
        }));
    }
    Ok(None)
}

/// Put the verified download at `to`: a hard link from the cache (which
/// keeps its copy for a later resume or install), else a rename.
fn place(download: &Path, to: &Path, cached: bool) -> Result<()> {
    // Like create_exclusive: whatever is already at `to` fails staging.
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(staging_error(
            &format!("cannot create {}", to.display()),
            "it already exists",
        ));
    }
    if cached {
        if std::fs::hard_link(download, to).is_ok() {
            return Ok(());
        }
        std::fs::copy(download, to).map(|_| ())
    } else {
        std::fs::rename(download, to)
    }
    .map_err(|e| staging_error("cannot place download", e))
}

/// Fetch what `a`'s URL serves and verify it (size, sha256). Returns its
/// path, where it came from and how many bytes were fetched now.
fn fetch_verified(
    a: &Artifact,
    fetcher: &dyn Fetch,
    dir: &Path,
    sources: &Sources<'_>,
    tick: Tick<'_>,
) -> Result<(PathBuf, String, u64)> {
    let url = HttpsUrl::field("artifact url", &a.url)?;
    let (want_sha, want_size) = a.download();
    let cap = want_size.unwrap_or(default_cap(a.kind));
    // Uncompressed images and files are the download itself: keep it sparse.
    let sparse = a.compression.is_none() && a.kind != ArtifactKind::Executable;
    let (done, partial) = match sources.cache {
        Some(c) => {
            crate::fsx::private_dir(c)?;
            (
                c.join(format!("{want_sha}.download")),
                c.join(format!("{want_sha}.partial")),
            )
        }
        None => (
            dir.join(format!("{}.download", a.id)),
            dir.join(format!("{}.download.partial", a.id)),
        ),
    };
    if sources.cache.is_some()
        && std::fs::symlink_metadata(&done).is_ok_and(|m| m.is_file())
        && want_size.is_none_or(|s| std::fs::metadata(&done).is_ok_and(|m| m.len() == s))
        && crate::fsx::sha256_file(&done).is_ok_and(|h| h == want_sha)
    {
        return Ok((done, "download cache".into(), 0));
    }
    // In the cache a partial download is resumed; in staging it must not
    // exist yet.
    let file = match sources.cache {
        Some(_) => OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&partial)
            .map_err(|e| staging_error(&format!("cannot open {}", partial.display()), e))?,
        None => create_exclusive(&partial)?,
    };
    // One download per file at a time (an install and a --plan, say).
    // SAFETY: flock on a valid, owned descriptor.
    if unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            libc::LOCK_EX | libc::LOCK_NB,
        )
    } != 0
    {
        return Err(Error::new(
            code::PLUGIN_BUSY,
            format!("another flintvm command is downloading {}", a.id),
        )
        .hint("wait for it to finish, then retry"));
    }
    let have = file.metadata().map(|m| m.len()).unwrap_or(0);
    let tick = |done| tick(Phase::Download, done, want_size);
    let mut sink = Sink::new(&file, cap, sparse, &tick);
    let mut source = "download";
    let mut fetched = None;
    if have > 0
        && have < cap
        && sink.resume(have).is_ok()
        && let Some(n) = fetcher.fetch_from(&url, have, cap - have, &mut sink)?
    {
        source = "resumed download";
        fetched = Some(n);
    }
    let fetched = match fetched {
        Some(n) => n,
        None => {
            file.set_len(0)
                .map_err(|e| staging_error("cannot restart download", e))?;
            sink = Sink::new(&file, cap, sparse, &tick);
            fetcher.fetch(&url, cap, &mut sink).map_err(|e| {
                if (e.code == code::FETCH_TOO_LARGE || sink.over) && want_size.is_some() {
                    Error::new(
                        code::ARTIFACT_SIZE_MISMATCH,
                        format!(
                            "artifact {} is larger than its declared download size {cap} bytes",
                            a.id
                        ),
                    )
                } else {
                    e
                }
            })?
        }
    };
    let (bytes, digest) = sink
        .finish()
        .map_err(|e| staging_error("cannot finish download", e))?;
    if let Some(size) = want_size
        && bytes != size
    {
        let _ = std::fs::remove_file(&partial);
        return Err(Error::new(
            code::ARTIFACT_SIZE_MISMATCH,
            format!(
                "artifact {} download is {bytes} bytes; the manifest pins {size}",
                a.id
            ),
        )
        .hint("the download was truncated or replaced; nothing was installed"));
    }
    if digest != want_sha {
        let _ = std::fs::remove_file(&partial);
        return Err(Error::new(
            code::ARTIFACT_HASH_MISMATCH,
            format!(
                "artifact {} from {url} has sha256 {digest}; the signed manifest pins {want_sha}",
                a.id
            ),
        )
        .hint("the file on the server is not the one the publisher signed; do not install it"));
    }
    file.sync_all()
        .map_err(|e| staging_error("cannot sync download", e))?;
    std::fs::rename(&partial, &done).map_err(|e| staging_error("cannot finish download", e))?;
    Ok((done, source.into(), fetched))
}

/// Decompress the verified download into `out` (sparse), at most `size`
/// bytes. Returns the bytes written and their sha256.
fn decompress(
    a: &Artifact,
    download: &Path,
    out: &File,
    size: u64,
    tick: Tick<'_>,
) -> Result<(u64, String)> {
    let input = File::open(download).map_err(|e| staging_error("cannot read download", e))?;
    let mut dec = zstd::stream::read::Decoder::new(input).map_err(|e| {
        Error::new(
            code::STAGING_FAILED,
            format!("artifact {}: cannot start decompressing: {e}", a.id),
        )
    })?;
    let sparse = a.kind != ArtifactKind::Executable;
    if sparse {
        // The final size up front: APFS keeps holes only inside the file.
        out.set_len(size)
            .map_err(|e| staging_error("cannot size the decompressed file", e))?;
    }
    let tick = |done| tick(Phase::Unpack, done, Some(size));
    let mut sink = Sink::new(out, size, sparse, &tick);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match dec.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                return Err(Error::new(
                    code::ARTIFACT_HASH_MISMATCH,
                    format!("artifact {} is not a valid zstd stream: {e}", a.id),
                )
                .hint("the publisher's compressed file is damaged; nothing was installed"));
            }
        };
        if let Err(e) = sink.write_all(&buf[..n]) {
            if sink.over {
                return Err(Error::new(
                    code::ARTIFACT_SIZE_MISMATCH,
                    format!(
                        "artifact {} decompresses to more than its declared {size} bytes",
                        a.id
                    ),
                )
                .hint("the publisher's compressed file does not match the signed manifest; nothing was installed"));
            }
            return Err(staging_error("cannot write decompressed file", e));
        }
    }
    sink.finish()
        .map_err(|e| staging_error("cannot finish decompressed file", e))
}

/// Forget cached downloads of `artifacts` (after they were installed), and
/// any cache entry older than a week.
pub fn forget_downloads(cache: &Path, artifacts: &[Artifact]) {
    for a in artifacts {
        let (sha, _) = a.download();
        let _ = std::fs::remove_file(cache.join(format!("{sha}.download")));
        let _ = std::fs::remove_file(cache.join(format!("{sha}.partial")));
    }
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    if let Ok(rd) = std::fs::read_dir(cache) {
        for e in rd.flatten() {
            if e.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > week))
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // Empty: gone (removing the last plugin leaves nothing behind).
    let _ = std::fs::remove_dir(cache);
}

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const MH_EXECUTE: u32 = 2;
const EXT4_MAGIC_OFFSET: usize = 1024 + 0x38;

fn cpu_name(cpu: u32) -> String {
    match cpu {
        CPU_TYPE_ARM64 => "arm64".into(),
        CPU_TYPE_X86_64 => "x86_64".into(),
        other => format!("cpu type {other:#x}"),
    }
}

/// Check what the verified bytes are against the declared kind and target.
fn detect(a: &Artifact, file: &mut File, bytes: u64) -> Result<String> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| staging_error("cannot read download", e))?;
    let mut head = vec![0u8; 4096.min(bytes as usize)];
    file.read_exact(&mut head)
        .map_err(|e| staging_error("cannot read download", e))?;
    let mismatch = |what: String| {
        Error::new(
            code::ARTIFACT_ARCH_MISMATCH,
            format!(
                "artifact {} is {what}, but the manifest declares {}",
                a.id, a.target
            ),
        )
        .hint("the publisher shipped the wrong build for this target; nothing was installed")
    };
    match a.kind {
        ArtifactKind::Executable
            if crate::hooks::native_executables() && head.starts_with(b"\x7fELF") =>
        {
            Ok("native test executable (test-hooks)".into())
        }
        ArtifactKind::Executable => describe_macho(&head).map_err(mismatch),
        ArtifactKind::File => Ok(format!("file, {bytes} bytes")),
        ArtifactKind::GuestExt4 => {
            let magic = head
                .get(EXT4_MAGIC_OFFSET..EXT4_MAGIC_OFFSET + 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]));
            if magic == Some(0xef53) {
                Ok("ext4 disk image".into())
            } else {
                Err(mismatch("not an ext4 disk image".into()))
            }
        }
    }
}

/// `Ok(description)` for an arm64 Mach-O executable (thin or universal with
/// an arm64 slice); `Err(what it is)` otherwise.
pub fn describe_macho(head: &[u8]) -> std::result::Result<String, String> {
    let u32_le = |o: usize| {
        head.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let u32_be = |o: usize| {
        head.get(o..o + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    };
    match (u32_le(0), u32_be(0)) {
        (Some(MH_MAGIC_64), _) => {
            let cpu = u32_le(4).unwrap_or(0);
            let filetype = u32_le(12).unwrap_or(0);
            if cpu != CPU_TYPE_ARM64 {
                return Err(format!("a {} Mach-O", cpu_name(cpu)));
            }
            if filetype != MH_EXECUTE {
                return Err(format!(
                    "an arm64 Mach-O of file type {filetype}, not an executable"
                ));
            }
            Ok("Mach-O arm64 executable".into())
        }
        (_, Some(magic @ (FAT_MAGIC | FAT_MAGIC_64))) => {
            let n = u32_be(4).unwrap_or(0) as usize;
            // Java class files share 0xcafebabe; a real universal binary has few slices.
            if n == 0 || n > 8 {
                return Err("not a Mach-O executable".into());
            }
            let stride = if magic == FAT_MAGIC { 20 } else { 32 };
            let cpus: Vec<u32> = (0..n).filter_map(|i| u32_be(8 + i * stride)).collect();
            if cpus.contains(&CPU_TYPE_ARM64) {
                Ok(format!(
                    "Mach-O universal executable ({})",
                    cpus.iter()
                        .map(|c| cpu_name(*c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            } else {
                Err(format!(
                    "a universal Mach-O without arm64 ({})",
                    cpus.iter()
                        .map(|c| cpu_name(*c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
        }
        _ if head.starts_with(b"\x7fELF") => Err("a Linux ELF binary".into()),
        _ if head.starts_with(b"#!") => {
            Err("a script (only signed Mach-O executables are allowed)".into())
        }
        _ => Err("not a Mach-O executable".into()),
    }
}

/// The smallest header `describe_macho` accepts, for fixtures and tests.
pub fn fake_macho(cpu_arm64: bool) -> Vec<u8> {
    let mut h = Vec::new();
    h.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    h.extend_from_slice(
        &(if cpu_arm64 {
            CPU_TYPE_ARM64
        } else {
            CPU_TYPE_X86_64
        })
        .to_le_bytes(),
    );
    h.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    h.extend_from_slice(&MH_EXECUTE.to_le_bytes());
    h.extend_from_slice(&[0u8; 16]); // ncmds, sizeofcmds, flags, reserved
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::url::HttpsUrl;

    /// Serves `body`; resumes ranges if `ranges`, and counts bytes sent.
    struct Mem {
        body: Vec<u8>,
        ranges: bool,
        sent: std::cell::Cell<u64>,
    }

    impl Fetch for Mem {
        fn fetch(&self, _: &HttpsUrl, max: u64, out: &mut dyn Write) -> Result<u64> {
            if self.body.len() as u64 > max {
                return Err(Error::new(code::FETCH_TOO_LARGE, "too large"));
            }
            out.write_all(&self.body)
                .map_err(|e| Error::new(code::STAGING_FAILED, e.to_string()))?;
            self.sent.set(self.sent.get() + self.body.len() as u64);
            Ok(self.body.len() as u64)
        }

        fn fetch_from(
            &self,
            _: &HttpsUrl,
            from: u64,
            _: u64,
            out: &mut dyn Write,
        ) -> Result<Option<u64>> {
            if !self.ranges {
                return Ok(None);
            }
            let rest = &self.body[from as usize..];
            out.write_all(rest)
                .map_err(|e| Error::new(code::STAGING_FAILED, e.to_string()))?;
            self.sent.set(self.sent.get() + rest.len() as u64);
            Ok(Some(rest.len() as u64))
        }
    }

    fn mem(body: &[u8], ranges: bool) -> Mem {
        Mem {
            body: body.to_vec(),
            ranges,
            sent: Default::default(),
        }
    }

    /// A 64 MiB "ext4 image": the magic, some data, the rest zeros (big
    /// enough for APFS, which keeps only holes of ~16 MiB or more).
    fn image() -> Vec<u8> {
        let mut img = vec![0u8; 64 << 20];
        img[EXT4_MAGIC_OFFSET..EXT4_MAGIC_OFFSET + 2].copy_from_slice(&0xef53u16.to_le_bytes());
        for (i, b) in img[1 << 20..(1 << 20) + 300_000].iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(2_654_435_761).to_be_bytes()[0] | 1;
        }
        img
    }

    fn compressed(id: &str, img: &[u8], zst: &[u8]) -> Artifact {
        Artifact {
            id: id.into(),
            kind: ArtifactKind::GuestExt4,
            target: crate::manifest::GUEST_TARGET.into(),
            url: "https://example.test/img.zst".into(),
            sha256: crate::trust::sha256_hex(img),
            size: Some(img.len() as u64),
            capabilities: vec![],
            compression: Some(Compression::Zstd),
            download_sha256: Some(crate::trust::sha256_hex(zst)),
            download_size: Some(zst.len() as u64),
            mode: None,
        }
    }

    #[test]
    fn a_compressed_image_is_verified_twice_and_written_sparse() {
        let dir = tempfile::tempdir().unwrap();
        let img = image();
        let zst = zstd::encode_all(&img[..], 3).unwrap();
        let a = compressed("img", &img, &zst);
        let v = stage_one(&a, &mem(&zst, false), dir.path(), &Sources::default()).unwrap();
        assert_eq!(
            (v.bytes, v.downloaded),
            (img.len() as u64, zst.len() as u64)
        );
        assert_eq!(v.detected, "ext4 disk image");
        let path = dir.path().join("img");
        assert_eq!(std::fs::read(&path).unwrap(), img);
        use std::os::unix::fs::MetadataExt;
        let blocks = std::fs::metadata(&path).unwrap().blocks() * 512;
        assert!(
            blocks < 8 << 20,
            "{blocks} bytes allocated for a mostly empty 64 MiB image"
        );
        // Only the image is left: the download is gone.
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
    }

    #[test]
    fn compressed_artifacts_that_dont_match_are_refused() {
        let img = image();
        let zst = zstd::encode_all(&img[..], 3).unwrap();
        let run = |a: &Artifact, body: &[u8]| {
            let dir = tempfile::tempdir().unwrap();
            let e = stage_one(a, &mem(body, false), dir.path(), &Sources::default()).unwrap_err();
            let final_left = dir.path().join(&a.id).exists()
                || dir.path().join(format!("{}.partial", a.id)).exists();
            (e, final_left)
        };
        // The compressed bytes don't match: never decompressed.
        let mut other = zst.clone();
        *other.last_mut().unwrap() ^= 1;
        let (e, left) = run(&compressed("img", &img, &zst), &other);
        assert_eq!(e.code, code::ARTIFACT_HASH_MISMATCH, "{e}");
        assert!(e.message.contains("signed manifest pins"), "{e}");
        assert!(!left, "nothing decompressed");
        // They match, but decompress to more than declared (a bomb).
        let mut a = compressed("img", &img, &zst);
        a.size = Some(1 << 20);
        let (e, _) = run(&a, &zst);
        assert_eq!(e.code, code::ARTIFACT_SIZE_MISMATCH, "{e}");
        assert!(e.message.contains("more than its declared"), "{e}");
        // ...or to the wrong bytes.
        let mut a = compressed("img", &img, &zst);
        a.sha256 = "0".repeat(64);
        let (e, _) = run(&a, &zst);
        assert_eq!(e.code, code::ARTIFACT_HASH_MISMATCH, "{e}");
        assert!(e.message.contains("decompresses to sha256"), "{e}");
        // Not zstd at all (pinned as if it were).
        let junk = b"not a zstd stream at all".to_vec();
        let (e, _) = run(&compressed("img", &img, &junk), &junk);
        assert!(e.message.contains("not a valid zstd stream"), "{e}");
    }

    #[test]
    fn downloads_resume_from_the_cache_and_are_reused_from_it() {
        let cache = tempfile::tempdir().unwrap();
        let img = image();
        let zst = zstd::encode_all(&img[..], 3).unwrap();
        let a = compressed("img", &img, &zst);
        let sources = Sources {
            cache: Some(cache.path()),
            releases: None,
        };
        // Half of it from an interrupted attempt.
        let half = zst.len() / 2;
        std::fs::write(
            cache
                .path()
                .join(format!("{}.partial", a.download_sha256.as_deref().unwrap())),
            &zst[..half],
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let f = mem(&zst, true);
        let v = stage_one(&a, &f, dir.path(), &sources).unwrap();
        assert_eq!(v.source, "resumed download");
        assert_eq!(f.sent.get(), (zst.len() - half) as u64, "only the rest");
        // Verified downloads stay in the cache: the next staging fetches nothing.
        let dir = tempfile::tempdir().unwrap();
        let f = mem(&zst, true);
        let v = stage_one(&a, &f, dir.path(), &sources).unwrap();
        assert_eq!((v.source.as_str(), f.sent.get()), ("download cache", 0));
        forget_downloads(cache.path(), std::slice::from_ref(&a));
        assert!(!cache.path().exists(), "emptied and removed");
        std::fs::create_dir(cache.path()).unwrap();
        // A server without ranges: the partial is discarded and it all comes again.
        std::fs::write(
            cache
                .path()
                .join(format!("{}.partial", a.download_sha256.as_deref().unwrap())),
            b"stale bytes from somewhere else",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let f = mem(&zst, false);
        let v = stage_one(&a, &f, dir.path(), &sources).unwrap();
        assert_eq!(
            (v.source.as_str(), f.sent.get()),
            ("download", zst.len() as u64)
        );
    }

    /// Serves a file from disk (for the opt-in big-image test).
    struct FromFile(PathBuf);

    impl Fetch for FromFile {
        fn fetch(&self, _: &HttpsUrl, _: u64, out: &mut dyn Write) -> Result<u64> {
            let mut f = File::open(&self.0).unwrap();
            std::io::copy(&mut f, out).map_err(|e| Error::new(code::STAGING_FAILED, e.to_string()))
        }
    }

    /// Opt-in (FLINTVM_PLUGIN_TEST_BIG_ZST=image.ext4.zst): stage a real,
    /// large compressed image and report time and disk use.
    #[test]
    #[ignore]
    fn stage_a_big_compressed_image() {
        let Ok(zst) = std::env::var("FLINTVM_PLUGIN_TEST_BIG_ZST") else {
            return;
        };
        let zst = PathBuf::from(zst);
        let t = std::time::Instant::now();
        let dl_sha = crate::fsx::sha256_file(&zst).unwrap();
        let dl_size = std::fs::metadata(&zst).unwrap().len();
        let mut h = Sha256::new();
        let size = std::io::copy(
            &mut zstd::stream::read::Decoder::new(File::open(&zst).unwrap()).unwrap(),
            &mut h,
        )
        .unwrap();
        let sha = hex::encode(h.finalize());
        println!("pinning took {:?}", t.elapsed());
        let a = Artifact {
            id: "img".into(),
            kind: ArtifactKind::GuestExt4,
            target: crate::manifest::GUEST_TARGET.into(),
            url: "https://example.test/img.zst".into(),
            sha256: sha,
            size: Some(size),
            capabilities: vec![],
            compression: Some(Compression::Zstd),
            download_sha256: Some(dl_sha),
            download_size: Some(dl_size),
            mode: None,
        };
        let dir = tempfile::tempdir_in(zst.parent().unwrap()).unwrap();
        let t = std::time::Instant::now();
        let v = stage_one(&a, &FromFile(zst.clone()), dir.path(), &Sources::default()).unwrap();
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(dir.path().join("img")).unwrap();
        println!(
            "staged {} ({} bytes from {} compressed) in {:?}; {} bytes allocated on disk",
            v.detected,
            v.bytes,
            dl_size,
            t.elapsed(),
            m.blocks() * 512
        );
    }

    #[test]
    fn files_are_only_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let body = b"\x7fELF linux tool".to_vec();
        let a = Artifact {
            id: "tool".into(),
            kind: ArtifactKind::File,
            target: "aarch64-unknown-linux-musl".into(),
            url: "https://example.test/tool".into(),
            sha256: crate::trust::sha256_hex(&body),
            size: Some(body.len() as u64),
            capabilities: vec![],
            compression: None,
            download_sha256: None,
            download_size: None,
            mode: Some("0444".into()),
        };
        let v = stage_one(&a, &mem(&body, false), dir.path(), &Sources::default()).unwrap();
        assert_eq!(v.detected, format!("file, {} bytes", body.len()));
        assert_eq!(a.file_mode(), 0o444);
    }

    #[test]
    fn recognizes_mach_o() {
        assert_eq!(
            describe_macho(&fake_macho(true)).unwrap(),
            "Mach-O arm64 executable"
        );
        assert_eq!(
            describe_macho(&fake_macho(false)).unwrap_err(),
            "a x86_64 Mach-O"
        );
        assert!(
            describe_macho(b"\x7fELF\x02\x01")
                .unwrap_err()
                .contains("ELF")
        );
        assert!(
            describe_macho(b"#!/bin/sh\n")
                .unwrap_err()
                .contains("script")
        );
        let mut fat = Vec::new();
        fat.extend_from_slice(&FAT_MAGIC.to_be_bytes());
        fat.extend_from_slice(&2u32.to_be_bytes());
        for cpu in [CPU_TYPE_X86_64, CPU_TYPE_ARM64] {
            fat.extend_from_slice(&cpu.to_be_bytes());
            fat.extend_from_slice(&[0u8; 16]);
        }
        assert!(describe_macho(&fat).unwrap().contains("arm64"));
    }
}
