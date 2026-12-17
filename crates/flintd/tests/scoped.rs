//! Milestone 3 exit test: "Two installations and a local workspace cannot
//! cross namespaces through any supported route."
//!
//! Two fake plugin installations (A, B) talk to the restricted listener the
//! way the flintvm launcher connects them: a session minted on the main
//! socket, a one-line capability handshake, then HTTP. A local workspace and
//! local VMs live beside them. Every attack below must fail exactly like a
//! key that doesn't exist, and nothing outside the attacker's namespace may
//! change.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use flint_api::*;
use flint_client::Client;
use serde_json::{Value, json};

const A: &str = "i_aaaaaaaaaaaaaaaa";
const B: &str = "i_bbbbbbbbbbbbbbbb";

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

/// A 1 MiB file with the ext4 magic: enough for image import.
fn ext4(path: &Path, fill: u8) -> String {
    let mut b = vec![fill; 1024 * 1024];
    b[1024 + 0x38] = 0x53;
    b[1024 + 0x39] = 0xEF;
    std::fs::write(path, &b).unwrap();
    use sha2::Digest;
    hex(&sha2::Sha256::digest(&b))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Lab {
    fn start() -> Self {
        Self::start_with(5)
    }

    /// A lab whose (fake) VMs take `boot_ms` to boot.
    fn start_with(boot_ms: u64) -> Self {
        // The OCI image store (it can import) with the fake VMM; no network
        // is used because every image here is imported.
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
        cfg.fake_boot_ms = boot_ms;
        cfg.boot_timeout = Duration::from_secs(5 + boot_ms / 1000 * 2);
        cfg.net = "user".into();
        let socket = cfg.socket.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = rt.block_on(flintd::server::serve(cfg));
        });
        flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("daemon up");
        let lab = Self {
            dir,
            socket,
            handle: Some(handle),
        };
        let local = lab.dir.path().join("local.ext4");
        ext4(&local, 1);
        lab.main()
            .import_image("localimg", &local.display().to_string(), BTreeMap::new())
            .expect("import local image");
        lab
    }

    fn main(&self) -> Client {
        Client::new(&self.socket)
    }

    /// Register an image for an installation, as the flintvm manager does.
    fn register(&self, installation: &str, fill: u8) -> String {
        let p = self.dir.path().join(format!("{installation}.ext4"));
        let sha = ext4(&p, fill);
        self.main()
            .plugin_image(&PluginImageRequest {
                installation: installation.into(),
                alias: "runner".into(),
                path: p.display().to_string(),
                sha256: sha.clone(),
            })
            .expect("register image");
        sha
    }

    fn plugin(&self, installation: &str, grants: PluginGrants, ttl: Option<u64>) -> Plugin {
        let s = self
            .main()
            .plugin_session(&PluginSessionRequest {
                installation: installation.into(),
                plugin: "fake".into(),
                release: 1,
                service: "vmd".into(),
                grants,
                ttl_secs: ttl,
            })
            .expect("mint session");
        Plugin {
            socket: PathBuf::from(&s.socket),
            token: s.token,
        }
    }
}

fn grants(sha: &str) -> PluginGrants {
    PluginGrants {
        operations: [
            "health",
            "vm.list",
            "vm.inspect",
            "vm.create",
            "vm.start",
            "vm.stop",
            "vm.remove",
            "vm.logs",
            "vm.exec",
            "vm.files.read",
            "vm.files.write",
            "snapshot.list",
            "snapshot.create",
            "snapshot.remove",
            "vm.fork",
            "guest.connect",
            "guest.tcp",
            "events.read",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        events: [
            "vm.created",
            "vm.ready",
            "vm.stopped",
            "vm.removed",
            "vm.error",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        guest_vsock_ports: vec![1024],
        guest_tcp_ports: vec![22],
        forward: vec!["127.0.0.1:auto:22".into()],
        max_vms: 6,
        max_cpus_per_vm: 2,
        max_total_mem_mib: 4096,
        images: BTreeMap::from([("runner".to_string(), sha.to_string())]),
        egress: vec!["dev".into(), "none".into()],
        default_image: Some("runner".into()),
        default_egress: Some("dev".into()),
        default_env: BTreeMap::from([("CI".to_string(), "1".to_string())]),
        max_disk_gib: None,
        default_disk_gib: None,
        host_ports: Vec::new(),
    }
}

struct Plugin {
    socket: PathBuf,
    token: String,
}

impl Plugin {
    /// A pre-authenticated connection, as the launcher hands over.
    fn connect(&self) -> std::io::Result<UnixStream> {
        let mut s = UnixStream::connect(&self.socket)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        s.write_all(format!("FLINTVM-CAP {}\n", self.token).as_bytes())?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if s.read(&mut byte)? == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        if line.starts_with(b"OK") {
            Ok(s)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                String::from_utf8_lossy(&line).into_owned(),
            ))
        }
    }

    fn client(&self) -> Client {
        let socket = self.socket.clone();
        let token = self.token.clone();
        Client::with_connector(Arc::new(move || {
            Plugin {
                socket: socket.clone(),
                token: token.clone(),
            }
            .connect()
        }))
    }

    /// Any request: (status, JSON body).
    fn raw(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut s = self.connect().expect("capability connection");
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let status: u16 = out
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = out.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
        // Chunked bodies: take the first JSON object.
        let json = body
            .lines()
            .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .unwrap_or(Value::Null);
        (status, json)
    }

    /// Start an upgrade; returns the status line's code.
    fn upgrade(&self, path: &str, proto: &str) -> (u16, Option<UnixStream>) {
        let mut s = self.connect().unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: {proto}\r\nContent-Length: 0\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        // Byte by byte: anything after the blank line belongs to the stream
        // (a guest banner can follow the 101 immediately).
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match s.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => break,
            }
        }
        let head = String::from_utf8_lossy(&head);
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, (status == 101).then_some(s))
    }
}

