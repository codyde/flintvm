//! One-time move of a pre-0.2 `~/.flint` store to `~/.flintvm`.
//!
//! flint was renamed to flintvm in 0.2.0. The first `flintvm` command (or
//! `install.sh`, or a `flintvmd` started on the default data directory) moves
//! the old store over:
//!
//! 1. Stop the old daemon on `~/.flint/flintd.sock`. Refuse if it still has
//!    live VMs, or if any `flint-vmm` process still runs from `~/.flint/vms`.
//! 2. Rename every data entry (state.db, vms, images, kernels, workspaces,
//!    logs, config.json, ...) into `~/.flintvm`. The old install prefix
//!    (`bin/`, `share/`) and runtime files (socket, pid) are not moved.
//! 3. Rewrite absolute `~/.flint/...` paths stored in the SQLite state, in
//!    JSON metadata files and in symlinks.
//! 4. Leave `~/.flint/MOVED_TO_FLINTVM`, and point the old `~/.flint/bin`
//!    entries at the new binaries so old shells and integrations keep working.
//!
//! Renames stay on one volume, so moving even large image stores is instant.
//! If a rename fails part way, the entries already moved are moved back.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use flint_api::legacy::{
    LOCK_FILE, MOVED_NOTE, MigrateError, Outcome, PID_FILE, Paths, Report, migrated, pending, tilde,
};

/// Old binary name in `~/.flint/bin` -> new binary name in `~/.flintvm/bin`.
const BIN_SHIMS: &[(&str, &str)] = &[
    ("flint", "flint"),
    ("flintd", "flintvmd"),
    ("flint-vmm", "flintvm-vmm"),
];
/// Metadata files larger than this are never rewritten (disk images, logs).
const MAX_REWRITE_BYTES: u64 = 4 * 1024 * 1024;
/// How deep to look for metadata files and symlinks under the new directory.
const MAX_WALK_DEPTH: usize = 5;

/// Migrate if [`pending`]. `Ok(None)` when there was nothing to do (including
/// when another process finished the migration while this one waited).
pub fn migrate(paths: &Paths) -> Result<Option<Report>, MigrateError> {
    if !pending(paths) {
        return Ok(None);
    }
    std::fs::create_dir_all(&paths.new).map_err(|e| {
        MigrateError::failed(
            format!("cannot create {}: {e}", paths.new.display()),
            "check permissions on your home directory",
        )
    })?;
    let _lock = Lock::acquire(&paths.new.join(LOCK_FILE))?;
    if !pending(paths) {
        return Ok(None);
    }
    let stopped_daemon = match stop_old_daemon(paths) {
        Ok(stopped) => stopped,
        Err(e) => {
            // Make `flint` the 0.2 shim now, so `flint stop --all` works even
            // in a shell that still has ~/.flint/bin on PATH. The old daemon
            // keeps its own flintd and flint-vmm until its VMs are stopped.
            if matches!(e, MigrateError::VmsRunning { .. }) {
                shim_old_bin(paths, &BIN_SHIMS[..1]);
            }
            return Err(e);
        }
    };
    let mut report = Report {
        stopped_daemon,
        ..Report::default()
    };
    let entries = flint_api::legacy::entries(&paths.old).map_err(|e| {
        MigrateError::failed(
            format!("cannot read {}: {e}", paths.old.display()),
            "check permissions on ~/.flint",
        )
    })?;
    preflight(paths, &entries)?;
    move_entries(paths, &entries)?;
    report.moved = entries;

    let old_prefix = format!("{}/", paths.old.display());
    let new_prefix = format!("{}/", paths.new.display());
    let db = paths.new.join("state.db");
    if db.exists() {
        report.db_values = rewrite_db(&db, &paths.old, &paths.new).map_err(|e| {
            MigrateError::failed(
                format!(
                    "moved the data to {}, but rewriting paths in state.db failed: {e}",
                    paths.new.display()
                ),
                format!(
                    "VM paths in state.db still point at {}; please report this",
                    paths.old.display()
                ),
            )
        })?;
        count_rows(&db, &mut report);
    }
    let (files, links) = rewrite_tree(&paths.new, &old_prefix, &new_prefix, 0);
    report.files = files;
    report.symlinks = links;
    report.images = count_dirs(&paths.new.join("images/images"));

    write_note(paths, &report);
    report.shimmed_bin = shim_old_bin(paths, BIN_SHIMS);
    if report.shimmed_bin {
        let _ = std::fs::remove_dir_all(paths.old.join("share/flint"));
        let _ = std::fs::remove_dir(paths.old.join("share"));
    }
    Ok(Some(report))
}

