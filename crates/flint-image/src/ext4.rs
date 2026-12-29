//! ext4 root-disk construction and APFS cloning.
//!
//! We run as an ordinary macOS user, so we cannot chown files while extracting
//! an image. Homebrew's e2fsprogs is built `--without-libarchive`, so
//! `mke2fs -d rootfs.tar` is unavailable here (it errors in
//! `__populate_fs_from_tar`). The fallback that keeps ownership exact:
//!
//! 1. extract the flattened tar into a staging directory as ourselves;
//! 2. `mke2fs -t ext4 -F -d <staging> <sparse file>` (preserves modes, setuid,
//!    symlinks, hardlinks and timestamps);
//! 3. replay the tar's uid/gid, xattrs and device nodes into the image with a
//!    `debugfs` command script (`sif`, `ea_set`, `mknod`).
//!
//! `debugfs` writes inodes directly and recomputes checksums, so the result is
//! byte-identical in ownership terms to a root-run extraction.
//!
//! Default APFS is case-insensitive, so an image containing both `FOO` and
//! `foo` cannot be staged in a directory. Those images (the golang official
//! image has case-differing kernel headers) use a second backend: create an
//! empty ext4 and populate it entirely through `debugfs` (`mkdir`, `write`,
//! `symlink`, `ln`, `mknod`, `sif`, `ea_set`). Names never touch the host
//! filesystem, so case collisions and other APFS name restrictions disappear.
//! `FLINTVM_DEBUGFS_POPULATE=1` forces this backend for testing.

use std::collections::HashSet;
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufReader, Write};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::error::{Error, Result};
use crate::flatten::normalize_path;

#[derive(Clone, Debug)]
pub struct ToolPaths {
    pub mke2fs: PathBuf,
    pub debugfs: PathBuf,
}

impl ToolPaths {
    /// Explicit overrides win. Release installs use their own tools; only
    /// source builds and older layouts should need system discovery.
    pub fn discover() -> Result<Self> {
        let mke2fs = flint_api::env::var_os("MKE2FS")
            .map(PathBuf::from)
            .or_else(|| {
                flint_api::share_dirs()
                    .into_iter()
                    .map(|dir| dir.join("mke2fs"))
                    .find(|tool| is_executable(tool))
            })
            .or_else(|| {
                [
                    "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs",
                    "/usr/local/opt/e2fsprogs/sbin/mke2fs",
                    "/opt/homebrew/sbin/mke2fs",
                    "/usr/local/sbin/mke2fs",
                    "/sbin/mke2fs",
                    "/usr/sbin/mke2fs",
                    "/usr/bin/mke2fs",
                ]
                .iter()
                .map(PathBuf::from)
                .find(|p| is_executable(p))
            })
            .or_else(|| find_in_path("mke2fs"))
            .ok_or_else(|| {
                Error::Other("mke2fs not found. Reinstall flintvm or set FLINTVM_MKE2FS".into())
            })?;

        if !is_executable(&mke2fs) {
            return Err(Error::Other(format!(
                "{} is missing or not executable",
                mke2fs.display()
            )));
        }
        let debugfs = flint_api::env::var_os("DEBUGFS")
            .map(PathBuf::from)
            .or_else(|| {
                let sibling = mke2fs.with_file_name("debugfs");
                is_executable(&sibling).then_some(sibling)
            })
            .or_else(|| find_in_path("debugfs"))
            .ok_or_else(|| {
                Error::Other(format!(
                    "debugfs not found next to {}; install e2fsprogs or set FLINTVM_DEBUGFS",
                    mke2fs.display()
                ))
            })?;

        if !is_executable(&debugfs) {
            return Err(Error::Other(format!(
                "{} is missing or not executable",
                debugfs.display()
            )));
        }
        Ok(ToolPaths { mke2fs, debugfs })
    }
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| is_executable(p))
}

/// A metadata fixup recorded from the flattened tar.
#[derive(Debug)]
struct Fixup {
    path: String,
    uid: u32,
    gid: u32,
    mtime: u64,
    xattrs: Vec<(String, PathBuf)>,
    device: Option<(char, u32, u32)>,
}

pub struct Ext4Build {
    pub entries: usize,
    /// `mke2fs-d` or `debugfs` (the case-collision fallback).
    pub backend: &'static str,
    pub mke2fs_ms: u64,
    pub fixup_ms: u64,
    pub disk_bytes: u64,
}