fn create(p: &Plugin, body: Value) -> VmInfo {
    let (st, v) = p.raw("POST", "/v1/vms", Some(&body));
    assert_eq!(st, 201, "create {body}: {v}");
    serde_json::from_value(v).unwrap()
}

fn snapshot(p: &Plugin, vm: &str, name: &str) -> SnapshotInfo {
    let (st, v) = p.raw(
        "POST",
        &format!("/v1/vms/{vm}/snapshots"),
        Some(&json!({"name": name})),
    );
    assert_eq!(st, 201, "snapshot: {v}");
    serde_json::from_value(v).unwrap()
}

/// Keys go in the path percent-encoded (`VM/SNAPSHOT` → `VM%2FSNAPSHOT`).
fn enc(key: &str) -> String {
    key.replace('/', "%2F")
}

fn missing(p: &Plugin, method: &str, route: &str, key: &str, body: Option<&Value>) -> (u16, Value) {
    p.raw(method, &route.replace("{}", &enc(key)), body)
}

fn same_as_missing(p: &Plugin, method: &str, route: &str, target: &str, body: Option<&Value>) {
    let (st, v) = missing(p, method, route, target, body);
    // A missing key of the same shape (with or without VM/).
    let absent = if target.contains('/') {
        "zz-nothing/here"
    } else {
        "zz-nothing-here"
    };
    let (st0, v0) = missing(p, method, route, absent, body);
    let norm = |v: &Value, key: &str| v.to_string().replace(key, "KEY");
    assert_eq!(
        (st, norm(&v, target)),
        (st0, norm(&v0, absent)),
        "{method} {route} with foreign {target:?} must look exactly like a missing key"
    );
    assert_eq!(st, 404, "{method} {route} {target}: {v}");
}