/// An exclusive `flock` on a file, released on drop.
struct Lock {
    file: std::fs::File,
    path: PathBuf,
}

impl Lock {
    fn acquire(path: &Path) -> Result<Self, MigrateError> {
        use std::os::fd::AsRawFd as _;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(|e| {
                MigrateError::failed(
                    format!("cannot open {}: {e}", path.display()),
                    "check permissions on ~/.flintvm",
                )
            })?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(MigrateError::failed(
                format!("cannot lock {}", path.display()),
                "another flintvm may be migrating; try again",
            ));
        }
        Ok(Lock {
            file,
            path: path.to_path_buf(),
        })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = &self.file;
    }
}

/// Stop the old daemon if it answers. Returns whether one was stopped.
fn stop_old_daemon(paths: &Paths) -> Result<bool, MigrateError> {
    let client = flint_client::Client::new(paths.legacy_socket());
    let mut stopped = false;
    if client.info().is_ok() {
        let vms = client.list_vms().map_err(|e| {
            MigrateError::failed(
                format!("the old flint daemon is running but could not list its VMs: {e}"),
                "stop it with `flint daemon stop`, then run flintvm again",
            )
        })?;
        let live: Vec<String> = vms
            .iter()
            .filter(|vm| {
                !matches!(
                    vm.state,
                    flint_api::VmState::Stopped | flint_api::VmState::Error
                )
            })
            .map(|vm| vm.name.clone())
            .collect();
        if !live.is_empty() {
            return Err(MigrateError::VmsRunning { vms: live });
        }
        let _ = client.shutdown();
        if !wait_until(Duration::from_secs(10), || client.info().is_err()) {
            return Err(MigrateError::failed(
                "the old flint daemon did not stop",
                "stop it with `flint daemon stop` (or kill the flintd process), then run flintvm again",
            ));
        }
        stopped = true;
    } else if let Some(pid) = legacy_daemon_pid(paths) {
        // Not answering but alive (wedged or still starting): ask it to exit.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if !wait_until(Duration::from_secs(5), || !pid_alive(pid)) {
            return Err(MigrateError::failed(
                format!("the old flint daemon (pid {pid}) did not stop"),
                format!("stop it with `kill {pid}`, then run flintvm again"),
            ));
        }
        stopped = true;
    }
    let orphans = legacy_vmm_pids(&paths.old);
    if !orphans.is_empty() {
        return Err(MigrateError::VmsRunning {
            vms: orphans
                .iter()
                .map(|pid| format!("flint-vmm pid {pid}"))
                .collect(),
        });
    }
    Ok(stopped)
}

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn pid_alive(pid: u32) -> bool {
    pid != 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// The pid in `~/.flint/flintd.pid`, if that process is alive and is flintd.
fn legacy_daemon_pid(paths: &Paths) -> Option<u32> {
    let text = std::fs::read_to_string(paths.old.join(PID_FILE)).ok()?;
    let pid: u32 = text.trim().parse().ok()?;
    if !pid_alive(pid) {
        return None;
    }
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .contains("flintd")
        .then_some(pid)
}

/// Pids of VMM processes whose arguments point into `<old>/vms/`.
pub(crate) fn legacy_vmm_pids(old: &Path) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    parse_vmm_pids(&String::from_utf8_lossy(&out.stdout), old)
}

