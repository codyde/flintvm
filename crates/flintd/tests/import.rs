//! Cross-store import (`POST /v1/vms/import`): stopped VMs from a flint 0.1
//! store (a `hatchway hosts connect` host's private flintd keeps this
//! layout) move into flintvmd with their disks, snapshots and image base,
//! atomically per VM. Temp stores only.

mod support;

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use flint_api::*;
use flint_client::Client;
use support::v01::{self, V01};

struct Lab {
    dir: tempfile::TempDir,
    socket: PathBuf,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = Client::new(&self.socket).shutdown();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Lab {
    fn start() -> Self {
        // SAFETY: set before any daemon thread starts; read at config time.
        unsafe { std::env::set_var("FLINTVM_DEV_IMAGES", "1") };
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("flintvm");
        let assets = dir.path().join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("vmlinux"), b"kernel-0.2").unwrap();
        std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
        let mut cfg = flintd::Config::resolve(true, Some(data.clone()));
        cfg.socket = data.join("flintvmd.sock");
        cfg.kernel = Some(assets.join("vmlinux"));
        cfg.image_store = data.join("images");
        cfg.fake_boot_ms = 5;
        cfg.boot_timeout = Duration::from_secs(5);
        let socket = cfg.socket.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = rt.block_on(flintd::server::serve(cfg));
        });
        flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("daemon up");
        Self {
            dir,
            socket,
            handle: Some(handle),
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.socket)
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("flintvm")
    }

    /// A fresh 0.1 store beside the daemon's.
    fn v01(&self, sub: &str, name: &str) -> V01 {
        let src = self.dir.path().join(sub);
        std::fs::create_dir_all(&src).unwrap();
        let disk = self.dir.path().join(format!("{sub}-disk"));
        std::fs::write(&disk, b"guest disk with /root/imported-marker").unwrap();
        let kernel = self.dir.path().join(format!("{sub}-kernel"));
        std::fs::write(&kernel, b"kernel-0.1").unwrap();
        let mut image = vec![0u8; 1024 * 1024];
        image[1080] = 0x53;
        image[1081] = 0xEF;
        let image_disk = self.dir.path().join(format!("{sub}-image"));
        std::fs::write(&image_disk, &image).unwrap();
        v01::build(&src, &disk, &kernel, &image_disk, name)
    }

    fn import(&self, s: &V01, owner: Option<&str>) -> Result<VmImportResponse, String> {
        self.client()
            .import_vms(&VmImportRequest {
                data_dir: s.dir.display().to_string(),
                image_store: None,
                vms: vec![s.vm_name.clone()],
                owner: owner.map(str::to_string),
            })
            .map_err(|e| e.to_string())
    }
}

