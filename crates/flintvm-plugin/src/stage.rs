//! Download pinned artifacts into a private staging directory and verify them:
//! exact size (when declared), SHA-256, then file type and architecture.
//! File names come from validated artifact IDs, never from URLs; files are
//! created exclusively with `O_NOFOLLOW`, so a planted symlink or existing
//! file in the staging directory fails the download instead of being followed.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result, code};
use crate::fetch::Fetch;
use crate::manifest::{Artifact, ArtifactKind};
use crate::url::HttpsUrl;

/// Upper bounds when a manifest does not declare `size`.
pub const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_GUEST_IMAGE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verified {
    pub id: String,
    pub bytes: u64,
    pub sha256: String,
    /// What the bytes are, e.g. `Mach-O arm64 executable`.
    pub detected: String,
}

/// Something to report while staging, for progress output.
pub enum Progress<'a> {
    Downloading {
        artifact: &'a Artifact,
        index: usize,
        total: usize,
    },
    Verified(&'a Verified),
}

struct Hashing<'a> {
    file: &'a mut File,
    hasher: Sha256,
}

impl Write for Hashing<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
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

/// Download and verify every artifact into `dir`, which must be a private
/// directory the caller created (and will remove). Stops at the first
/// failure; partial files stay inside `dir`.
pub fn stage_all(
    artifacts: &[Artifact],
    fetcher: &dyn Fetch,
    dir: &Path,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Vec<Verified>> {
    let mut out = Vec::new();
    for (i, a) in artifacts.iter().enumerate() {
        progress(Progress::Downloading {
            artifact: a,
            index: i + 1,
            total: artifacts.len(),
        });
        let v = stage_one(a, fetcher, dir)?;
        progress(Progress::Verified(&v));
        out.push(v);
    }
    Ok(out)
}

pub fn stage_one(a: &Artifact, fetcher: &dyn Fetch, dir: &Path) -> Result<Verified> {
    let url = HttpsUrl::field("artifact url", &a.url)?;
    let cap = a.size.unwrap_or(match a.kind {
        ArtifactKind::Executable => MAX_EXECUTABLE_BYTES,
        ArtifactKind::GuestExt4 => MAX_GUEST_IMAGE_BYTES,
    });
    let partial: PathBuf = dir.join(format!("{}.partial", a.id));
    let mut file = create_exclusive(&partial)?;
    let mut sink = Hashing {
        file: &mut file,
        hasher: Sha256::new(),
    };
    let bytes = fetcher.fetch(&url, cap, &mut sink).map_err(|e| {
        if e.code == code::FETCH_TOO_LARGE && a.size.is_some() {
            Error::new(
                code::ARTIFACT_SIZE_MISMATCH,
                format!(
                    "artifact {} is larger than its declared size {} bytes",
                    a.id, cap
                ),
            )
        } else {
            e
        }
    })?;
    let digest = hex::encode(sink.hasher.finalize());
    if let Some(size) = a.size
        && bytes != size
    {
        return Err(Error::new(
            code::ARTIFACT_SIZE_MISMATCH,
            format!(
                "artifact {} is {bytes} bytes; the manifest pins {size}",
                a.id
            ),
        )
        .hint("the download was truncated or replaced; nothing was installed"));
    }
    if digest != a.sha256 {
        return Err(Error::new(
            code::ARTIFACT_HASH_MISMATCH,
            format!(
                "artifact {} from {url} has sha256 {digest}; the signed manifest pins {}",
                a.id, a.sha256
            ),
        )
        .hint("the file on the server is not the one the publisher signed; do not install it"));
    }
    file.sync_all()
        .map_err(|e| staging_error("cannot sync download", e))?;
    let detected = detect(a, &mut file, bytes)?;
    let final_path = dir.join(&a.id);
    std::fs::rename(&partial, &final_path)
        .map_err(|e| staging_error("cannot finish download", e))?;
    Ok(Verified {
        id: a.id.clone(),
        bytes,
        sha256: digest,
        detected,
    })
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
