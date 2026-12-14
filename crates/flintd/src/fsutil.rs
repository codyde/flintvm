//! Filesystem helpers: APFS copy-on-write clones for VM disks and snapshot
//! trees, plus directory sizing and log tails.

use std::io;
use std::path::Path;

/// Clone a file. On APFS this is a metadata-only CoW clone (`clonefile`); on
/// other filesystems it falls back to a copy.
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let csrc = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let cdst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        let rc = unsafe { libc::clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
        // Cross-device or non-APFS: fall through to a copy.
        if dst.exists() {
            let _ = std::fs::remove_file(dst);
        }
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

/// Recursively clone a directory (used to copy a snapshot chain into a fork's
/// store). Files are cloned where the filesystem allows it.
pub fn clone_dir(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            clone_dir(&from, &to)?;
        } else if ty.is_file() {
            clone_file(&from, &to)?;
        } else if ty.is_symlink() {
            #[cfg(unix)]
            {
                let target = std::fs::read_link(&from)?;
                let _ = std::fs::remove_file(&to);
                std::os::unix::fs::symlink(target, &to)?;
            }
        }
    }
    Ok(())
}

/// Allocated bytes on disk for a file or tree (APFS aware via st_blocks).
pub fn dir_allocated(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        let mut total = 0;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                total += dir_allocated(&entry.path());
            }
        }
        total
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            meta.blocks().saturating_mul(512)
        }
        #[cfg(not(unix))]
        {
            meta.len()
        }
    }
}

pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

/// Last `n` lines of a file (whole file if shorter).
pub fn tail_lines(path: &Path, n: usize) -> io::Result<String> {
    let data = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&data);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.bin");
        std::fs::write(&src, vec![7u8; 4096]).unwrap();
        let dst = dir.path().join("sub/b.bin");
        clone_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), std::fs::read(&src).unwrap());
        assert_eq!(dir_size(dir.path()), 8192);
    }

    #[test]
    fn clone_dir_recurses() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("snap");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("manifest.json"), b"{}").unwrap();
        std::fs::write(src.join("nested/mem"), b"x").unwrap();
        let dst = dir.path().join("copy");
        clone_dir(&src, &dst).unwrap();
        assert!(dst.join("manifest.json").exists());
        assert!(dst.join("nested/mem").exists());
    }

    #[test]
    fn tail_reads_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("log");
        std::fs::write(&p, "1\n2\n3\n").unwrap();
        assert_eq!(tail_lines(&p, 2).unwrap(), "2\n3\n");
    }
}
