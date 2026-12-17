//! CLI tests: run the real `flintvm` binary against a real flintvmd on a temp socket,
//! with the fake backend, and assert on stdout/stderr/exit codes.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::JoinHandle;
use std::time::Duration;

use flint_client::Client;

fn write_assets(dir: &Path) {
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("vmlinux"), b"fake-kernel").unwrap();
    std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    socket: PathBuf,
    daemon: Option<JoinHandle<()>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_assets(dir.path());
        let mut cfg = flintd::Config::resolve(true, Some(dir.path().to_path_buf()));
        cfg.socket = dir.path().join("flintvmd.sock");
        cfg.fake_boot_ms = 4;
        // The fork test runs five 512 MiB fake VMs, independent of runner RAM.
        cfg.budget_mib = 4096;
        cfg.boot_timeout = Duration::from_secs(5);
        let socket = cfg.socket.clone();
        let daemon = std::thread::spawn(move || {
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
            daemon: Some(daemon),
        }
    }

    /// Every CLI call has a deadline: a hung `flintvm` fails its test
    /// instead of stalling the suite.
    fn flintvm(&self, args: &[&str]) -> Output {
        use std::process::Stdio;
        let child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
            .args(args)
            .env("FLINTVM_DATA_DIR", self.dir.path())
            .env("FLINTVM_SOCKET", &self.socket)
            .env("FLINTVM_FAKE_VMM", "1")
            .env("NO_COLOR", "1")
            .env_remove("FLINTVM_VMM")
            .env_remove("FLINTVM_KERNEL")
            .env_remove("FLINTVM_ROOTFS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run flintvm");
        output_within(child, CLI_DEADLINE, &format!("flintvm {}", args.join(" ")))
    }

    fn client(&self) -> Client {
        Client::new(&self.socket)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.client().shutdown();
        // Never wait forever for the daemon to wind down: a stuck shutdown
        // is reported and left behind, not a hung test process.
        if let Some(h) = self.daemon.take() {
            let until = std::time::Instant::now() + Duration::from_secs(15);
            while !h.is_finished() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                eprintln!("warning: the test daemon did not stop within 15 s; leaving it");
            }
        }
    }
}

/// A whole-test deadline: if the test is still running after `limit`, kill
/// every child process of this test binary and exit, so a hang can never
/// stall CI (the per-call deadlines cover the usual cases; this covers the
/// rest: fixture setup, joins, teardown).
struct Watchdog(Option<std::sync::mpsc::Sender<()>>);

impl Watchdog {
    fn arm(what: &'static str, limit: Duration) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                // Not eprintln!: libtest captures that, and exiting loses it.
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "{what} did not finish within {limit:?}: killing its processes and exiting"
                );
                let me = std::process::id().to_string();
                let _ = Command::new("pkill").args(["-9", "-P", &me]).status();
                std::process::exit(124);
            }
        });
        Self(Some(tx))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // Disarm (also when the test panicked: the failure is reported).
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// Hard per-child deadline: a hung `flintvm connect` fails the test with a
/// clear message instead of stalling CI until the job timeout.
const CHILD_DEADLINE: Duration = Duration::from_secs(10);
/// Any other `flintvm` call (run, exec, fork, …).
const CLI_DEADLINE: Duration = Duration::from_secs(60);
/// A whole connect test.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// `wait_with_output`, but SIGKILL the child and panic after `limit`.
fn output_within(child: std::process::Child, limit: Duration, what: &str) -> Output {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let out = child.wait_with_output();
        let _ = tx.send(());
        out
    });
    if rx.recv_timeout(limit).is_err() {
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let _ = waiter.join();
        panic!("{what} did not finish within {limit:?}; killed pid {pid}");
    }
    waiter.join().unwrap().expect("wait for child")
}

/// One `flintvm connect vm PORT` round trip: send `payload`, half-close,
/// collect the echo.
fn connect_echo(f: &Fixture, payload: &[u8], what: &str) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["connect", "vm", "7000"])
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("FLINTVM_FAKE_VMM", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(payload).unwrap();
    drop(stdin);
    output_within(child, CHILD_DEADLINE, what)
}

/// Like `connect_echo`, but stdin is written from another thread while the
/// echo is read (a payload bigger than the pipes would otherwise deadlock
/// the harness itself).
fn connect_echo_streamed(f: &Fixture, payload: &[u8], what: &str) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["connect", "vm", "7000"])
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("FLINTVM_FAKE_VMM", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let data = payload.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let out = output_within(child, CHILD_DEADLINE, what);
    let _ = writer.join();
    out
}