fn parse_vmm_pids(table: &str, old: &Path) -> Vec<u32> {
    let needle = format!("{}/vms/", old.display());
    table
        .lines()
        .filter(|line| line.contains("-vmm") && line.contains(&needle))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

/// Refuse before moving anything if a target already holds different data.
fn preflight(paths: &Paths, entries: &[String]) -> Result<(), MigrateError> {
    for name in entries {
        let src = paths.old.join(name);
        let dst = paths.new.join(name);
        if let Some(conflict) = conflict(&src, &dst) {
            return Err(MigrateError::failed(
                format!(
                    "cannot move {} to {}: {} already exists",
                    paths.old.display(),
                    paths.new.display(),
                    conflict.display()
                ),
                format!(
                    "move or remove {} and run flintvm again",
                    conflict.display()
                ),
            ));
        }
    }
    Ok(())
}

/// The first path that would be overwritten when merging `src` into `dst`.
/// Byte-identical files (a kernel or image blob fetched into both) are not
/// conflicts: the copy already in `dst` is kept.
fn conflict(src: &Path, dst: &Path) -> Option<PathBuf> {
    let Ok(meta) = std::fs::symlink_metadata(dst) else {
        return None;
    };
    let src_is_dir = std::fs::symlink_metadata(src).is_ok_and(|m| m.is_dir());
    if !(meta.is_dir() && src_is_dir) {
        return (!same_file_contents(src, dst)).then(|| dst.to_path_buf());
    }
    let children = std::fs::read_dir(src).ok()?;
    for child in children.flatten() {
        if let Some(c) = conflict(&child.path(), &dst.join(child.file_name())) {
            return Some(c);
        }
    }
    None
}

/// Rename (or merge into an existing directory) each entry; undo on failure.
fn move_entries(paths: &Paths, entries: &[String]) -> Result<(), MigrateError> {
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    for name in entries {
        let src = paths.old.join(name);
        let dst = paths.new.join(name);
        if let Err(e) = merge_move(&src, &dst, &mut done) {
            for (from, to) in done.iter().rev() {
                let _ = std::fs::rename(to, from);
            }
            let hint = if e.raw_os_error() == Some(libc::EXDEV) {
                "~/.flint and ~/.flintvm are on different volumes; move ~/.flint's contents by hand, or set FLINTVM_DATA_DIR".to_string()
            } else {
                "nothing was changed; fix the error and run flintvm again".to_string()
            };
            return Err(MigrateError::Failed {
                message: format!("cannot move {} to {}: {e}", src.display(), dst.display()),
                hint: Some(hint),
            });
        }
    }
    Ok(())
}

fn merge_move(src: &Path, dst: &Path, done: &mut Vec<(PathBuf, PathBuf)>) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dst) {
        Err(_) => {
            std::fs::rename(src, dst)?;
            done.push((src.to_path_buf(), dst.to_path_buf()));
        }
        Ok(meta) if meta.is_dir() => {
            for child in std::fs::read_dir(src)? {
                let child = child?;
                merge_move(&child.path(), &dst.join(child.file_name()), done)?;
            }
            let _ = std::fs::remove_dir(src);
        }
        // Already there with the same bytes: keep it, the old copy stays behind.
        Ok(_) if same_file_contents(src, dst) => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} already exists", dst.display()),
            ));
        }
    }
    Ok(())
}

/// Two regular files with identical contents.
fn same_file_contents(a: &Path, b: &Path) -> bool {
    use std::io::Read as _;
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let (mut ra, mut rb) = (
        std::io::BufReader::with_capacity(1 << 20, fa),
        std::io::BufReader::with_capacity(1 << 20, fb),
    );
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = match ra.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return true;
        }
        if rb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

