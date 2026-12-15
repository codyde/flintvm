//! VM disks grown at create (`disk_gib`): the clone is extended sparsely,
//! the agent must report the grown filesystem, shrinking is refused, and
//! snapshots and forks keep the size. Fake backend.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Duration;

use flint_api::*;
use flint_client::Client;

const GIB: u64 = 1 << 30;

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
        // SAFETY: set before the daemon thread starts.
        unsafe { std::env::set_var("FLINTVM_DEV_IMAGES", "1") };
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("vmlinux"), b"fake-kernel").unwrap();
        std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
        let mut cfg = flintd::Config::resolve(true, Some(dir.path().to_path_buf()));
        cfg.socket = dir.path().join("flintvmd.sock");
        cfg.kernel = Some(assets.join("vmlinux"));
        cfg.image_store = dir.path().join("images");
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

    fn c(&self) -> Client {
        Client::new(&self.socket)
    }

    /// Import a sparse ext4-looking image of `bytes`.
    fn image(&self, name: &str, bytes: u64) {
        let p = self.dir.path().join(format!("{name}.ext4"));
        let mut head = vec![0u8; 2048];
        head[1080] = 0x53;
        head[1081] = 0xEF;
        std::fs::write(&p, &head).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(bytes.max(1 << 20))
            .unwrap();
        self.c()
            .import_image(name, &p.display().to_string(), BTreeMap::new())
            .unwrap();
    }

    fn create(&self, name: &str, image: &str, disk_gib: Option<u64>) -> Result<VmInfo, String> {
        self.c()
            .create_vm(&CreateVmRequest {
                name: Some(name.into()),
                image: Some(image.into()),
                disk_gib,
                mem_mib: Some(256),
                ..Default::default()
            })
            .map_err(|e| e.to_string())
    }
}

fn disk_len(vm: &VmInfo) -> u64 {
    std::fs::metadata(&vm.rootfs).unwrap().len()
}

#[test]
fn a_disk_grows_at_create_and_clones_keep_it() {
    let lab = Lab::start();
    lab.image("runner", 70 << 20);
    let vm = lab.create("big", "runner", Some(3)).unwrap();
    assert_eq!(
        vm.state,
        VmState::Running,
        "the agent reported the grown filesystem"
    );
    assert_eq!(vm.disk_gib, Some(3));
    assert_eq!(disk_len(&vm), 3 * GIB);
    use std::os::unix::fs::MetadataExt;
    assert!(
        std::fs::metadata(&vm.rootfs).unwrap().blocks() * 512 < (70 << 20) + (8 << 20),
        "sparse: the growth takes no space"
    );
    // Restarting keeps it (the check passes again).
    lab.c().stop_vm("big").unwrap();
    assert_eq!(lab.c().start_vm("big").unwrap().state, VmState::Running);

    // Snapshots and forks keep the size; a different size is refused.
    let snap = lab
        .c()
        .snapshot_vm("big", Some("s"), BTreeMap::new())
        .unwrap();
    assert_eq!(snap.disk_gib, Some(3));
    let fork = lab.c().fork_vm(&snap.id, &ForkRequest::default()).unwrap();
    let clone = lab.c().get_vm(&fork.vms[0].id).unwrap();
    // (The fake snapshot's disk is a placeholder; real HVF checks its length.)
    assert_eq!(clone.disk_gib, Some(3));
    let err = lab
        .c()
        .fork_vm(
            &snap.id,
            &ForkRequest {
                disk_gib: Some(8),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("clones keep their snapshot's disk (3 GiB)"),
        "{err}"
    );
    lab.c()
        .fork_vm(
            &snap.id,
            &ForkRequest {
                disk_gib: Some(3),
                ..Default::default()
            },
        )
        .expect("the same size is fine");

    // Without a size, nothing changes.
    let plain = lab.create("plain", "runner", None).unwrap();
    assert_eq!((plain.disk_gib, disk_len(&plain)), (None, 70 << 20));
}

#[test]
fn shrinking_and_silly_sizes_are_refused() {
    let lab = Lab::start();
    // (Shrinking against a multi-GiB image is covered by the unit test;
    // importing one here would copy gigabytes.)
    lab.image("wide", 70 << 20);
    let err = lab.create("zero", "wide", Some(0)).unwrap_err();
    assert!(err.contains("1-4096 GiB"), "{err}");
    let err = lab.create("huge", "wide", Some(1 << 20)).unwrap_err();
    assert!(err.contains("1-4096 GiB"), "{err}");
    assert!(
        lab.c().list_vms().unwrap().is_empty(),
        "nothing left behind"
    );
}

#[test]
fn an_old_agent_is_refused_instead_of_a_tiny_disk() {
    let lab = Lab::start();
    lab.image("old-agent-img", 70 << 20);
    let err = lab.create("box", "old-agent-img", Some(4)).unwrap_err();
    assert!(err.contains("predates disk growing"), "{err}");
    assert!(
        lab.c().get_vm("box").is_err(),
        "a failed create leaves no VM"
    );
    // Without a size it runs as before.
    assert_eq!(
        lab.create("ok", "old-agent-img", None).unwrap().state,
        VmState::Running
    );
}

#[test]
fn workspaces_take_a_disk_size() {
    let lab = Lab::start();
    lab.image("runner", 70 << 20);
    let ws = lab
        .c()
        .create_workspace(&WorkspaceCreateRequest {
            name: "dev".into(),
            image: Some("runner".into()),
            disk_gib: Some(2),
            ..Default::default()
        })
        .unwrap();
    let vm = lab.c().get_vm(&ws.vm_id).unwrap();
    assert_eq!((vm.disk_gib, disk_len(&vm)), (Some(2), 2 * GIB));
}