fn code(o: &Output) -> i32 {
    o.status
        .code()
        .unwrap_or_else(|| 128 + o.status.signal().unwrap_or(0))
}

#[test]
fn workspace_cli_lifecycle_and_secrets() {
    let f = Fixture::new();
    let host = f.dir.path().join("host");
    std::fs::create_dir_all(&host).unwrap();
    let mount = format!("{}:/work/h:ro", host.display());
    let out = f.flintvm(&[
        "workspace",
        "create",
        "--secret",
        "API_KEY=s3cret",
        "--env",
        "FOO=bar",
        "--mount",
        mount.as_str(),
        "--net",
        "full",
        "ws",
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(all.contains("ws"), "{all}");

    let json = f.flintvm(&["--json", "workspace", "ls"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "ws");
    assert_eq!(arr[0]["state"], "running");
    assert_eq!(arr[0]["secrets"], serde_json::json!(["API_KEY"]));
    assert_eq!(arr[0]["net"], "full");
    assert!(!stdout(&json).contains("s3cret"));

    let out = f.flintvm(&["workspace", "exec", "ws", "--", "printenv", "API_KEY"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "s3cret\n");
    let out = f.flintvm(&["workspace", "exec", "ws", "--", "printenv", "FOO"]);
    assert_eq!(stdout(&out), "bar\n");

    // Warm stop, inspect shows stopped+warm, start resumes and secrets return.
    let out = f.flintvm(&["workspace", "stop", "ws"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let insp = f.flintvm(&["--json", "workspace", "inspect", "ws"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&insp)).unwrap();
    assert_eq!(v["state"], "stopped");
    assert_eq!(v["warm"], true);
    let out = f.flintvm(&["workspace", "start", "ws"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["workspace", "exec", "ws", "--", "printenv", "API_KEY"]);
    assert_eq!(stdout(&out), "s3cret\n");

    // Live secrets set/unset/ls: values never printed; agent updated.
    let out = f.flintvm(&["workspace", "secrets", "set", "ws", "NEW=live-value"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["workspace", "exec", "ws", "--", "printenv", "NEW"]);
    assert_eq!(stdout(&out), "live-value\n");
    let out = f.flintvm(&["workspace", "secrets", "ls", "ws"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("NEW"), "{}", stdout(&out));
    assert!(stdout(&out).contains("API_KEY"), "{}", stdout(&out));
    assert!(
        !stdout(&out).contains("live-value"),
        "values leaked: {}",
        stdout(&out)
    );
    let out = f.flintvm(&["workspace", "secrets", "unset", "ws", "NEW"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["workspace", "exec", "ws", "--", "printenv", "NEW"]);
    assert_ne!(code(&out), 0, "secret should be gone");
    let out = f.flintvm(&["workspace", "secrets", "ls", "ws"]);
    assert!(!stdout(&out).contains("NEW"), "{}", stdout(&out));

    // Fork default clears secrets; --keep-secrets keeps them.
    let out = f.flintvm(&[
        "workspace",
        "fork",
        "ws",
        "-n",
        "2",
        "--name-prefix",
        "task-",
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&[
        "workspace",
        "fork",
        "ws",
        "--clone-name",
        "kept",
        "--keep-secrets",
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["exec", "kept", "--", "printenv", "API_KEY"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "s3cret\n");

    let out = f.flintvm(&["workspace", "rm", "ws"]);
    assert_ne!(code(&out), 0, "forks exist, rm needs --force");
    let out = f.flintvm(&["workspace", "rm", "ws", "--force"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let insp = f.flintvm(&["workspace", "inspect", "ws"]);
    assert_ne!(code(&insp), 0);
}

#[test]
fn mcp_stdio_server_manages_vms_separately_from_workspaces() {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let f = Fixture::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .arg("mcp")
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("FLINTVM_FAKE_VMM", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    fn call(
        stdin: &mut impl Write,
        stdout: &mut impl BufRead,
        req: serde_json::Value,
    ) -> serde_json::Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad response {line:?}: {e}"))
    }
    let init = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "flintvm");
    // Notifications get no reply; send one and then tools/list.
    writeln!(
        &mut stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    let tools = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for want in [
        "vm_create",
        "vm_list",
        "vm_inspect",
        "vm_start",
        "vm_pause",
        "vm_resume",
        "vm_stop",
        "vm_update",
        "vm_exec",
        "vm_rm",
        "workspace_create",
        "workspace_exec",
        "workspace_read_file",
        "workspace_write_file",
        "workspace_fork",
        "workspace_diff",
        "workspace_pull",
        "workspace_rm",
    ] {
        assert!(names.contains(&want), "missing {want} in {names:?}");
    }

    let created = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "workspace_create", "arguments": {"name": "mcpws", "env": {"FOO": "bar"}}}
        }),
    );
    assert_eq!(created["result"]["isError"], false, "{created}");

    let wrote = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "workspace_write_file", "arguments": {"name": "mcpws", "path": "/tmp/mcp.txt", "content": "hi from mcp"}}
        }),
    );
    assert_eq!(wrote["result"]["isError"], false, "{wrote}");
    let read = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "workspace_read_file", "arguments": {"name": "mcpws", "path": "/tmp/mcp.txt"}}
        }),
    );
    assert_eq!(read["result"]["content"][0]["text"], "hi from mcp");

    let exec = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {"name": "workspace_exec", "arguments": {"name": "mcpws", "command": "printenv FOO"}}
        }),
    );
    assert_eq!(exec["result"]["isError"], false, "{exec}");
    assert!(
        exec["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("bar")
    );

    // Exercise the real stdio transport, client, daemon, and persistent store.
    let mut vm = |name: &str, args: Value, fails: bool| {
        let response = call(
            &mut stdin,
            &mut stdout,
            json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":name,"arguments":args}}),
        );
        let result = &response["result"];
        assert_eq!(result["isError"], fails, "{name}: {response}");
        let data = &result["structuredContent"];
        if !fails {
            assert_eq!(
                serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap())
                    .unwrap(),
                *data
            );
        }
        data.clone()
    };
    let ws = f.client().get_workspace("mcpws").unwrap();
    vm("vm_rm", json!({"name":ws.vm_id,"force":true}), true);
    vm("vm_exec", json!({"name":"mcpws","command":"true"}), true);
    assert_eq!(vm("vm_list", json!({}), false)["vms"], json!([]));
    vm(
        "vm_create",
        json!({"labels":{"flint.workspace":"spoof"}}),
        true,
    );
    vm("vm_create", json!({"kernel":"/tmp/x"}), true);
    vm("vm_create", json!({"ports":["invalid"]}), true);
    let created = vm(
        "vm_create",
        json!({"name":"demo","start":false,"mem":"256M","labels":{"old":"x"},"env":{"KEY":"hidden"}}),
        false,
    );
    assert_eq!(created["state"], "stopped");
    assert!(created.get("env").is_none() && created.get("vm_dir").is_none());
    let target = json!({"name":created["id"]});
    vm(
        "vm_update",
        json!({"name":"demo","mem_mib":512,"labels":{"flint.workspace":"oops"}}),
        true,
    );
    assert_eq!(vm("vm_inspect", target.clone(), false)["mem_mib"], 256);
    let updated = vm(
        "vm_update",
        json!({"name":"demo","cpus":1,"mem":"512M","labels":{"old":null,"team":"a"}}),
        false,
    );
    assert_eq!(updated["labels"], json!({"team":"a"}));
    assert_eq!(
        vm("vm_list", json!({"labels":{"team":"a"}}), false)["vms"],
        json!([updated])
    );
    assert_eq!(
        vm("vm_list", json!({"labels":{"team":"b"}}), false)["vms"],
        json!([])
    );
    let started = vm("vm_start", target.clone(), false);
    assert_eq!(started["mem_mib"], 512);
    assert_eq!(started["cpus"], 1);
    vm("vm_update", json!({"name":"demo","mem":"1G"}), true);
    vm("vm_rm", target.clone(), true);
    let output = vm(
        "vm_exec",
        json!({"name":"demo","argv":["echo","hello"]}),
        false,
    );
    assert_eq!(output["exit_code"], 0);
    assert_eq!(output["stdout"], "hello\n");
    for (tool, state) in [
        ("vm_pause", "paused"),
        ("vm_resume", "running"),
        ("vm_stop", "stopped"),
    ] {
        assert_eq!(vm(tool, target.clone(), false)["state"], state);
    }
    assert_eq!(vm("vm_rm", target.clone(), false)["removed"], true);
    vm("vm_inspect", target, true);

    let removed = call(
        &mut stdin,
        &mut stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "workspace_rm", "arguments": {"name": "mcpws"}}
        }),
    );
    assert_eq!(removed["result"]["isError"], false, "{removed}");
    drop(stdin);
    let _ = child.wait();
}

