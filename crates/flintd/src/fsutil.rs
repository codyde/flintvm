//! Filesystem helpers: APFS copy-on-write clones for VM disks and snapshot
//! trees, plus directory sizing and log tails.

use std::io;
use std::path::Path;

/// Open a file in a VM's own directory. The VMM process writes to that directory, so a VMM that
/// was taken over could leave a link to another file of this user there: refuse symlinks, hard
/// links and anything that is not a regular file. Truncate the result, if needed, after this check.
pub fn open_private(path: &Path, options: &mut std::fs::OpenOptions) -> io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // O_NONBLOCK: do not wait for the other end of a FIFO. Regular files ignore it.
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => io::Error::other(format!("{} is a symlink", path.display())),
            _ => e,
        })?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() > 1 {
        return Err(io::Error::other(format!(
            "{} is not a regular file with a single name",
            path.display()
        )));
    }
    Ok(file)
}

/// Create a directory that only this user can enter, or check the one that is there. The default
/// run directory is in /tmp, where another user of the Mac could have made it first.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a directory of this user", path.display()),
        ));
    }
    if meta.mode() & 0o7777 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// [`open_private`] for reading.
pub fn read_private(path: &Path) -> io::Result<std::fs::File> {
    open_private(path, std::fs::OpenOptions::new().read(true))
}

/// Create a file in a VM's own directory, or empty the one that is there.
pub fn create_private(path: &Path) -> io::Result<std::fs::File> {
    let file = open_private(path, std::fs::OpenOptions::new().write(true).create(true))?;
    file.set_len(0)?;
    Ok(file)
}

/// Clone a file out of a VM's own directory, with the checks of [`open_private`].
pub fn clone_private_file(src: &Path, dst: &Path) -> io::Result<()> {
    let mut from = read_private(src)?;
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let cdst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // Clones the file that was checked, whatever has its name now.
        let rc = unsafe { libc::fclonefileat(from.as_raw_fd(), libc::AT_FDCWD, cdst.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
    }
    let mode = from.metadata()?.permissions();
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    io::copy(&mut from, &mut to)?;
    to.set_permissions(mode)
}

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
/// store). Files are cloned where the filesystem allows it. A snapshot has no links in it; one that
/// does was tampered with, and is refused.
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
            clone_private_file(&from, &to)?;
        } else if ty.is_symlink() {
            return Err(io::Error::other(format!("{} is a symlink", from.display())));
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
    let mut data = Vec::new();
    io::Read::read_to_end(&mut read_private(path)?, &mut data)?;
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
    fn files_of_a_vm_are_not_opened_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"host secret").unwrap();
        let soft = dir.path().join("soft.log");
        std::os::unix::fs::symlink(&secret, &soft).unwrap();
        let hard_target = dir.path().join("other");
        std::fs::write(&hard_target, b"host other").unwrap();
        let hard = dir.path().join("hard.log");
        std::fs::hard_link(&hard_target, &hard).unwrap();
        for path in [&soft, &hard] {
            assert!(read_private(path).is_err());
            assert!(create_private(path).is_err());
            assert!(tail_lines(path, 10).is_err());
            assert!(clone_private_file(path, &dir.path().join("copy")).is_err());
            assert!(!dir.path().join("copy").exists());
        }
        assert_eq!(std::fs::read(&secret).unwrap(), b"host secret");
        assert_eq!(std::fs::read(&hard_target).unwrap(), b"host other");

        let log = dir.path().join("vmm.log");
        std::fs::write(&log, b"old").unwrap();
        create_private(&log).unwrap();
        assert_eq!(std::fs::read(&log).unwrap(), b"");
    }

    #[test]
    fn a_snapshot_with_a_link_in_it_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"host secret").unwrap();
        for hard in [false, true] {
            let snap = dir.path().join(format!("snap{hard}"));
            std::fs::create_dir(&snap).unwrap();
            if hard {
                std::fs::hard_link(&secret, snap.join("disk.img")).unwrap();
            } else {
                std::os::unix::fs::symlink(&secret, snap.join("disk.img")).unwrap();
            }
            let out = dir.path().join(format!("out{hard}"));
            assert!(clone_dir(&snap, &out).is_err());
            assert!(!out.join("disk.img").exists());
        }
    }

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

    #[test]
    fn a_private_dir_is_ours_and_closed_to_others() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let dir = tmp.path().join("a/run");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
        // Owned by root.
        assert!(ensure_private_dir(Path::new("/usr")).is_err());
    }
}
