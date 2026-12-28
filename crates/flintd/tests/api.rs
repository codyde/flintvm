//! End-to-end tests for the daemon API against the in-process fake backend:
//! lifecycle, streaming exec, shell upgrade, logs, events, snapshots, forks,
//! files, admission control and restart reconciliation.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use flint_api::*;
use flint_client::Client;

fn write_assets(dir: &Path) {
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("vmlinux"), b"fake-kernel").unwrap();
    std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
}

/// Start flintvmd on a background thread. Returns (socket, join handle).
fn start_daemon(dir: &Path, budget_mib: Option<u64>) -> (PathBuf, JoinHandle<()>) {
    write_assets(dir);
    let mut cfg = flintd::Config::resolve(true, Some(dir.to_path_buf()));
    cfg.socket = dir.join("flintvmd.sock");
    cfg.fake_boot_ms = 5;
    cfg.boot_timeout = Duration::from_secs(5);
    // The default, whatever FLINTVM_NET or a config file says.
    cfg.net = DEFAULT_NET.into();
    if let Some(b) = budget_mib {
        cfg.budget_mib = b;
    }
    let socket = cfg.socket.clone();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = rt.block_on(flintd::server::serve(cfg));
    });
    flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("daemon ready");
    (socket, handle)
}

fn stop_daemon(socket: &Path, handle: JoinHandle<()>) {
    let _ = Client::new(socket).shutdown();
    let _ = handle.join();
}

