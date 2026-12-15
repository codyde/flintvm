//! Cross-store import: move stopped VMs from another flint/flintvm data
//! directory into this daemon's store (`POST /v1/vms/import`;
//! `flintvm plugin adopt NAME --from-data-dir DIR VM…`).
//!
//! The other store is typically a `hatchway hosts connect` host's private
//! flintd (its own `FLINT_DATA_DIR`) or a 0.1 `~/.flint`. For each VM:
//!
//! 1. Preflight: the source daemon is not serving the store, no VMM runs
//!    from it, the VM is stopped, not a workspace, not already moved, and
//!    nothing here has its ID or name.
//! 2. Clone its directory (disk, logs, snapshots and their chains) into a
//!    staging directory, rewrite absolute paths in its JSON metadata and
//!    symlinks, and rename it into place. Copy its image base if this store
//!    doesn't have it, and its kernel if no identical kernel is here.
//! 3. Insert the VM and its snapshots in one transaction, paths rewritten
//!    and (optionally) owner-stamped.
//! 4. Only then mark the source rows `flint.moved_to=<this data dir>`. If
//!    that fails, the import is undone.
//!
//! The source is read from a private copy of its `state.db` (opening the
//! original would migrate its schema), so it is untouched until step 4.
//! Files are APFS clones on macOS: no extra space until either side writes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use flint_api::{
    ImportedVm, OWNER_LABEL, SnapshotInfo, VmImportRequest, VmImportResponse, VmState,
    is_installation_id,
};

use crate::error::{DResult, DaemonError};
use crate::manager::Daemon;
use crate::store::{StateStore, VmRow};

/// Stamped on source rows once their VM lives elsewhere.
pub const MOVED_LABEL: &str = "flint.moved_to";

/// One VM to import, read from the source store.
struct Item {
    row: VmRow,
    snaps: Vec<SnapshotInfo>,
    /// Whether this store already resolves the VM's image.
    image_here: bool,
}

struct Source {
    dir: PathBuf,
    images: PathBuf,
    _copy: TempDir,
    store: StateStore,
}

/// A private scratch directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(parent: &Path) -> std::io::Result<Self> {
        let bytes: [u8; 6] = rand::random();
        let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let p = parent.join(format!(".import-src-{name}"));
        std::fs::create_dir_all(&p)?;
        Ok(Self(p))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn import(d: &Arc<Daemon>, req: VmImportRequest) -> DResult<VmImportResponse> {
    if let Some(o) = &req.owner
        && !is_installation_id(o)
    {
        return Err(DaemonError::bad_request(format!(
            "{o:?} is not an installation ID"
        )));
    }
    if req.vms.is_empty() {
        return Err(DaemonError::bad_request("name at least one VM to import"));
    }
    let d2 = Arc::clone(d);
    let req2 = req.clone();
    let (src, mut items) = blocking(move || prepare(&d2, &req2)).await?;
    for it in &mut items {
        it.image_here = d.images.resolve(&it.row.info.image).await.is_ok();
    }
    let d2 = Arc::clone(d);
    blocking(move || apply(&d2, &src, items, req.owner.as_deref())).await
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> DResult<T> + Send + 'static,
) -> DResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| DaemonError::internal(format!("import task: {e}")))?
}

fn io(what: &str, p: &Path, e: std::io::Error) -> DaemonError {
    DaemonError::internal(format!("{what} {}: {e}", p.display()))
}