#[test]
fn run_executes_and_removes_the_vm() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "--timings", "--", "echo", "hello"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "hello\n");
    assert!(stderr(&out).contains("create timings"), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("booted in"),
        "stderr: {}",
        stderr(&out)
    );
    // Default (no --keep) removes it; the daemon does the teardown after the
    // exec stream ends so the CLI can return the exit code first.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let ls = f.flintvm(&["ls"]);
        if stdout(&ls).contains("no VMs") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "VM still present: {}",
            stdout(&ls)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn run_propagates_the_command_exit_code() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "--", "sh", "-c", "exit 7"]);
    assert_eq!(code(&out), 7);
    let out = f.flintvm(&["run", "alpine", "--", "uname", "-a"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("Linux"), "{}", stdout(&out));
    assert!(stdout(&out).contains("aarch64"));
}

#[test]
fn run_keep_ls_table_and_json() {
    let f = Fixture::new();
    let out = f.flintvm(&[
        "run", "--name", "kept", "--keep", "-m", "256m", "--", "true",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("kept"));

    let ls = f.flintvm(&["ls"]);
    let text = stdout(&ls);
    assert!(text.contains("NAME"), "{text}");
    assert!(text.contains("STATE"), "{text}");
    assert!(text.contains("kept"), "{text}");
    assert!(text.contains("running"), "{text}");
    assert!(text.contains("256 MiB"), "{text}");

    let json = f.flintvm(&["--json", "ls"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let vms = v.as_array().unwrap();
    assert_eq!(vms.len(), 1);
    assert_eq!(vms[0]["name"], "kept");
    assert_eq!(vms[0]["state"], "running");
    assert_eq!(vms[0]["mem_mib"], 256);
}

#[test]
fn exec_streams_stdout_stderr_and_exit_code() {
    let f = Fixture::new();
    f.flintvm(&["run", "--name", "work", "--keep", "--", "true"]);
    let out = f.flintvm(&["exec", "work", "--", "flint-fake-stream"]);
    assert_eq!(code(&out), 3);
    let so = stdout(&out);
    assert!(so.contains("one") && so.contains("two"), "{so}");
    assert!(
        stderr(&out).contains("warn: fake stderr"),
        "{}",
        stderr(&out)
    );

    // Piped stdin reaches the guest.
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["exec", "work", "--", "cat"])
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"piped input\n")
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("piped input"));
}

