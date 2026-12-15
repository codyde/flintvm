//! Agent-managed per-workspace secrets.
//!
//! Secrets arrive over vsock from flintvmd and never live on the VM disk:
//! they are kept in this process's memory (as defaults for every exec's
//! environment) and mirrored as 0600 files under `/run/secrets` (tmpfs).
//! flintvmd clears them before memory snapshots and re-injects on resume, and
//! clears them on fork restores unless `--keep-secrets` was asked for.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn store() -> &'static Mutex<BTreeMap<String, String>> {
    static STORE: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn dir() -> PathBuf {
    std::env::var_os("FLINT_SECRETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/secrets"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && !name.starts_with('-')
}

fn write_files(dir: &Path, old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        // Non-init/test contexts may not be able to create /run/secrets; the
        // in-memory env copy still works.
        if crate::init::is_init() {
            crate::init::console(&format!("secrets dir {}: {e}", dir.display()));
        }
        return;
    }
    let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
    for name in old.keys() {
        if valid_name(name) {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
    for (name, value) in new {
        if !valid_name(name) {
            continue;
        }
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = f.write_all(value.as_bytes());
                let _ = std::fs::set_permissions(
                    &path,
                    std::os::unix::fs::PermissionsExt::from_mode(0o600),
                );
            }
            Err(e) => {
                if crate::init::is_init() {
                    crate::init::console(&format!("secret {name}: {e}"));
                }
            }
        }
    }
}

/// E2E-only hook: when this file exists, clearing secrets fails. Lets the
/// macOS e2e exercise the daemon's fail-closed scrub check with a real VM,
/// without shipping a separate fake agent image.
const TEST_SCRUB_BLOCK: &str = "/run/flint-test-secrets-stuck";

/// Replace the managed secret set (empty clears) and rewrite `/run/secrets`.
pub fn apply(new: BTreeMap<String, String>) -> std::io::Result<()> {
    if new.is_empty() && Path::new(TEST_SCRUB_BLOCK).exists() {
        return Err(std::io::Error::other(
            "test hook: secret scrub is blocked by /run/flint-test-secrets-stuck",
        ));
    }
    let mut g = store().lock().unwrap_or_else(|e| e.into_inner());
    write_files(&dir(), &g, &new);
    *g = new;
    Ok(())
}

fn count_entries(dir: &Path) -> std::io::Result<usize> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(entries.filter_map(|e| e.ok()).count()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Residual secret state for the daemon's pre-snapshot confirmation:
/// `(map_entries, /run/secrets_entries)`.
pub fn status() -> std::io::Result<(usize, usize)> {
    let count = store().lock().unwrap_or_else(|e| e.into_inner()).len();
    Ok((count, count_entries(&dir())?))
}

/// Current secrets as env defaults for exec.
pub fn env() -> BTreeMap<String, String> {
    store().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_private_and_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-secrets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut old = BTreeMap::new();
        old.insert("OLD".to_string(), "gone".to_string());
        let mut new = BTreeMap::new();
        new.insert("API_KEY".to_string(), "s3cret".to_string());
        new.insert("../evil".to_string(), "nope".to_string());
        write_files(&dir, &old, &new);
        assert_eq!(
            std::fs::read_to_string(dir.join("API_KEY")).unwrap(),
            "s3cret"
        );
        assert!(!dir.join("OLD").exists());
        assert!(!dir.join("../evil").exists());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("API_KEY"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_counts_directory_entries() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-secrets-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert_eq!(count_entries(&dir).unwrap(), 0);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(count_entries(&dir).unwrap(), 0);
        std::fs::write(dir.join("A"), b"1").unwrap();
        std::fs::write(dir.join("B"), b"2").unwrap();
        assert_eq!(count_entries(&dir).unwrap(), 2);
        std::fs::remove_file(dir.join("A")).unwrap();
        std::fs::remove_file(dir.join("B")).unwrap();
        assert_eq!(count_entries(&dir).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