/// Populate `disk` (a pre-sized sparse file) from `tar`.
pub fn build_ext4(
    tar: &Path,
    disk: &Path,
    staging: &Path,
    xattr_dir: &Path,
    disk_bytes: u64,
    tools: &ToolPaths,
) -> Result<Ext4Build> {
    if let Some(parent) = disk.parent() {
        fs::create_dir_all(parent)?;
    }
    // Sparse file first; mke2fs fills the metadata and leaves free space holey.
    {
        let file = File::create(disk)?;
        file.set_len(disk_bytes)?;
        file.sync_all().ok();
    }

    let force_debugfs = flint_api::env::var_os("DEBUGFS_POPULATE").is_some();
    let use_debugfs = force_debugfs || (cfg!(target_os = "macos") && has_case_collisions(tar)?);

    if use_debugfs {
        let mke2fs_start = Instant::now();
        run_mke2fs(&tools.mke2fs, None, disk)?;
        let mke2fs_ms = mke2fs_start.elapsed().as_millis() as u64;

        let fixup_start = Instant::now();
        let entries = populate_with_debugfs(tar, disk, staging, tools)?;
        let fixup_ms = fixup_start.elapsed().as_millis() as u64;

        let mut perms = fs::metadata(disk)?.permissions();
        perms.set_mode(0o444);
        fs::set_permissions(disk, perms)?;
        return Ok(Ext4Build {
            entries,
            backend: "debugfs",
            mke2fs_ms,
            fixup_ms,
            disk_bytes,
        });
    }

    let (fixups, entries) = extract_flattened(tar, staging, xattr_dir)?;

    let mke2fs_start = Instant::now();
    run_mke2fs(&tools.mke2fs, Some(staging), disk)?;
    let mke2fs_ms = mke2fs_start.elapsed().as_millis() as u64;

    let fixup_start = Instant::now();
    apply_fixups(&tools.debugfs, disk, &fixups, xattr_dir)?;
    let fixup_ms = fixup_start.elapsed().as_millis() as u64;

    // The base disk is immutable by contract: per-VM disks are clones.
    let mut perms = fs::metadata(disk)?.permissions();
    perms.set_mode(0o444);
    fs::set_permissions(disk, perms)?;

    Ok(Ext4Build {
        entries,
        backend: "mke2fs-d",
        mke2fs_ms,
        fixup_ms,
        disk_bytes,
    })
}