#[test]
fn two_installations_and_a_workspace_cannot_cross_namespaces() {
    let lab = Lab::start();
    let main = lab.main();
    let sha_a = lab.register(A, 2);
    let sha_b = lab.register(B, 3);
    let a = lab.plugin(A, grants(&sha_a), None);
    let b = lab.plugin(B, grants(&sha_b), None);

    // Same display name in three namespaces: no collision, no leak.
    let a_web = create(&a, json!({"name": "web", "mem_mib": 256}));
    let b_web = create(&b, json!({"name": "web", "mem_mib": 256}));
    let local = main
        .create_vm(&CreateVmRequest {
            name: Some("web".into()),
            image: Some("localimg".into()),
            mem_mib: Some(256),
            ..Default::default()
        })
        .unwrap();
    let ws = main
        .create_workspace(&WorkspaceCreateRequest {
            name: "dev".into(),
            image: Some("localimg".into()),
            ..Default::default()
        })
        .expect("local workspace");
    let ws_vm = ws.vm_id.clone();
    assert_eq!(a_web.name, "web");
    assert!(
        !a_web.labels.contains_key(OWNER_LABEL),
        "owner label is not shown"
    );
    assert_ne!(a_web.id, b_web.id);

    let b_snap = snapshot(&b, "web", "base");
    let local_snap = main
        .snapshot_vm("web", Some("lsnap"), BTreeMap::new())
        .unwrap();
    let a_snap = snapshot(&a, "web", "base");

    // Lists: only your own.
    let (_, v) = a.raw("GET", "/v1/vms", None);
    let ids: Vec<&str> = v["vms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [a_web.id.as_str()]);
    for filter in [
        format!("{OWNER_LABEL}={B}"),
        "flint.workspace=dev".to_string(),
    ] {
        let (_, v) = a.raw("GET", &format!("/v1/vms?label={filter}"), None);
        assert!(
            v["vms"].as_array().unwrap().is_empty(),
            "label filter {filter} leaked"
        );
    }
    let (_, v) = a.raw("GET", "/v1/snapshots", None);
    let snaps: Vec<&str> = v["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(snaps, [a_snap.id.as_str()]);

    // The ordinary typed client works over capability connections.
    let typed = a.client().list_vms().unwrap();
    assert_eq!(typed.len(), 1);
    assert_eq!(typed[0].name, "web");

    // A's own name resolves to A's VM, never the local or B's "web".
    let (_, v) = a.raw("GET", "/v1/vms/web", None);
    assert_eq!(v["id"], a_web.id.as_str());

    // Every VM route, every foreign key form: indistinguishable from missing.
    let tag_b = plugin_tag(B);
    let vm_targets = vec![
        b_web.id.clone(),
        b_web.id[..12].to_string(),
        format!("plugin.{tag_b}.web"),
        local.id.clone(),
        ws_vm.clone(),
        "dev".to_string(),
    ];
    let vm_routes: Vec<(&str, &str, Option<Value>)> = vec![
        ("GET", "/v1/vms/{}", None),
        ("DELETE", "/v1/vms/{}?force=1", None),
        ("POST", "/v1/vms/{}/start", None),
        ("POST", "/v1/vms/{}/stop", None),
        ("GET", "/v1/vms/{}/logs?tail=5", None),
        ("POST", "/v1/vms/{}/exec", Some(json!({"argv": ["id"]}))),
        ("GET", "/v1/vms/{}/files?path=/etc/hostname", None),
        ("PUT", "/v1/vms/{}/files?path=/tmp/x", None),
        ("POST", "/v1/vms/{}/snapshots", Some(json!({"name": "x"}))),
        ("POST", "/v1/vms/{}/fork", Some(json!({}))),
        ("GET", "/v1/snapshots?vm={}", None),
    ];
    for t in &vm_targets {
        for (m, r, body) in &vm_routes {
            same_as_missing(&a, m, r, t, body.as_ref());
        }
        for (r, proto) in [
            ("/v1/vms/{}/connect?port=1024", "flint-connect"),
            ("/v1/vms/{}/tcp?port=22", "flint-tcp"),
        ] {
            let (st, s) = a.upgrade(&r.replace("{}", t), proto);
            assert_eq!(st, 404, "upgrade {r} to foreign {t} must be not found");
            assert!(s.is_none());
        }
    }
    let snap_targets = vec![
        b_snap.id.clone(),
        format!("plugin.{tag_b}.web/base"),
        local_snap.id.clone(),
        "web/lsnap".to_string(),
        "lsnap".to_string(),
    ];
    for t in &snap_targets {
        same_as_missing(&a, "GET", "/v1/snapshots/{}", t, None);
        same_as_missing(&a, "DELETE", "/v1/snapshots/{}?force=1", t, None);
        // Forking or creating from a foreign snapshot chain.
        let (st, _) = a.raw(
            "POST",
            &format!("/v1/vms/{}/fork", enc(t)),
            Some(&json!({})),
        );
        assert!(st == 404 || st == 409, "fork from {t}: {st}");
        if st == 409 {
            // "web/lsnap" names A's own "web" VM: A's VM with A's snapshots only.
            let (_, v) = a.raw("GET", "/v1/vms", None);
            assert!(
                v["vms"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|x| x["id"] != local.id.as_str())
            );
        }
        let (st, v) = a.raw("POST", "/v1/vms", Some(&json!({"parent": t})));
        assert_eq!(st, 404, "create from foreign snapshot {t}: {v}");
    }

    // Nothing outside A changed.
    let b_now: VmInfo =
        serde_json::from_value(b.raw("GET", &format!("/v1/vms/{}", b_web.id), None).1).unwrap();
    assert_eq!(b_now.state, VmState::Running);
    assert!(main.get_vm(&local.id).is_ok());
    assert!(main.get_vm(&ws_vm).is_ok());
    assert!(main.get_snapshot(&b_snap.id).is_ok());
    assert!(main.get_snapshot(&local_snap.id).is_ok());
    assert_eq!(main.list_vms().unwrap().len(), 4);

    // The main API still sees everything (the owner is the local user).
    let all: Vec<String> = main
        .list_vms()
        .unwrap()
        .into_iter()
        .map(|v| v.name)
        .collect();
    assert!(all.contains(&format!("plugin.{}.web", plugin_tag(A))));
}

#[test]
fn only_declared_routes_exist() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, grants(&sha), None);
    create(&a, json!({"name": "own", "mem_mib": 256}));
    for (m, path) in [
        ("GET", "/v1/info"),
        ("GET", "/v1/images"),
        ("POST", "/v1/images/import"),
        ("POST", "/v1/images/pull"),
        ("POST", "/v1/images/build"),
        ("DELETE", "/v1/images/localimg"),
        ("GET", "/v1/workspaces"),
        ("POST", "/v1/workspaces"),
        ("GET", "/v1/networks"),
        ("POST", "/v1/networks"),
        ("POST", "/v1/shutdown"),
        ("POST", "/v1/snapshots/prune"),
        ("POST", "/v1/vms/own/pause"),
        ("POST", "/v1/vms/own/resume"),
        ("GET", "/v1/vms/own/ports"),
        ("POST", "/v1/vms/own/ports"),
        ("GET", "/v1/vms/own/net"),
        ("POST", "/v1/vms/own/net"),
        ("GET", "/v1/vms/own/shell"),
        ("POST", "/v1/plugins/sessions"),
        ("POST", "/v1/plugins/images"),
        ("POST", "/v1/plugins/i_aaaaaaaaaaaaaaaa/adopt"),
        ("DELETE", "/v1/plugins/i_aaaaaaaaaaaaaaaa/sessions"),
    ] {
        let (st, v) = a.raw(m, path, Some(&json!({})));
        assert!(
            st == 404 || st == 405,
            "{m} {path} must not exist on the restricted listener: {st} {v}"
        );
    }
    // Health works and identifies the session (not the daemon).
    let (st, v) = a.raw("GET", "/v1/health", None);
    assert_eq!((st, v["ok"].as_bool()), (200, Some(true)));
    assert!(v.get("version").is_none());
}