fn prepare(d: &Daemon, req: &VmImportRequest) -> DResult<(Source, Vec<Item>)> {
    let dir = std::fs::canonicalize(&req.data_dir)
        .map_err(|e| DaemonError::bad_request(format!("{}: {e}", req.data_dir)))?;
    let here = std::fs::canonicalize(&d.cfg.data_dir).unwrap_or(d.cfg.data_dir.clone());
    if dir == here {
        return Err(DaemonError::bad_request(
            "that is this daemon's own data directory",
        ));
    }
    if !dir.join("state.db").is_file() {
        return Err(DaemonError::bad_request(format!(
            "{} has no state.db; it is not a flint or flintvm data directory",
            dir.display()
        )));
    }
    refuse_if_live(&dir)?;
    let images = match &req.image_store {
        Some(p) => {
            std::fs::canonicalize(p).map_err(|e| DaemonError::bad_request(format!("{p}: {e}")))?
        }
        None => dir.join("images"),
    };
    let copy = TempDir::new(&d.cfg.data_dir).map_err(|e| DaemonError::internal(e.to_string()))?;
    for f in ["state.db", "state.db-wal", "state.db-shm"] {
        let from = dir.join(f);
        if from.exists() {
            let to = copy.path().join(f);
            std::fs::copy(&from, &to).map_err(|e| io("copy", &from, e))?;
            // Our copy must be writable (the schema is brought up to date
            // in it), whatever the source's mode.
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| io("chmod", &to, e))?;
        }
    }
    let store = StateStore::open(&copy.path().join("state.db"))
        .map_err(|e| DaemonError::internal(format!("reading {}/state.db: {e}", dir.display())))?;
    let rows = store
        .list_vms()
        .map_err(|e| DaemonError::internal(e.to_string()))?;
    let mut items = Vec::new();
    let mut names = std::collections::HashSet::new();
    for key in &req.vms {
        let row = pick(&rows, key).ok_or_else(|| {
            DaemonError::not_found(
                format!("no VM matching {key:?} in {}", dir.display()),
                "use the VM's name or ID in that store",
            )
        })?;
        let i = &row.info;
        if !names.insert(i.id.clone()) {
            continue;
        }
        if let Some(to) = i.labels.get(MOVED_LABEL) {
            return Err(DaemonError::conflict(format!(
                "{} was already moved to {to}",
                i.name
            )));
        }
        if !matches!(i.state, VmState::Stopped | VmState::Error) {
            return Err(DaemonError::conflict(format!(
                "{} is {} in {}; stop it there first",
                i.name,
                i.state.as_str(),
                dir.display()
            )));
        }
        if i.labels.contains_key("flint.workspace") {
            return Err(DaemonError::conflict(format!(
                "{} is a workspace; workspaces are not imported",
                i.name
            )));
        }
        if let (Some(have), Some(want)) = (i.labels.get(OWNER_LABEL), &req.owner)
            && have != want
        {
            return Err(DaemonError::conflict(format!(
                "{} belongs to plugin installation {have}",
                i.name
            )));
        }
        // Compare canonical paths too: the store may have recorded `/var/…`
        // or `/tmp/…` while `dir` is canonical (`/private/var/…` on macOS).
        let vm_dir = Path::new(&i.vm_dir);
        let vm_canon = std::fs::canonicalize(vm_dir).ok();
        let inside = vm_dir.starts_with(&dir)
            || vm_dir.starts_with(&req.data_dir)
            || vm_canon.as_deref().is_some_and(|c| c.starts_with(&dir));
        if !inside {
            return Err(DaemonError::conflict(format!(
                "{}'s files ({}) are outside {}; not importing them",
                i.name,
                i.vm_dir,
                dir.display()
            )));
        }
        let existing = d
            .store
            .get_vm(&i.id)
            .map_err(|e| DaemonError::internal(e.to_string()))?
            .or(d
                .store
                .get_vm_by_name(&i.name)
                .map_err(|e| DaemonError::internal(e.to_string()))?);
        if let Some(e) = existing {
            return Err(DaemonError::conflict(format!(
                "a VM {} ({}) already exists here",
                e.info.name, e.info.id
            ))
            .with_hint("rename or remove it, or the source VM, first"));
        }
        if let Some(n) = &i.network
            && d.store
                .get_network(n)
                .map_err(|e| DaemonError::internal(e.to_string()))?
                .is_none()
        {
            return Err(DaemonError::conflict(format!(
                "{} is on network {n}, which doesn't exist here",
                i.name
            ))
            .with_hint(format!("flintvm network create {n}, then import again")));
        }
        let snaps = store
            .list_snapshots(Some(&i.id))
            .map_err(|e| DaemonError::internal(e.to_string()))?;
        items.push(Item {
            row: row.clone(),
            snaps,
            image_here: false,
        });
    }
    Ok((
        Source {
            dir,
            images,
            _copy: copy,
            store,
        },
        items,
    ))
}