fn run_mke2fs(mke2fs: &Path, staging: Option<&Path>, disk: &Path) -> Result<()> {
    let mut command = Command::new(mke2fs);
    let config = mke2fs.with_file_name("mke2fs.conf");
    if config.is_file() && std::env::var_os("MKE2FS_CONFIG").is_none() {
        command.env("MKE2FS_CONFIG", config);
    }
    command.args([
        "-t",
        "ext4",
        "-F",
        "-q",
        "-b",
        "4096",
        "-I",
        "256",
        "-m",
        "0",
        "-O",
        "^has_journal",
    ]);
    if let Some(staging) = staging {
        command.arg("-d").arg(staging);
    }
    let output = command.arg(disk).output().map_err(Error::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("__populate_fs_from_tar") {
            return Err(Error::Other(
                "this mke2fs lacks libarchive tar support; flint-image builds ext4 from a staging directory instead"
                    .into(),
            ));
        }
        return Err(Error::Tool {
            tool: mke2fs.to_path_buf(),
            stderr: format!(
                "{}{}",
                stderr,
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        });
    }
    Ok(())
}

/// True when two distinct tar paths differ only by ASCII/Unicode case.
fn has_case_collisions(tar_path: &Path) -> Result<bool> {
    let file = File::open(tar_path)?;
    let mut archive = tar::Archive::new(BufReader::new(file));
    let mut exact: HashSet<String> = HashSet::new();
    let mut folded: HashSet<String> = HashSet::new();
    for entry in archive.entries()? {
        let entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();
        let Some(rel) = normalize_path(&raw)? else {
            continue;
        };
        if !exact.insert(rel.clone()) {
            continue;
        }
        if !folded.insert(rel.to_lowercase()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Populate an empty ext4 entirely with `debugfs`, so image paths never touch
/// the host filesystem. Used when staging would collide on case-insensitive
/// APFS (and forced by `FLINTVM_DEBUGFS_POPULATE=1`).
fn populate_with_debugfs(
    tar_path: &Path,
    disk: &Path,
    work: &Path,
    tools: &ToolPaths,
) -> Result<usize> {
    let files_dir = work.join("files");
    let xattr_dir = work.join("xattrs");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&xattr_dir)?;

    let mut script = Script::default();
    let mut created_dirs: HashSet<String> = HashSet::new();
    created_dirs.insert("/".to_string());
    let mut entries = 0usize;
    let mut file_counter = 0usize;
    let mut xattr_counter = 0usize;

    let file = File::open(tar_path)?;
    let mut archive = tar::Archive::new(BufReader::with_capacity(1024 * 1024, file));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();
        let Some(rel) = normalize_path(&raw)? else {
            continue;
        };
        let path = format!("/{rel}");
        ensure_parents(&mut script, &mut created_dirs, &path)?;
        entries += 1;

        let header = entry.header();
        let etype = header.entry_type();
        let mode = header.mode().unwrap_or(0o644) & 0o7777;
        let uid = header.uid().unwrap_or(0) as u32;
        let gid = header.gid().unwrap_or(0) as u32;
        let mtime = header.mtime().unwrap_or(0);
        let major = header.device_major().ok().flatten().unwrap_or(0);
        let minor = header.device_minor().ok().flatten().unwrap_or(0);
        let xattrs = read_xattrs(&mut entry)?;
        let mut xattr_files = Vec::new();
        for (name, value) in xattrs {
            let host = xattr_dir.join(format!("{xattr_counter}.bin"));
            xattr_counter += 1;
            fs::write(&host, &value)?;
            xattr_files.push((name, host));
        }
        let q = quote_debugfs(&path);

        if etype.is_dir() {
            if created_dirs.insert(path.clone()) {
                script.line(&format!("mkdir {q}"))?;
            }
            push_meta(
                &mut script,
                &path,
                0o040000 | mode,
                uid,
                gid,
                mtime,
                &xattr_files,
            )?;
        } else if etype.is_symlink() {
            let target = entry
                .link_name()?
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            script.line(&format!("symlink {q} {}", quote_debugfs(&target)))?;
            push_meta(&mut script, &path, 0o120000 | mode, uid, gid, mtime, &[])?;
        } else if etype.is_hard_link() {
            let target = entry
                .link_name()?
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(target) = normalize_path(&target)? else {
                continue;
            };
            let target = format!("/{target}");
            script.line(&format!("ln {} {q}", quote_debugfs(&target)))?;
        } else if etype.is_file() || etype.is_contiguous() {
            let host = files_dir.join(format!("{file_counter}"));
            file_counter += 1;
            let mut out = File::create(&host)?;
            std::io::copy(&mut entry, &mut out)?;
            out.flush().ok();
            drop(out);
            script.line(&format!("write {} {q}", quote_host_path(&host)?))?;
            push_meta(
                &mut script,
                &path,
                0o100000 | mode,
                uid,
                gid,
                mtime,
                &xattr_files,
            )?;
        } else if etype.is_character_special() {
            script.line(&format!("mknod {q} c {major} {minor}"))?;
            push_meta(
                &mut script,
                &path,
                0o020000 | mode,
                uid,
                gid,
                mtime,
                &xattr_files,
            )?;
        } else if etype.is_block_special() {
            script.line(&format!("mknod {q} b {major} {minor}"))?;
            push_meta(
                &mut script,
                &path,
                0o060000 | mode,
                uid,
                gid,
                mtime,
                &xattr_files,
            )?;
        } else if etype.is_fifo() {
            // debugfs's `mknod NAME p` allocates an inode without a directory
            // entry, so create an empty file and switch its type bits.
            let host = files_dir.join("empty-fifo");
            if !host.is_file() {
                File::create(&host)?;
            }
            script.line(&format!("write {} {q}", quote_host_path(&host)?))?;
            push_meta(
                &mut script,
                &path,
                0o010000 | mode,
                uid,
                gid,
                mtime,
                &xattr_files,
            )?;
        } else {
            // Sockets cannot be represented in a base image.
            continue;
        }
    }

    let (stdout, stderr) = script.run(&tools.debugfs, disk, &work.join("populate.debugfs"))?;
    if stdout.contains("File exists")
        || stdout.contains("File not found")
        || stdout.contains("Invalid argument")
        || stdout.contains("while trying to open")
    {
        return Err(Error::Tool {
            tool: tools.debugfs.clone(),
            stderr: format!("{stderr}\n{}", tail(&stdout, 25)),
        });
    }
    Ok(entries)
}

fn ensure_parents(script: &mut Script, created: &mut HashSet<String>, path: &str) -> Result<()> {
    let rel = path.trim_start_matches('/');
    let parts: Vec<&str> = rel.split('/').collect();
    let mut current = String::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        current.push('/');
        current.push_str(part);
        if created.insert(current.clone()) {
            let q = quote_debugfs(&current);
            script.line(&format!("mkdir {q}"))?;
            push_meta(script, &current, 0o040755, 0, 0, 0, &[])?;
        }
    }
    Ok(())
}

fn push_meta(
    script: &mut Script,
    path: &str,
    mode_with_type: u32,
    uid: u32,
    gid: u32,
    mtime: u64,
    xattrs: &[(String, PathBuf)],
) -> Result<()> {
    let q = quote_debugfs(path);
    script.line(&format!("sif {q} mode 0{mode_with_type:o}"))?;
    script.line(&format!("sif {q} uid {uid}"))?;
    script.line(&format!("sif {q} gid {gid}"))?;
    script.line(&format!("sif {q} mtime {mtime}"))?;
    for (name, host) in xattrs {
        script.line(&format!(
            "ea_set -f {} {q} {}",
            quote_host_path(host)?,
            name
        ))?;
    }
    Ok(())
}

fn extract_flattened(
    tar_path: &Path,
    staging: &Path,
    xattr_dir: &Path,
) -> Result<(Vec<Fixup>, usize)> {
    fs::create_dir_all(staging)?;
    fs::create_dir_all(xattr_dir)?;
    let file = File::open(tar_path)?;
    let mut archive = tar::Archive::new(BufReader::with_capacity(1024 * 1024, file));
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(false);

    let mut fixups = Vec::new();
    let mut seen_case_folded: HashSet<String> = HashSet::new();
    let mut xattr_counter = 0usize;
    let mut entries = 0usize;
    let case_sensitive_fs = flint_api::env::var_os("CASE_SENSITIVE_STORE").is_some();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();
        let Some(rel) = normalize_path(&raw)? else {
            continue;
        };
        entries += 1;

        if !case_sensitive_fs && cfg!(target_os = "macos") {
            let folded = rel.to_lowercase();
            if !seen_case_folded.insert(folded) {
                return Err(Error::Other(format!(
                    "image has paths that collide on a case-insensitive filesystem (APFS): {rel:?}"
                )));
            }
        }

        let header = entry.header();
        let etype = header.entry_type();
        let uid = header.uid().unwrap_or(0) as u32;
        let gid = header.gid().unwrap_or(0) as u32;
        let mtime = header.mtime().unwrap_or(0);
        let device = if etype.is_character_special() {
            Some((
                'c',
                header.device_major().ok().flatten().unwrap_or(0),
                header.device_minor().ok().flatten().unwrap_or(0),
            ))
        } else if etype.is_block_special() {
            Some((
                'b',
                header.device_major().ok().flatten().unwrap_or(0),
                header.device_minor().ok().flatten().unwrap_or(0),
            ))
        } else {
            None
        };
        let xattrs = read_xattrs(&mut entry)?;

        if device.is_none() {
            if let Some(parent) = Path::new(&rel).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(staging.join(parent))?;
            }
            let unpacked = entry.unpack_in(staging)?;
            if !unpacked {
                return Err(Error::Other(format!(
                    "tar entry {rel:?} escaped the staging directory"
                )));
            }
        }

        // Write xattr payloads to files for `debugfs ea_set -f`.
        let mut xattr_files = Vec::new();
        for (name, value) in xattrs {
            let file = xattr_dir.join(format!("{xattr_counter}.bin"));
            xattr_counter += 1;
            fs::write(&file, &value)?;
            xattr_files.push((name, file));
        }

        fixups.push(Fixup {
            path: format!("/{rel}"),
            uid,
            gid,
            mtime,
            xattrs: xattr_files,
            device,
        });
    }

    // mke2fs creates / as 0:0 already, but be explicit in case a layer changed
    // root metadata.
    fixups.push(Fixup {
        path: "/".to_string(),
        uid: 0,
        gid: 0,
        mtime: 0,
        xattrs: Vec::new(),
        device: None,
    });
    Ok((fixups, entries))
}

