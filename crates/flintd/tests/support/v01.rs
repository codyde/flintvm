//! A flint 0.1-layout data directory (the `~/.flint` of v0.1.x, and what a
//! `hatchway hosts connect` host keeps as its private flintd store): the
//! v0.1.3 schema, the kernel in `share/flint/`, a stopped VM with a disk,
//! logs and a full snapshot whose manifest holds absolute paths, and an
//! imported image (`images/imported/<name>/disk.img` + `meta.json`).
//! Shared by `tests/import.rs` and `examples/v01-store.rs` (real HVF).
#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub struct V01 {
    pub dir: PathBuf,
    pub vm_id: String,
    pub vm_name: String,
    pub snap_id: String,
    pub image: String,
}

/// The v0.1.3 tables the import reads (`git show v0.1.3:crates/flintd/src/store.rs`).
const SCHEMA_V01: &str = r#"
CREATE TABLE vms (
    id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, image TEXT NOT NULL, state TEXT NOT NULL,
    cpus INTEGER NOT NULL, mem_mib INTEGER NOT NULL, created_at_ms INTEGER NOT NULL,
    started_at_ms INTEGER, stopped_at_ms INTEGER, pid INTEGER, exit_code INTEGER, boot_ms INTEGER,
    parent TEXT, labels TEXT NOT NULL DEFAULT '{}', env TEXT NOT NULL DEFAULT '{}',
    ports TEXT NOT NULL DEFAULT '[]', cmd TEXT NOT NULL DEFAULT '[]', kernel TEXT NOT NULL,
    rootfs TEXT NOT NULL, vm_dir TEXT NOT NULL, console_log TEXT NOT NULL,
    vmm_log TEXT NOT NULL DEFAULT '', workdir TEXT, user TEXT, net TEXT,
    agent INTEGER NOT NULL DEFAULT 0, last_error TEXT, cmdline_extra TEXT NOT NULL DEFAULT '',
    volumes TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE snapshots (
    id TEXT PRIMARY KEY, name TEXT NOT NULL, vm_id TEXT NOT NULL, vm_name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL, path TEXT NOT NULL, kind TEXT NOT NULL, parent TEXT,
    size_bytes INTEGER NOT NULL, mem_mib INTEGER NOT NULL, cpus INTEGER NOT NULL,
    image TEXT NOT NULL, net TEXT, env TEXT NOT NULL DEFAULT '{}', workdir TEXT, user TEXT,
    cmd TEXT NOT NULL DEFAULT '[]', labels TEXT NOT NULL DEFAULT '{}',
    agent INTEGER NOT NULL DEFAULT 0, volumes TEXT NOT NULL DEFAULT '[]', UNIQUE(vm_id, name)
);
CREATE TABLE workspaces (
    name TEXT PRIMARY KEY, vm_id TEXT NOT NULL, image TEXT NOT NULL,
    repo_mode TEXT NOT NULL DEFAULT 'none', repo_source TEXT, host_repo TEXT, base_commit TEXT,
    workdir TEXT NOT NULL DEFAULT '/work', mounts TEXT NOT NULL DEFAULT '[]',
    net_policy TEXT NOT NULL DEFAULT 'full', env TEXT NOT NULL DEFAULT '{}',
    secret_names TEXT NOT NULL DEFAULT '[]', idle_secs INTEGER, created_at_ms INTEGER NOT NULL,
    last_used_at_ms INTEGER NOT NULL, state_snapshot TEXT
);
CREATE TABLE images (
    reference TEXT PRIMARY KEY, id TEXT NOT NULL, size_bytes INTEGER NOT NULL,
    kernel TEXT NOT NULL, rootfs TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
    labels TEXT NOT NULL DEFAULT '{}'
);
"#;

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// Build the store in `dir` (created) from a guest `disk`, a `kernel` and an
/// `image_disk` (copied; clones on APFS). The VM is `name`.
pub fn build(dir: &Path, disk: &Path, kernel: &Path, image_disk: &Path, name: &str) -> V01 {
    let vm_id = "0a1b2c3d4e5f".to_string();
    let snap_id = "5f4e3d2c1b0a".to_string();
    let image = "old-runner".to_string();
    let vm_dir = dir.join("vms").join(&vm_id);
    let snap_dir = vm_dir.join("snapshots/base");
    let share = dir.join("share/flint");
    let img_dir = dir.join("images/imported").join(&image);
    for d in [&snap_dir, &share, &img_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::copy(kernel, share.join("vmlinux")).unwrap();
    std::fs::copy(disk, vm_dir.join("disk.img")).unwrap();
    std::fs::write(vm_dir.join("console.log"), "flint 0.1 console\n").unwrap();
    std::fs::write(snap_dir.join("mem.bin"), vec![7u8; 4096]).unwrap();
    std::fs::write(
        snap_dir.join("manifest.json"),
        serde_json::json!({
            "snapshot_type": "Full",
            "memory": snap_dir.join("mem.bin"),
            "disk": vm_dir.join("disk.img"),
            "parent": null,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::copy(image_disk, img_dir.join("disk.img")).unwrap();
    let img_bytes = std::fs::metadata(img_dir.join("disk.img")).unwrap().len();
    std::fs::write(
        img_dir.join("meta.json"),
        serde_json::json!({
            "name": image,
            "digest": format!("sha256:{}", sha256_hex(image.as_bytes())),
            "size_bytes": img_bytes,
            "created_at_ms": 1_700_000_000_000i64,
            "labels": {},
        })
        .to_string(),
    )
    .unwrap();

    let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    conn.execute_batch(SCHEMA_V01).unwrap();
    let s = |p: &Path| p.display().to_string();
    conn.execute(
        "INSERT INTO vms (id,name,image,state,cpus,mem_mib,created_at_ms,stopped_at_ms,labels,env,
            kernel,rootfs,vm_dir,console_log,vmm_log,net,agent,cmdline_extra)
         VALUES (?1,?2,?3,'stopped',1,512,1700000000000,1700000100000,'{\"team\":\"old\"}','{}',
            ?4,?5,?6,?7,?8,'user',1,?9)",
        rusqlite::params![
            vm_id,
            name,
            image,
            s(&share.join("vmlinux")),
            s(&vm_dir.join("disk.img")),
            s(&vm_dir),
            s(&vm_dir.join("console.log")),
            s(&vm_dir.join("vmm.log")),
            // What 0.1 recorded at create (v0.1.3 manager.rs).
            format!("init=/sbin/flint-agent flint.hostname={name}"),
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO snapshots (id,name,vm_id,vm_name,created_at_ms,path,kind,size_bytes,mem_mib,cpus,image,net,agent)
         VALUES (?1,'base',?2,?3,1700000050000,?4,'full',4096,512,1,?5,'user',1)",
        rusqlite::params![snap_id, vm_id, name, s(&snap_dir), image],
    )
    .unwrap();
    V01 {
        dir: dir.to_path_buf(),
        vm_id,
        vm_name: name.to_string(),
        snap_id,
        image,
    }
}