fn pick<'a>(rows: &'a [VmRow], key: &str) -> Option<&'a VmRow> {
    rows.iter()
        .find(|r| r.info.id == key || r.info.name == key)
        .or_else(|| {
            let m: Vec<_> = rows
                .iter()
                .filter(|r| key.len() >= 4 && r.info.id.starts_with(key))
                .collect();
            (m.len() == 1).then(|| m[0])
        })
}

/// Refuse while the source daemon serves the store or a VMM runs from it.
fn refuse_if_live(dir: &Path) -> DResult<()> {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "sock")
                && std::os::unix::net::UnixStream::connect(&p).is_ok()
            {
                return Err(DaemonError::conflict(format!(
                    "a daemon is serving {}; stop it (and its VMs) first",
                    p.display()
                )));
            }
        }
    }
    for f in ["flintd.pid", "flintvmd.pid"] {
        if let Some(pid) = std::fs::read_to_string(dir.join(f))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            // SAFETY: signal 0 only checks that the process exists.
            && pid > 0
            && unsafe { libc::kill(pid, 0) } == 0
        {
            return Err(DaemonError::conflict(format!(
                "the daemon of {} is running (pid {pid}); stop it first",
                dir.display()
            )));
        }
    }
    let pids = crate::migrate::legacy_vmm_pids(dir);
    if !pids.is_empty() {
        return Err(DaemonError::conflict(format!(
            "VMs from {} are still running (pids {pids:?}); stop them first",
            dir.display()
        )));
    }
    Ok(())
}

/// Files or directories created by one VM's import, removed if it fails.
#[derive(Default)]
struct Undo(Vec<PathBuf>);