fn read_xattrs(entry: &mut tar::Entry<'_, BufReader<File>>) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(extensions) = entry.pax_extensions()? {
        for ext in extensions {
            let ext = ext?;
            let key = ext.key_bytes();
            let name = if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
                name
            } else if let Some(name) = key.strip_prefix(b"LIBARCHIVE.xattr.") {
                name
            } else {
                continue;
            };
            let name = String::from_utf8_lossy(name).into_owned();
            if keep_xattr(&name)? {
                out.push((name, ext.value_bytes().to_vec()));
            }
        }
    }
    Ok(out)
}

fn apply_fixups(debugfs: &Path, disk: &Path, fixups: &[Fixup], xattr_dir: &Path) -> Result<()> {
    let mut script = Script::default();
    for fixup in fixups {
        let path = quote_debugfs(&fixup.path);
        script.line(&format!("sif {path} uid {}", fixup.uid))?;
        script.line(&format!("sif {path} gid {}", fixup.gid))?;
        if fixup.mtime != 0 {
            script.line(&format!("sif {path} mtime {}", fixup.mtime))?;
        }
        for (name, file) in &fixup.xattrs {
            script.line(&format!(
                "ea_set -f {} {path} {}",
                quote_host_path(file)?,
                name
            ))?;
        }
        if let Some((kind, major, minor)) = fixup.device {
            script.line(&format!("mknod {path} {kind} {major} {minor}"))?;
        }
    }
    let (stdout, stderr) = script.run(debugfs, disk, &xattr_dir.join("fixups.debugfs"))?;
    // debugfs reports per-command failures on stdout but still exits 0.
    if stdout.contains("File not found by ext2_lookup")
        || stdout.contains("while trying to open")
        || stderr.contains("Illegal")
    {
        return Err(Error::Tool {
            tool: debugfs.to_path_buf(),
            stderr: format!("{stderr}\n{}", tail(&stdout, 20)),
        });
    }
    Ok(())
}