fn source_labels(s: &V01) -> String {
    rusqlite::Connection::open(s.dir.join("state.db"))
        .unwrap()
        .query_row("SELECT labels FROM vms WHERE id=?1", [&s.vm_id], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
}

fn set_source(s: &V01, sql: &str) {
    rusqlite::Connection::open(s.dir.join("state.db"))
        .unwrap()
        .execute(sql, [&s.vm_id])
        .unwrap();
}

#[test]
fn a_01_store_vm_moves_with_its_disk_snapshot_and_image() {
    let lab = Lab::start();
    let s = lab.v01("old-flint", "old-box");
    let r = lab.import(&s, None).expect("import");
    assert_eq!(r.imported.len(), 1, "{r:?}");
    let v = &r.imported[0];
    assert_eq!(
        (v.name.as_str(), v.snapshots, v.image_copied),
        ("old-box", 1, true)
    );

    let c = lab.client();
    let vm = c.get_vm("old-box").unwrap();
    let data = std::fs::canonicalize(lab.data()).unwrap();
    for p in [&vm.rootfs, &vm.vm_dir, &vm.console_log, &vm.kernel] {
        // The daemon records its configured data dir; on macOS that may be
        // `/var/…` while the canonical form is `/private/var/…`.
        assert!(
            Path::new(p).starts_with(&data) || Path::new(p).starts_with(lab.data()),
            "{p} should point into this store"
        );
        assert!(!p.contains("old-flint"), "{p}");
    }
    assert_eq!(vm.state, VmState::Stopped);
    assert_eq!(vm.labels["team"], "old", "labels kept");
    assert_eq!(
        std::fs::read(&vm.rootfs).unwrap(),
        b"guest disk with /root/imported-marker",
        "the disk's data"
    );
    // The 0.1 kernel isn't this store's: kept as an exact copy.
    assert!(vm.kernel.contains("kernels/imported-"), "{}", vm.kernel);
    assert_eq!(std::fs::read(&vm.kernel).unwrap(), b"kernel-0.1");
    // The snapshot and its manifest's absolute paths.
    let snap = c.get_snapshot(&s.snap_id).unwrap();
    assert_eq!(snap.name, "base");
    assert!(
        Path::new(&snap.path).starts_with(&data) || Path::new(&snap.path).starts_with(lab.data())
    );
    let manifest = std::fs::read_to_string(Path::new(&snap.path).join("manifest.json")).unwrap();
    assert!(
        !manifest.contains("old-flint") && manifest.contains(&vm.vm_dir),
        "{manifest}"
    );
    // The image base came along.
    let images = c.list_images().unwrap();
    assert!(
        images.iter().any(|i| i.reference == "old-runner"),
        "{images:?}"
    );

    // The source: untouched files, row marked moved, re-import refused.
    assert!(s.dir.join("vms").join(&s.vm_id).join("disk.img").is_file());
    let labels = source_labels(&s);
    assert!(labels.contains("flint.moved_to"), "{labels}");
    let err = lab.import(&s, None).unwrap_err();
    assert!(err.contains("already moved"), "{err}");

    // It runs here.
    c.start_vm("old-box").unwrap();
    assert_eq!(c.get_vm("old-box").unwrap().state, VmState::Running);
}

#[test]
fn import_refuses_live_running_workspace_and_conflicting_vms() {
    let lab = Lab::start();
    let s = lab.v01("hosts-connect", "box-1");
    // The source daemon still serves the store.
    let sock = std::os::unix::net::UnixListener::bind(s.dir.join("flintd.sock")).unwrap();
    let err = lab.import(&s, None).unwrap_err();
    assert!(err.contains("a daemon is serving"), "{err}");
    drop(sock);
    std::fs::remove_file(s.dir.join("flintd.sock")).unwrap();
    // The VM is running there.
    set_source(&s, "UPDATE vms SET state='running' WHERE id=?1");
    let err = lab.import(&s, None).unwrap_err();
    assert!(err.contains("is running"), "{err}");
    set_source(&s, "UPDATE vms SET state='stopped' WHERE id=?1");
    // Workspaces aren't imported.
    set_source(
        &s,
        "UPDATE vms SET labels='{\"flint.workspace\":\"dev\"}' WHERE id=?1",
    );
    let err = lab.import(&s, None).unwrap_err();
    assert!(err.contains("workspace"), "{err}");
    set_source(&s, "UPDATE vms SET labels='{}' WHERE id=?1");
    // A VM of that name exists here.
    let mut ext4 = vec![0u8; 1024 * 1024];
    ext4[1080] = 0x53;
    ext4[1081] = 0xEF;
    let img = lab.dir.path().join("here.ext4");
    std::fs::write(&img, &ext4).unwrap();
    let c = lab.client();
    c.import_image("here", &img.display().to_string(), Default::default())
        .unwrap();
    c.create_vm(&CreateVmRequest {
        name: Some("box-1".into()),
        image: Some("here".into()),
        start: Some(false),
        ..Default::default()
    })
    .unwrap();
    let err = lab.import(&s, None).unwrap_err();
    assert!(err.contains("already exists here"), "{err}");
    // Nothing was marked moved by any refusal.
    assert!(!source_labels(&s).contains("flint.moved_to"));
}

#[test]
fn a_failed_import_is_undone_and_leaves_the_source_as_it_was() {
    let lab = Lab::start();
    let s = lab.v01("readonly", "box-ro");
    // The source can't be marked moved: the import must undo itself.
    use std::os::unix::fs::PermissionsExt;
    let db = s.dir.join("state.db");
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
    let err = lab.import(&s, None).unwrap_err();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(err.contains("import was undone"), "{err}");
    let c = lab.client();
    assert!(c.get_vm("box-ro").is_err(), "no row");
    assert!(!lab.data().join("vms").join(&s.vm_id).exists(), "no files");
    let stray: Vec<_> = std::fs::read_dir(lab.data().join("vms"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(stray.is_empty(), "no staging left: {stray:?}");
    assert!(
        !lab.data().join("kernels").exists()
            || std::fs::read_dir(lab.data().join("kernels"))
                .unwrap()
                .count()
                == 0,
        "the copied kernel was removed"
    );
    assert!(
        !c.list_images()
            .unwrap()
            .iter()
            .any(|i| i.reference == "old-runner")
    );
    assert!(!source_labels(&s).contains("flint.moved_to"));
    // And it works once the source is writable again.
    lab.import(&s, None)
        .expect("import after fixing the source");
}

#[test]
fn import_can_stamp_a_plugin_owner_in_the_same_step() {
    let lab = Lab::start();
    let s = lab.v01("for-plugin", "hb-box");
    let owner = "i_aaaaaaaaaaaaaaaa";
    lab.import(&s, Some(owner)).expect("import");
    let c = lab.client();
    let vm = c.get_vm("hb-box").unwrap();
    assert_eq!(vm.labels[OWNER_LABEL], owner);
    let snap = c.get_snapshot(&s.snap_id).unwrap();
    assert_eq!(snap.labels[OWNER_LABEL], owner);
    let err = c
        .import_vms(&VmImportRequest {
            data_dir: s.dir.display().to_string(),
            vms: vec!["x".into()],
            owner: Some("not-an-installation".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("installation"), "{err}");
}