impl Undo {
    fn run(&mut self) {
        for p in self.0.drain(..).rev() {
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}

fn apply(
    d: &Daemon,
    src: &Source,
    items: Vec<Item>,
    owner: Option<&str>,
) -> DResult<VmImportResponse> {
    let mut out = VmImportResponse::default();
    for it in items {
        let mut undo = Undo::default();
        match import_one(d, src, it, owner, &mut undo, &mut out.notes) {
            Ok(v) => out.imported.push(v),
            Err(e) => {
                undo.run();
                // Earlier VMs stay imported (each is atomic on its own).
                return Err(match out.imported.len() {
                    0 => e,
                    n => {
                        let done: Vec<_> = out.imported.iter().map(|v| v.name.clone()).collect();
                        let mut e = e;
                        e.body.error = format!(
                            "{} (the {n} VM{} before it imported: {})",
                            e.body.error,
                            if n == 1 { "" } else { "s" },
                            done.join(", ")
                        );
                        e
                    }
                });
            }
        }
    }
    Ok(out)
}

fn import_one(
    d: &Daemon,
    src: &Source,
    it: Item,
    owner: Option<&str>,
    undo: &mut Undo,
    notes: &mut Vec<String>,
) -> DResult<ImportedVm> {
    let Item {
        mut row,
        mut snaps,
        image_here,
    } = it;
    let id = row.info.id.clone();
    let src_vm_dir = PathBuf::from(&row.info.vm_dir);
    let dst_vm_dir = d.cfg.vms_dir.join(&id);
    if dst_vm_dir.exists() {
        return Err(DaemonError::conflict(format!(
            "{} already exists",
            dst_vm_dir.display()
        )));
    }
    let here = std::fs::canonicalize(&d.cfg.data_dir).unwrap_or(d.cfg.data_dir.clone());
    let rw = Rewrite::new(&src.dir, &here, &src_vm_dir, &dst_vm_dir);

    // 1. The VM directory: disk, logs, snapshots (and their chains).
    let staging = d.cfg.vms_dir.join(format!(".import-{id}"));
    let _ = std::fs::remove_dir_all(&staging);
    undo.0.push(staging.clone());
    clone_tree(&src_vm_dir, &staging)?;
    rw.tree(&staging);
    std::fs::rename(&staging, &dst_vm_dir).map_err(|e| io("move into place", &dst_vm_dir, e))?;
    undo.0.pop();
    undo.0.push(dst_vm_dir.clone());

    // 2. The image base, if this store lacks it.
    let mut image_copied = false;
    if !image_here && (d.images.kind() != "oci" || d.images.root().is_empty()) {
        notes.push(format!(
            "{}: image {} not copied (this daemon's {} image store can't hold it); the VM boots from its own disk",
            row.info.name,
            row.info.image,
            d.images.kind()
        ));
    } else if !image_here {
        match copy_image(d, src, &row.info.image, undo)? {
            true => image_copied = true,
            false => notes.push(format!(
                "{}: image {} was not found in {}; the VM boots from its own disk, but forks of it need the image",
                row.info.name,
                row.info.image,
                src.images.display()
            )),
        }
    }

    // 3. The kernel: an identical one here, else a copy.
    let kernel = pick_kernel(
        d,
        &rw,
        Path::new(&row.info.kernel),
        undo,
        notes,
        &row.info.name,
    )?;

    // 4. Rows, in one transaction.
    let i = &mut row.info;
    i.vm_dir = dst_vm_dir.display().to_string();
    i.rootfs = rw.path(&i.rootfs);
    i.console_log = rw.path(&i.console_log);
    i.vmm_log = rw.path(&i.vmm_log);
    i.kernel = kernel.clone();
    i.pid = None;
    if let Some(o) = owner {
        i.labels.insert(OWNER_LABEL.into(), o.to_string());
    }
    let snap_ids: Vec<String> = snaps.iter().map(|s| s.id.clone()).collect();
    if let Some(p) = &i.parent
        && !snap_ids.contains(p)
        && d.store.get_snapshot(p).ok().flatten().is_none()
    {
        notes.push(format!(
            "{}: forked from snapshot {p}, which stays in the other store",
            i.name
        ));
        i.parent = None;
    }
    for s in &mut snaps {
        s.path = rw.path(&s.path);
        s.parent = s.parent.as_deref().map(|p| rw.path(p));
        if let Some(o) = owner {
            s.labels.insert(OWNER_LABEL.into(), o.to_string());
        }
    }
    d.store
        .insert_vm_with_snapshots(&row, &snaps)
        .map_err(|e| DaemonError::internal(format!("recording {}: {e}", row.info.name)))?;

    // 5. Commit point passed: mark the source. If that fails, undo ours.
    if let Err(e) = mark_moved(&src.dir.join("state.db"), &id, &here) {
        let _ = d.store.delete_vm_with_snapshots(&id);
        return Err(DaemonError::internal(format!(
            "imported {}, but marking it moved in {} failed, so the import was undone: {e}",
            row.info.name,
            src.dir.display()
        )));
    }
    let _ = &src.store;
    Ok(ImportedVm {
        source_id: id.clone(),
        id,
        name: row.info.name.clone(),
        snapshots: snaps.len(),
        image: row.info.image.clone(),
        image_copied,
        kernel,
    })
}

/// Path mapping from the source store to this one, most specific first.
struct Rewrite {
    pairs: Vec<(String, String)>,
}

impl Rewrite {
    fn new(src: &Path, here: &Path, src_vm: &Path, dst_vm: &Path) -> Self {
        let s = |p: &Path| format!("{}/", p.display());
        let mut pairs = vec![(s(src_vm), s(dst_vm))];
        // The root as the other store recorded it (`<root>/vms/<id>`), which
        // may differ from the canonical path (`/tmp` vs `/private/tmp`).
        let recorded = src_vm.parent().and_then(Path::parent);
        for root in [Some(src), recorded].into_iter().flatten() {
            // 0.1 kept kernels and the agent in the install prefix.
            pairs.push((
                format!("{}share/flint/", s(root)),
                format!("{}share/flintvm/", s(here)),
            ));
            pairs.push((s(root), s(here)));
        }
        Self { pairs }
    }

    fn path(&self, p: &str) -> String {
        for (from, to) in &self.pairs {
            if let Some(rest) = p.strip_prefix(from.as_str()) {
                return format!("{to}{rest}");
            }
            if p == from.trim_end_matches('/') {
                return to.trim_end_matches('/').to_string();
            }
        }
        p.to_string()
    }

    /// JSON metadata and symlinks under `dir` (snapshot manifests, …).
    fn tree(&self, dir: &Path) {
        for (from, to) in &self.pairs {
            crate::migrate::rewrite_tree(dir, from, to, 0);
        }
    }
}

/// Copy a tree: APFS clones of files on macOS, symlinks as symlinks.
fn clone_tree(from: &Path, to: &Path) -> DResult<()> {
    let meta = std::fs::symlink_metadata(from).map_err(|e| io("read", from, e))?;
    if meta.is_dir() {
        std::fs::create_dir_all(to).map_err(|e| io("create", to, e))?;
        std::fs::set_permissions(to, meta.permissions()).map_err(|e| io("chmod", to, e))?;
        for e in std::fs::read_dir(from).map_err(|e| io("read", from, e))? {
            let e = e.map_err(|e| io("read", from, e))?;
            clone_tree(&e.path(), &to.join(e.file_name()))?;
        }
    } else if meta.file_type().is_symlink() {
        let target = std::fs::read_link(from).map_err(|e| io("read", from, e))?;
        std::os::unix::fs::symlink(&target, to).map_err(|e| io("link", to, e))?;
    } else if meta.is_file() {
        clone_file(from, to)?;
    }
    Ok(())
}

fn clone_file(from: &Path, to: &Path) -> DResult<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let a = std::ffi::CString::new(from.as_os_str().as_bytes())
            .map_err(|e| DaemonError::internal(e.to_string()))?;
        let b = std::ffi::CString::new(to.as_os_str().as_bytes())
            .map_err(|e| DaemonError::internal(e.to_string()))?;
        // SAFETY: two valid C strings; clonefile copies on write (same volume).
        if unsafe { libc::clonefile(a.as_ptr(), b.as_ptr(), 0) } == 0 {
            return Ok(());
        }
    }
    std::fs::copy(from, to).map_err(|e| io("copy", from, e))?;
    Ok(())
}