fn tail(text: &str, lines: usize) -> String {
    text.lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `debugfs` command script. debugfs can run host commands and read and write host files, and
/// names in it come from the image, so every line goes through [`Script::line`].
#[derive(Default)]
struct Script(String);

impl Script {
    /// debugfs reads a script in pieces of `BUFSIZ` (1024 on macOS) bytes and takes the rest of a
    /// longer line as another command.
    const MAX_LINE: usize = 1000;

    fn line(&mut self, line: &str) -> Result<()> {
        if line.len() >= Self::MAX_LINE || line.contains(char::is_control) {
            return Err(Error::Other(format!(
                "cannot build this image: a path or link in it is too long or has control characters: {:?}",
                line.chars().take(120).collect::<String>()
            )));
        }
        self.0.push_str(line);
        self.0.push('\n');
        Ok(())
    }

    /// Run the script on `disk`. Returns stdout and stderr.
    fn run(&self, debugfs: &Path, disk: &Path, script_path: &Path) -> Result<(String, String)> {
        fs::write(script_path, &self.0)?;
        let output = debugfs_command(debugfs)
            .arg("-w")
            .arg("-f")
            .arg(script_path)
            .arg(disk)
            .output()
            .map_err(Error::Io)?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            return Err(Error::Tool {
                tool: debugfs.to_path_buf(),
                stderr: format!("{stderr}\n{}", tail(&stdout, 25)),
            });
        }
        Ok((stdout, stderr))
    }
}

/// debugfs, unable to start other programs or use the network. The checks in [`Script`] come
/// first; this limits what a mistake in them could do.
fn debugfs_command(debugfs: &Path) -> Command {
    let sandbox = Path::new("/usr/bin/sandbox-exec");
    if cfg!(target_os = "macos") && sandbox.is_file() {
        let mut command = Command::new(sandbox);
        command
            .arg("-p")
            .arg("(version 1)(allow default)(deny process-fork)(deny network*)")
            .arg(debugfs);
        command
    } else {
        Command::new(debugfs)
    }
}