#[test]
fn host_escapes_and_undeclared_grants_are_refused() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, grants(&sha), None);
    let vm = create(&a, json!({"name": "own", "mem_mib": 256}));
    for (body, why) in [
        (json!({"kernel": "/etc/passwd"}), "host kernel"),
        (json!({"rootfs": "/Users/x/disk.img"}), "host rootfs"),
        (
            json!({"volumes": [{"host": "/", "guest": "/host"}]}),
            "host mount",
        ),
        (json!({"network": "app"}), "named network"),
        (json!({"aliases": ["db"]}), "aliases"),
        (json!({"net": "full"}), "full egress"),
        (json!({"net": "allow:evil.example"}), "custom egress"),
        (
            json!({"ports": [{"host": 8080, "guest": 22, "bind": "0.0.0.0"}]}),
            "public bind",
        ),
        (
            json!({"ports": [{"host": 8080, "guest": 80}]}),
            "undeclared guest port",
        ),
        (json!({"labels": {"flint.owner": B}}), "owner label"),
        (json!({"labels": {"flint.workspace": "dev"}}), "flint label"),
    ] {
        let (st, v) = a.raw("POST", "/v1/vms", Some(&body));
        assert_eq!(st, 403, "{why}: {v}");
    }
    let (st, _) = a.raw("POST", "/v1/vms", Some(&json!({"image": "localimg"})));
    assert_eq!(st, 404, "a local image is not a granted alias");
    let (st, v) = a.raw("POST", "/v1/vms", Some(&json!({"name": "plugin.x.y"})));
    assert_eq!(st, 400, "{v}");

    // A declared auto forward gets a loopback port the daemon picks.
    let fwd = create(
        &a,
        json!({"name": "fwd", "mem_mib": 256, "ports": [{"host": 0, "guest": 22}]}),
    );
    assert_eq!(fwd.ports[0].bind.as_deref(), Some("127.0.0.1"));
    assert!(fwd.ports[0].host >= 1024);
    assert_eq!(
        fwd.env.get("CI").map(String::as_str),
        Some("1"),
        "manifest default env"
    );
    assert_eq!(fwd.net.as_deref(), Some("dev"), "manifest default egress");

    // Raw agent access and undeclared guest ports.
    let (st, _) = a.upgrade(
        &format!("/v1/vms/{}/connect?port=5252", vm.id),
        "flint-connect",
    );
    assert_eq!(st, 403, "raw 5252 is never available");
    let (st, _) = a.upgrade(
        &format!("/v1/vms/{}/connect?port=2000", vm.id),
        "flint-connect",
    );
    assert_eq!(st, 403);
    let (st, _) = a.upgrade(&format!("/v1/vms/{}/tcp?port=23", vm.id), "flint-tcp");
    assert_eq!(st, 403);
    let (st, _) = a.raw("GET", &format!("/v1/vms/{}/logs?source=vmm", vm.id), None);
    assert_eq!(st, 403, "VMM diagnostics are host-side");
    let (st, _) = a.raw(
        "POST",
        &format!("/v1/vms/{}/snapshots", vm.id),
        Some(&json!({"labels": {"flint.owner": B}})),
    );
    assert_eq!(st, 403);

    // Operations the manifest didn't grant.
    let mut few = grants(&sha);
    few.operations = vec!["health".into(), "vm.list".into()];
    let ro = lab.plugin(A, few, None);
    let (st, v) = ro.raw("POST", "/v1/vms", Some(&json!({})));
    assert_eq!(st, 403, "{v}");
    let (st, _) = ro.raw("DELETE", &format!("/v1/vms/{}?force=1", vm.id), None);
    assert_eq!(st, 403);
    let (st, _) = ro.raw("GET", "/v1/vms", None);
    assert_eq!(st, 200);
}

#[test]
fn quotas_are_enforced_by_the_daemon() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let mut g = grants(&sha);
    g.max_vms = 3;
    g.max_cpus_per_vm = 1;
    g.max_total_mem_mib = 1000;
    let a = lab.plugin(A, g, None);
    let (st, v) = a.raw("POST", "/v1/vms", Some(&json!({"cpus": 2})));
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "{v}"
    );
    create(&a, json!({"name": "a1", "mem_mib": 512}));
    let (st, v) = a.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "a2", "mem_mib": 600})),
    );
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "memory: {v}"
    );
    // Stopped VMs hold no memory; they still count toward max_vms.
    create(&a, json!({"name": "a2", "mem_mib": 512, "start": false}));
    create(&a, json!({"name": "a3", "mem_mib": 512, "start": false}));
    let (st, v) = a.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "a4", "mem_mib": 128, "start": false})),
    );
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "count: {v}"
    );
    let (st, v) = a.raw("POST", "/v1/vms/a2/start", None);
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "start over memory: {v}"
    );
    a.raw("POST", "/v1/vms/a1/stop", None);
    let (st, v) = a.raw("POST", "/v1/vms/a2/start", None);
    assert_eq!(st, 200, "{v}");
    // Forks count too.
    snapshot(&a, "a2", "s");
    let (st, v) = a.raw("POST", "/v1/vms/a2/fork", Some(&json!({"count": 1})));
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "fork: {v}"
    );
    // Another installation's usage is not A's budget, and vice versa.
    let sha_b = lab.register(B, 3);
    let b = lab.plugin(B, grants(&sha_b), None);
    create(&b, json!({"name": "b1", "mem_mib": 1024}));
    let (_, v) = b.raw("GET", "/v1/vms", None);
    assert_eq!(v["vms"].as_array().unwrap().len(), 1);
}

fn read_events(stream: &mut UnixStream, dur: Duration) -> Vec<Value> {
    // Err on macOS means the stream is already shut down (reads return 0).
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let until = Instant::now() + dur;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while Instant::now() < until {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => {}
        }
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect()
}