fn safe_name(name: &str) -> String {
    // As the image store names imported images on disk.
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Copy an image base from the source image store into ours. `false` if
/// the source has none under that reference.
fn copy_image(d: &Daemon, src: &Source, reference: &str, undo: &mut Undo) -> DResult<bool> {
    let ours = PathBuf::from(d.images.root());
    let mut candidates = vec![PathBuf::from("imported").join(safe_name(reference))];
    if let Ok(r) = flint_image::Reference::parse(reference) {
        candidates.push(PathBuf::from("images").join(r.cache_key()));
    }
    for rel in candidates {
        let from = src.images.join(&rel);
        if !from.is_dir() {
            continue;
        }
        let to = ours.join(&rel);
        if to.exists() {
            return Ok(true);
        }
        let staging = ours.join(format!(".import-{}", safe_name(reference)));
        let _ = std::fs::remove_dir_all(&staging);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io("create", parent, e))?;
        }
        undo.0.push(staging.clone());
        clone_tree(&from, &staging)?;
        let rw = Rewrite::new(&src.images, &ours, &from, &to);
        rw.tree(&staging);
        std::fs::rename(&staging, &to).map_err(|e| io("move into place", &to, e))?;
        undo.0.pop();
        undo.0.push(to);
        return Ok(true);
    }
    Ok(false)
}