/// One argument of a debugfs command: in quotes, a quote is doubled and a backslash is itself.
fn quote_debugfs(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

fn quote_host_path(path: &Path) -> Result<String> {
    path.to_str()
        .map(quote_debugfs)
        .ok_or_else(|| Error::Other(format!("path is not UTF-8: {}", path.display())))
}

/// Whether to write an extended attribute to the disk. Attributes that Linux has no namespace for
/// (`com.apple.*` in an archive made on a Mac) are left out; a malformed name is an error.
fn keep_xattr(name: &str) -> Result<bool> {
    if name.is_empty()
        || name.len() > 255
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:@+/".contains(&b))
    {
        return Err(Error::Other(format!(
            "unsupported extended attribute name in image: {:?}",
            name.chars().take(80).collect::<String>()
        )));
    }
    Ok(["user.", "security.", "trusted.", "system."]
        .iter()
        .any(|namespace| name.starts_with(namespace)))
}

/// Pick the image size: content plus a little filesystem overhead and the
/// configured headroom, but never below the default (2 GiB for flintvm).
pub fn choose_disk_size(
    content_bytes: u64,
    requested: Option<u64>,
    headroom: u64,
    default_size: u64,
) -> Result<u64> {
    let overhead = content_bytes / 8;
    let needed = content_bytes
        .saturating_add(overhead)
        .saturating_add(headroom);
    let chosen = match requested {
        Some(size) if size < needed => {
            return Err(Error::Other(format!(
                "requested disk size {} MiB is too small for this image (need at least {} MiB)",
                size / (1024 * 1024),
                needed.div_ceil(1024 * 1024)
            )));
        }
        Some(size) => size,
        None => default_size.max(needed),
    };
    // mke2fs works best on whole MiB sizes.
    const MIB: u64 = 1024 * 1024;
    Ok(chosen.div_ceil(MIB) * MIB)
}

/// Clone a base disk to a per-VM writable disk.
///
/// On APFS this is `clonefile(2)`: instant and copy-on-write. Anywhere else
/// (non-APFS volume, Linux dev host) it falls back to a regular copy, and the
/// destination is made writable.
pub fn clone_disk(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        fs::remove_file(dst)?;
    }

    #[cfg(target_os = "macos")]
    {
        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| Error::Other("source path contains a NUL byte".into()))?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| Error::Other("destination path contains a NUL byte".into()))?;
        // SAFETY: both C strings are valid and NUL-terminated.
        let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
        if rc == 0 {
            let mut perms = fs::metadata(dst)?.permissions();
            perms.set_mode(0o644);
            fs::set_permissions(dst, perms)?;
            return Ok(());
        }
        // ENOTSUP / EXDEV / EPERM: fall through to a byte copy. Keep the errno
        // for the error message if the copy also fails.
    }

    fs::copy(src, dst)?;
    let mut perms = fs::metadata(dst)?.permissions();
    perms.set_mode(0o644);
    fs::set_permissions(dst, perms)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_size_default_is_two_gib() {
        assert_eq!(
            choose_disk_size(10 * 1024 * 1024, None, 256 * 1024 * 1024, 2 << 30).unwrap(),
            2 << 30
        );
    }

    #[test]
    fn disk_size_grows_for_large_content() {
        let content = 3 * 1024 * 1024 * 1024u64;
        let size = choose_disk_size(content, None, 256 * 1024 * 1024, 2 << 30).unwrap();
        assert!(size > content);
        assert_eq!(size % (1024 * 1024), 0);
    }

    #[test]
    fn rejects_too_small_request() {
        assert!(choose_disk_size(1024 * 1024 * 1024, Some(64 * 1024 * 1024), 0, 0).is_err());
    }

    #[test]
    #[ignore = "needs e2fsprogs and writes a sparse image"]
    fn debugfs_populator_handles_case_collisions_hardlinks_and_xattrs() {
        use crate::tarwrite::{Kind, TarEntry, TarWriter};

        let tmp = tempfile::tempdir().unwrap();
        let tar_path = tmp.path().join("rootfs.tar");
        let mut writer = TarWriter::new(File::create(&tar_path).unwrap());
        let foo = b"foo";
        let upper = b"FOO";
        let mut foo_reader: &[u8] = foo;
        let mut upper_reader: &[u8] = upper;
        writer
            .append(TarEntry {
                path: "a",
                kind: Kind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000,
                link: None,
                xattrs: &[],
                device: None,
                data: None,
                size: 0,
            })
            .unwrap();
        writer
            .append(TarEntry {
                path: "a/foo",
                kind: Kind::Regular,
                mode: 0o640,
                uid: 1000,
                gid: 1000,
                mtime: 1_700_000_000,
                link: None,
                xattrs: &[("user.test".to_string(), b"v".to_vec())],
                device: None,
                data: Some(&mut foo_reader),
                size: foo.len() as u64,
            })
            .unwrap();
        writer
            .append(TarEntry {
                path: "a/FOO",
                kind: Kind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000,
                link: None,
                xattrs: &[],
                device: None,
                data: Some(&mut upper_reader),
                size: upper.len() as u64,
            })
            .unwrap();
        writer
            .append(TarEntry {
                path: "a/link",
                kind: Kind::Symlink,
                mode: 0o777,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000,
                link: Some("foo"),
                xattrs: &[],
                device: None,
                data: None,
                size: 0,
            })
            .unwrap();
        writer
            .append(TarEntry {
                path: "a/hard",
                kind: Kind::Hardlink,
                mode: 0o640,
                uid: 1000,
                gid: 1000,
                mtime: 1_700_000_000,
                link: Some("a/foo"),
                xattrs: &[],
                device: None,
                data: None,
                size: 0,
            })
            .unwrap();
        writer.finish().unwrap();

        let tools = ToolPaths::discover().unwrap();
        let disk = tmp.path().join("disk.ext4");
        let file = File::create(&disk).unwrap();
        file.set_len(32 * 1024 * 1024).unwrap();
        drop(file);
        run_mke2fs(&tools.mke2fs, None, &disk).unwrap();
        populate_with_debugfs(&tar_path, &disk, &tmp.path().join("work"), &tools).unwrap();

        let run = |request: &str| {
            let output = Command::new(&tools.debugfs)
                .arg("-R")
                .arg(request)
                .arg(&disk)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let listing = run("ls -l /a");
        assert!(listing.contains("foo"), "{listing}");
        assert!(listing.contains("FOO"), "{listing}");
        assert!(listing.contains("link"), "{listing}");
        let foo_stat = run("stat /a/foo");
        let hard_stat = run("stat /a/hard");
        let inode = |text: &str| -> String {
            text.split("Inode:")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(inode(&foo_stat), inode(&hard_stat));
        assert!(foo_stat.contains("Mode:  0640"), "{foo_stat}");
        let attrs = run("ea_list /a/foo");
        assert!(attrs.contains("user.test"), "{attrs}");
    }

    #[test]
    #[ignore = "needs e2fsprogs and writes a sparse image"]
    fn xattrs_survive_ext4_build() {
        use crate::tarwrite::{Kind, TarEntry, TarWriter};
        let tmp = tempfile::tempdir().unwrap();
        let tar_path = tmp.path().join("rootfs.tar");
        let mut writer = TarWriter::new(File::create(&tar_path).unwrap());
        let bytes = b"hello";
        let mut reader: &[u8] = bytes;
        writer
            .append(TarEntry {
                path: "usr/bin/capbin",
                kind: Kind::Regular,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000,
                link: None,
                xattrs: &[("security.capability".to_string(), vec![1, 2, 3, 4])],
                device: None,
                data: Some(&mut reader),
                size: bytes.len() as u64,
            })
            .unwrap();
        writer.finish().unwrap();

        let tools = ToolPaths::discover().unwrap();
        let disk = tmp.path().join("disk.ext4");
        build_ext4(
            &tar_path,
            &disk,
            &tmp.path().join("staging"),
            &tmp.path().join("xattrs"),
            16 * 1024 * 1024,
            &tools,
        )
        .unwrap();
        let output = Command::new(&tools.debugfs)
            .arg("-R")
            .arg("ea_list /usr/bin/capbin")
            .arg(&disk)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("security.capability"), "ea_list: {text}");
    }

    #[test]
    fn debugfs_arguments_are_quoted() {
        assert_eq!(quote_debugfs("/a b"), "\"/a b\"");
        assert_eq!(quote_debugfs("/a\"b"), "\"/a\"\"b\"");
        assert_eq!(quote_debugfs("/a\\x2db"), "\"/a\\x2db\"");
    }

    #[test]
    fn a_script_line_stays_one_command() {
        let mut script = Script::default();
        script.line("mkdir \"/ok\"").unwrap();
        for bad in [
            format!("mkdir \"/{}\"", "a/".repeat(600)),
            "mkdir \"/a\nb\"".to_string(),
            "mkdir \"/a\rb\"".to_string(),
            "mkdir \"/a\0b\"".to_string(),
        ] {
            assert!(script.line(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(script.0, "mkdir \"/ok\"\n");
    }

    #[test]
    fn xattr_names_are_checked() {
        assert!(keep_xattr("security.capability").unwrap());
        assert!(keep_xattr("user.a-b:c").unwrap());
        assert!(!keep_xattr("com.apple.provenance").unwrap());
        for bad in ["", "user.a\nb", "user.a b", "user.a\"b", "user.\u{e9}"] {
            assert!(keep_xattr(bad).is_err(), "{bad:?}");
        }
        assert!(keep_xattr(&format!("user.{}", "a".repeat(300))).is_err());
    }

    /// A tar with one empty file (or symlink) and one attribute.
    fn hostile_tar(dir: &Path, path: &str, link: Option<&str>, xattr: &str) -> PathBuf {
        use crate::tarwrite::{Kind, TarEntry, TarWriter};
        let tar_path = dir.join("rootfs.tar");
        let mut writer = TarWriter::new(File::create(&tar_path).unwrap());
        let mut data: &[u8] = b"";
        writer
            .append(TarEntry {
                path,
                kind: if link.is_some() {
                    Kind::Symlink
                } else {
                    Kind::Regular
                },
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 1_700_000_000,
                link,
                xattrs: &[(xattr.to_string(), b"v".to_vec())],
                device: None,
                data: if link.is_some() {
                    None
                } else {
                    Some(&mut data)
                },
                size: 0,
            })
            .unwrap();
        writer.finish().unwrap();
        tar_path
    }

    /// Both backends refuse the image before debugfs starts: the tool here records that it ran.
    #[test]
    fn hostile_names_never_reach_debugfs() {
        let long = "a/".repeat(600);
        for (path, link, xattr) in [
            ("f", None, "user.a\nmkdir /injected"),
            ("f", None, "user.a mkdir"),
            ("l", Some(long.as_str()), "user.ok"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let ran = tmp.path().join("ran");
            let tool = tmp.path().join("debugfs");
            fs::write(&tool, format!("#!/bin/sh\n: > '{}'\n", ran.display())).unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
            let tar_path = hostile_tar(tmp.path(), path, link, xattr);
            let tools = ToolPaths {
                mke2fs: tool.clone(),
                debugfs: tool,
            };
            let disk = tmp.path().join("disk");
            assert!(
                populate_with_debugfs(&tar_path, &disk, &tmp.path().join("w"), &tools).is_err()
            );
            if link.is_none() {
                let (staging, xattrs) = (tmp.path().join("s"), tmp.path().join("x"));
                assert!(extract_flattened(&tar_path, &staging, &xattrs).is_err());
            }
            assert!(!ran.exists(), "debugfs ran for {path:?} {xattr:?}");
        }
    }

    #[test]
    #[ignore = "needs e2fsprogs and writes a sparse image"]
    fn unusual_names_survive_both_backends() {
        let tools = ToolPaths::discover().unwrap();
        for name in ["a\\x2db", "a\"b", "a b", "!a", "\u{e9}t\u{e9}"] {
            let tmp = tempfile::tempdir().unwrap();
            let tar_path = hostile_tar(tmp.path(), name, None, "user.ok");
            for debugfs_only in [true, false] {
                let disk = tmp.path().join(format!("disk-{debugfs_only}"));
                File::create(&disk).unwrap().set_len(16 << 20).unwrap();
                let work = tmp.path().join(format!("work-{debugfs_only}"));
                if debugfs_only {
                    run_mke2fs(&tools.mke2fs, None, &disk).unwrap();
                    populate_with_debugfs(&tar_path, &disk, &work, &tools).unwrap();
                } else {
                    let xattrs = tmp.path().join("xattrs");
                    build_ext4(&tar_path, &disk, &work, &xattrs, 16 << 20, &tools).unwrap();
                }
                let output = Command::new(&tools.debugfs)
                    .arg("-R")
                    .arg(format!("ea_list {}", quote_debugfs(&format!("/{name}"))))
                    .arg(&disk)
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(text.contains("user.ok"), "{name:?} {debugfs_only}: {text}");
            }
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn debugfs_cannot_start_programs() {
        let output = debugfs_command(Path::new("/bin/sh"))
            .args(["-c", "/usr/bin/true; echo status $?"])
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&output.stdout).contains("status 0"));
    }
}