/// Replace `<old>/...` with `<new>/...` in every TEXT column of every table.
fn rewrite_db(db: &Path, old: &Path, new: &Path) -> rusqlite::Result<usize> {
    let mut conn = rusqlite::Connection::open(db)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let old_dir = old.display().to_string();
    let new_dir = new.display().to_string();
    let old_prefix = format!("{old_dir}/");
    let new_prefix = format!("{new_dir}/");
    // Kernel and agent paths into the old install prefix: share/flint is
    // share/flintvm now.
    let old_share = format!("{old_dir}/share/flint/");
    let new_share = format!("{new_dir}/share/flintvm/");
    let tx = conn.transaction()?;
    let tables: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut changed = 0;
    for table in &tables {
        let columns: Vec<String> = {
            let mut stmt = tx.prepare(&format!("PRAGMA table_info({})", quote_ident(table)))?;
            stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|(_, ty)| ty.to_ascii_uppercase().contains("TEXT") || ty.is_empty())
                .map(|(name, _)| name)
                .collect()
        };
        for column in &columns {
            let (t, c) = (quote_ident(table), quote_ident(column));
            changed += tx.execute(
                &format!(
                    "UPDATE {t} SET {c} = replace(replace({c}, ?1, ?2), ?3, ?4) WHERE typeof({c}) = 'text' AND instr({c}, ?3) > 0"
                ),
                [&old_share, &new_share, &old_prefix, &new_prefix],
            )?;
            changed += tx.execute(
                &format!("UPDATE {t} SET {c} = ?2 WHERE {c} = ?1"),
                [&old_dir, &new_dir],
            )?;
        }
    }
    tx.commit()?;
    Ok(changed)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn count_rows(db: &Path, report: &mut Report) {
    let Ok(conn) = rusqlite::Connection::open(db) else {
        return;
    };
    let count = |table: &str| -> usize {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|n| n as usize)
        .unwrap_or(0)
    };
    report.vms = count("vms");
    report.snapshots = count("snapshots");
    report.workspaces = count("workspaces");
}

fn count_dirs(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .count()
        })
        .unwrap_or(0)
}

/// Rewrite old paths in small JSON metadata files and in symlink targets.
/// Returns (files, symlinks) changed. Best effort: errors are skipped.
pub(crate) fn rewrite_tree(
    dir: &Path,
    old_prefix: &str,
    new_prefix: &str,
    depth: usize,
) -> (usize, usize) {
    let (mut files, mut links) = (0, 0);
    if depth > MAX_WALK_DEPTH {
        return (0, 0);
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ty) = entry.file_type() else { continue };
        if ty.is_symlink() {
            if let Ok(target) = std::fs::read_link(&path) {
                let t = target.to_string_lossy();
                if let Some(rest) = t.strip_prefix(old_prefix) {
                    let new_target = format!("{new_prefix}{rest}");
                    if std::fs::remove_file(&path).is_ok()
                        && std::os::unix::fs::symlink(&new_target, &path).is_ok()
                    {
                        links += 1;
                    }
                }
            }
        } else if ty.is_dir() {
            // Image blobs and build staging trees never hold our metadata.
            let name = entry.file_name();
            if name == "blobs" || name == "tmp" || name == "staging" {
                continue;
            }
            let (f, l) = rewrite_tree(&path, old_prefix, new_prefix, depth + 1);
            files += f;
            links += l;
        } else if ty.is_file()
            && path.extension().is_some_and(|e| e == "json")
            && entry.metadata().is_ok_and(|m| m.len() <= MAX_REWRITE_BYTES)
            && rewrite_file(&path, old_prefix, new_prefix)
        {
            files += 1;
        }
    }
    (files, links)
}