#[test]
fn snapshot_snapshots_fork_and_rm() {
    let f = Fixture::new();
    f.flintvm(&["run", "--name", "src", "--keep", "--", "true"]);
    let snap = f.flintvm(&["snapshot", "src", "--name", "base"]);
    assert_eq!(code(&snap), 0, "{}", stderr(&snap));
    assert!(
        stdout(&snap).contains("snapshot base saved in"),
        "{}",
        stdout(&snap)
    );

    let list = f.flintvm(&["snapshots", "ls"]);
    assert!(stdout(&list).contains("base"), "{}", stdout(&list));
    assert!(stdout(&list).contains("src"));

    let fork = f.flintvm(&["fork", "base", "-n", "2", "--json"]);
    assert_eq!(code(&fork), 0, "{}", stderr(&fork));
    let v: serde_json::Value = serde_json::from_str(&stdout(&fork)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);

    let human = f.flintvm(&["fork", "base", "-n", "1"]);
    assert!(stdout(&human).contains("running"), "{}", stdout(&human));

    let ls = f.flintvm(&["ls"]);
    assert_eq!(stdout(&ls).lines().count(), 5, "{}", stdout(&ls)); // header + 1 + 2 + 1

    // The snapshot has forks; removing it needs --force, then it is gone.
    let refused = f.flintvm(&["snapshots", "rm", "base"]);
    assert_eq!(code(&refused), 1);
    assert!(stderr(&refused).contains("--force"), "{}", stderr(&refused));
    let forced = f.flintvm(&["snapshots", "rm", "base", "--force"]);
    assert_eq!(code(&forced), 0, "{}", stderr(&forced));
    assert_eq!(code(&f.flintvm(&["snapshots", "rm", "base"])), 1);
}

#[test]
fn cp_uploads_and_downloads() {
    let f = Fixture::new();
    f.flintvm(&["run", "--name", "files", "--keep", "--", "true"]);
    let host = f.dir.path().join("host.txt");
    std::fs::write(&host, b"hello from host").unwrap();

    let up = f.flintvm(&["cp", host.to_str().unwrap(), "files:/tmp/host.txt"]);
    assert_eq!(code(&up), 0, "{}", stderr(&up));
    let exec = f.flintvm(&["exec", "files", "--", "cat", "/tmp/host.txt"]);
    assert_eq!(stdout(&exec), "hello from host");

    let down_path = f.dir.path().join("down.txt");
    let down = f.flintvm(&["cp", "files:/etc/os-release", down_path.to_str().unwrap()]);
    assert_eq!(code(&down), 0, "{}", stderr(&down));
    let text = std::fs::read_to_string(&down_path).unwrap();
    assert!(text.contains("Alpine Linux"), "{text}");

    let bad = f.flintvm(&["cp", "files:/elsewhere", "files:/tmp/x"]);
    assert_eq!(code(&bad), 1);
    assert!(stderr(&bad).contains("two VMs"), "{}", stderr(&bad));
}