/// The kernel a VM keeps: the identical file if this store has one, else a
/// copy under `kernels/imported-<sha12>` (snapshots need the exact kernel).
fn pick_kernel(
    d: &Daemon,
    rw: &Rewrite,
    k: &Path,
    undo: &mut Undo,
    notes: &mut Vec<String>,
    vm: &str,
) -> DResult<String> {
    let mut candidates: Vec<PathBuf> = d.cfg.kernel.iter().cloned().collect();
    let kernels = d.cfg.data_dir.join("kernels");
    if let Ok(rd) = std::fs::read_dir(&kernels) {
        candidates.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_file()));
    }
    let source = if k.is_file() {
        k.to_path_buf()
    } else {
        // A 0.1 install prefix that moved: look where the rewrite points.
        let mapped = PathBuf::from(rw.path(&k.display().to_string()));
        if mapped.is_file() {
            return Ok(mapped.display().to_string());
        }
        let fallback = candidates.first().cloned().ok_or_else(|| {
            DaemonError::conflict(format!(
                "{vm}'s kernel {} is gone and no kernel is installed here",
                k.display()
            ))
        })?;
        notes.push(format!(
            "{vm}: its kernel {} is gone; it boots with {} (snapshots taken with the old kernel may not restore)",
            k.display(),
            fallback.display()
        ));
        return Ok(fallback.display().to_string());
    };
    let sha = crate::images::sha256_file(&source).map_err(|e| io("read", &source, e))?;
    for c in &candidates {
        if crate::images::sha256_file(c).is_ok_and(|s| s == sha) {
            return Ok(c.display().to_string());
        }
    }
    std::fs::create_dir_all(&kernels).map_err(|e| io("create", &kernels, e))?;
    let to = kernels.join(format!("imported-{}", &sha[..12]));
    if !to.exists() {
        clone_file(&source, &to)?;
        undo.0.push(to.clone());
    }
    Ok(to.display().to_string())
}

/// Stamp the source rows `flint.moved_to=<here>` (works on 0.1 schemas).
fn mark_moved(db: &Path, id: &str, here: &Path) -> rusqlite::Result<()> {
    let mut conn = rusqlite::Connection::open(db)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let cols = |conn: &rusqlite::Connection, t: &str| -> rusqlite::Result<Vec<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({t})"))?;
        stmt.query_map([], |r| r.get::<_, String>(1))?.collect()
    };
    let vm_cols = cols(&conn, "vms")?;
    let snap_cols = cols(&conn, "snapshots").unwrap_or_default();
    let to = here.display().to_string();
    let tx = conn.transaction()?;
    let set = "labels = json_set(COALESCE(NULLIF(labels, ''), '{}'), '$.\"flint.moved_to\"', ?2)";
    if vm_cols.iter().any(|c| c == "labels") {
        let n = tx.execute(&format!("UPDATE vms SET {set} WHERE id = ?1"), [id, &to])?;
        if n != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
    }
    if vm_cols.iter().any(|c| c == "last_error") {
        tx.execute(
            "UPDATE vms SET last_error = ?2 WHERE id = ?1",
            [id, &format!("moved to {to} (flintvm import)")],
        )?;
    }
    if snap_cols.iter().any(|c| c == "labels") {
        tx.execute(
            &format!("UPDATE snapshots SET {set} WHERE vm_id = ?1"),
            [id, &to],
        )?;
    }
    tx.commit()
}