fn rewrite_file(path: &Path, old_prefix: &str, new_prefix: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    if !text.contains(old_prefix) {
        return false;
    }
    let old_share = format!("{old_prefix}share/flint/");
    let new_share = format!("{new_prefix}share/flintvm/");
    let updated = text
        .replace(&old_share, &new_share)
        .replace(old_prefix, new_prefix);
    let tmp = path.with_extension("json.migrate");
    let perms = std::fs::metadata(path).map(|m| m.permissions());
    let ok = std::fs::write(&tmp, updated).is_ok()
        && perms.is_ok_and(|p| std::fs::set_permissions(&tmp, p).is_ok())
        && std::fs::rename(&tmp, path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

fn write_note(paths: &Paths, report: &Report) {
    let body = format!(
        "flint was renamed to flintvm in 0.2.0.\n\
         \n\
         Your VMs, snapshots, workspaces and images moved to {new}\n\
         ({summary}).\n\
         \n\
         Use the `flintvm` command from now on. This directory only keeps\n\
         compatibility links to the new binaries; once nothing refers to\n\
         {old}/bin any more, remove it with:\n\
         \n\
         \x20   rm -rf {old}\n",
        new = paths.new.display(),
        old = paths.old.display(),
        summary = report.summary(paths),
    );
    if let Ok(mut f) = std::fs::File::create(paths.old.join(MOVED_NOTE)) {
        let _ = f.write_all(body.as_bytes());
    }
}

/// If the old directory was an install prefix and the new one is too, replace
/// the given old binaries with links to the new ones (the 0.1 binaries would
/// start an empty daemon on `~/.flint`). Returns whether any were replaced.
fn shim_old_bin(paths: &Paths, shims: &[(&str, &str)]) -> bool {
    let old_bin = paths.old.join("bin");
    let new_bin = paths.new.join("bin");
    if !old_bin.is_dir() || !new_bin.join("flintvm").is_file() {
        return false;
    }
    let mut any = false;
    for (old_name, new_name) in shims {
        let old = old_bin.join(old_name);
        let new = new_bin.join(new_name);
        let is_file = std::fs::symlink_metadata(&old).is_ok_and(|m| m.file_type().is_file());
        if !is_file || !new.exists() {
            continue;
        }
        if std::fs::remove_file(&old).is_ok() && std::os::unix::fs::symlink(&new, &old).is_ok() {
            any = true;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_store(home: &Path) -> Paths {
        let paths = Paths::for_home(home);
        let old = &paths.old;
        std::fs::create_dir_all(old.join("vms/abc/snapshots/s1")).unwrap();
        std::fs::create_dir_all(old.join("images/images/alpine")).unwrap();
        std::fs::create_dir_all(old.join("workspaces/demo")).unwrap();
        std::fs::create_dir_all(old.join("logs")).unwrap();
        std::fs::create_dir_all(old.join("bin")).unwrap();
        std::fs::create_dir_all(old.join("share/flint")).unwrap();
        std::fs::write(old.join("share/flint/vmlinux"), b"k").unwrap();
        std::fs::write(old.join("bin/flintd"), b"old").unwrap();
        std::fs::write(old.join("logs/flintd.log"), b"log").unwrap();
        std::fs::write(old.join("images/images/alpine/disk.ext4"), b"disk").unwrap();
        std::fs::write(
            old.join("vms/abc/snapshots/s1/manifest.json"),
            format!("{{\"disk\":\"{}/vms/abc/rootfs.ext4\"}}", old.display()),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            old.join("images/images/alpine/disk.ext4"),
            old.join("vms/abc/base.ext4"),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(old.join("state.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE vms (id TEXT, vm_dir TEXT NOT NULL, kernel TEXT, cpus INTEGER, volumes TEXT);
             CREATE TABLE snapshots (id TEXT, path TEXT);
             CREATE TABLE workspaces (name TEXT);",
        )
        .unwrap();
        let o = old.display().to_string();
        conn.execute(
            "INSERT INTO vms VALUES ('abc', ?1, ?2, 2, ?3)",
            [
                format!("{o}/vms/abc"),
                format!("{o}/share/flint/vmlinux"),
                format!("[{{\"host\":\"{o}/workspaces/demo\"}},{{\"host\":\"{o}vm/x\"}}]"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO snapshots VALUES ('s1', ?1)",
            [format!("{o}/vms/abc/snapshots/s1")],
        )
        .unwrap();
        conn.execute("INSERT INTO workspaces VALUES ('demo')", [])
            .unwrap();
        paths
    }

    #[test]
    fn migrates_a_legacy_store_and_rewrites_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = legacy_store(tmp.path());
        // An install already created the new prefix and a daemon log.
        std::fs::create_dir_all(paths.new.join("bin")).unwrap();
        std::fs::create_dir_all(paths.new.join("logs")).unwrap();
        std::fs::write(paths.new.join("logs/flintvmd.log"), b"new").unwrap();
        std::fs::write(paths.new.join("bin/flintvm"), b"new").unwrap();
        std::fs::write(paths.new.join("bin/flintvmd"), b"new").unwrap();
        // The same kernel was already fetched into the new store.
        std::fs::create_dir_all(paths.old.join("kernels")).unwrap();
        std::fs::create_dir_all(paths.new.join("kernels")).unwrap();
        std::fs::write(paths.old.join("kernels/k"), b"kernel").unwrap();
        std::fs::write(paths.new.join("kernels/k"), b"kernel").unwrap();
        assert!(pending(&paths));

        let report = migrate(&paths).unwrap().expect("migrated");
        assert_eq!((report.vms, report.snapshots, report.workspaces), (1, 1, 1));
        assert_eq!(report.images, 1);
        assert!(report.moved.contains(&"state.db".to_string()));
        assert!(!report.moved.contains(&"bin".to_string()));
        assert!(report.db_values >= 3);
        assert_eq!((report.files, report.symlinks), (1, 1));

        let (o, n) = (paths.old.display(), paths.new.display());
        let conn = rusqlite::Connection::open(paths.new.join("state.db")).unwrap();
        let (vm_dir, kernel, volumes): (String, String, String) = conn
            .query_row("SELECT vm_dir, kernel, volumes FROM vms", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(vm_dir, format!("{n}/vms/abc"));
        assert_eq!(kernel, format!("{n}/share/flintvm/vmlinux"));
        // Only whole `~/.flint/` prefixes are rewritten.
        assert!(volumes.contains(&format!("{n}/workspaces/demo")));
        assert!(volumes.contains(&format!("{o}vm/x")));
        let manifest =
            std::fs::read_to_string(paths.new.join("vms/abc/snapshots/s1/manifest.json")).unwrap();
        assert_eq!(
            manifest,
            format!("{{\"disk\":\"{n}/vms/abc/rootfs.ext4\"}}")
        );
        assert_eq!(
            std::fs::read_link(paths.new.join("vms/abc/base.ext4")).unwrap(),
            paths.new.join("images/images/alpine/disk.ext4")
        );
        assert_eq!(
            std::fs::read(paths.new.join("logs/flintd.log")).unwrap(),
            b"log"
        );
        assert_eq!(
            std::fs::read(paths.new.join("logs/flintvmd.log")).unwrap(),
            b"new"
        );

        // The old directory keeps only the note and links to the new binaries.
        assert!(paths.old.join(MOVED_NOTE).is_file());
        assert!(!paths.old.join("state.db").exists());
        assert!(!paths.old.join("share").exists());
        assert!(report.shimmed_bin);
        assert_eq!(
            std::fs::read_link(paths.old.join("bin/flintd")).unwrap(),
            paths.new.join("bin/flintvmd")
        );
        assert!(!pending(&paths));
        assert!(migrate(&paths).unwrap().is_none());
    }

    #[test]
    fn refuses_to_overwrite_existing_data() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = legacy_store(tmp.path());
        std::fs::create_dir_all(paths.new.join("vms/abc/snapshots/s1")).unwrap();
        std::fs::write(paths.new.join("vms/abc/snapshots/s1/manifest.json"), b"{}").unwrap();
        let err = migrate(&paths).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        // Nothing moved.
        assert!(paths.old.join("state.db").exists());
        assert!(!paths.old.join(MOVED_NOTE).exists());
    }

    #[test]
    fn nothing_to_do_without_a_legacy_store() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_home(tmp.path());
        assert!(!pending(&paths));
        // Only the old install prefix: nothing to migrate.
        std::fs::create_dir_all(paths.old.join("bin")).unwrap();
        assert!(!pending(&paths));
        assert!(migrate(&paths).unwrap().is_none());
        // New state wins: never migrate over an existing ~/.flintvm store.
        std::fs::create_dir_all(paths.old.join("vms")).unwrap();
        std::fs::create_dir_all(&paths.new).unwrap();
        std::fs::write(paths.new.join("state.db"), b"").unwrap();
        assert!(!pending(&paths));
    }

    #[test]
    fn finds_vmm_processes_under_the_old_store() {
        let old = Path::new("/Users/me/.flint");
        let table = "  101 /Users/me/.flint/bin/flint-vmm --store /Users/me/.flint/vms/abc\n  \
                     202 /x/flintvm-vmm --store /Users/me/.flintvm/vms/def\n  \
                     303 /usr/bin/sleep 10\n";
        assert_eq!(parse_vmm_pids(table, old), vec![101]);
    }
}