fn exec_capture(client: &Client, vm: &str, argv: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let req = ExecRequest {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = client
        .exec(vm, &req, |ev| match ev {
            ExecEvent::Stdout(d) => out.extend_from_slice(&d),
            ExecEvent::Stderr(d) => err.extend_from_slice(&d),
            _ => {}
        })
        .unwrap();
    (out, err, status.code())
}

#[test]
fn a_new_vm_does_not_reach_the_host_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let vm = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("api-net".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        vm.net.as_deref(),
        Some("full,host:none"),
        "an API create without `net` must get the same default as `flintvm run`"
    );
    let ws = c
        .create_workspace(&WorkspaceCreateRequest {
            name: "ws-net".into(),
            image: Some("alpine".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ws.net, "full,host:none");
    // Asking for it still works, and so does a single port.
    for net in ["user", "full", "full,host:none,host:11435"] {
        let vm = c
            .create_vm(&CreateVmRequest {
                net: Some(net.into()),
                start: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(vm.net.as_deref(), Some(net));
    }
    let off = c
        .create_vm(&CreateVmRequest {
            name: Some("api-nonet".into()),
            net: Some("none".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(off.net.as_deref(), Some("none"));
    stop_daemon(&socket, handle);
}

#[test]
fn named_networks_attach_alias_fork_and_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);

    let app = c.create_network("app").unwrap();
    assert_eq!(app.name, "app");
    assert!(app.subnet.ends_with(".0/24"));
    assert!(c.create_network("app").is_err(), "duplicate network");
    let other = c.create_network("other").unwrap();
    assert_ne!(app.subnet, other.subnet);

    // --alias without --network is rejected.
    let err = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("lonely".into()),
            aliases: vec!["x".into()],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.status(), Some(400), "{err}");

    // Unknown network is actionable.
    let err = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("badnet".into()),
            network: Some("nope".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.status(), Some(400));
    assert!(
        err.hint()
            .unwrap_or("")
            .contains("flintvm network create nope")
    );

    let db = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("db".into()),
            network: Some("app".into()),
            aliases: vec!["database".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(db.network.as_deref(), Some("app"));
    assert_eq!(db.aliases, vec!["database"]);
    let db_ip = db.network_ip.clone().unwrap();
    assert!(db_ip.starts_with("10.89."), "{db_ip}");

    let client = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("client".into()),
            network: Some("app".into()),
            ..Default::default()
        })
        .unwrap();
    assert_ne!(client.network_ip, db.network_ip);
    assert_eq!(client.aliases, Vec::<String>::new());

    // Alias collisions within a network are refused (also against VM names).
    let dup = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("other-app".into()),
            network: Some("app".into()),
            aliases: vec!["database".into()],
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(dup.status(), Some(409), "{dup}");

    // A VM on another network gets that network's subnet; no network = no IP.
    let out = c
        .create_vm(&CreateVmRequest {
            image: Some("alpine".into()),
            name: Some("outsider".into()),
            network: Some("other".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(out.network_ip.as_deref().unwrap().starts_with("10.89."));
    let o_ip: std::net::Ipv4Addr = out.network_ip.as_deref().unwrap().parse().unwrap();
    let d_ip: std::net::Ipv4Addr = db_ip.parse().unwrap();
    assert_ne!(o_ip.octets()[2], d_ip.octets()[2], "different subnets");

    // Network ls reports members.
    // The peer sockets of a network's VMs share a directory that other networks' VMs do not
    // have: the VMM's sandbox allows that directory only.
    let net_dir = |vm: &VmInfo| {
        let json = std::fs::read(Path::new(&vm.vm_dir).join("net.json")).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let sock = PathBuf::from(v["peer_sock"].as_str().unwrap());
        assert_eq!(
            sock.parent(),
            Path::new(v["udp_sock"].as_str().unwrap()).parent()
        );
        let own = sock.parent().unwrap();
        assert!(own.ends_with(&vm.id), "{own:?}");
        own.parent().unwrap().to_path_buf()
    };
    let octet = |vm: &VmInfo| {
        let ip: std::net::Ipv4Addr = vm.network_ip.as_deref().unwrap().parse().unwrap();
        ip.octets()[2]
    };
    assert!(net_dir(&db).ends_with(format!("net-{}", octet(&db))));
    assert_eq!(net_dir(&db), net_dir(&client));
    assert_ne!(net_dir(&db), net_dir(&out));

    let nets = c.list_networks().unwrap();
    let app_listed = nets.iter().find(|n| n.name == "app").unwrap();
    assert_eq!(app_listed.vms, vec!["client", "db"]);

    // rm refuses while VMs/snapshots reference it.
    assert_eq!(c.remove_network("app").unwrap_err().status(), Some(409));

    // A fork of a network VM joins the network with a fresh IP; an alias can be
    // attached to a single fork.
    let snap = c
        .snapshot_vm("db", Some("net-snap"), Default::default())
        .unwrap();
    assert_eq!(snap.network.as_deref(), Some("app"));
    let fork = c
        .fork_vm(
            &snap.id,
            &ForkRequest {
                name: Some("db-fork".into()),
                aliases: vec!["db-ro".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let f = &fork.vms[0];
    assert_eq!(f.network.as_deref(), Some("app"));
    assert_ne!(f.network_ip.as_deref(), Some(db_ip.as_str()));
    assert_eq!(f.aliases, vec!["db-ro"]);
    // A multi-fork cannot share one alias.
    let multi = c.fork_vm(
        &snap.id,
        &ForkRequest {
            count: Some(2),
            aliases: vec!["dup".into()],
            ..Default::default()
        },
    );
    assert_eq!(multi.unwrap_err().status(), Some(400));

    // Workspace create/fork attach to the network too.
    let ws = c
        .create_workspace(&WorkspaceCreateRequest {
            name: "wsnet".into(),
            image: Some("alpine".into()),
            network: Some("app".into()),
            aliases: vec!["ws-alias".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ws.network.as_deref(), Some("app"));
    let vm = c.get_vm("wsnet").unwrap();
    assert_eq!(vm.network.as_deref(), Some("app"));
    assert_eq!(vm.aliases, vec!["ws-alias"]);
    let wf = c
        .fork_workspace(
            "wsnet",
            &WorkspaceForkRequest {
                count: Some(1),
                name: Some("wsnet-fork".into()),
                network: Some("app".into()),
                aliases: vec!["ws-alias-2".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(wf.vms[0].network.as_deref(), Some("app"));
    assert_eq!(wf.vms[0].aliases, vec!["ws-alias-2"]);

    // Remove everything, then the network can be removed.
    for name in ["db-fork", "wsnet", "wsnet-fork", "db", "client", "outsider"] {
        let _ = c.remove_vm(name, true);
    }
    c.remove_network("app").unwrap();
    c.remove_network("other").unwrap();
    assert!(c.list_networks().unwrap().is_empty());
    stop_daemon(&socket, handle);
}

#[test]
fn workspaces_lifecycle_secrets_fork_remove() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let host_dir = dir.path().join("host-mount");
    std::fs::create_dir_all(&host_dir).unwrap();

    let created = c
        .create_workspace(&WorkspaceCreateRequest {
            name: "ws".into(),
            cpus: Some(2),
            mem_mib: Some(256),
            mounts: vec![WorkspaceMount {
                host: host_dir.display().to_string(),
                guest: "/work/host".into(),
                read_only: true,
            }],
            ports: vec![PortMapping {
                host: 45221,
                guest: 80,
                protocol: None,
                bind: None,
                stride: None,
            }],
            net: Some("full".into()),
            env: [("FOO".to_string(), "bar".to_string())].into(),
            secrets: [
                ("API_KEY".to_string(), "s3cret".to_string()),
                ("OTHER".to_string(), "x".to_string()),
            ]
            .into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(created.name, "ws");
    assert_eq!(created.state, VmState::Running);
    assert_eq!(created.workdir, "/work");
    assert_eq!(created.net, "full");
    assert_eq!(created.secrets, vec!["API_KEY", "OTHER"]);
    assert_eq!(created.mounts.len(), 1);
    assert_eq!(created.ports.len(), 1);
    assert_eq!(created.repo_mode, "none");

    // Secrets are never in the API payload or the state DB; they live in a
    // 0600 file under the data dir and reach exec env + /run/secrets.
    let listed = serde_json::to_string(&c.list_workspaces().unwrap()).unwrap();
    assert!(!listed.contains("s3cret"), "{listed}");
    let secret_file = dir.path().join("workspaces/ws/secrets.json");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&secret_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        std::fs::read_to_string(&secret_file)
            .unwrap()
            .contains("s3cret")
    );

    let (out, _, code) = exec_capture(&c, "ws", &["printenv", "API_KEY"]);
    assert_eq!(String::from_utf8_lossy(&out), "s3cret\n");
    assert_eq!(code, 0);
    let (out, _, code) = exec_capture(&c, "ws", &["printenv", "FOO"]);
    assert_eq!(String::from_utf8_lossy(&out), "bar\n");
    assert_eq!(code, 0);

    // Warm stop snapshots memory+disk; start restores and re-injects secrets.
    let stopped = c.stop_workspace("ws", false).unwrap();
    assert_eq!(stopped.state, VmState::Stopped);
    assert!(stopped.warm);
    assert!(stopped.state_snapshot.is_some());
    let started = c.start_workspace("ws").unwrap();
    assert_eq!(started.state, VmState::Running);
    let (out, _, _) = exec_capture(&c, "ws", &["printenv", "API_KEY"]);
    assert_eq!(String::from_utf8_lossy(&out), "s3cret\n");

    // Paused workspace resumes transparently on exec.
    c.pause_vm("ws").unwrap();
    assert_eq!(c.get_vm("ws").unwrap().state, VmState::Paused);
    let (out, _, code) = exec_capture(&c, "ws", &["printenv", "API_KEY"]);
    assert_eq!(String::from_utf8_lossy(&out), "s3cret\n");
    assert_eq!(code, 0);
    assert_eq!(c.get_vm("ws").unwrap().state, VmState::Running);

    // Fork default: secrets cleared, even though the workspace had them.
    let forks = c
        .fork_workspace(
            "ws",
            &WorkspaceForkRequest {
                count: Some(2),
                name_prefix: Some("task-".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(forks.vms.len(), 2);
    for f in &forks.vms {
        assert_eq!(
            f.labels.get("flint.secrets").map(String::as_str),
            Some("clear")
        );
        assert_eq!(
            f.labels.get("flint.workspace_src").map(String::as_str),
            Some("ws")
        );
        assert!(!f.labels.contains_key("flint.workspace"));
        let (out, _, code) = exec_capture(&c, &f.name, &["printenv", "API_KEY"]);
        assert!(out.is_empty(), "default fork leaked secret: {out:?}");
        assert_eq!(code, 1);
    }
    // --keep-secrets re-injects the workspace's secrets into the clone.
    let kept = c
        .fork_workspace(
            "ws",
            &WorkspaceForkRequest {
                count: Some(1),
                name: Some("kept".into()),
                keep_secrets: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(kept.vms.len(), 1);
    assert_eq!(
        kept.vms[0].labels.get("flint.secrets").map(String::as_str),
        Some("keep")
    );
    let (out, _, code) = exec_capture(&c, "kept", &["printenv", "API_KEY"]);
    assert_eq!(String::from_utf8_lossy(&out), "s3cret\n");
    assert_eq!(code, 0);

    // Live secrets update: persisted 0600, pushed to the agent, names only.
    let upd = c
        .workspace_update_secrets(
            "ws",
            &WorkspaceSecretsUpdate {
                set: [("NEW".to_string(), "live-value".to_string())].into(),
                unset: vec!["OTHER".to_string()],
            },
        )
        .unwrap();
    assert_eq!(upd.names, vec!["API_KEY", "NEW"]);
    let (out, _, code) = exec_capture(&c, "ws", &["printenv", "NEW"]);
    assert_eq!(String::from_utf8_lossy(&out), "live-value\n");
    assert_eq!(code, 0);
    let (out, _, code) = exec_capture(&c, "ws", &["printenv", "OTHER"]);
    assert!(out.is_empty());
    assert_eq!(code, 1);
    let names = c.workspace_secret_names("ws").unwrap().names;
    assert_eq!(names, vec!["API_KEY", "NEW"]);
    let file = std::fs::read_to_string(&secret_file).unwrap();
    assert!(file.contains("live-value"));
    assert!(!file.contains("\"OTHER\""));

    // `ls --size` and `workspace gc` report allocated disk per workspace.
    let sized = c.list_workspaces_sized(true).unwrap();
    assert!(sized[0].disk_bytes.unwrap_or(0) > 0);
    let gc = c.gc_workspaces().unwrap();
    assert_eq!(gc.workspaces.len(), 1);
    assert!(gc.workspaces[0].disk_bytes > 0);
    assert!(gc.workspaces[0].snapshots >= 1);

    // Removing a workspace with forks needs --force.
    assert!(c.delete_workspace("ws", false).is_err());
    let kept_name = kept.vms[0].name.clone();
    for f in &forks.vms {
        c.remove_vm(&f.name, true).unwrap();
    }
    c.remove_vm(&kept_name, true).unwrap();
    // Removing the last fork GCs its `ws-fork-*` snapshot; the warm state one stays.
    let snaps = c.list_snapshots(Some("ws")).unwrap();
    assert!(
        snaps.iter().all(|s| !s.name.starts_with("ws-fork-")),
        "{:?}",
        snaps.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    assert!(snaps.iter().any(|s| s.name.starts_with("ws-state-")));
    // prune is a no-op once the forks are gone, and does not touch state snapshots.
    let pruned = c.prune_snapshots(false).unwrap();
    assert!(pruned.iter().all(|p| !p.contains("ws-fork-")), "{pruned:?}");
    c.delete_workspace("ws", true).unwrap();
    assert!(c.get_workspace("ws").is_err());
    assert!(!secret_file.exists());
    stop_daemon(&socket, handle);
}

#[test]
fn lifecycle_exec_streams_logs_snapshots_forks() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);

    let info = c.info().unwrap();
    assert_eq!(info.vmm.backend, "fake");
    assert!(info.capabilities.iter().any(|c| c == "streaming-exec"));
    assert_eq!(c.list_vms().unwrap().len(), 0);

    let vm = c
        .create_vm(&CreateVmRequest {
            name: Some("web".into()),
            cpus: Some(2),
            mem_mib: Some(256),
            env: [("GREETING".to_string(), "hello".to_string())].into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(vm.name, "web");
    assert_eq!(vm.state, VmState::Running);
    assert!(vm.boot_ms.is_some());
    assert!(vm.agent);

    // VM env reaches exec (the fake guest implements printenv).
    let (out, _, code) = exec_capture(&c, "web", &["printenv", "GREETING"]);
    assert_eq!(String::from_utf8_lossy(&out), "hello\n");
    assert_eq!(code, 0);

    // Exit codes propagate.
    let (out, _, code) = exec_capture(&c, "web", &["sh", "-c", "exit 42"]);
    assert_eq!(code, 42);
    assert!(out.is_empty());

    // Streaming: stdout chunks, stderr, then exit 3.
    let mut order = Vec::new();
    let status = c
        .exec(
            "web",
            &ExecRequest {
                argv: vec!["flint-fake-stream".into()],
                ..Default::default()
            },
            |ev| match ev {
                ExecEvent::Stdout(d) => order.push(format!("out:{}", String::from_utf8_lossy(&d))),
                ExecEvent::Stderr(d) => order.push(format!("err:{}", String::from_utf8_lossy(&d))),
                _ => {}
            },
        )
        .unwrap();
    assert_eq!(status.code(), 3);
    assert_eq!(order, ["out:one\n", "out:two\n", "err:warn: fake stderr\n"]);

    // Console log.
    let mut log = Vec::new();
    c.logs("web", false, None, |chunk| log.extend_from_slice(chunk))
        .unwrap();
    let log = String::from_utf8_lossy(&log);
    assert!(log.contains("FLINT_AGENT_READY"), "log: {log}");

    // Files.
    c.upload("web", "/tmp/notes.txt", 0o600, b"from the host")
        .unwrap();
    assert_eq!(
        c.download("web", "/tmp/notes.txt").unwrap(),
        b"from the host"
    );
    let err = c.download("web", "/nope").unwrap_err();
    assert_eq!(err.status(), Some(400));

    // Snapshot and fork.
    let snap = c
        .snapshot_vm("web", Some("clean"), Default::default())
        .unwrap();
    assert_eq!(snap.name, "clean");
    assert_eq!(snap.vm_name, "web");
    assert_eq!(snap.kind, "full");
    assert!(Path::new(&snap.path).join("manifest.json").exists());
    assert_eq!(c.list_snapshots(None).unwrap().len(), 1);
    assert_eq!(c.list_snapshots(Some("web")).unwrap().len(), 1);

    let forks = c
        .fork_vm(
            "clean",
            &ForkRequest {
                count: Some(2),
                ..Default::default()
            },
        )
        .unwrap()
        .vms;
    assert_eq!(forks.len(), 2);
    for f in &forks {
        assert_eq!(f.state, VmState::Running);
        assert_eq!(f.parent.as_deref(), Some(snap.id.as_str()));
        assert_eq!(f.cpus, 2);
    }
    // Forks are bootable and independent.
    let (out, _, code) = exec_capture(&c, &forks[0].name, &["echo", "forked"]);
    assert_eq!(String::from_utf8_lossy(&out), "forked\n");
    assert_eq!(code, 0);

    // Forking by VM name uses its latest snapshot.
    let more = c
        .fork_vm(
            "web",
            &ForkRequest {
                count: Some(1),
                ..Default::default()
            },
        )
        .unwrap()
        .vms;
    assert_eq!(more.len(), 1);

    // Pause/resume/stop/start.
    assert_eq!(c.pause_vm("web").unwrap().state, VmState::Paused);
    assert_eq!(c.resume_vm("web").unwrap().state, VmState::Running);
    assert_eq!(c.stop_vm("web").unwrap().state, VmState::Stopped);
    let err = c
        .exec(
            "web",
            &ExecRequest {
                argv: vec!["true".into()],
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
    assert_eq!(err.status(), Some(409));
    assert_eq!(c.start_vm("web").unwrap().state, VmState::Running);
    assert_eq!(c.get_vm("web").unwrap().state, VmState::Running);

    // Remove needs force while running, and then the record and dir are gone.
    let err = c.remove_vm("web", false).unwrap_err();
    assert_eq!(err.status(), Some(409));
    c.remove_vm("web", true).unwrap();
    assert!(c.get_vm("web").is_err());
    assert!(!Path::new(&vm.vm_dir).exists());

    // Images.
    let images = c.list_images().unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].reference, "alpine");
    let pulled = c.pull_image("alpine").unwrap();
    assert!(!pulled.pulled);

    // Unknown endpoints and VMs have actionable errors.
    let missing = c.get_vm("nope").unwrap_err();
    assert_eq!(missing.status(), Some(404));
    assert!(missing.hint().unwrap().contains("flintvm ls"));

    stop_daemon(&socket, handle);
}

#[test]
fn admission_control_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), Some(600));
    let c = Client::new(&socket);

    c.create_vm(&CreateVmRequest {
        mem_mib: Some(512),
        ..Default::default()
    })
    .unwrap();
    let err = c
        .create_vm(&CreateVmRequest {
            mem_mib: Some(512),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.status(), Some(409));
    let msg = err.to_string();
    assert!(msg.contains("not enough VM memory"), "{msg}");
    assert!(err.hint().unwrap().contains("vm_budget"));

    // A refused create leaves no record behind.
    assert_eq!(c.list_vms().unwrap().len(), 1);

    // Stopped VMs do not hold budget.
    let vm = c.list_vms().unwrap().into_iter().next().unwrap();
    c.stop_vm(&vm.name).unwrap();
    c.create_vm(&CreateVmRequest {
        mem_mib: Some(512),
        ..Default::default()
    })
    .unwrap();

    // Name validation.
    let err = c
        .create_vm(&CreateVmRequest {
            name: Some("Bad Name".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.status(), Some(400));
    assert!(err.hint().unwrap().contains("--name"));

    stop_daemon(&socket, handle);
}

#[test]
fn shell_upgrade_is_bidirectional() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    c.create_vm(&CreateVmRequest {
        name: Some("shell".into()),
        ..Default::default()
    })
    .unwrap();

    let mut session = c
        .shell(
            "shell",
            &ExecRequest {
                argv: vec!["/bin/sh".into()],
                tty: true,
                rows: Some(30),
                cols: Some(100),
                ..Default::default()
            },
        )
        .unwrap();
    session
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut saw_prompt = false;
    let mut all = Vec::new();
    let mut buf = [0u8; 1024];
    while !saw_prompt {
        let n = session.read(&mut buf).unwrap();
        assert!(n > 0, "shell closed before prompt");
        all.extend_from_slice(&buf[..n]);
        saw_prompt = String::from_utf8_lossy(&all).contains(":~#");
    }
    let frame = |tag: u8, payload: &[u8]| {
        let mut f = vec![tag];
        f.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        f.extend_from_slice(payload);
        f
    };
    session.write_all(&frame(0, b"echo interactive\n")).unwrap();
    session.flush().unwrap();
    let mut text = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !text.contains("interactive") && std::time::Instant::now() < deadline {
        let n = session.read(&mut buf).unwrap();
        text.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    assert!(text.contains("interactive"), "shell output: {text:?}");
    session.write_all(&frame(1, &[0, 30, 0, 100])).unwrap();
    session.write_all(&frame(0, b"exit\n")).unwrap();
    let mut tail = String::new();
    loop {
        match session.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => tail.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => break,
        }
    }
    assert!(tail.contains("exit") || tail.is_empty());
    stop_daemon(&socket, handle);
}

#[test]
fn events_stream_reports_state_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);

    // Subscribe before creating anything.
    let mut raw = UnixStream::connect(&socket).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(
        b"GET /v1/events HTTP/1.1\r\nHost: flintvmd\r\nAccept: text/event-stream\r\n\r\n",
    )
    .unwrap();
    let mut reader = BufReader::new(raw);
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
    }

    let c = Client::new(&socket);
    let vm = c
        .create_vm(&CreateVmRequest {
            name: Some("ev".into()),
            ..Default::default()
        })
        .unwrap();
    c.stop_vm(&vm.name).unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        line.clear();
        if reader.read_line(&mut line).is_err() {
            continue;
        }
        if let Some(data) = line.strip_prefix("data: ") {
            let ev: Event = serde_json::from_str(data.trim()).unwrap();
            events.push(ev);
            if events
                .iter()
                .any(|e| e.kind == "vm.stopped" && e.state == Some(VmState::Stopped))
            {
                break;
            }
        }
    }
    assert!(events.iter().any(|e| e.kind == "vm.created"), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| e.kind == "vm.stopped" && e.state == Some(VmState::Stopped)),
        "{events:?}"
    );
    // Sequence numbers increase.
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");

    stop_daemon(&socket, handle);
}

#[test]
fn log_follow_ends_when_the_vm_stops() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    c.create_vm(&CreateVmRequest {
        name: Some("logs".into()),
        ..Default::default()
    })
    .unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let follow_client = Client::new(&socket);
    let t = std::thread::spawn(move || {
        let mut text = String::new();
        let result = follow_client.logs("logs", true, Some(5), |chunk| {
            text.push_str(&String::from_utf8_lossy(chunk));
        });
        let _ = tx.send((result.is_ok(), text));
    });
    std::thread::sleep(Duration::from_millis(300));
    c.stop_vm("logs").unwrap();
    let (ok, text) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(ok);
    assert!(
        text.contains("FLINT_AGENT_READY") || text.contains("powered off"),
        "{text}"
    );
    t.join().unwrap();
    stop_daemon(&socket, handle);
}

#[test]
fn restart_reconciles_running_vms_to_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let vm = c
        .create_vm(&CreateVmRequest {
            name: Some("phoenix".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(vm.state, VmState::Running);
    stop_daemon(&socket, handle);

    // New daemon, same state.db: the fake guest cannot have survived.
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let after = c.get_vm("phoenix").unwrap();
    assert_eq!(after.state, VmState::Stopped);
    assert!(after.pid.is_none());
    stop_daemon(&socket, handle);
}

#[test]
fn labels_filter_snapshots_and_fork_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let labels: std::collections::BTreeMap<String, String> = [
        ("suite".to_string(), "e2e".to_string()),
        ("team".to_string(), "dx".to_string()),
    ]
    .into();
    let vm = c
        .create_vm(&CreateVmRequest {
            name: Some("labelled".into()),
            labels: labels.clone(),
            ..Default::default()
        })
        .unwrap();
    let mut one = std::collections::BTreeMap::new();
    one.insert("suite".to_string(), "e2e".to_string());
    assert_eq!(c.list_vms_with_labels(&one).unwrap().len(), 1);
    one.insert("team".to_string(), "other".to_string());
    assert!(c.list_vms_with_labels(&one).unwrap().is_empty());

    // Snapshot labels, fork labels and name prefix.
    let snap = c
        .snapshot_vm(
            &vm.name,
            Some("base"),
            [("stage".to_string(), "warm".to_string())].into(),
        )
        .unwrap();
    assert_eq!(snap.labels["stage"], "warm");
    assert_eq!(snap.labels["suite"], "e2e");
    let forks = c
        .fork_vm(
            "base",
            &ForkRequest {
                count: Some(2),
                name_prefix: Some("job-".into()),
                labels: [("fork".to_string(), "yes".to_string())].into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(forks.timings.len(), 2);
    let forks = forks.vms;
    assert_eq!(forks.len(), 2);
    for f in &forks {
        assert!(f.name.starts_with("job-"), "{}", f.name);
        assert_eq!(f.labels["stage"], "warm");
        assert_eq!(f.labels["fork"], "yes");
        assert_eq!(f.labels["suite"], "e2e");
    }

    // A snapshot with forks cannot be removed without force.
    let err = c.delete_snapshot("base", false).unwrap_err();
    assert_eq!(err.status(), Some(409));
    assert!(err.hint().unwrap().contains("--force"));
    c.delete_snapshot("base", true).unwrap();
    assert!(c.get_snapshot("base").is_err());

    // Prune removes records whose directory disappeared.
    let snap2 = c
        .snapshot_vm(&vm.name, Some("gone"), Default::default())
        .unwrap();
    std::fs::remove_dir_all(&snap2.path).unwrap();
    let pruned = c.prune_snapshots(false).unwrap();
    assert!(pruned.iter().any(|p| p.ends_with("/gone")), "{pruned:?}");
    stop_daemon(&socket, handle);
}

#[test]
fn raw_connect_reaches_the_guest_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    c.create_vm(&CreateVmRequest {
        name: Some("raw".into()),
        ..Default::default()
    })
    .unwrap();
    let mut session = c.connect_guest("raw", 5252).unwrap();
    session
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    flint_proto::write_message(&mut session, &flint_proto::Request::Ping).unwrap();
    let ev = flint_proto::read_message::<_, flint_proto::Event>(&mut session)
        .unwrap()
        .expect("pong");
    match ev {
        flint_proto::Event::Pong {
            version, features, ..
        } => {
            assert_eq!(version, flint_proto::AGENT_VERSION);
            assert!(
                features.iter().any(|f| f == "virtiofs-mounts"),
                "agent must advertise virtiofs-mounts: {features:?}"
            );
        }
        other => panic!("expected pong, got {other:?}"),
    }
    stop_daemon(&socket, handle);
}

fn raw_http(socket: &Path, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut raw = UnixStream::connect(socket).unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: flintvmd\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    raw.write_all(req.as_bytes()).unwrap();
    let mut response = String::new();
    raw.read_to_string(&mut response).unwrap();
    let status = response
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn strict_bodies_accept_network_fields_for_vm_fork_workspace_and_networks() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);

    // /v1/networks: strict body (name accepted, unknown field rejected).
    let (status, body) = raw_http(&socket, "POST", "/v1/networks", r#"{"name":"strictnet"}"#);
    assert_eq!(status, 201, "body: {body}");
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/networks",
        r#"{"name":"badnet","unknown_net_field":1}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("unknown_net_field"), "{body}");

    // POST /v1/vms: network + aliases accepted alongside nested ports/volumes.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"image":"alpine","name":"strict-db","network":"strictnet","aliases":["database"],"ports":[],"volumes":[]}"#,
    );
    assert_eq!(status, 201, "body: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(created["network"], "strictnet", "{body}");
    assert_eq!(created["aliases"][0], "database", "{body}");

    // Snapshot + POST /v1/vms/{key}/fork: network/aliases + empty ports accepted.
    let c = Client::new(&socket);
    let snap = c
        .snapshot_vm("strict-db", Some("strict-snap"), Default::default())
        .unwrap();
    let (status, body) = raw_http(
        &socket,
        "POST",
        &format!("/v1/vms/{}/fork", snap.id),
        r#"{"count":1,"name":"strict-fork","network":"strictnet","aliases":["forkalias"],"ports":[]}"#,
    );
    assert_eq!(status, 200, "body: {body}");
    let forked: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(forked["vms"][0]["network"], "strictnet", "{body}");
    assert_eq!(forked["vms"][0]["aliases"][0], "forkalias", "{body}");

    // POST /v1/workspaces: network + aliases accepted with mounts/ports.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/workspaces",
        r#"{"name":"strict-ws","image":"alpine","network":"strictnet","aliases":["wsalias"],"mounts":[],"ports":[]}"#,
    );
    assert_eq!(status, 200, "body: {body}");
    let ws: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ws["network"], "strictnet", "{body}");

    // POST /v1/workspaces/{name}/fork: network/aliases + ports accepted.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/workspaces/strict-ws/fork",
        r#"{"count":1,"name":"strict-ws-fork","network":"strictnet","aliases":["wsfalias"],"ports":[]}"#,
    );
    assert_eq!(status, 200, "body: {body}");
    let wsf: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(wsf["vms"][0]["network"], "strictnet", "{body}");
    assert_eq!(wsf["vms"][0]["aliases"][0], "wsfalias", "{body}");

    stop_daemon(&socket, handle);
}

#[test]
fn api_accepts_service_request_fields_and_nested_image_config() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);

    // New create fields: entrypoint, cmd, no_cmd and restart are accepted by
    // strict ApiJson and reflected in the created VM.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"name":"svc-api","image":"alpine","entrypoint":["/bin/sh"],"cmd":["-c","echo hi"],"no_cmd":false,"restart":"on-failure","start":false}"#,
    );
    assert_eq!(status, 201, "body: {body}");
    let vm: VmInfo = serde_json::from_str(&body).unwrap();
    assert_eq!(vm.cmd, vec!["/bin/sh", "-c", "echo hi"]);
    let svc = vm.service_spec.expect("service_spec");
    assert_eq!(svc.argv, vec!["/bin/sh", "-c", "echo hi"]);
    assert_eq!(svc.restart, RestartPolicy::OnFailure);
    assert!(vm.service.is_none());

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"name":"svc-nocmd","image":"alpine","cmd":["/bin/true"],"no_cmd":true,"restart":"always"}"#,
    );
    assert_eq!(status, 201, "body: {body}");
    let vm: VmInfo = serde_json::from_str(&body).unwrap();
    assert!(vm.service_spec.is_none(), "--no-cmd must skip the service");
    assert_eq!(vm.cmd, vec!["/bin/true"]);

    // Nested image config now includes our OCI StopSignal/ExposedPorts fields;
    // they must pass RequestFields validation (the dev image store may reject
    // the import itself, but never as an unknown field / invalid body).
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/images/import",
        r#"{"name":"svc-cfg","path":"/nonexistent.ext4","config":{"entrypoint":["/bin/sh"],"cmd":["-c","true"],"env":["A=1"],"working_dir":"/tmp","user":"nobody","labels":{"k":"v"},"stop_signal":"SIGTERM","exposed_ports":["8080/tcp"]}}"#,
    );
    assert_ne!(status, 400, "nested config fields must be allowed: {body}");
    assert!(!body.contains("unknown field"), "{body}");
    assert!(!body.contains("invalid request body"), "{body}");

    stop_daemon(&socket, handle);
}

#[test]
fn api_accepts_fork_hook_env_ports_and_detach_request_fields() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    c.create_vm(&CreateVmRequest {
        name: Some("hooksrc".into()),
        ..Default::default()
    })
    .unwrap();

    // Snapshot defaults on_fork/env pass strict ApiJson and are recorded.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/hooksrc/snapshots",
        r#"{"name":"hookbase","labels":{},"allow_secrets_in_snapshot":false,"on_fork":"echo base","env":{"DB_HOST":"base-db"}}"#,
    );
    assert!((200..300).contains(&status), "{status}: {body}");
    let snap: SnapshotInfo = serde_json::from_str(&body).unwrap();
    assert_eq!(snap.on_fork.as_deref(), Some("echo base"));
    assert_eq!(snap.fork_env["DB_HOST"], "base-db");

    // Fork combines lane/agent's on_fork/env with lane/cli's ports + stride.
    let p = test_port_block(1);
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/hookbase/fork",
        &format!(
            r#"{{"count":2,"name_prefix":"hk-","on_fork":"echo clone","env":{{"DB_HOST":"fork-db"}},"ports":[{{"host":{p},"guest":80,"stride":1}}]}}"#
        ),
    );
    assert!((200..300).contains(&status), "{status}: {body}");
    let resp: ForkResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(resp.vms.len(), 2);
    for (i, vm) in resp.vms.iter().enumerate() {
        assert_eq!(vm.ports.len(), 1, "{:?}", vm.ports);
        assert_eq!(vm.ports[0].guest, 80);
        let log = std::fs::read_to_string(Path::new(&vm.vm_dir).join("fork-hook.log")).unwrap();
        let rec: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(rec["command"], "echo clone");
        assert_eq!(rec["env"]["DB_HOST"], "fork-db");
        assert!(rec["index"].as_u64().unwrap() < 2, "clone {i}: {rec}");
    }
    let mut hosts: Vec<u16> = resp.vms.iter().map(|v| v.ports[0].host).collect();
    hosts.sort();
    assert_eq!(hosts, vec![p, p + 1]);

    // Workspace fork accepts the same trio.
    c.create_workspace(&WorkspaceCreateRequest {
        name: "hookws".into(),
        mem_mib: Some(256),
        ..Default::default()
    })
    .unwrap();
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/workspaces/hookws/fork",
        &format!(
            r#"{{"count":1,"name":"hookws-1","on_fork":"echo ws","env":{{"DB_HOST":"ws-db"}},"ports":[{{"host":{},"guest":3000}}]}}"#,
            p + 10
        ),
    );
    assert!((200..300).contains(&status), "{status}: {body}");
    let resp: ForkResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(resp.vms[0].ports[0].host, p + 10);
    let log =
        std::fs::read_to_string(Path::new(&resp.vms[0].vm_dir).join("fork-hook.log")).unwrap();
    let rec: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(rec["command"], "echo ws");
    assert_eq!(rec["env"]["DB_HOST"], "ws-db");

    // exec detach is accepted by the strict ExecRequest and returns a pid.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/hooksrc/exec",
        r#"{"argv":["sleep","60"],"detach":true}"#,
    );
    assert_eq!(status, 200, "body: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["pid"].as_u64().is_some(), "{body}");

    // Typos next to the new fields are still rejected.
    for (path, json, field) in [
        (
            "/v1/vms/hookbase/fork",
            r#"{"count":1,"on_fork_cmd":"x"}"#,
            "on_fork_cmd",
        ),
        (
            "/v1/vms/hooksrc/snapshots",
            r#"{"name":"x","fork_envs":{}}"#,
            "fork_envs",
        ),
        (
            "/v1/workspaces/nope/fork",
            r#"{"count":1,"on_fork":"x","envv":{}}"#,
            "envv",
        ),
    ] {
        let (status, body) = raw_http(&socket, "POST", path, json);
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains(field), "{path}: {body}");
    }

    stop_daemon(&socket, handle);
}

#[test]
fn unknown_request_fields_return_400_with_the_field_name() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"name":"bad","bogus_field":true}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["code"], "bad_request");
    assert!(
        v["error"].as_str().unwrap_or("").contains("bogus_field"),
        "{body}"
    );

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"name":"bad2","ports":[{"host":18888,"guest":80,"nested_bogus":1}]}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("nested_bogus"), "{body}");

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms",
        r#"{"name":"bad3","volumes":[{"host":"/tmp","guest":"/x","vol_future":1}]}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("vol_future"), "{body}");

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/workspaces",
        r#"{"name":"badws","mounts":[{"host":"/tmp","guest":"/x","mount_future":1}]}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("mount_future"), "{body}");

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/images/import",
        r#"{"name":"x","path":"/tmp/x","config":{"future_cfg":1}}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("future_cfg"), "{body}");

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/anything/fork",
        r#"{"ports":[{"host":18080,"guest":80,"fork_future":1}]}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("fork_future"), "{body}");

    // The hatchway driver's create body is accepted verbatim.
    let port = test_port_block(1);
    let hatchway = format!(
        r#"{{"image":"alpine","name":"hatch","cpus":2,"mem_mib":256,"labels":{{"hatchway.owner":"u"}},"ports":[{{"host":{port},"guest":22}}],"net":"user","start":true}}"#
    );
    let (status, body) = raw_http(&socket, "POST", "/v1/vms", &hatchway);
    assert_eq!(status, 201, "body: {body}");

    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/hatch/ports",
        r#"{"host":18081,"guest":80,"port_future":1}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("port_future"), "{body}");

    // Live port API: list/add/remove on a running VM.
    let c = Client::new(&socket);
    let p = c
        .add_vm_port(
            "hatch",
            &PortMapping {
                host: test_port_block(1),
                guest: 80,
                protocol: None,
                bind: None,
                stride: None,
            },
        )
        .unwrap();
    assert_eq!(p.ports.len(), 2);
    let listed = c.list_vm_ports("hatch").unwrap();
    assert_eq!(listed.ports.len(), 2);
    let added = listed.ports[1].host;
    let after = c.remove_vm_port("hatch", added).unwrap();
    assert_eq!(after.ports.len(), 1);
    assert!(after.ports[0].host == port);

    // Unknown field on an exec body is also a 400 naming it.
    let (status, body) = raw_http(
        &socket,
        "POST",
        "/v1/vms/hatch/exec",
        r#"{"argv":["true"],"surprise":1}"#,
    );
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("surprise"), "{body}");

    stop_daemon(&socket, handle);
}