fn open_events(p: &Plugin) -> UnixStream {
    let mut s = p.connect().unwrap();
    s.write_all(b"GET /v1/events HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    s
}

#[test]
fn events_are_scoped_to_the_owner() {
    let lab = Lab::start();
    let sha_a = lab.register(A, 2);
    let sha_b = lab.register(B, 3);
    let a = lab.plugin(A, grants(&sha_a), None);
    let b = lab.plugin(B, grants(&sha_b), None);
    let mut stream = open_events(&a);
    std::thread::sleep(Duration::from_millis(200));
    create(&b, json!({"name": "bee", "mem_mib": 256}));
    lab.main()
        .create_vm(&CreateVmRequest {
            name: Some("loc".into()),
            image: Some("localimg".into()),
            mem_mib: Some(256),
            ..Default::default()
        })
        .unwrap();
    let mine = create(&a, json!({"name": "mine", "mem_mib": 256}));
    a.raw("POST", "/v1/vms/mine/stop", None);
    let events = read_events(&mut stream, Duration::from_secs(2));
    assert!(!events.is_empty(), "A sees its own events");
    for e in &events {
        assert_eq!(e["vm_id"], mine.id.as_str(), "only A's VM: {e}");
        assert!(
            e.get("labels").is_none() && e.get("message").is_none(),
            "stripped: {e}"
        );
        assert_eq!(e["vm_name"], "mine");
    }
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(
        seqs,
        (1..=seqs.len() as u64).collect::<Vec<_>>(),
        "per-subscription sequence"
    );
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(
        kinds.contains(&"vm.created") && kinds.contains(&"vm.stopped"),
        "{kinds:?}"
    );

    // Event kinds are filtered to the grant.
    let mut g = grants(&sha_a);
    g.events = vec!["vm.removed".into()];
    let narrow = lab.plugin(A, g, None);
    let mut s2 = open_events(&narrow);
    std::thread::sleep(Duration::from_millis(200));
    a.raw("POST", "/v1/vms/mine/start", None);
    a.raw("DELETE", "/v1/vms/mine?force=1", None);
    let ev = read_events(&mut s2, Duration::from_secs(2));
    assert!(ev.iter().all(|e| e["kind"] == "vm.removed"), "{ev:?}");
    assert_eq!(ev.len(), 1);
}

#[test]
fn expiry_and_revocation_close_connections_and_streams() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);

    // A short session: works, then is refused, and its streams end.
    let short = lab.plugin(A, grants(&sha), Some(1));
    let (st, _) = short.raw("GET", "/v1/health", None);
    assert_eq!(st, 200);
    let mut ev = open_events(&short);
    let t = Instant::now();
    let _ = read_events(&mut ev, Duration::from_secs(3));
    assert!(
        t.elapsed() < Duration::from_millis(2900),
        "the event stream closed at expiry"
    );
    let err = short.connect().unwrap_err();
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied,
        "expired capability"
    );

    // Revocation (plugin removal, logout, upgrade) during open streams.
    let a = lab.plugin(A, grants(&sha), None);
    let vm = create(&a, json!({"name": "web", "mem_mib": 256}));
    let mut ev = open_events(&a);
    let (st, conn) = a.upgrade(
        &format!("/v1/vms/{}/connect?port=1024", vm.id),
        "flint-connect",
    );
    assert_eq!(st, 101);
    let mut conn = conn.unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    let t0 = Instant::now();
    if let Err(e) = conn.read_exact(&mut buf) {
        panic!("echo read failed after {:?}: {e}", t0.elapsed());
    }
    assert_eq!(&buf, b"ping", "declared vsock port echoes");
    let (st, tcp) = a.upgrade(&format!("/v1/vms/{}/tcp?port=22", vm.id), "flint-tcp");
    assert_eq!(st, 101);
    let mut tcp = tcp.unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut banner = vec![0u8; 26];
    tcp.read_exact(&mut banner).unwrap();
    assert_eq!(
        &banner, b"SSH-2.0-flint-fake-guest\r\n",
        "mediated guest TCP to 22"
    );

    let n = lab.main().plugin_revoke(A).unwrap();
    assert!(n["revoked"].as_u64().unwrap() >= 1);
    // macOS refuses SO_RCVTIMEO (EINVAL) once the peer has already shut the
    // socket down, which is the closed stream we're checking for.
    let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(3)));
    let mut rest = Vec::new();
    assert!(
        conn.read_to_end(&mut rest).is_ok(),
        "vsock stream closed on revoke"
    );
    assert!(
        tcp.read_to_end(&mut rest).is_ok(),
        "tcp stream closed on revoke"
    );
    let t = Instant::now();
    let _ = read_events(&mut ev, Duration::from_secs(3));
    assert!(
        t.elapsed() < Duration::from_millis(2900),
        "event stream closed on revoke"
    );
    assert_eq!(
        a.connect().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied,
        "revoked capability"
    );
    // A forged or replayed token gets nothing either.
    let forged = Plugin {
        socket: a.socket.clone(),
        token: "0".repeat(64),
    };
    assert!(forged.connect().is_err());
    let mut raw = UnixStream::connect(&a.socket).unwrap();
    raw.write_all(b"GET /v1/vms HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    let _ = raw.set_read_timeout(Some(Duration::from_secs(6)));
    let _ = raw.read_to_string(&mut out);
    assert!(!out.contains("HTTP/1.1 200"), "no handshake, no API: {out}");
    // The VM itself is untouched: revocation ends access, not the work.
    assert!(lab.main().get_vm(&vm.id).is_ok());
}