#[test]
fn errors_are_one_line_with_a_hint() {
    let f = Fixture::new();
    let out = f.flintvm(&["stop", "ghost"]);
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(err.contains("error:"), "{err}");
    assert!(err.contains("no VM matching"), "{err}");
    assert!(err.contains("hint:"), "{err}");
    assert!(err.contains("flintvm ls"), "{err}");
    assert_eq!(
        err.lines().count(),
        2,
        "error output should be two lines: {err}"
    );

    let out = f.flintvm(&["run", "debian", "--", "true"]);
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(err.contains("error:") && err.contains("hint:"), "{err}");
    assert!(
        err.contains("local dev image") || err.contains("flintvm pull"),
        "{err}"
    );
}

#[test]
fn lifecycle_commands_update_state() {
    let f = Fixture::new();
    f.flintvm(&["run", "--name", "life", "--keep", "--", "true"]);
    let out = f.flintvm(&["stop", "life"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("stopped"), "{}", stdout(&out));
    let ls = f.flintvm(&["ls"]);
    assert!(stdout(&ls).contains("stopped"));

    let start = f.flintvm(&["start", "life"]);
    assert!(stdout(&start).contains("booted in"), "{}", stdout(&start));

    // Running VMs need --force to remove.
    let rm = f.flintvm(&["rm", "life"]);
    assert_eq!(code(&rm), 1);
    assert!(
        stderr(&rm).contains("--force") || stderr(&rm).contains("-f"),
        "{}",
        stderr(&rm)
    );
    let force = f.flintvm(&["rm", "-f", "life"]);
    assert_eq!(code(&force), 0, "{}", stderr(&force));
    assert!(stdout(&f.flintvm(&["ls"])).contains("no VMs"));
}

#[test]
fn info_logs_and_inspect() {
    let f = Fixture::new();
    f.flintvm(&["run", "--name", "inspectme", "--keep", "--", "true"]);

    let info = f.flintvm(&["--json", "info"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&info)).unwrap();
    assert_eq!(v["vmm"]["backend"], "fake");
    assert!(
        v["capabilities"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("exec"))
    );
    assert_eq!(v["default_image"], "alpine");

    let human = f.flintvm(&["info"]);
    assert!(
        stdout(&human).contains("capabilities"),
        "{}",
        stdout(&human)
    );

    let logs = f.flintvm(&["logs", "inspectme"]);
    assert!(
        stdout(&logs).contains("FLINT_AGENT_READY"),
        "{}",
        stdout(&logs)
    );
    let tail = f.flintvm(&["logs", "inspectme", "--tail", "1"]);
    assert_eq!(stdout(&tail).lines().count(), 1);

    let inspect = f.flintvm(&["--json", "inspect", "inspectme"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&inspect)).unwrap();
    assert_eq!(v["name"], "inspectme");
    assert_eq!(v["agent"], true);

    let human = f.flintvm(&["inspect", "inspectme"]);
    assert!(stdout(&human).contains("console"), "{}", stdout(&human));
}

#[test]
fn doctor_json_and_completions() {
    let f = Fixture::new();
    let out = f.flintvm(&["--json", "doctor"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("doctor json");
    let checks = v.as_array().unwrap();
    assert!(checks.len() >= 8, "{}", stdout(&out));
    assert!(
        checks
            .iter()
            .any(|c| c["check"] == "flintvmd" && c["ok"] == true)
    );

    let zsh = f.flintvm(&["completions", "zsh"]);
    assert_eq!(code(&zsh), 0);
    assert!(stdout(&zsh).contains("compdef") || stdout(&zsh).contains("#compdef"));
    let fish = f.flintvm(&["completions", "fish"]);
    assert!(stdout(&fish).contains("complete -c flintvm"));
}

#[test]
fn help_subcommand_and_fork_count_validation() {
    let f = Fixture::new();
    let help = f.flintvm(&["help", "run"]);
    assert_eq!(code(&help), 0, "{}", stderr(&help));
    assert!(stdout(&help).contains("flintvm run"), "{}", stdout(&help));

    let bad = f.flintvm(&["fork", "base", "-n", "0"]);
    assert_eq!(code(&bad), 2, "{}", stderr(&bad));
    assert!(stderr(&bad).contains("0"), "{}", stderr(&bad));
}

#[test]
fn run_auto_pulls_a_missing_image() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "debian", "--", "true"]);
    let err = stderr(&out);
    assert_eq!(code(&out), 1);
    assert!(err.contains("First use: downloading debian"), "{err}");
    // The dev image store has no debian, so the pull error must be actionable.
    assert!(err.contains("hint:"), "{err}");
}