#[test]
fn client_deserializes_unknown_nested_response_fields() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let c = Client::new(&socket);
    let port = test_port_block(1);
    let vm = c
        .create_vm(&CreateVmRequest {
            name: Some("future".into()),
            ports: vec![PortMapping {
                host: port,
                guest: 80,
                protocol: None,
                bind: None,
                stride: None,
            }],
            ..Default::default()
        })
        .unwrap();
    let mut value = serde_json::to_value(&vm).unwrap();
    value["ports"][0]["future_field"] = serde_json::json!(true);
    value["ports"][0]["future_nested"] = serde_json::json!({"a": 1});
    value["lineage"] = serde_json::json!("snap:future");
    let body = serde_json::to_vec(&value).unwrap();

    // A mock daemon sends a newer response shape; the real client must accept
    // it because shared response types are lenient on deserialize.
    let mock = dir.path().join("mock.sock");
    let _ = std::fs::remove_file(&mock);
    let listener = std::os::unix::net::UnixListener::bind(&mock).unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = s.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&body).unwrap();
        let _ = s.flush();
    });
    let parsed = Client::new(&mock).get_vm("future").unwrap();
    assert_eq!(parsed.ports[0].host, port);
    assert_eq!(parsed.lineage.as_deref(), Some("snap:future"));
    server.join().unwrap();
    let _ = std::fs::remove_file(&mock);

    // Shared nested response types tolerate future fields too.
    let ws: WorkspaceInfo = serde_json::from_str(
        r#"{"name":"w","vm_id":"v","state":"running","image":"alpine","cpus":2,"mem_mib":256,"repo_mode":"none","repo_source":null,"host_repo":null,"base_commit":null,"workdir":"/work","mounts":[{"host":"/h","guest":"/work","future_field":1}],"net":"full","env":{},"secrets":[],"idle_secs":null,"created_at_ms":1,"last_used_at_ms":1,"state_snapshot":null,"warm":false,"ports":[{"host":8080,"guest":80,"future_field":1}]}"#,
    )
    .unwrap();
    assert_eq!(ws.mounts[0].host, "/h");
    assert_eq!(ws.ports[0].host, 8080);
    let cfg: ImageConfigInfo =
        serde_json::from_str(r#"{"cmd":["true"],"future_field":1}"#).unwrap();
    assert_eq!(cfg.cmd, vec!["true"]);
    stop_daemon(&socket, handle);
}

