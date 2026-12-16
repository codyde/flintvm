//! Small filesystem primitives for the plugin manager: private directories,
//! atomic replace (write a temp file, fsync, rename, fsync the directory),
//! a non-blocking per-plugin lock, and random installation IDs.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result, code};

fn io(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::new(
        code::STATE_INVALID,
        format!("cannot {what} {}: {e}", path.display()),
    )
}

/// Create `path` (and parents) as directories with mode 0700. Refuses a
/// symlink in place of the final directory.
pub fn private_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Error::new(
                code::PATH_UNSAFE,
                format!("{} exists and is not a directory", path.display()),
            ));
        }
        return Ok(());
    }
    std::fs::create_dir_all(path).map_err(|e| io("create", path, e))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| io("set permissions on", path, e))
}

/// Atomically replace `path` with `bytes` at `mode`: no reader ever sees a
/// partial file, and a crash leaves either the old or the new contents.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        random_hex(6)
    ));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| io("create", &tmp, e))?;
    let res = (|| {
        f.write_all(bytes)?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok::<_, std::io::Error>(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(io("write", path, e));
    }
    Ok(())
}

/// Remove a file if present.
pub fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io("remove", path, e)),
    }
}

/// Remove a directory tree if present, never following a symlink at `path`.
pub fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io("inspect", path, e)),
        Ok(m) if m.file_type().is_symlink() || m.is_file() => remove_file(path),
        Ok(_) => std::fs::remove_dir_all(path).map_err(|e| io("remove", path, e)),
    }
}

/// An exclusive, non-blocking lock on a plugin directory, released on drop
/// (and by the kernel if the process dies).
pub struct Lock {
    _file: File,
    pub path: PathBuf,
}

pub fn lock(path: &Path, name: &str) -> Result<Lock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| io("open", path, e))?;
    // SAFETY: flock on a valid, owned descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(Error::new(
            code::PLUGIN_BUSY,
            format!("another flintvm command is changing {name}"),
        )
        .hint("wait for it to finish, then retry"));
    }
    Ok(Lock {
        _file: file,
        path: path.to_path_buf(),
    })
}

/// `n` random bytes as hex, from the OS.
pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    let ok = File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf))
        .is_ok();
    if !ok {
        // Never expected on macOS or Linux; fall back to time and pid.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (t >> ((i % 16) * 8)) as u8 ^ std::process::id() as u8;
        }
    }
    hex::encode(buf)
}

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    crate::index::now_unix()
}

/// sha256 hex of a file's contents, streamed.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    // Large reads: guest images run to gigabytes.
    let mut f = std::io::BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}