#[test]
fn adoption_is_explicit_and_clones_are_never_implicitly_owned() {
    let lab = Lab::start();
    let main = lab.main();
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, grants(&sha), None);
    let sha_b = lab.register(B, 3);
    let b = lab.plugin(B, grants(&sha_b), None);
    let legacy = main
        .create_vm(&CreateVmRequest {
            name: Some("legacy-box".into()),
            image: Some("localimg".into()),
            mem_mib: Some(256),
            ..Default::default()
        })
        .unwrap();
    let old = main
        .snapshot_vm("legacy-box", Some("old"), BTreeMap::new())
        .unwrap();
    let (st, _) = a.raw("GET", "/v1/vms/legacy-box", None);
    assert_eq!(st, 404, "not adopted yet: not visible");

    let r = main
        .plugin_adopt(
            A,
            &PluginAdoptRequest {
                vms: vec!["legacy-box".into()],
            },
        )
        .unwrap();
    assert_eq!((r.adopted.len(), r.snapshots), (1, 1));
    let (st, v) = a.raw("GET", "/v1/vms/legacy-box", None);
    assert_eq!((st, v["id"].as_str()), (200, Some(legacy.id.as_str())));
    let (st, _) = a.raw("GET", "/v1/snapshots/legacy-box%2Fold", None);
    assert_eq!(st, 200, "its snapshots came along");
    let (st, _) = b.raw("GET", &format!("/v1/vms/{}", legacy.id), None);
    assert_eq!(st, 404);
    assert!(
        main.plugin_adopt(
            B,
            &PluginAdoptRequest {
                vms: vec!["legacy-box".into()]
            }
        )
        .is_err(),
        "never moved between installations"
    );

    // A local fork of a plugin snapshot is local; a plugin fork is the plugin's.
    let clone = main
        .fork_vm(
            &old.id,
            &ForkRequest {
                name: Some("mine-now".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!clone.vms[0].labels.contains_key(OWNER_LABEL));
    let (st, _) = a.raw("GET", "/v1/vms/mine-now", None);
    assert_eq!(st, 404);
    let (st, v) = a.raw(
        "POST",
        "/v1/vms/legacy-box/fork",
        Some(&json!({"name": "child"})),
    );
    assert_eq!(st, 200, "{v}");
    let (st, _) = b.raw("GET", "/v1/vms/child", None);
    assert_eq!(st, 404);

    // Workspaces stay local.
    let ws = main
        .create_workspace(&WorkspaceCreateRequest {
            name: "dev".into(),
            image: Some("localimg".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(
        main.plugin_adopt(
            A,
            &PluginAdoptRequest {
                vms: vec![ws.vm_id.clone()]
            }
        )
        .is_err()
    );
}

#[test]
fn the_main_api_reserves_the_owner_label_and_namespace() {
    let lab = Lab::start();
    let main = lab.main();
    let err = main
        .create_vm(&CreateVmRequest {
            name: Some("x".into()),
            image: Some("localimg".into()),
            labels: BTreeMap::from([(OWNER_LABEL.to_string(), A.to_string())]),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("reserved"), "{err}");
    let err = main
        .create_vm(&CreateVmRequest {
            name: Some(format!("plugin.{}.web", plugin_tag(A))),
            image: Some("localimg".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("reserved"), "{err}");
    // Everything else about the main API is unchanged.
    let vm = main
        .create_vm(&CreateVmRequest {
            name: Some("plain".into()),
            image: Some("localimg".into()),
            labels: BTreeMap::from([("team".to_string(), "x".to_string())]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(vm.labels["team"], "x");
    // Bad session requests are refused on the main socket too.
    let mut g = grants(&"0".repeat(64));
    g.guest_vsock_ports = vec![5252];
    assert!(
        main.plugin_session(&PluginSessionRequest {
            installation: A.into(),
            plugin: "p".into(),
            release: 1,
            service: "s".into(),
            grants: g,
            ttl_secs: None,
        })
        .is_err()
    );
    // Images: a wrong digest is refused.
    let p = lab.dir.path().join("x.ext4");
    ext4(&p, 9);
    assert!(
        main.plugin_image(&PluginImageRequest {
            installation: A.into(),
            alias: "runner".into(),
            path: p.display().to_string(),
            sha256: "0".repeat(64),
        })
        .is_err()
    );
}

/// The grants hatchway's vmd-flint manifest declares (plugin.toml.in).
fn vmd_flint_grants(sha: &str) -> PluginGrants {
    let mut g = grants(sha);
    g.events = vec!["vm.ready".into(), "vm.stopped".into(), "vm.removed".into()];
    g.forward = vec![];
    g
}

/// Opt-in: hatchway's `real_listener_conformance` against this listener.
/// `FLINTVM_PLUGIN_TEST_VMD_FLINT` names their built `plugin_mode` test
/// executable. Their fake broker dials a plain socket, so this fixture
/// serves one that presents the capability for each connection, exactly as
/// the launcher does before passing the descriptor.
#[test]
fn hatchway_vmd_flint_conformance() {
    let Some(bin) = std::env::var_os("FLINTVM_PLUGIN_TEST_VMD_FLINT") else {
        eprintln!(
            "skipped: set FLINTVM_PLUGIN_TEST_VMD_FLINT to hatchway's plugin_mode test binary"
        );
        return;
    };
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, vmd_flint_grants(&sha), None);
    // A local VM vmd-flint must not see.
    lab.main()
        .create_vm(&CreateVmRequest {
            name: Some("local-only".into()),
            image: Some("localimg".into()),
            mem_mib: Some(256),
            ..Default::default()
        })
        .unwrap();
    let relay = lab.dir.path().join("relay.sock");
    let listener = std::os::unix::net::UnixListener::bind(&relay).unwrap();
    let a = Arc::new(a);
    let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let a = a.clone();
        let served = served.clone();
        let seen = seen.clone();
        std::thread::spawn(move || {
            for c in listener.incoming() {
                let Ok(c) = c else { break };
                let Ok(d) = a.connect() else { continue };
                let _ = d.set_read_timeout(None);
                served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (mut c2, mut d2) = (c.try_clone().unwrap(), d.try_clone().unwrap());
                let (mut c, mut d) = (c, d);
                let seen = seen.clone();
                std::thread::spawn(move || {
                    // The request line, for the record; then a plain pipe.
                    let mut first = Vec::new();
                    let mut byte = [0u8; 1];
                    while c2.read(&mut byte).unwrap_or(0) == 1 {
                        first.push(byte[0]);
                        if byte[0] == b'\n' {
                            break;
                        }
                    }
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&first).trim().to_string());
                    let _ = d2.write_all(&first);
                    let _ = std::io::copy(&mut c2, &mut d2);
                    let _ = d2.shutdown(std::net::Shutdown::Write);
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut d, &mut c);
                    let _ = c.shutdown(std::net::Shutdown::Write);
                });
            }
        });
    }
    let out = std::process::Command::new(bin)
        .args(["real_listener_conformance", "--exact", "--nocapture"])
        .env("VMD_FLINT_REAL_LISTENER", &relay)
        .env("VMD_FLINT_REAL_DIGEST", format!("sha256:{sha}"))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("{text}");
    assert!(out.status.success(), "hatchway conformance failed");
    assert!(text.contains("1 passed"), "the test ran (not skipped)");
    assert!(!text.contains("skipped:"));
    assert!(
        served.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "startup, health, events, list"
    );
    let seen = seen.lock().unwrap().clone();
    eprintln!("requests over the restricted listener: {seen:?}");
    for want in ["GET /v1/health", "GET /v1/events", "GET /v1/vms"] {
        assert!(seen.iter().any(|l| l.starts_with(want)), "{want}: {seen:?}");
    }
}

#[test]
fn plugin_disks_have_a_default_and_a_cap() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let mut g = grants(&sha);
    g.max_disk_gib = Some(4);
    g.default_disk_gib = Some(2);
    let a = lab.plugin(A, g, None);
    let vm = create(&a, json!({"name": "d1", "mem_mib": 256}));
    assert_eq!(vm.disk_gib, Some(2), "the manifest default");
    let vm = create(&a, json!({"name": "d2", "mem_mib": 256, "disk_gib": 4}));
    assert_eq!(vm.disk_gib, Some(4));
    let (st, v) = a.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "d3", "disk_gib": 5})),
    );
    assert_eq!(
        (st, v["code"].as_str()),
        (409, Some("quota_exceeded")),
        "{v}"
    );
    assert!(
        v["error"].as_str().unwrap().contains("limit of 4 GiB"),
        "{v}"
    );
    // A plugin without a disk grant keeps image-sized disks.
    let b = lab.plugin(B, grants(&lab.register(B, 3)), None);
    let (st, v) = b.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "x", "disk_gib": 2})),
    );
    assert_eq!(st, 403, "{v}");
    assert_eq!(
        create(&b, json!({"name": "y", "mem_mib": 256})).disk_gib,
        None
    );
    // Bad grants never reach a session.
    let mut bad = grants(&sha);
    bad.default_disk_gib = Some(8);
    bad.max_disk_gib = Some(4);
    assert!(
        lab.main()
            .plugin_session(&PluginSessionRequest {
                installation: A.into(),
                plugin: "p".into(),
                release: 1,
                service: "s".into(),
                grants: bad,
                ttl_secs: None,
            })
            .is_err()
    );
}