#[test]
fn http_shape_and_health() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, handle) = start_daemon(dir.path(), None);
    let mut raw = UnixStream::connect(&socket).unwrap();
    raw.write_all(b"GET /v1/health HTTP/1.1\r\nHost: flintvmd\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    raw.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"ok\":true"));

    let mut raw = UnixStream::connect(&socket).unwrap();
    raw.write_all(b"GET /v1/nope HTTP/1.1\r\nHost: flintvmd\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    raw.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.contains("no such endpoint"));
    stop_daemon(&socket, handle);
}

fn test_port_block(n: u16) -> u16 {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // 20000..32000 is below both macOS (49152+) and Linux (32768+) ephemeral
    // ranges, so outgoing connections never take a port a test is about to
    // bind. Parallel tests get disjoint blocks from one counter (offset per
    // process) and each block is still probed.
    const LO: usize = 20_000;
    const SPAN: usize = 12_000;
    static NEXT: AtomicUsize = AtomicUsize::new(usize::MAX);
    let _ = NEXT.compare_exchange(
        usize::MAX,
        (std::process::id() as usize * 997) % SPAN,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    for _ in 0..SPAN {
        let off = NEXT.fetch_add(n as usize + 1, Ordering::SeqCst) % SPAN;
        if off + n as usize >= SPAN {
            continue;
        }
        let base = LO + off;
        let probes: Vec<_> = (0..n)
            .map(|i| std::net::TcpListener::bind(("127.0.0.1", (base + i as usize) as u16)))
            .collect();
        if probes.iter().all(Result::is_ok) {
            return base as u16;
        }
    }
    panic!("no free test port block of {n}");
}
