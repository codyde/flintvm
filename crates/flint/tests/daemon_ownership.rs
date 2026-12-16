//! The CLI starts flintvmd, and removes a stale socket, only for the store it
//! owns (`<data dir>/flintvmd.sock`). Another store's socket is never
//! replaced, its file never removed, and no other store's pid is signalled.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Lab {
    dir: tempfile::TempDir,
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("own")).unwrap();
        std::fs::create_dir_all(dir.path().join("host")).unwrap();
        // A "flintvmd" that only records that it was started, and how.
        let fake = dir.path().join("fake-flintvmd");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\n",
                dir.path().join("spawned").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn own(&self) -> PathBuf {
        self.dir.path().join("own")
    }

    /// Another store's socket, like a hatchway host's flintd.
    fn host_socket(&self) -> PathBuf {
        self.dir.path().join("host/flintd.sock")
    }

    fn spawned(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join("spawned")).ok()
    }

    fn flintvm(&self, args: &[&str], envs: &[(&str, &Path)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_flintvm"));
        cmd.args(args)
            .env("FLINTVM_DATA_DIR", self.own())
            .env("FLINTVMD", self.dir.path().join("fake-flintvmd"))
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            .env_remove("FLINTVM_SOCKET")
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("run flintvm")
    }
}

/// A socket file left behind with nothing listening (`ECONNREFUSED`).
fn stale_socket(path: &Path) {
    drop(UnixListener::bind(path).unwrap());
    assert!(path.exists());
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn another_stores_socket_is_never_replaced() {
    let lab = Lab::new();
    let host = lab.host_socket();
    let host_s = host.display().to_string();
    for stale in [true, false] {
        if stale {
            stale_socket(&host);
        }
        for (how, args, envs) in [
            ("--socket", vec!["--socket", host_s.as_str(), "ls"], vec![]),
            (
                "FLINTVM_SOCKET",
                vec!["ls"],
                vec![("FLINTVM_SOCKET", host.as_path())],
            ),
            (
                "daemon start",
                vec!["--socket", host_s.as_str(), "daemon", "start"],
                vec![],
            ),
        ] {
            let out = lab.flintvm(&args, &envs);
            let err = stderr(&out);
            assert_eq!(out.status.code(), Some(1), "{how}: {err}");
            assert!(
                err.contains(&format!(
                    "error[daemon_unavailable]: no flintvmd is answering at {host_s}"
                )),
                "{how}: {err}"
            );
            assert!(err.contains("drop --socket/FLINTVM_SOCKET"), "{how}: {err}");
            assert_eq!(host.exists(), stale, "{how}: the socket file is untouched");
            assert_eq!(lab.spawned(), None, "{how}: nothing was started");
        }
        if stale {
            std::fs::remove_file(&host).unwrap();
        }
    }
    // launchd setup is for the default store only.
    let out = lab.flintvm(&["--socket", &host_s, "daemon", "install"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("default store"), "{}", stderr(&out));
}

#[test]
fn a_live_socket_is_never_removed() {
    // Something listens but never answers: not stale, whoever owns it.
    let lab = Lab::new();
    let owned = lab.own().join("flintvmd.sock");
    let _live = UnixListener::bind(&owned).unwrap();
    let out = lab.flintvm(&["daemon", "start"], &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("is not answering"), "{err}");
    assert!(owned.exists(), "a live daemon keeps its socket");
    assert_eq!(lab.spawned(), None);
}

#[test]
fn the_owned_store_still_starts_its_daemon_with_its_data_dir() {
    let lab = Lab::new();
    let owned = lab.own().join("flintvmd.sock");
    stale_socket(&owned);
    // Spelled differently, still the owned socket.
    let alias = lab.own().join("../own/flintvmd.sock");
    let out = lab.flintvm(&["ls"], &[("FLINTVM_SOCKET", alias.as_path())]);
    // The fake daemon never answers, so the command fails after starting it.
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("did not answer"), "{}", stderr(&out));
    let spawned = lab.spawned().expect("the owned store's daemon was started");
    assert!(spawned.starts_with("serve --socket "), "{spawned}");
    assert!(
        spawned.contains(&format!("--data-dir {}", lab.own().display())),
        "the same data dir: {spawned}"
    );
    assert!(!owned.exists(), "the stale socket was cleared for it");
}

/// A daemon that answers `info` (as pid `pid`) and accepts `shutdown`, but
/// never goes away.
fn stubborn_daemon(socket: &Path, pid: u32) {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            let reply = if line.starts_with("GET /v1/info") {
                serde_json::to_string(&flint_api::Info {
                    pid,
                    ..Default::default()
                })
                .unwrap()
            } else {
                "{}".to_string()
            };
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
}

fn sleeper() -> Child {
    Command::new("sleep").arg("60").spawn().unwrap()
}

fn exited(child: &mut Child, within: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return Some(st);
        }
        if start.elapsed() > within {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn stopping_another_store_never_signals_this_stores_pid() {
    use std::os::unix::process::ExitStatusExt;
    let lab = Lab::new();
    // This store's pid file names some other live process.
    let mut ours = sleeper();
    std::fs::write(lab.own().join("flintvmd.pid"), format!("{}\n", ours.id())).unwrap();
    // The daemon behind the other socket reports its own pid and won't stop.
    let mut theirs = sleeper();
    stubborn_daemon(&lab.host_socket(), theirs.id());
    let out = lab.flintvm(
        &[
            "--socket",
            &lab.host_socket().display().to_string(),
            "daemon",
            "stop",
        ],
        &[],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let st = exited(&mut theirs, Duration::from_secs(5))
        .expect("the daemon that answered on that socket was signalled");
    assert_eq!(st.signal(), Some(libc::SIGTERM));
    assert!(
        exited(&mut ours, Duration::from_millis(300)).is_none(),
        "the pid in this store's pid file was never signalled"
    );
    let _ = ours.kill();
    let _ = ours.wait();
    assert!(lab.host_socket().exists(), "its socket stays");
}