#[test]
fn daemon_status_does_not_start_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("nothing.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["daemon", "status"])
        .env("FLINTVM_DATA_DIR", dir.path())
        .env("FLINTVM_SOCKET", &socket)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(code(&out), 1);
    assert!(stdout(&out).contains("not running"), "{}", stdout(&out));
    assert!(!socket.exists(), "status must not create a socket");
}

#[test]
fn daemon_lifecycle_without_launchd() {
    let f = Fixture::new();
    let status = f.flintvm(&["daemon", "status"]);
    assert_eq!(code(&status), 0, "{}", stderr(&status));
    assert!(stdout(&status).contains("pid"), "{}", stdout(&status));
    // Stop via the CLI; a subsequent ls auto-starts a fresh daemon.
    let stop = f.flintvm(&["daemon", "stop"]);
    assert_eq!(code(&stop), 0, "{}", stderr(&stop));
    assert!(stdout(&stop).contains("stopped"));
    assert!(Client::new(&f.socket).info().is_err());
}

#[test]
fn exec_streams_stdin_and_returns_despite_open_stdin_and_background_stdio() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::mpsc;

    let f = Fixture::new();
    let out = f.flintvm(&["run", "-d", "--name", "vm", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // Streaming stdin: the first line must be echoed before stdin closes.
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["exec", "vm", "--", "cat"])
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("FLINTVM_FAKE_VMM", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    stdin.write_all(b"alpha\n").unwrap();
    stdin.flush().unwrap();
    let first = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("stdin was buffered until EOF");
    assert_eq!(first, b"alpha\n");
    stdin.write_all(b"beta\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let mut rest = Vec::new();
    while let Ok(chunk) = rx.recv() {
        rest.extend_from_slice(&chunk);
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert!(status.success());
    assert_eq!(rest, b"beta\n");

    // A command that exits without draining an open stdin must still finish.
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["exec", "vm", "--", "flint-fake-stream"])
        .env("FLINTVM_DATA_DIR", f.dir.path())
        .env("FLINTVM_SOCKET", &f.socket)
        .env("FLINTVM_FAKE_VMM", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _open_stdin = child.stdin.take().unwrap(); // keep the pipe open
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("one") && text.contains("two"), "{text}");
}

#[test]
fn exec_detach_prints_pid() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "-d", "--name", "vm", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = f.flintvm(&["exec", "-d", "vm", "--", "sleep", "30"]);
    assert_eq!(
        code(&out),
        0,
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert_eq!(stdout(&out).trim(), "4242");
}

#[test]
fn connect_sequential_and_concurrent_echo_is_byte_exact() {
    let _deadline = Watchdog::arm(
        "connect_sequential_and_concurrent_echo_is_byte_exact",
        TEST_DEADLINE,
    );
    let f = std::sync::Arc::new(Fixture::new());
    let out = f.flintvm(&["run", "-d", "--name", "vm", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    for i in 0..50u32 {
        let payload = format!("sequential-{i}-{}-payload", "a".repeat(64)).into_bytes();
        let out = connect_echo(&f, &payload, &format!("sequential connect {i}"));
        assert!(out.status.success(), "stderr: {}", stderr(&out));
        assert_eq!(out.stdout, payload, "seq {i}");
    }
    let mut threads = Vec::new();
    for i in 0..10u32 {
        let payload = format!("concurrent-{i}-{}-payload", "b".repeat(256)).into_bytes();
        let f = std::sync::Arc::clone(&f);
        threads.push(std::thread::spawn(move || {
            let out = connect_echo(&f, &payload, &format!("concurrent connect {i}"));
            assert!(out.status.success(), "stderr: {}", stderr(&out));
            assert_eq!(out.stdout, payload, "concurrent {i}");
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
}

/// Many connects at once, each larger than every pipe and socket buffer on
/// the way (stdin pipe, CLI → daemon socket, tunnel, fake guest, back), so
/// each direction must keep flowing while the other is full: a half-close or
/// wake-up lost anywhere shows up as a hang (caught by the deadlines).
#[test]
fn connect_concurrent_large_echo_is_byte_exact() {
    let _deadline = Watchdog::arm("connect_concurrent_large_echo_is_byte_exact", TEST_DEADLINE);
    let f = std::sync::Arc::new(Fixture::new());
    let out = f.flintvm(&["run", "-d", "--name", "vm", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let threads: Vec<_> = (0..16u32)
        .map(|i| {
            let f = std::sync::Arc::clone(&f);
            std::thread::spawn(move || {
                let payload: Vec<u8> = (0..512 * 1024u32)
                    .map(|j| (j.wrapping_mul(31).wrapping_add(i * 7) % 251) as u8)
                    .collect();
                let out = connect_echo_streamed(&f, &payload, &format!("large connect {i}"));
                assert!(out.status.success(), "stderr: {}", stderr(&out));
                assert!(
                    out.stdout == payload,
                    "large {i}: {} of {} bytes back",
                    out.stdout.len(),
                    payload.len()
                );
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// Guard against per-process slowness on the connect path (a `flintvm
/// connect` round trip against the fake VM takes a few ms).
#[test]
fn connect_round_trip_is_fast() {
    let _deadline = Watchdog::arm("connect_round_trip_is_fast", TEST_DEADLINE);
    let f = Fixture::new();
    let out = f.flintvm(&["run", "-d", "--name", "vm", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let fastest = (0..3)
        .map(|i| {
            let start = std::time::Instant::now();
            let out = connect_echo(&f, b"ping", &format!("connect round trip {i}"));
            assert!(out.status.success(), "stderr: {}", stderr(&out));
            assert_eq!(out.stdout, b"ping");
            start.elapsed()
        })
        .min()
        .unwrap();
    assert!(
        fastest < Duration::from_secs(1),
        "fastest fake connect round trip took {fastest:?} (want < 1 s)"
    );
}

#[test]
fn fork_on_fork_hook_and_env_overrides() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "-d", "--name", "base", "alpine"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = f.flintvm(&[
        "snapshot",
        "base",
        "--name",
        "snap",
        "--on-fork",
        "echo restart",
        "--env",
        "DB_HOST=snapshot-db",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // Fork uses the snapshot default and writes the env override.
    let out = f.flintvm(&["fork", "snap", "-n", "2", "--name-prefix", "c-"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let ls = f.flintvm(&["--json", "ls"]);
    let vms: serde_json::Value = serde_json::from_str(&stdout(&ls)).unwrap();
    let clones: Vec<&serde_json::Value> = vms
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["name"].as_str().unwrap_or("").starts_with("c-"))
        .collect();
    assert_eq!(clones.len(), 2, "{vms}");
    let mut indices = Vec::new();
    for v in &clones {
        let name = v["name"].as_str().unwrap();
        let dir = PathBuf::from(v["vm_dir"].as_str().unwrap());
        let log = std::fs::read_to_string(dir.join("fork-hook.log")).unwrap();
        let rec: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(rec["command"], "echo restart");
        assert_eq!(rec["parent"], "base/snap");
        assert_eq!(rec["vm_name"], name);
        assert_eq!(rec["env"]["DB_HOST"], "snapshot-db");
        indices.push(rec["index"].as_u64().unwrap());
        let out = f.flintvm(&["exec", name, "--", "printenv", "DB_HOST"]);
        assert_eq!(stdout(&out), "snapshot-db\n");
    }
    indices.sort();
    assert_eq!(indices, vec![0, 1]);

    // Per-fork override wins over the snapshot default.
    let out = f.flintvm(&[
        "fork",
        "snap",
        "--name",
        "override",
        "--on-fork",
        "echo custom",
        "--env",
        "DB_HOST=fork-db",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let insp = f.flintvm(&["--json", "inspect", "override"]);
    let info: serde_json::Value = serde_json::from_str(&stdout(&insp)).unwrap();
    let dir = PathBuf::from(info["vm_dir"].as_str().unwrap());
    let log = std::fs::read_to_string(dir.join("fork-hook.log")).unwrap();
    let rec: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(rec["command"], "echo custom");
    assert_eq!(rec["env"]["DB_HOST"], "fork-db");
    assert_eq!(rec["index"], 0);
    let out = f.flintvm(&["exec", "override", "--", "printenv", "DB_HOST"]);
    assert_eq!(stdout(&out), "fork-db\n");
}

fn free_port() -> u16 {
    test_port_block(1)
}

fn free_port_block(n: u16) -> u16 {
    test_port_block(n)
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

#[test]
fn fork_publish_live_ports_lineage_and_rm_papercuts() {
    let f = Fixture::new();
    let out = f.flintvm(&["run", "-d", "--name", "pvm"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));

    // Live port add/ls/rm, including bind address + warning.
    let p1 = free_port();
    let out = f.flintvm(&["port", "add", "pvm", &format!("127.0.0.1:{p1}:80")]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains(&format!("127.0.0.1:{p1}:80")));
    let p2 = free_port();
    let out = f.flintvm(&["port", "add", "pvm", &format!("0.0.0.0:{p2}:81")]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("warning:"), "{}", stderr(&out));
    assert!(stderr(&out).contains("non-loopback"), "{}", stderr(&out));
    let out = f.flintvm(&["--json", "port", "ls", "pvm"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let ports: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(ports.as_array().unwrap().len(), 2);
    assert_eq!(ports[1]["bind"], "0.0.0.0");
    let out = f.flintvm(&["port", "rm", "pvm", &p1.to_string()]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["port", "rm", "pvm", &p1.to_string()]);
    assert_ne!(code(&out), 0);
    assert!(
        stderr(&out).contains("flintvm port ls pvm"),
        "{}",
        stderr(&out)
    );

    // Fork --publish per-clone increment and lineage/FROM.
    let out = f.flintvm(&["snapshot", "pvm", "--name", "base"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let base = free_port_block(2);
    let out = f.flintvm(&[
        "fork",
        "base",
        "-n",
        "2",
        "--name-prefix",
        "c-",
        "--publish",
        &format!("{base}+:3000"),
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert!(text.contains(&format!("{base}:3000")), "{text}");
    assert!(text.contains(&format!("{}:3000", base + 1)), "{text}");
    let out = f.flintvm(&["--json", "ls"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let vms: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let forked = vms
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"].as_str().is_some_and(|n| n.starts_with("c-")))
        .unwrap();
    assert_eq!(forked["lineage"], "snap:base");
    let out = f.flintvm(&["ls"]);
    assert!(stdout(&out).contains("snap:base"), "{}", stdout(&out));
    let out = f.flintvm(&["ls", "--tree"]);
    assert!(stdout(&out).contains("snap:base"), "{}", stdout(&out));

    // Workspace fork --publish and ws: lineage.
    let out = f.flintvm(&["workspace", "create", "blog"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let p3 = free_port();
    let out = f.flintvm(&[
        "workspace",
        "fork",
        "blog",
        "--clone-name",
        "wsfork",
        "--publish",
        &format!("{p3}:8000"),
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains(&format!("{p3}:8000")),
        "{}",
        stdout(&out)
    );
    let out = f.flintvm(&["--json", "inspect", "wsfork"]);
    let ws: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(ws["lineage"], "ws:blog");

    // rm reports removed snapshots; snapshots rm missing hints at VM ownership.
    let out = f.flintvm(&["rm", "-f", "pvm"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("removed 1 snapshot: base"),
        "{}",
        stdout(&out)
    );
    let out = f.flintvm(&["snapshots", "rm", "no-such-snapshot"]);
    assert_ne!(code(&out), 0);
    assert!(
        stderr(&out).contains("snapshots go with their VM"),
        "{}",
        stderr(&out)
    );

    // rm on a running VM prints the exact force command.
    let out = f.flintvm(&["run", "-d", "--name", "web-test"]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    let out = f.flintvm(&["rm", "web-test"]);
    assert_ne!(code(&out), 0);
    assert!(
        stderr(&out).contains("flintvm rm -f web-test"),
        "{}",
        stderr(&out)
    );

    // Non-loopback warning on run and bind stored in JSON.
    let p4 = free_port();
    let out = f.flintvm(&[
        "run",
        "-d",
        "--name",
        "bindvm",
        "--publish",
        &format!("0.0.0.0:{p4}:80"),
    ]);
    assert_eq!(code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("warning:"), "{}", stderr(&out));
    let out = f.flintvm(&["--json", "inspect", "bindvm"]);
    let vm: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(vm["ports"][0]["bind"], "0.0.0.0");
}

#[test]
fn a_closed_stdout_pipe_exits_quietly() {
    use std::io::Read;
    use std::process::Stdio;
    // `flintvm completions zsh | head -c 10`: the reader goes away early.
    let mut child = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .args(["completions", "zsh"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 10];
    child.stdout.take().unwrap().read_exact(&mut first).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(141), "{out:?}");
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