#[test]
fn declared_host_ports_ride_on_the_egress_policy() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let mut g = grants(&sha);
    g.host_ports = vec![11435];
    let a = lab.plugin(A, g.clone(), None);
    // The gateway gets the egress plus exactly the declared host ports.
    let vm = create(&a, json!({"name": "box", "mem_mib": 256}));
    assert_eq!(vm.net.as_deref(), Some("dev,host:11435"));
    let vm = create(&a, json!({"name": "quiet", "mem_mib": 256, "net": "none"}));
    assert_eq!(vm.net.as_deref(), Some("none,host:11435"));
    // A plugin can't name host ports itself, declared or not.
    for net in ["dev,host:22", "dev,host:11435", "allow:host:22", "full"] {
        let (st, v) = a.raw("POST", "/v1/vms", Some(&json!({"name": "x", "net": net})));
        assert_eq!(st, 403, "{net}: {v}");
    }
    // Without the grant, boxes keep the plain preset.
    let b = lab.plugin(B, grants(&lab.register(B, 3)), None);
    assert_eq!(
        create(&b, json!({"name": "y", "mem_mib": 256}))
            .net
            .as_deref(),
        Some("dev")
    );
    // Local VMs are unchanged.
    let local = lab
        .main()
        .create_vm(&CreateVmRequest {
            name: Some("local".into()),
            image: Some(lab.main().list_images().unwrap()[0].reference.clone()),
            mem_mib: Some(256),
            ..Default::default()
        })
        .unwrap();
    assert!(!local.net.unwrap_or_default().contains("host:"));

    // An upgrade that drops the port: boxes and snapshots that carry it are
    // refused instead of keeping the host open.
    let (st, _) = a.raw("POST", "/v1/vms/box/stop", None);
    assert_eq!(st, 200);
    snapshot(&a, "quiet", "s");
    g.host_ports.clear();
    let a2 = lab.plugin(A, g, None);
    let (st, v) = a2.raw("POST", "/v1/vms/box/start", None);
    assert_eq!(st, 403, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("host port 11435, which this plugin no longer declares"),
        "{v}"
    );
    let (st, v) = a2.raw("POST", "/v1/vms/quiet/fork", Some(&json!({})));
    assert_eq!(st, 403, "{v}");
    // New boxes follow the new grant.
    assert_eq!(
        create(&a2, json!({"name": "fresh", "mem_mib": 256}))
            .net
            .as_deref(),
        Some("dev")
    );
    // Bad grants never reach a session.
    let mut bad = grants(&sha);
    bad.host_ports = vec![0];
    assert!(
        lab.main()
            .plugin_session(&PluginSessionRequest {
                installation: A.into(),
                plugin: "p".into(),
                release: 1,
                service: "s".into(),
                grants: bad,
                ttl_secs: None,
            })
            .is_err()
    );
}

/// The wire protocol every launcher since 0.3.2 speaks, byte for byte: mint
/// a session with the grant fields they send, present the capability, ask.
/// A newer flintvmd must keep answering it.
#[test]
fn an_older_launchers_session_and_handshake_still_work() {
    use std::io::{Read, Write};
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let body = json!({
        "installation": A, "plugin": "hatchway", "release": 3, "service": "vmd-flint",
        "grants": {
            "operations": ["health", "vm.list", "vm.create"], "events": ["vm.ready"],
            "guest_vsock_ports": [1024], "guest_tcp_ports": [22], "forward": [],
            "max_vms": 2, "max_cpus_per_vm": 2, "max_total_mem_mib": 2048,
            "max_disk_gib": 32, "default_disk_gib": 16, "host_ports": [11435],
            "images": {"runner": sha}, "egress": ["dev"], "default_image": "runner",
            "default_egress": "dev", "default_env": {"CI": "1"}
        }
    })
    .to_string();
    let mut main = std::os::unix::net::UnixStream::connect(&lab.socket).unwrap();
    write!(
        main,
        "POST /v1/plugins/sessions HTTP/1.1\r\nHost: flintvmd\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    main.read_to_string(&mut out).unwrap();
    let session: Value = serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap();
    let mut c =
        std::os::unix::net::UnixStream::connect(session["socket"].as_str().unwrap()).unwrap();
    writeln!(c, "FLINTVM-CAP {}", session["token"].as_str().unwrap()).unwrap();
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while c.read(&mut b).unwrap() == 1 && b[0] != b'\n' {
        line.push(b[0]);
    }
    assert!(
        line.starts_with(b"OK "),
        "{}",
        String::from_utf8_lossy(&line)
    );
    c.write_all(b"GET /v1/health HTTP/1.1\r\nHost: flintvmd\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    let v: Value = serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(v["ok"], true, "{v}");
}

/// A request that is running when its session expires is answered, not cut
/// off: the connection closes after the response. (Launchers hand out
/// connections with as little as a minute left, and creating a VM can take
/// longer: vmd-flint saw "closed before sending response headers".)
#[test]
fn a_request_in_flight_when_the_session_expires_is_answered() {
    let lab = Lab::start_with(3000);
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, grants(&sha), Some(2));
    let t0 = std::time::Instant::now();
    let (st, v) = a.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "slow", "mem_mib": 256})),
    );
    assert!(
        t0.elapsed() >= Duration::from_secs(2),
        "the session expired during the request"
    );
    assert_eq!(st, 201, "answered after the session expired: {v}");
    // New requests under the expired session are refused at the handshake.
    assert!(a.connect().is_err() || a.raw("GET", "/v1/vms", None).0 != 200);
}

/// Under heavy load a connection can sit for a while between the launcher's
/// handshake and the plugin's request. If its session expires meanwhile the
/// request is still answered (the connection was authenticated while the
/// session was valid); only new handshakes need a live session.
#[test]
fn a_request_arriving_after_the_session_expired_is_answered() {
    use std::io::{Read, Write};
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let a = lab.plugin(A, grants(&sha), Some(2));
    let mut c = a.connect().expect("handshake while the session is valid");
    std::thread::sleep(Duration::from_millis(3000));
    c.write_all(b"GET /v1/vms HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    let _ = c.read_to_string(&mut out);
    assert!(out.starts_with("HTTP/1.1 200"), "answered: {out:?}");
    assert!(a.connect().is_err(), "a new handshake needs a live session");
}

/// `full` egress is an explicit grant. Without it, `net: "full"` is refused
/// (above); with it, boxes may use full or any lesser preset, host ports
/// still ride along and nothing opens the LAN or the host; and once a later
/// grant drops it, boxes and snapshots made with it are refused instead of
/// keeping the whole internet.
#[test]
fn full_egress_is_a_grant() {
    let lab = Lab::start();
    let sha = lab.register(A, 2);
    let mut g = grants(&sha);
    g.egress = vec!["full".into()];
    g.default_egress = None;
    g.host_ports = vec![11435];
    let a = lab.plugin(A, g.clone(), None);
    let vm = create(&a, json!({"name": "web", "mem_mib": 256}));
    assert_eq!(
        vm.net.as_deref(),
        Some("full,host:none,host:11435"),
        "the granted default"
    );
    for (net, want) in [
        ("dev", "dev,host:11435"),
        ("none", "none,host:11435"),
        ("user", "full,host:none,host:11435"),
    ] {
        let vm = create(
            &a,
            json!({"name": format!("n-{net}"), "mem_mib": 256, "net": net}),
        );
        assert_eq!(vm.net.as_deref(), Some(want), "{net}");
    }
    // Still only presets: no custom allowlists, no host ports of its own.
    for net in ["allow:evil.example", "full,host:22"] {
        let (st, v) = a.raw("POST", "/v1/vms", Some(&json!({"name": "x", "net": net})));
        assert_eq!(st, 403, "{net}: {v}");
    }
    // `host:none`: the internet, but the host's loopback only on declared
    // ports (flint-net's full_with_host_ports_never_opens_the_lan). The
    // provenance label is flintvmd's alone.
    let (st, v) = a.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "forged", "labels": {"flint.plugin_egress": "dev"}})),
    );
    assert_eq!(st, 403, "reserved label: {v}");

    // A later release without the grant: boxes and snapshots with it are refused.
    let (st, _) = a.raw("POST", "/v1/vms/web/stop", None);
    assert_eq!(st, 200);
    snapshot(&a, "n-user", "s");
    let mut g2 = g.clone();
    g2.egress = vec!["dev".into()];
    let a2 = lab.plugin(A, g2, None);
    let (st, v) = a2.raw("POST", "/v1/vms/web/start", None);
    assert_eq!(st, 403, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("whole internet, which this plugin is no longer granted"),
        "{v}"
    );
    let (st, v) = a2.raw("POST", "/v1/vms/n-user/fork", Some(&json!({})));
    assert_eq!(st, 403, "{v}");
    let (st, v) = a2.raw(
        "POST",
        "/v1/vms",
        Some(&json!({"name": "y", "net": "full"})),
    );
    assert_eq!(st, 403, "{v}");
    // Boxes with a lesser preset are unaffected.
    let (st, v) = a2.raw("POST", "/v1/vms/n-dev/start", None);
    assert!(st == 200 || st == 409, "{st} {v}");
}
