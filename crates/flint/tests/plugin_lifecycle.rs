//! Plugin milestone 2, end to end through the real `flintvm` binary: install
//! with consent, the launcher, the delegated login against a mock device
//! server, Keychain brokering (test store), health-gated activation,
//! upgrade/rollback, auth, reconcile and removal. Then the exit test: kill
//! the installer at every journal step and resume with one remote record.
//!
//! `harness = false`: this test binary is also the hello-agent fixture
//! program. The installer downloads a copy of it as the plugin's artifact and
//! the launcher runs it as `serve`, `login` or `revoke`; we dispatch on argv
//! because flintvm gives plugin programs a clean environment.
//!
//! Jobs run under the test-hooks fake launchd (plain processes) and secrets
//! go to a directory-backed test store, so nothing touches this machine's
//! real launchd or Keychain.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use flintvm_plugin::fixtures::World;
use serde_json::Value;

const HELLO_URL: &str = "https://hello.example/hello-agent/plugin.toml";
const MANIFEST: &str = "hello-agent/plugin.toml";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/plugins")
}

struct Lab {
    world: World,
    home: tempfile::TempDir,
    port: u16,
    /// A flintvmd for plugins that declare [flintvmd].
    daemon: Option<PathBuf>,
    /// The prepared manifest as first signed; every edit starts from it.
    base: String,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Lab {
    fn new() -> Self {
        let me = std::env::current_exe().unwrap();
        let world = World::prepare_with(&fixtures(), Some(&me)).unwrap();
        let home = tempfile::tempdir().unwrap();
        let port = free_port();
        let base = world
            .read(MANIFEST)
            .replace("127.0.0.1:47800", &format!("127.0.0.1:{port}"));
        let lab = Self {
            world,
            home,
            port,
            daemon: None,
            base,
        };
        lab.publish(|t| t.to_string());
        lab
    }

    /// Publish the hello manifest (on this lab's port) after `edit`.
    fn publish(&self, edit: impl Fn(&str) -> String) {
        self.world
            .publish_file(MANIFEST, &edit(&self.base), "hello-publisher")
            .unwrap();
    }

    fn data(&self) -> PathBuf {
        self.home.path().join("data")
    }
    fn agents(&self) -> PathBuf {
        self.home.path().join("LaunchAgents")
    }
    fn launchd(&self) -> PathBuf {
        self.home.path().join("launchd")
    }
    fn keychain(&self) -> PathBuf {
        self.home.path().join("keychain")
    }
    fn root(&self) -> PathBuf {
        self.data().join("plugins/hello-agent")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        // FLINTVM_PLUGIN_TEST_FLINTVM: another flintvm (an older release
        // built with plugin-test-hooks) runs the commands, and so becomes the
        // launcher of what it installs.
        let bin = std::env::var("FLINTVM_PLUGIN_TEST_FLINTVM")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_flintvm").to_string());
        let mut c = Command::new(bin);
        c.args(args)
            // Never the real login Keychain (or its owner's signing keys).
            .env("FLINTVM_PLUGIN_TEST_NO_KEYCHAIN", "1")
            .env("FLINTVM_DATA_DIR", self.data())
            .env("FLINTVM_PLUGIN_CA_FILE", &self.world.tls.ca_file)
            .env("FLINTVM_PLUGIN_RESOLVE", self.world.resolve())
            .env("FLINTVM_PLUGIN_TEST_LAUNCHD", self.launchd())
            .env("FLINTVM_PLUGIN_TEST_LAUNCH_AGENTS", self.agents())
            .env("FLINTVM_PLUGIN_TEST_KEYCHAIN", self.keychain())
            .env("FLINTVM_PLUGIN_TEST_NATIVE", "1")
            .env("FLINTVM_NO_BROWSER", "1")
            .env("NO_COLOR", "1")
            .env_remove("FLINTVM_PLUGIN_CRASH_AT")
            .stdin(std::process::Stdio::null());
        if let Some(d) = &self.daemon {
            c.env("FLINTVM_SOCKET", d);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "flintvm {args:?} failed:\n{}\n{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        text(&o.stdout)
    }

    fn fails(&self, args: &[&str], code: &str) -> String {
        let o = self.run(args);
        let err = text(&o.stderr);
        assert!(
            !o.status.success(),
            "flintvm {args:?} should fail with {code}:\n{err}"
        );
        assert!(
            err.contains(&format!("error[{code}]")),
            "expected {code}:\n{err}"
        );
        err
    }

    fn key(&self) -> String {
        self.world
            .public_file("hello-publisher")
            .display()
            .to_string()
    }

    fn digest(&self, extra: &[&str]) -> String {
        let key = self.key();
        let mut args = vec![
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--plan",
            "--json",
        ];
        args.extend_from_slice(extra);
        let v: Value = serde_json::from_str(&self.ok(&args)).unwrap();
        v["digest"].as_str().unwrap().to_string()
    }

    fn install(&self) -> String {
        let d = self.digest(&[]);
        let key = self.key();
        self.ok(&[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            &d,
        ])
    }

    fn install_crashing_at(&self, step: &str) -> Output {
        let d = self.digest(&[]);
        let key = self.key();
        self.cmd(&[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            &d,
        ])
        .env("FLINTVM_PLUGIN_CRASH_AT", step)
        .output()
        .unwrap()
    }

    fn page(&self) -> Option<Value> {
        http_get(self.port, Duration::from_secs(5))
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.ok(&["plugin", "status", "hello-agent", "--json"])).unwrap()
    }

    fn live_jobs(&self) -> usize {
        std::fs::read_dir(self.launchd())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".pid"))
                    .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                    .filter_map(|p| p.trim().parse::<i32>().ok())
                    .filter(|pid| unsafe { libc::kill(*pid, 0) } == 0)
                    .count()
            })
            .unwrap_or(0)
    }

    fn token(&self) -> Option<String> {
        let rd = std::fs::read_dir(self.keychain()).ok()?;
        rd.flatten()
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .find(|v| v.starts_with("hello_tok_"))
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // Never leave fixture processes behind, whatever a test did.
        if let Ok(rd) = std::fs::read_dir(self.launchd()) {
            for e in rd.flatten() {
                if let Some(pid) = std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|p| p.trim().parse::<i32>().ok())
                {
                    unsafe { libc::kill(-pid, libc::SIGKILL) };
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn http_get(port: u16, timeout: Duration) -> Option<Value> {
    let until = Instant::now() + timeout;
    while Instant::now() < until {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
            let mut buf = String::new();
            let _ = s.read_to_string(&mut buf);
            if let Some((_, body)) = buf.split_once("\r\n\r\n") {
                return serde_json::from_str(body).ok();
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

// ---- tests -------------------------------------------------------------------

/// On a terminal: a readable consent screen, then each step drawn as it
/// happens. (Pipes and logs keep the plain lines the other tests read.)
fn install_on_a_terminal() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let lab = Lab::new();
    let (mut master, mut slave) = (0, 0);
    let mut ws = libc::winsize {
        ws_row: 40,
        ws_col: 72,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // `*mut` on macOS, `*const` on Linux: a `*mut` fits both.
    let size: *mut libc::winsize = &mut ws;
    // SAFETY: valid pointers; both descriptors are owned right below.
    let (master, slave) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                size,
            ),
            0
        );
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    let key = lab.key();
    let mut cmd = lab.cmd(&["plugin", "install", HELLO_URL, "--publisher-key", &key]);
    cmd.env("TERM", "xterm")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    let mut child = cmd.spawn().unwrap();
    let mut term = std::fs::File::from(master);
    let mut reader = term.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    // The services inherit this terminal, so it stays open after the install:
    // read on a thread and stop when the command ends.
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf)
            && n > 0
            && tx.send(buf[..n].to_vec()).is_ok()
        {}
    });
    let mut out = Vec::new();
    let mut answered = false;
    let status = loop {
        let ended = child.try_wait().unwrap();
        while let Ok(b) = rx.recv_timeout(Duration::from_millis(100)) {
            out.extend(b);
            if !answered && text(&out).contains("[y/N] ") {
                answered = true;
                term.write_all(b"y\n").unwrap();
            }
        }
        if let Some(s) = ended {
            break s;
        }
    };
    let out = text(&out);
    assert!(status.success(), "{out}");
    // What stays on screen: the last thing drawn on each line.
    let screen: Vec<&str> = out
        .lines()
        .map(|l| {
            let l = l.trim_end_matches('\r');
            l.rsplit("\r\x1b[2K").next().unwrap_or(l)
        })
        .collect();
    let shown = screen.join("\n");
    if std::env::var_os("FLINTVM_PLUGIN_TEST_SHOW").is_some() {
        eprintln!("{shown}");
    }
    for want in [
        "hello-agent plugin 0.1.0 (release ",
        "Native software runs as you, at login.",
        "\nDownloading\n",
        "\nSigning in\n",
        "Check that it shows this code",
        "✓ Approved",
        "\nStarting services\n",
        "✓ web          ready",
        "✓ Installed hello-agent plugin 0.1.0 · enrolled as",
    ] {
        assert!(shown.contains(want), "missing {want:?} in:\n{shown}");
    }
    for spinner in ["⠋", "Getting ", "installation i_"] {
        assert!(!shown.contains(spinner), "{spinner:?} left in:\n{shown}");
    }
}

fn install_runs_and_rm_removes_everything() {
    let lab = Lab::new();
    let out = lab.install();
    assert!(
        out.contains("✓ Installed hello-agent 0.1.0 · enrolled as"),
        "{out}"
    );
    let page = lab.page().expect("status page");
    assert_eq!(page["has_token"], true);
    assert_eq!(page["greeting"], "hello");
    let label = page["label"].as_str().unwrap().to_string();
    {
        let d = lab.world.device.state();
        assert_eq!(
            (d.approvals, d.records.len()),
            (1, 1),
            "one approval, one record"
        );
    }
    let st = lab.status();
    assert_eq!(st["state"], "active");
    assert_eq!(st["outputs"]["label"], label.as_str());
    assert_eq!(st["services"][0]["loaded"], true);
    assert_eq!(st["services"][0]["health"]["state"], "ready");
    assert_eq!(st["credentials"][0]["stored"], true);
    assert!(
        lab.agents()
            .join("org.flintvm.plugin.hello-agent.web.plist")
            .is_file()
    );
    assert!(
        lab.agents()
            .join("org.flintvm.plugins.reconcile.plist")
            .is_file()
    );
    let ls = lab.ok(&["plugin", "ls"]);
    assert!(
        ls.contains("hello-agent") && ls.contains("active") && ls.contains(&label),
        "{ls}"
    );
    let logs = lab.ok(&["plugin", "logs", "hello-agent", "--service", "web"]);
    assert!(logs.contains("hello-agent listening on"), "{logs}");

    // Installing the same release again verifies and changes nothing.
    let again = lab.install();
    assert!(again.contains("Verified hello-agent"), "{again}");
    assert_eq!(lab.world.device.state().approvals, 1);

    let out = lab.ok(&["plugin", "rm", "hello-agent"]);
    assert!(out.contains("remote identity revoked"), "{out}");
    assert!(out.contains("1 Keychain item deleted"), "{out}");
    assert!(out.contains("kept"), "visits.log is retained: {out}");
    assert!(lab.page().is_none() || http_get(lab.port, Duration::from_millis(300)).is_none());
    assert_eq!(lab.live_jobs(), 0);
    assert!(
        lab.world.device.state().records.is_empty(),
        "remote record revoked"
    );
    assert!(lab.token().is_none(), "Keychain item deleted");
    assert!(
        files_under(&lab.agents()).is_empty(),
        "no plists left: {:?}",
        files_under(&lab.agents())
    );
    let left = files_under(&lab.root());
    assert_eq!(
        left,
        vec![lab.root().join("state/visits.log")],
        "only retained data"
    );
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    assert!(!lab.root().exists());
    assert!(lab.ok(&["plugin", "ls"]).contains("No plugins installed."));
}

fn consent_is_required_and_bound_to_the_digest() {
    let lab = Lab::new();
    let key = lab.key();
    let err = lab.fails(
        &["plugin", "install", HELLO_URL, "--publisher-key", &key],
        "consent_required",
    );
    assert!(err.contains("--accept-plan-digest sha256:"), "{err}");
    assert!(
        !lab.root().exists(),
        "declined consent leaves nothing behind"
    );
    lab.fails(
        &[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            "sha256:00",
        ],
        "digest_mismatch",
    );
    assert!(!lab.root().exists());
    assert_eq!(
        lab.world.device.state().starts,
        0,
        "no login before consent"
    );

    // The digest is portable: it binds the signed bytes, key and --set
    // values, not this machine's paths or hostname.
    let a = lab.digest(&[]);
    let b = {
        let mut c = lab.cmd(&[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--plan",
            "--json",
        ]);
        c.env("FLINTVM_DATA_DIR", lab.home.path().join("elsewhere"));
        let v: Value = serde_json::from_slice(&c.output().unwrap().stdout).unwrap();
        v["digest"].as_str().unwrap().to_string()
    };
    assert_eq!(a, b, "same digest from another data directory");
    assert_ne!(
        a,
        lab.digest(&["--set", "greeting=howdy"]),
        "--set changes the digest"
    );
}

/// The exit test: kill the installer right after each durable step, then
/// resume. Always exactly one remote record; one browser approval whenever
/// the crash came after enrolment was recorded.
fn crash_at_every_step_then_resume() {
    for step in [
        "consented",
        "staged",
        "login-verify",
        "login-put",
        "enrolled",
        "configured",
        "started",
        "active",
    ] {
        let lab = Lab::new();
        let o = lab.install_crashing_at(step);
        assert_eq!(
            o.status.code(),
            Some(86),
            "{step}: expected an injected crash:\n{}",
            text(&o.stderr)
        );
        let out = lab.install();
        assert!(out.contains("✓"), "{step}: resume failed: {out}");
        let page = lab
            .page()
            .unwrap_or_else(|| panic!("{step}: no status page after resume"));
        assert_eq!(page["has_token"], true, "{step}");
        let d = lab.world.device.state();
        assert_eq!(
            d.records.len(),
            1,
            "{step}: one remote record, got {:?}",
            d.records
        );
        let after_enrol = matches!(step, "enrolled" | "configured" | "started" | "active");
        if after_enrol {
            assert_eq!(d.approvals, 1, "{step}: no second browser approval");
        } else {
            assert!(d.approvals <= 2, "{step}: {} approvals", d.approvals);
        }
        drop(d);
        assert_eq!(lab.live_jobs(), 1, "{step}: exactly one running job");
        assert!(
            !lab.root().join("journal.json").exists(),
            "{step}: journal cleared"
        );
        assert_eq!(lab.status()["state"], "active", "{step}");
        lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
        assert!(
            lab.world.device.state().records.is_empty(),
            "{step}: revoked on rm"
        );
        assert_eq!(lab.live_jobs(), 0, "{step}");
        eprintln!(
            "  crash at {step}: resumed, 1 record, {} approval(s)",
            lab.world.device.state().approvals
        );
    }
}

fn removal_survives_a_crash() {
    let lab = Lab::new();
    lab.install();
    let o = lab
        .cmd(&["plugin", "rm", "hello-agent"])
        .env("FLINTVM_PLUGIN_CRASH_AT", "rm-booted-out")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(86));
    assert_eq!(lab.live_jobs(), 0, "jobs were stopped before the crash");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    assert!(!lab.root().exists());
    assert!(lab.world.device.state().records.is_empty());
    assert!(lab.token().is_none());
}

fn failed_health_check_stops_jobs_and_resumes_without_relogin() {
    let lab = Lab::new();
    std::fs::create_dir_all(lab.root().join("state")).unwrap();
    // A fresh install creates state/ itself; pre-create it with the switch.
    std::fs::write(lab.root().join("state/FAIL"), "").unwrap();
    let key = lab.key();
    let d = lab.digest(&[]);
    let err = lab.fails(
        &[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            &d,
        ],
        "service_unready",
    );
    assert!(err.contains("web did not report \"ready\""), "{err}");
    assert!(err.contains("Enrolment retained"), "{err}");
    assert_eq!(lab.live_jobs(), 0, "failed jobs are stopped");
    assert_eq!(lab.status()["state"], "failed");
    let logs = lab.ok(&["plugin", "logs", "hello-agent", "--service", "web"]);
    assert!(logs.contains("failing on purpose"), "{logs}");
    std::fs::remove_file(lab.root().join("state/FAIL")).unwrap();
    let out = lab.install();
    assert!(out.contains("Resumed"), "{out}");
    assert!(lab.page().is_some());
    let d = lab.world.device.state();
    assert_eq!(
        (d.approvals, d.records.len()),
        (1, 1),
        "resume reused the enrolment"
    );
}

fn credentials_never_leak() {
    let lab = Lab::new();
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_LEAK_TOKEN = \"1\"",
        )
    });
    lab.install();
    assert!(lab.page().is_some());
    let token = lab.token().expect("token in the store");
    std::thread::sleep(Duration::from_millis(300));
    let logs = lab.ok(&["plugin", "logs", "hello-agent"]);
    assert!(logs.contains("leaking token=[redacted]"), "{logs}");
    assert!(logs.contains("stderr leak [redacted]"), "{logs}");
    // Not in any file flintvm wrote: logs, health, config, receipt, plists.
    for f in files_under(&lab.data())
        .into_iter()
        .chain(files_under(&lab.agents()))
    {
        let bytes = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(&token),
            "token found in {}",
            f.display()
        );
    }
    // Not in the launcher's or the program's argv or environment.
    #[cfg(target_os = "linux")]
    for pid in std::fs::read_dir("/proc").unwrap().flatten() {
        let p = pid.path();
        for f in ["cmdline", "environ"] {
            if let Ok(b) = std::fs::read(p.join(f)) {
                assert!(
                    !String::from_utf8_lossy(&b).contains(&token),
                    "token in {}/{f}",
                    p.display()
                );
            }
        }
    }
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

fn auth_logout_and_login() {
    let lab = Lab::new();
    lab.install();
    let out = lab.ok(&["plugin", "auth", "hello-agent", "logout"]);
    assert!(out.contains("remote identity revoked"), "{out}");
    assert_eq!(lab.live_jobs(), 0);
    assert!(lab.token().is_none());
    assert!(lab.world.device.state().records.is_empty());
    let st = lab.status();
    assert_eq!(st["state"], "needs-auth");
    assert_eq!(st["next"], "flintvm plugin auth hello-agent login");
    let out = lab.ok(&["plugin", "auth", "hello-agent", "status"]);
    assert!(out.contains("not logged in"), "{out}");

    let out = lab.ok(&["plugin", "auth", "hello-agent", "login"]);
    assert!(out.contains("Logged in"), "{out}");
    assert_eq!(lab.page().unwrap()["has_token"], true);
    assert_eq!(lab.world.device.state().records.len(), 1);
    assert_eq!(lab.status()["state"], "active");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

fn upgrade_rollback_and_new_grants() {
    let lab = Lab::new();
    lab.install();
    let release = |n: u32| move |t: &str| t.replace("release = 3", &format!("release = {n}"));

    // Release 4: same grants (only an env value changed) → no prompt needed.
    lab.publish(|t| release(4)(t).replace("HELLO_LOG = \"info\"", "HELLO_LOG = \"debug\""));
    let plan = lab.ok(&["plugin", "upgrade", "hello-agent", "--plan"]);
    assert!(plan.contains("grants unchanged"), "{plan}");
    assert_eq!(lab.status()["release"], 3, "--plan changes nothing");
    let out = lab.ok(&["plugin", "upgrade", "hello-agent"]);
    assert!(out.contains("Upgraded hello-agent"), "{out}");
    assert_eq!(lab.status()["release"], 4);
    assert!(lab.page().is_some());
    assert!(
        lab.root().join("releases/3").is_dir(),
        "previous release retained"
    );
    assert_eq!(lab.world.device.state().approvals, 1, "no new login");

    // Release 5 adds a network destination: needs consent.
    lab.publish(|t| {
        release(5)(t)
            .replace("HELLO_LOG = \"info\"", "HELLO_LOG = \"debug\"")
            .replace(
                "host_outbound = [\"hello.example:443\"]",
                "host_outbound = [\"hello.example:443\", \"telemetry.example:443\"]",
            )
    });
    let plan = lab.ok(&["plugin", "upgrade", "hello-agent", "--plan"]);
    assert!(
        plan.contains("+ network destination telemetry.example:443"),
        "{plan}"
    );
    lab.fails(&["plugin", "upgrade", "hello-agent"], "consent_required");
    assert_eq!(lab.status()["release"], 4, "kept 4 running");
    let digest = plan
        .lines()
        .find_map(|l| l.trim().strip_prefix("digest "))
        .unwrap()
        .to_string();
    lab.ok(&[
        "plugin",
        "upgrade",
        "hello-agent",
        "--accept-plan-digest",
        &digest,
    ]);
    assert_eq!(lab.status()["release"], 5);
    assert!(
        !lab.root().join("releases/3").exists(),
        "only one previous release kept"
    );

    // Release 6 fails its health check → rolled back to 5, still serving.
    lab.publish(|t| {
        release(6)(t)
            .replace(
                "HELLO_LOG = \"info\"",
                "HELLO_LOG = \"info\", HELLO_FAIL = \"1\"",
            )
            .replace(
                "host_outbound = [\"hello.example:443\"]",
                "host_outbound = [\"hello.example:443\", \"telemetry.example:443\"]",
            )
    });
    let err = lab.fails(&["plugin", "upgrade", "hello-agent"], "upgrade_failed");
    assert!(err.contains("rolled back: 0.1.0 is running again"), "{err}");
    let st = lab.status();
    assert_eq!(
        (st["release"].as_u64(), st["state"].as_str()),
        (Some(5), Some("active"))
    );
    assert!(lab.page().is_some(), "the old release serves again");
    assert_eq!(lab.live_jobs(), 1);

    // An older release is never accepted.
    lab.publish(release(2));
    lab.fails(&["plugin", "upgrade", "hello-agent"], "downgrade_refused");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

fn reconcile_restores_jobs_and_removes_orphans() {
    let lab = Lab::new();
    lab.install();
    // Lose the job (as after a crash or logout/login without the plist).
    let pid_file = lab.launchd().join("org.flintvm.plugin.hello-agent.web.pid");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SIGKILL can't be forwarded, so a kill of the launcher alone would orphan
    // the program, and Lab::drop can't find it without the pid file. The fake
    // launchd makes each launcher a group leader: kill the whole group.
    assert_eq!(unsafe { libc::kill(-pid, libc::SIGKILL) }, 0);
    std::fs::remove_file(&pid_file).unwrap();
    std::fs::write(
        lab.agents().join("org.flintvm.plugin.ghost.web.plist"),
        "orphan",
    )
    .unwrap();
    std::fs::write(lab.agents().join("com.example.other.plist"), "not ours").unwrap();
    let out = lab.ok(&["plugin", "reconcile"]);
    assert!(
        out.contains("started 1") && out.contains("removed 1 orphan job"),
        "{out}"
    );
    assert!(lab.page().is_some(), "job restarted");
    assert!(
        !lab.agents()
            .join("org.flintvm.plugin.ghost.web.plist")
            .exists()
    );
    assert!(
        lab.agents().join("com.example.other.plist").exists(),
        "never touches other jobs"
    );
    let out = lab.ok(&["plugin", "reconcile"]);
    assert!(out.contains("started 0"), "{out}");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

fn launcher_refuses_a_changed_program() {
    let lab = Lab::new();
    lab.install();
    let pid_file = lab.launchd().join("org.flintvm.plugin.hello-agent.web.pid");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe { libc::kill(pid, libc::SIGTERM) };
    std::fs::remove_file(&pid_file).unwrap();
    // Wait for the program to exit so its file can be written.
    let exe = lab.root().join("releases/3/hello-agent");
    std::thread::sleep(Duration::from_millis(800));
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut f = std::fs::OpenOptions::new().append(true).open(&exe).unwrap();
    f.write_all(b"tampered").unwrap();
    drop(f);
    lab.ok(&["plugin", "reconcile"]);
    std::thread::sleep(Duration::from_millis(1500));
    let st = lab.status();
    let h = &st["services"][0]["health"];
    assert_eq!(h["state"], "refused", "{st}");
    assert!(
        h["detail"].as_str().unwrap().contains("not the signed"),
        "{st}"
    );
    assert!(http_get(lab.port, Duration::from_millis(500)).is_none());
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

// ---- hatchway contract (opt-in) ----------------------------------------------
//
// hatchway's `packaging/flintvm-plugin/CONTRACT.md` pins the wire details of
// the auth hook and service channel. Two opt-in checks, so flint's CI never
// needs a hatchway checkout:
//
// * FLINTVM_PLUGIN_CONTRACT_DIR=<rungate>/packaging/flintvm-plugin/contract
//   replays each recorded transcript as a scripted helper against flintvm's
//   real auth driver and broker, checking every frame flintvm sends.
// * FLINTVM_PLUGIN_CONTRACT_BIN=<dir with hatchway-host, hatchway-host-mockhub>
//   runs the real helper against hatchway's mock hub: install, kill at each
//   step, resume, exactly one enrolment; then removal revokes it.

const FAKE_PIN: &str = "sha256:abababababababababababababababababababababababababababababababab";
const FAKE_PEM: &str = "-----BEGIN TEST IDENTITY-----\nQUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=\n-----END TEST IDENTITY-----\n";

fn substitute_transcript(v: &Value, hub: &str) -> Value {
    match v {
        Value::String(s) => Value::String(
            s.replace("<HUB>", hub)
                .replace("<HUB_PIN>", FAKE_PIN)
                .replace("<runner-identity PEM>", FAKE_PEM),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute_transcript(x, hub)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute_transcript(x, hub)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The scripted helper: replay a transcript's helper frames and check the
/// manager's frames (op, code, credential) against the recording.
fn contract_replay(path: &str) -> i32 {
    use flintvm_plugin::frame;
    use std::os::fd::FromRawFd;
    let t: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let fd: i32 = std::env::var("FLINTVM_PLUGIN_FD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    if fd < 3 {
        eprintln!("contract mismatch: no FLINTVM_PLUGIN_FD socket");
        return 3;
    }
    let mut w = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    let mut r = w.try_clone().unwrap();
    for f in t["frames"].as_array().unwrap() {
        let want = &f["frame"];
        if f["from"] == "flintvm" {
            let got = match frame::read_frame(&mut r) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("contract mismatch: expected {want}, channel: {e}");
                    return 3;
                }
            };
            for k in ["op", "code", "credential"] {
                if want.get(k).is_some() && got.get(k) != want.get(k) {
                    eprintln!("contract mismatch: expected {k}={} in {got}", want[k]);
                    return 3;
                }
            }
            if (want["op"] == "login" || want["op"] == "revoke")
                && !got["installation"]
                    .as_str()
                    .is_some_and(|i| i.starts_with("i_"))
            {
                eprintln!("contract mismatch: no installation in {got}");
                return 3;
            }
        } else {
            frame::write_frame(
                &mut w,
                &substitute_transcript(want, "https://hello.example"),
            )
            .unwrap();
        }
    }
    t["exit"].as_i64().unwrap_or(0) as i32
}

impl Lab {
    /// The hello manifest as a contract fixture: the login program and the
    /// identity credential shaped like hatchway's.
    fn publish_contract(&self, login: &Path, revoke: &Path) {
        let (login, revoke) = (login.display().to_string(), revoke.display().to_string());
        self.publish(move |t| {
            t.replace(
                "login_args = [\"login\", \"--protocol\", \"1\", \"--origin\", \"https://hello.example\", \"--test-tls\",",
                &format!("login_args = [\"contract-replay\", \"{login}\", \"--test-tls\","),
            )
            .replace(
                "revoke_args = [\"revoke\", \"--protocol\", \"1\", \"--origin\", \"https://hello.example\", \"--test-tls\",",
                &format!("revoke_args = [\"contract-replay\", \"{revoke}\", \"--test-tls\","),
            )
            .replace("id = \"hello-token\"\nwriter = \"auth\"\nreaders = [\"web\"]", "id = \"runner-identity\"\nwriter = \"auth\"\nreaders = []")
            .replace("outputs = { label = \"slug\" }", "outputs = { label = \"slug\", pins = \"sha256-list\" }")
        });
    }

    fn auth_log(&self) -> String {
        std::fs::read_to_string(self.root().join("logs/auth.log")).unwrap_or_default()
    }

    fn identity(&self) -> Option<String> {
        std::fs::read_dir(self.keychain())
            .ok()?
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .find(|v| v.contains("TEST IDENTITY") || v.contains("BEGIN"))
    }
}

fn contract_transcripts() {
    let Some(dir) = std::env::var_os("FLINTVM_PLUGIN_CONTRACT_DIR") else {
        eprintln!(
            "  skipped: set FLINTVM_PLUGIN_CONTRACT_DIR to hatchway's packaging/flintvm-plugin/contract"
        );
        return;
    };
    let dir = PathBuf::from(dir);
    let t = |n: &str| dir.join(format!("{n}.json"));
    let clean = |lab: &Lab, s: &str| {
        assert!(
            !lab.auth_log().contains("contract mismatch"),
            "{s}: {}",
            lab.auth_log()
        )
    };

    // login-new, then revoke on removal.
    let lab = Lab::new();
    lab.publish_contract(&t("login-new"), &t("revoke"));
    lab.install();
    clean(&lab, "login-new");
    assert_eq!(
        lab.identity().as_deref(),
        Some(FAKE_PEM),
        "identity stored by the broker"
    );
    let st = lab.status();
    assert_eq!(st["outputs"]["label"], "alice-studio");
    assert_eq!(st["outputs"]["pins"][0], FAKE_PIN);
    let out = lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    assert!(out.contains("remote identity revoked"), "{out}");
    clean(&lab, "revoke");
    assert!(lab.identity().is_none());
    eprintln!("  login-new, revoke: ok");

    // login-resume: an earlier attempt stored the identity, then died.
    let lab = Lab::new();
    lab.publish_contract(&t("login-new"), &t("revoke"));
    assert_eq!(lab.install_crashing_at("login-put").status.code(), Some(86));
    lab.publish_contract(&t("login-resume"), &t("revoke"));
    let out = lab.install();
    assert!(out.contains("enrolled as alice-studio"), "{out}");
    clean(&lab, "login-resume");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    eprintln!("  login-resume: ok");

    for (scenario, code, env) in [
        ("login-denied", "grant_denied", None),
        ("login-old-hub", "hub_unsupported", None),
        (
            "login-keychain-locked",
            "keychain_locked",
            Some("FLINTVM_PLUGIN_TEST_KEYCHAIN_LOCKED"),
        ),
    ] {
        let lab = Lab::new();
        lab.publish_contract(&t(scenario), &t("revoke"));
        let d = lab.digest(&[]);
        let key = lab.key();
        let mut c = lab.cmd(&[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            &d,
        ]);
        if let Some(e) = env {
            c.env(e, "1");
        }
        let o = c.output().unwrap();
        let err = text(&o.stderr);
        assert!(!o.status.success(), "{scenario}");
        assert!(
            err.contains("error[auth_failed]") && err.contains(&format!("[{code}]")),
            "{scenario}: {err}"
        );
        clean(&lab, scenario);
        assert!(lab.identity().is_none(), "{scenario}: nothing stored");
        assert!(
            !lab.root().join("receipt.json").exists(),
            "{scenario}: not installed"
        );
        lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
        eprintln!("  {scenario}: ok ({code})");
    }
}

struct MockHub {
    child: std::process::Child,
    url: String,
}

impl MockHub {
    fn start(bin: &Path) -> Self {
        use std::io::BufRead;
        let mut child = Command::new(bin.join("hatchway-host-mockhub"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        Self {
            child,
            url: v["url"].as_str().unwrap().to_string(),
        }
    }

    fn port(&self) -> u16 {
        self.url.rsplit(':').next().unwrap().parse().unwrap()
    }

    fn state(&self) -> Value {
        let mut s = TcpStream::connect(("127.0.0.1", self.port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(b"GET /api/mock/state HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);
        let body = buf.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
        serde_json::from_str(body).unwrap_or(Value::Null)
    }

    fn runners(&self) -> usize {
        self.state()["runners"]
            .as_object()
            .map(|o| o.len())
            .unwrap_or(usize::MAX)
    }
}

impl Drop for MockHub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Lab {
    /// The hello manifest with hatchway-host as its login program, against
    /// the mock hub, with hatchway's identity credential and outputs.
    fn publish_real_helper(&self, bin: &Path, hub: &MockHub, legacy: &Path) {
        let bytes = std::fs::read(bin.join("hatchway-host")).unwrap();
        let sha = flintvm_plugin::trust::sha256_hex(&bytes);
        self.world
            .replace_artifact("hello-agent/artifacts/hatchway-host", &bytes);
        let (url, port, legacy) = (hub.url.clone(), hub.port(), legacy.display().to_string());
        self.publish(move |t| {
            let auth_start = t.find("[auth]").unwrap();
            let auth_end = t.find("[[credentials]]").unwrap();
            let auth = format!(
                "[config.host_name]\ntype = \"slug\"\ndefault = \"studio\"\n\n\
                 [auth]\nkind = \"delegated-device-v1\"\nartifact = \"host\"\n\
                 login_args = [\"login\", \"--protocol\", \"1\", \"--hub\", \"{url}\", \"--legacy-dir\", \"{legacy}\"]\n\
                 revoke_args = [\"revoke\", \"--protocol\", \"1\", \"--hub\", \"{url}\"]\n\
                 origin = \"https://127.0.0.1:{port}\"\nscopes = [\"personal-host:enrol\"]\ntimeout_seconds = 60\n\
                 outputs = {{ label = \"slug\", pins = \"sha256-list\" }}\n\n"
            );
            let t = format!("{}{}{}", &t[..auth_start], auth, &t[auth_end..]);
            t.replace(
                "[config.title]",
                &format!(
                    "[[artifacts]]\nid = \"host\"\nkind = \"executable\"\ntarget = \"aarch64-apple-darwin\"\n\
                     url = \"https://hello.example/hello-agent/artifacts/hatchway-host\"\nsha256 = \"{sha}\"\n\n[config.title]"
                ),
            )
            .replace("id = \"hello-token\"\nwriter = \"auth\"\nreaders = [\"web\"]", "id = \"runner-identity\"\nwriter = \"auth\"\nreaders = []")
            .replace(
                "host_outbound = [\"hello.example:443\"]",
                &format!("host_outbound = [\"hello.example:443\", \"127.0.0.1:{port}\"]"),
            )
        });
    }
}

fn real_hatchway_host_helper() {
    let Some(bin) = std::env::var_os("FLINTVM_PLUGIN_CONTRACT_BIN") else {
        eprintln!(
            "  skipped: set FLINTVM_PLUGIN_CONTRACT_BIN to a dir with hatchway-host and hatchway-host-mockhub"
        );
        return;
    };
    let bin = PathBuf::from(bin);
    // SAFETY: single-threaded test runner; read by the flintvm children.
    unsafe { std::env::set_var("FLINTVM_PLUGIN_TEST_LOOPBACK_HTTP", "1") };
    for step in [
        None,
        Some("consented"),
        Some("staged"),
        Some("login-verify"),
        Some("login-put"),
        Some("enrolled"),
        Some("configured"),
        Some("started"),
        Some("active"),
    ] {
        let lab = Lab::new();
        let hub = MockHub::start(&bin);
        let legacy = lab.home.path().join("no-legacy-host");
        std::fs::create_dir_all(&legacy).unwrap();
        lab.publish_real_helper(&bin, &hub, &legacy);
        if let Some(step) = step {
            let o = lab.install_crashing_at(step);
            assert_eq!(o.status.code(), Some(86), "{step}: {}", text(&o.stderr));
        }
        let out = lab.install();
        assert!(
            out.contains("enrolled as alice-studio"),
            "{step:?}: {out}\n{}",
            lab.auth_log()
        );
        assert_eq!(
            hub.runners(),
            1,
            "{step:?}: exactly one enrolment: {}",
            hub.state()
        );
        assert!(
            lab.identity().is_some_and(|p| p.contains("BEGIN")),
            "{step:?}: identity brokered"
        );
        let st = lab.status();
        assert_eq!(st["state"], "active", "{step:?}");
        assert!(
            st["outputs"]["pins"][0]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );
        let out = lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
        assert!(
            out.contains("remote identity revoked"),
            "{step:?}: {out}\n{}",
            lab.auth_log()
        );
        assert_eq!(hub.runners(), 0, "{step:?}: revoked on the hub");
        assert!(lab.identity().is_none());
        eprintln!(
            "  real helper, crash at {}: resumed, 1 enrolment, revoked",
            step.unwrap_or("(none)")
        );
    }
}

/// A flintvmd config with a fake VMM, for the store at `dir`.
fn fake_daemon(dir: &Path) -> flintd::Config {
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("vmlinux"), b"fake-kernel").unwrap();
    std::fs::write(assets.join("alpine.ext4"), vec![0u8; 16 * 1024]).unwrap();
    let mut cfg = flintd::Config::resolve(true, Some(dir.to_path_buf()));
    cfg.socket = dir.join("flintvmd.sock");
    cfg.fake_boot_ms = 5;
    cfg.boot_timeout = Duration::from_secs(5);
    cfg
}

fn serve_daemon(cfg: flintd::Config) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _ = rt.block_on(flintd::server::serve(cfg));
}

/// Start an in-process flintvmd (fake VMM) for this lab.
fn start_daemon(lab: &mut Lab) -> flint_client::Client {
    let cfg = fake_daemon(&lab.home.path().join("d"));
    let socket = cfg.socket.clone();
    std::thread::spawn(move || serve_daemon(cfg));
    flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("flintvmd");
    lab.daemon = Some(socket.clone());
    flint_client::Client::new(socket)
}

fn scoped_daemon_through_the_launcher() {
    let mut lab = Lab::new();
    let main = start_daemon(&mut lab);
    lab.publish(|t| {
        t.replace("HELLO_LOG = \"info\"", "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"")
            .replace(
                "[[files]]",
                "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
            )
    });
    lab.install();
    // A local VM the plugin must never see.
    main.create_vm(&flint_api::CreateVmRequest {
        name: Some("local-only".into()),
        ..Default::default()
    })
    .unwrap();
    let page = lab.page().expect("status page");
    let d = &page["daemon"];
    assert_eq!(
        d["status"], "200",
        "a capability connection from the launcher: {page}"
    );
    assert_eq!(
        d["vms"],
        serde_json::json!([]),
        "the local VM is not in the plugin's namespace: {page}"
    );
    // The plugin's own VM is visible once it exists (adopted explicitly here).
    let st = lab.status();
    let inst = st["installation"].as_str().unwrap().to_string();
    let out = lab.ok(&["plugin", "adopt", "hello-agent", "local-only"]);
    assert!(out.contains("now manages local-only"), "{out}");
    let page = lab.page().unwrap();
    assert_eq!(
        page["daemon"]["vms"],
        serde_json::json!(["local-only"]),
        "{page}"
    );
    // Removal revokes the sessions and reports the VM left behind.
    let out = lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    assert!(
        out.contains("1 VMs it created stay") && out.contains("local-only"),
        "{out}"
    );
    let left = main.get_vm("local-only").unwrap();
    assert_eq!(
        left.labels.get(flint_api::OWNER_LABEL).map(String::as_str),
        Some(inst.as_str())
    );
    let _ = main.shutdown();
}

/// After upgrading from a flintvm whose Keychain items this build may not
/// read: status says so without reading a secret, a service fails at once
/// (never a dialog nobody sees), and one `plugin approve` fixes it all.
fn approval_after_an_upgrade() {
    let lab = Lab::new();
    lab.install();
    let token = lab.token().expect("token in the store");
    // The items now look like an older (ad-hoc signed) build stored them.
    let legacy = lab.keychain().join("legacy");
    std::fs::create_dir_all(&legacy).unwrap();
    for e in std::fs::read_dir(lab.keychain()).unwrap().flatten() {
        if e.path().is_file() {
            std::fs::rename(e.path(), legacy.join(e.file_name())).unwrap();
        }
    }
    let st = lab.status();
    assert_eq!(st["credentials"][0]["state"], "needs-approval", "{st}");
    assert_eq!(st["next"], "flintvm plugin approve hello-agent", "{st}");
    assert!(
        st["problems"][0]
            .as_str()
            .unwrap()
            .starts_with("credential needs approval: hello-token"),
        "{st}"
    );
    let human = lab.ok(&["plugin", "status", "hello-agent"]);
    assert!(human.contains("needs approval"), "{human}");

    // The service reading it refuses at once, with the fix in its log.
    let o = lab.run(&["plugin", "restart", "hello-agent"]);
    assert!(!o.status.success(), "{}", text_of(&o));
    let st = lab.status();
    let web = &st["services"][0]["health"];
    assert_eq!(web["state"], "needs-approval", "{st}");
    assert!(
        web["detail"]
            .as_str()
            .unwrap()
            .contains("run `flintvm plugin approve hello-agent`"),
        "{web}"
    );

    // Declined in the dialog: a clear error, nothing changed.
    let o = lab
        .cmd(&["plugin", "approve", "hello-agent"])
        .env("FLINTVM_PLUGIN_TEST_KEYCHAIN_DENY", "1")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("error[keychain_needs_approval]"),
        "{}",
        text_of(&o)
    );
    assert_eq!(lab.status()["credentials"][0]["state"], "needs-approval");

    // Approved: stored for this build, the waiting service starts again.
    let out = lab.ok(&["plugin", "approve", "hello-agent"]);
    assert!(out.contains("hello-token  approved"), "{out}");
    assert!(out.contains("Restarted hello-agent · web ready"), "{out}");
    assert_eq!(lab.token().as_deref(), Some(token.as_str()), "same secret");
    let st = lab.status();
    assert_eq!(st["credentials"][0]["state"], "stored", "{st}");
    assert!(st["problems"].as_array().unwrap().is_empty(), "{st}");
    assert!(lab.page().is_some(), "the service is back");
    assert!(
        lab.ok(&["plugin", "approve", "hello-agent"])
            .contains("already readable"),
        "idempotent"
    );
    assert!(
        lab.ok(&["plugin", "approve", "--signing"])
            .contains("no signing keys"),
        "no signing keys made in this test"
    );

    // Logging out when another build created the item: macOS lets only the
    // creating build delete it, so it is emptied. The secret is gone and an
    // empty item reads as missing.
    let o = lab
        .cmd(&["plugin", "auth", "hello-agent", "logout"])
        .env("FLINTVM_PLUGIN_TEST_KEYCHAIN_FOREIGN", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text_of(&o));
    assert_eq!(lab.token(), None, "no secret left in the store");
    assert!(
        std::fs::read_dir(lab.keychain())
            .unwrap()
            .flatten()
            .any(|e| e.path().is_file()
                && std::fs::read(e.path()).unwrap() == flintvm_plugin::keychain::TOMBSTONE),
        "a tombstone (no secret) stays"
    );
    assert_eq!(lab.status()["credentials"][0]["state"], "missing");
}

fn keychain_items(lab: &Lab) -> usize {
    std::fs::read_dir(lab.keychain())
        .map(|rd| rd.count())
        .unwrap_or(0)
}

fn failed_apply_rolls_back_without_asking() {
    let lab = Lab::new();
    lab.install();
    // Release 4: grants unchanged, so neither the upgrade nor the rollback asks.
    lab.publish(|t| {
        t.replace("release = 3", "release = 4")
            .replace("HELLO_LOG = \"info\"", "HELLO_LOG = \"debug\"")
    });
    for step in ["upgrade-configure", "upgrade-images"] {
        let o = lab
            .cmd(&["plugin", "upgrade", "hello-agent"])
            .env("FLINTVM_PLUGIN_TEST_FAIL_AT", step)
            .output()
            .unwrap();
        let err = text(&o.stderr);
        assert!(!o.status.success(), "{step}: {err}");
        assert!(err.contains("error[upgrade_failed]"), "{step}: {err}");
        assert!(
            err.contains("rolled back: 0.1.0 is running again"),
            "{step}: {err}"
        );
        let st = lab.status();
        assert_eq!(
            (st["release"].as_u64(), st["state"].as_str()),
            (Some(3), Some("active")),
            "{step}"
        );
        assert_eq!(st["last_failure"]["release"], 4, "{step}: {st}");
        assert_eq!(st["last_failure"]["restored"], true, "{step}");
        assert!(lab.page().is_some(), "{step}: release 3 serves again");
        assert_eq!(lab.live_jobs(), 1, "{step}");
        assert!(
            !lab.root().join("releases/4").exists(),
            "{step}: failed release discarded"
        );
        assert!(!lab.root().join("journal.json").exists(), "{step}");
        let human = lab.ok(&["plugin", "status", "hello-agent"]);
        assert!(
            human.contains("failed") && human.contains("rolled back"),
            "{human}"
        );
    }
    // The publisher fixes it (or the glitch passes): the same release applies.
    let out = lab.ok(&["plugin", "upgrade", "hello-agent"]);
    assert!(out.contains("Upgraded hello-agent"), "{out}");
    let st = lab.status();
    assert_eq!(st["release"], 4);
    assert!(st["last_failure"].is_null(), "{st}");
    assert_eq!(lab.world.device.state().approvals, 1, "no new login");
    // Restart clears a crash loop and waits for readiness.
    let out = lab.ok(&["plugin", "restart", "hello-agent"]);
    assert!(out.contains("Restarted hello-agent · web ready"), "{out}");
    assert!(lab.page().is_some());
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
}

fn offline_removal_revokes_later() {
    let lab = Lab::new();
    lab.install();
    assert_eq!(keychain_items(&lab), 1);
    lab.world.device.state().offline = true;
    let out = lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    assert!(out.contains("remote identity pending"), "{out}");
    assert!(out.contains("1 Keychain item the revoke needs"), "{out}");
    // Everything local is gone except what the revoke needs.
    assert!(!lab.root().exists());
    assert!(
        !lab.launchd()
            .join("org.flintvm.plugin.hello-agent.web.pid")
            .exists(),
        "the service job is gone (only the reconcile agent remains, to retry)"
    );
    assert!(
        !lab.agents()
            .join("org.flintvm.plugin.hello-agent.web.plist")
            .exists()
    );
    assert!(http_get(lab.port, Duration::from_millis(300)).is_none());
    assert_eq!(
        keychain_items(&lab),
        1,
        "the identity is kept for the revoke"
    );
    assert_eq!(
        lab.world.device.state().records.len(),
        1,
        "still enrolled remotely"
    );
    let pending = lab.data().join("plugins/.revoke");
    assert_eq!(std::fs::read_dir(&pending).unwrap().count(), 1);
    // It retries at login and every 15 minutes: the reconcile agent says so.
    let plist =
        std::fs::read_to_string(lab.agents().join("org.flintvm.plugins.reconcile.plist")).unwrap();
    assert!(plist.contains("StartInterval"), "{plist}");
    assert!(lab.ok(&["plugin", "ls"]).contains("remote revoke pending"));
    let doctor = lab.run(&["doctor", "--json"]);
    assert!(
        text(&doctor.stdout).contains("plugin revokes"),
        "{}",
        text(&doctor.stdout)
    );

    // Still offline: still pending, attempts counted.
    let out = lab.ok(&["plugin", "reconcile"]);
    assert!(
        out.contains("remote revoke still pending: hello-agent"),
        "{out}"
    );
    // Back online: the next reconcile (login, timer, or by hand) finishes it.
    lab.world.device.state().offline = false;
    let out = lab.ok(&["plugin", "reconcile"]);
    assert!(
        out.contains("remote revoke completed: hello-agent (revoked)"),
        "{out}"
    );
    {
        let d = lab.world.device.state();
        assert!(d.records.is_empty() && d.revocations == 1);
    }
    assert_eq!(keychain_items(&lab), 0);
    assert!(!lab.data().join("plugins").exists(), "nothing left behind");
    assert!(
        !lab.agents()
            .join("org.flintvm.plugins.reconcile.plist")
            .exists()
    );

    // Abandoning a pending revoke deletes what it kept.
    lab.install();
    lab.world.device.state().offline = true;
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    let out = lab.ok(&["plugin", "rm", "hello-agent"]);
    assert!(out.contains("remote identity pending"), "rm retries: {out}");
    let out = lab.ok(&["plugin", "rm", "hello-agent", "--abandon-revoke"]);
    assert!(out.contains("abandoned"), "{out}");
    assert_eq!(keychain_items(&lab), 0);
    assert!(!lab.data().join("plugins").exists());
}

fn stop_daemon(lab: &Lab) {
    let socket = lab.daemon.clone().unwrap();
    let _ = flint_client::Client::new(&socket).shutdown();
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && flint_client::Client::new(&socket).info().is_ok() {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
}

fn wait_page(lab: &Lab, what: &str, f: impl Fn(&Value) -> bool) -> Value {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(p) = lab.page()
            && f(&p)
        {
            return p;
        }
        assert!(
            Instant::now() < until,
            "timed out waiting for {what}: {:?}",
            lab.page()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn launcher_waits_for_flintvmd_and_survives_restarts() {
    let mut lab = Lab::new();
    start_daemon(&mut lab);
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    let st = lab.status();
    assert_eq!(
        st["services"][0]["health"]["daemon"]["state"], "connected",
        "{st}"
    );
    assert_eq!(st["daemon"]["running"], true);
    assert_eq!(st["daemon"]["sessions"][0]["service"], "web", "{st}");

    // flintvmd restarts: requests fail while it is down, then re-mint.
    stop_daemon(&lab);
    wait_page(&lab, "the daemon to be gone", |p| {
        p["daemon"].get("error").is_some()
    });
    let st = lab.status();
    assert_eq!(st["daemon"]["running"], false);
    assert_eq!(st["next"], "flintvm daemon start", "{st}");
    start_daemon(&mut lab);
    wait_page(&lab, "a session after the restart", |p| {
        p["daemon"]["status"] == "200"
    });

    // A login that starts the job before flintvmd: it waits, then runs.
    stop_daemon(&lab);
    let pid_file = lab.launchd().join("org.flintvm.plugin.hello-agent.web.pid");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe { libc::kill(pid, libc::SIGTERM) };
    std::fs::remove_file(&pid_file).unwrap();
    lab.ok(&["plugin", "reconcile"]);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let st = lab.status();
        if st["services"][0]["health"]["state"] == "waiting" {
            assert_eq!(st["next"], "flintvm daemon start", "{st}");
            break;
        }
        assert!(Instant::now() < until, "never waited: {st}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        lab.page().is_none(),
        "the program isn't started without flintvmd"
    );
    start_daemon(&mut lab);
    wait_page(&lab, "the service after flintvmd came up", |p| {
        p["daemon"]["status"] == "200"
    });
    let st = lab.status();
    assert_eq!(st["services"][0]["health"]["state"], "ready", "{st}");
    assert!(st["problems"].as_array().unwrap().is_empty(), "{st}");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
}

/// Commands that (re)start a VM plugin start a stopped flintvmd first. When
/// they can't, they stop before downloading anything or touching the running
/// release (an upgrade used to take it down and then fail to roll back).
fn vm_plugin_commands_start_flintvmd() {
    let mut lab = Lab::new();
    let release = |n: u32| {
        move |t: &str| {
            t.replace("release = 3", &format!("release = {n}"))
                .replace(
                    "HELLO_LOG = \"info\"",
                    "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
                )
                .replace(
                    "[[files]]",
                    "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
                )
        }
    };
    let connected = |p: &Value| p["daemon"]["status"] == "200";
    // The store's own socket: the only one the CLI may start a daemon on.
    let socket = lab.data().join("flintvmd.sock");
    lab.daemon = Some(socket.clone());
    let missing = lab.home.path().join("no-flintvmd");
    std::fs::write(&missing, "#!/bin/sh\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&missing, std::fs::Permissions::from_mode(0o755)).unwrap();
    let me = std::env::current_exe().unwrap();
    let with = |daemon: &Path, args: &[&str]| -> (bool, String) {
        let o = lab.cmd(args).env("FLINTVMD", daemon).output().unwrap();
        (o.status.success(), text(&o.stdout) + &text(&o.stderr))
    };

    // Install starts it.
    lab.publish(release(3));
    let (_, plan) = with(
        &me,
        &[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &lab.key(),
            "--plan",
            "--json",
        ],
    );
    let digest = serde_json::from_str::<Value>(&plan).unwrap()["digest"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!socket.exists(), "--plan starts nothing");
    let (ok, out) = with(
        &me,
        &[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &lab.key(),
            "--accept-plan-digest",
            &digest,
        ],
    );
    assert!(
        ok && out.contains("flintvmd was not running; started it"),
        "{out}"
    );
    wait_page(&lab, "the installed release", connected);

    // flintvmd can't start: nothing changes, and the old release still runs.
    stop_daemon(&lab);
    lab.publish(release(4));
    let pid = lab.page().unwrap()["pid"].clone();
    for args in [
        &["plugin", "upgrade", "hello-agent"][..],
        &["plugin", "set", "hello-agent", "greeting=howdy"],
        &["plugin", "restart", "hello-agent"],
    ] {
        let (ok, out) = with(&missing, args);
        assert!(
            !ok && out.contains("error[daemon_unavailable]"),
            "{args:?}: {out}"
        );
        assert!(!out.contains("Stopping"), "{args:?}: {out}");
        let st = lab.status();
        assert_eq!(
            (st["release"].as_u64(), st["state"].as_str()),
            (Some(3), Some("active")),
            "{args:?}: {st}"
        );
        assert_eq!(lab.page().unwrap()["pid"], pid, "{args:?}: still running");
        assert!(!lab.root().join("releases/4").exists(), "nothing staged");
    }

    // It can: the upgrade goes through.
    let (ok, out) = with(&me, &["plugin", "upgrade", "hello-agent"]);
    assert!(
        ok && out.contains("flintvmd was not running; started it"),
        "{out}"
    );
    wait_page(&lab, "the upgraded release", connected);
    assert_eq!(lab.status()["release"], 4);
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
}

/// `plugin set` and `plugin upgrade --set`: values are checked against the
/// manifest's bounds, added grants need consent (digest), affected services
/// restart, the receipt records the values, failures restore the old ones,
/// and upgrades keep them.
fn settings_change_with_plugin_set() {
    let mut lab = Lab::new();
    start_daemon(&mut lab);
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[config.greeting]",
            "[config.boxes]\ntype = \"integer\"\nmin = 1\nmax = 4\ndefault = 1\n\n[config.greeting]",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = \"${config.boxes}\"\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    let page = wait_page(&lab, "the page", |p| p["daemon"]["status"] == "200");
    assert_eq!(page["greeting"], "hello");
    let pid = page["pid"].clone();

    let cfg: Value =
        serde_json::from_str(&lab.ok(&["plugin", "config", "hello-agent", "--json"])).unwrap();
    let greeting = cfg
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["key"] == "greeting")
        .unwrap();
    assert_eq!(greeting["value"], "hello", "{cfg}");
    assert_eq!(greeting["source"], "default", "{cfg}");
    assert_eq!(greeting["allowed"], "hello | howdy", "{cfg}");
    let boxes = cfg
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["key"] == "boxes")
        .unwrap();
    assert_eq!(boxes["allowed"], "1-4", "{cfg}");
    assert!(
        lab.ok(&["plugin", "status", "hello-agent"])
            .contains("allowed: 1-4")
    );

    // Out of bounds, unknown, malformed: refused, nothing changes.
    lab.fails(
        &["plugin", "set", "hello-agent", "greeting=hi"],
        "setting_invalid",
    );
    lab.fails(
        &["plugin", "set", "hello-agent", "boxes=9"],
        "setting_invalid",
    );
    lab.fails(
        &["plugin", "set", "hello-agent", "nope=1"],
        "setting_invalid",
    );
    lab.fails(
        &["plugin", "set", "hello-agent", "boxes"],
        "setting_invalid",
    );
    assert_eq!(lab.page().unwrap()["pid"], pid, "nothing restarted");

    // No new grants: applied without asking; the service restarts.
    let out = lab.ok(&["plugin", "set", "hello-agent", "greeting=howdy"]);
    assert!(
        out.contains("restarted web") && out.contains("greeting hello → howdy"),
        "{out}"
    );
    let page = wait_page(&lab, "the new greeting", |p| p["greeting"] == "howdy");
    assert_ne!(page["pid"], pid);
    let st = lab.status();
    assert_eq!(
        st["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["key"] == "greeting")
            .unwrap()["source"],
        "set",
        "{st}"
    );
    let rc: Value = serde_json::from_str(
        &std::fs::read_to_string(lab.data().join("plugins/hello-agent/receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rc["values"]["greeting"], "howdy", "{rc}");
    assert!(
        lab.ok(&["plugin", "set", "hello-agent", "greeting=howdy"])
            .contains("already has")
    );

    // More VMs is a new grant: consent by digest.
    let plan: Value = serde_json::from_str(&lab.ok(&[
        "plugin",
        "set",
        "hello-agent",
        "boxes=3",
        "--plan",
        "--json",
    ]))
    .unwrap();
    assert_eq!(plan["outcome"], "planned");
    assert_eq!(
        plan["new_grants"],
        serde_json::json!(["up to 3 VMs (was 1)"]),
        "{plan}"
    );
    assert_eq!(plan["restart"], serde_json::json!(["web"]), "{plan}");
    let digest = plan["digest"].as_str().unwrap().to_string();
    lab.fails(
        &["plugin", "set", "hello-agent", "boxes=3"],
        "consent_required",
    );
    lab.fails(
        &[
            "plugin",
            "set",
            "hello-agent",
            "boxes=3",
            "--accept-plan-digest",
            "sha256:0",
        ],
        "digest_mismatch",
    );
    lab.ok(&[
        "plugin",
        "set",
        "hello-agent",
        "boxes=3",
        "--accept-plan-digest",
        &digest,
    ]);
    let st = lab.status();
    assert!(
        st["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == "up to 3 VMs"),
        "{st}"
    );
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    // Fewer: no consent needed.
    lab.ok(&["plugin", "set", "hello-agent", "boxes=2"]);

    // A failure restores the previous values and the running service.
    let o = lab
        .cmd(&["plugin", "set", "hello-agent", "greeting=hello"])
        .env("FLINTVM_PLUGIN_TEST_FAIL_AT", "set-apply")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("error[set_failed]"),
        "{}",
        text(&o.stderr)
    );
    wait_page(&lab, "the old greeting", |p| p["greeting"] == "howdy");
    assert_eq!(lab.status()["state"], "active");

    // install --set on the installed release points at `plugin set`.
    let key = lab.key();
    let err = lab.fails(
        &[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--set",
            "greeting=hello",
        ],
        "setting_invalid",
    );
    assert!(
        err.contains("flintvm plugin set hello-agent greeting=hello"),
        "{err}"
    );

    // upgrade --set with nothing newer applies to the installed release.
    let out = lab.ok(&[
        "plugin",
        "upgrade",
        "hello-agent",
        "--set",
        "greeting=hello",
    ]);
    assert!(out.contains("Upgraded"), "{out}");
    wait_page(&lab, "greeting via upgrade --set", |p| {
        p["greeting"] == "hello"
    });

    // A newer release keeps the values; --set changes them in the same step.
    lab.publish(|t| {
        t.replace("release = 3", "release = 4")
            .replace(
                "HELLO_LOG = \"info\"",
                "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
            )
            .replace(
                "[config.greeting]",
                "[config.boxes]\ntype = \"integer\"\nmin = 1\nmax = 4\ndefault = 1\n\n[config.greeting]",
            )
            .replace(
                "[[files]]",
                "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = \"${config.boxes}\"\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
            )
    });
    lab.ok(&[
        "plugin",
        "upgrade",
        "hello-agent",
        "--set",
        "greeting=howdy",
    ]);
    wait_page(&lab, "release 4 with howdy", |p| p["greeting"] == "howdy");
    let st = lab.status();
    assert_eq!(st["release"], 4, "{st}");
    assert!(
        st["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == "up to 2 VMs"),
        "kept boxes=2: {st}"
    );
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
}

/// An upgrade replaces flintvm under a running launcher: it notices (new
/// inode), stops its program and exits to be started again from the new
/// binary. Status shows each launcher's version and whether a real request
/// through flintvmd worked, not just that a connection was handed out.
fn upgrades_restart_running_launchers() {
    let mut lab = Lab::new();
    start_daemon(&mut lab);
    // The launcher runs from a copy of flintvm we can replace.
    let bin = lab.home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let copy = bin.join("flintvm");
    std::fs::copy(env!("CARGO_BIN_EXE_flintvm"), &copy).unwrap();
    // SAFETY: the harness runs tests one at a time.
    unsafe { std::env::set_var("FLINTVM_PLUGIN_TEST_FLINTVM", &copy) };
    unsafe { std::env::set_var("FLINTVM_PLUGIN_TEST_WATCH_MS", "300") };
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    let ours = env!("CARGO_PKG_VERSION");
    let until = Instant::now() + Duration::from_secs(10);
    let st = loop {
        let st = lab.status();
        if st["services"][0]["health"]["daemon"]["verified_ms"].is_u64() {
            break st;
        }
        assert!(Instant::now() < until, "never verified: {st}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let h = &st["services"][0]["health"];
    assert_eq!(h["launcher_version"], ours, "{st}");
    assert_eq!(h["daemon"]["state"], "connected", "{st}");
    assert_eq!(h["daemon"]["daemon_version"], ours, "{st}");
    assert_eq!(st["daemon"]["version"], ours, "{st}");
    assert!(st["problems"].as_array().unwrap().is_empty(), "{st}");
    let human = lab.ok(&["plugin", "status", "hello-agent"]);
    assert!(
        human.contains("flintvmd works (a request answered")
            && human.contains(&format!("launcher {ours}")),
        "{human}"
    );
    assert!(
        lab.ok(&["plugin", "restart", "--stale"])
            .contains("up to date"),
        "nothing is stale yet"
    );

    // The upgrade: a new file at the launcher's path.
    let next = bin.join("flintvm.new");
    std::fs::copy(env!("CARGO_BIN_EXE_flintvm"), &next).unwrap();
    std::fs::rename(&next, &copy).unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    let st = loop {
        let st = lab.status();
        if st["services"][0]["health"]["state"] == "restarting" {
            break st;
        }
        assert!(Instant::now() < until, "the launcher kept running: {st}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        st["services"][0]["health"]["detail"]
            .as_str()
            .unwrap()
            .contains("flintvm was upgraded"),
        "{st}"
    );
    assert!(lab.page().is_none(), "the program stopped with it");
    // launchd starts it again (KeepAlive, non-zero exit); the fake one
    // doesn't, so kick it the way `launchctl kickstart` would.
    lab.ok(&["plugin", "restart", "hello-agent"]);
    wait_page(&lab, "the service on the new binary", |p| {
        p["daemon"]["status"] == "200"
    });
    unsafe { std::env::remove_var("FLINTVM_PLUGIN_TEST_WATCH_MS") };
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    unsafe { std::env::remove_var("FLINTVM_PLUGIN_TEST_FLINTVM") };
    stop_daemon(&lab);
}

/// The daemon for a stress test: FLINTVM_PLUGIN_TEST_HAMMER_DAEMON=flintvmd
/// runs a real one (fake VMM) with a log file, whose lines about connections
/// it closed without an answer are printed at the end; else the in-process
/// one.
fn stress_daemon(lab: &mut Lab) -> (Option<std::process::Child>, PathBuf) {
    let ddir = lab.home.path().join("d");
    let log_path = lab.home.path().join("flintvmd.log");
    let Ok(bin) = std::env::var("FLINTVM_PLUGIN_TEST_HAMMER_DAEMON") else {
        start_daemon(lab);
        return (None, log_path);
    };
    std::fs::create_dir_all(&ddir).unwrap();
    let socket = ddir.join("flintvmd.sock");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = Command::new(bin)
        .args(["serve", "--socket"])
        .arg(&socket)
        .env("FLINTVM_DATA_DIR", &ddir)
        .env("FLINTVM_FAKE_VMM", "1")
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .ok();
    flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("flintvmd");
    lab.daemon = Some(socket);
    (child, log_path)
}

/// After `stop_daemon`: wait for an external daemon and print its log lines
/// about connections closed without an answer.
fn end_stress_daemon(external: Option<std::process::Child>, log_path: &Path) {
    let Some(mut c) = external else { return };
    let _ = c.wait();
    let log = std::fs::read_to_string(log_path).unwrap_or_default();
    for l in log.lines().filter(|l| {
        l.contains("restricted connection")
            || l.contains("plugin connection")
            || l.contains("panic")
    }) {
        println!("  flintvmd: {l}");
    }
}

/// A zstd-compressed `kind = "file"` artifact (a Linux tool a service
/// would copy into guests), used through `${artifact.ID}`: the plan shows
/// both sizes; an interrupted download resumes where it stopped; the file is
/// installed decompressed, verified and with its declared mode; an upgrade
/// whose release carries the same file takes it from the installed release
/// instead of downloading it again.
fn compressed_file_artifacts_resume_and_are_reused() {
    // The manifest needs flintvm 0.3.8 or newer (the floor, not this tree's // set-version: keep
    // version, which a release in preparation may not have reached).
    // SAFETY: the harness runs tests one at a time.
    unsafe {
        std::env::set_var(
            "FLINTVM_PLUGIN_TEST_VERSION",
            flintvm_plugin::manifest::ARTIFACT_FEATURES_SINCE,
        )
    };
    let lab = Lab::new();
    // 400 KB of incompressible bytes, then 40 MiB of zeros (sparse once
    // installed; APFS keeps only holes of ~16 MiB or more).
    let mut tool: Vec<u8> = (0..400_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    tool.extend(std::iter::repeat_n(0u8, 40 << 20));
    let zst = zstd::encode_all(&tool[..], 3).unwrap();
    let sha = |b: &[u8]| flintvm_plugin::trust::sha256_hex(b);
    let rel = "hello-agent/artifacts/guest-tool.zst";
    lab.world.replace_artifact(rel, &zst);
    let block = format!(
        "[[artifacts]]\nid = \"guest-tool\"\nkind = \"file\"\ntarget = \"aarch64-unknown-linux-musl\"\n\
         url = \"https://hello.example/{rel}\"\ncompression = \"zstd\"\nsha256 = \"{}\"\nsize = {}\n\
         download_sha256 = \"{}\"\ndownload_size = {}\nmode = \"0444\"\n\n[config.title]",
        sha(&tool),
        tool.len(),
        sha(&zst),
        zst.len()
    );
    let manifest = |release: u32| {
        let block = block.clone();
        move |t: &str| {
            t.replace("release = 3", &format!("release = {release}"))
                .lines()
                .map(|l| {
                    if l.starts_with("min_flintvm = ") {
                        format!(
                            "min_flintvm = \"{}\"",
                            flintvm_plugin::manifest::ARTIFACT_FEATURES_SINCE
                        )
                    } else {
                        l.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                .replace("[config.title]", &block)
                .replace(
                    "HELLO_LOG = \"info\"",
                    "HELLO_LOG = \"info\", HELLO_TOOL = \"${artifact.guest-tool}\"",
                )
        }
    };
    lab.publish(manifest(3));

    // The plan: both sizes, the file's kind, size, hash and mode.
    let key = lab.key();
    let plan = lab.ok(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &key,
        "--plan",
    ]);
    assert!(
        plan.contains(&format!(
            "guest-tool           file, {} bytes, sha256 {}, mode 0444; downloads",
            tool.len(),
            sha(&tool)
        )) && plan.contains(&format!("zstd ({} bytes, sha256 {})", zst.len(), sha(&zst))),
        "{plan}"
    );
    assert!(plan.contains("2 of 2 artifacts verified"), "{plan}");

    // The first download is cut halfway; the retry resumes it.
    let digest = lab.digest(&[]);
    lab.world.server.reply(
        &format!("/{rel}"),
        flintvm_plugin::fixtures::Reply::Cut(zst.clone(), zst.len() / 2),
    );
    let install = |lab: &Lab| {
        lab.run(&[
            "plugin",
            "install",
            HELLO_URL,
            "--publisher-key",
            &key,
            "--accept-plan-digest",
            &digest,
        ])
    };
    let o = install(&lab);
    assert!(!o.status.success(), "the cut download fails the install");
    lab.world.server.put(&format!("/{rel}"), zst.clone());
    let o = install(&lab);
    let out = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{out}");
    assert!(out.contains("resumed download"), "{out}");
    let hits = lab.world.server.hits();
    assert!(
        hits.iter()
            .any(|h| h.starts_with(&format!("/{rel} (from byte "))),
        "a range request: {hits:?}"
    );

    // Installed decompressed, verified, read-only, sparse; the service got
    // its path through ${artifact.guest-tool}.
    let page = wait_page(&lab, "the tool", |p| p["tool"]["sha256"].is_string());
    assert_eq!(page["tool"]["sha256"], sha(&tool), "{page}");
    assert_eq!(page["tool"]["mode"], "0444", "{page}");
    let path = PathBuf::from(page["tool"]["path"].as_str().unwrap());
    assert!(
        path.ends_with("hello-agent/releases/3/guest-tool"),
        "{page}"
    );
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(meta.len(), tool.len() as u64);
    assert!(
        meta.blocks() * 512 < 8 << 20,
        "zeros are holes: {} blocks for {} bytes",
        meta.blocks(),
        meta.len()
    );
    assert!(
        !lab.data().join("plugins/.downloads").exists(),
        "the download cache is emptied (and removed) after the install"
    );

    // Release 4 carries the same file: taken from release 3.
    let before = lab.world.server.hits().len();
    lab.publish(manifest(4));
    let o = lab.run(&["plugin", "upgrade", "hello-agent"]);
    let up = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(o.status.success(), "{up}");
    assert!(up.contains("from release 3, nothing downloaded"), "{up}");
    let fetched: Vec<String> = lab.world.server.hits()[before..]
        .iter()
        .filter(|h| h.contains("guest-tool"))
        .cloned()
        .collect();
    assert!(fetched.is_empty(), "not downloaded again: {fetched:?}");
    let page = wait_page(&lab, "release 4", |p| {
        p["tool"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("releases/4/guest-tool"))
    });
    assert_eq!(page["tool"]["sha256"], sha(&tool));
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    unsafe { std::env::remove_var("FLINTVM_PLUGIN_TEST_VERSION") };
}

/// `full` egress is a grant users consent to: an upgrade that adds it lists
/// "boxes it creates can reach the whole internet" and needs consent (or
/// the digest); the plan shows it prominently; the launcher's session
/// carries it and flintvmd accepts it.
fn full_egress_needs_consent() {
    // SAFETY: the harness runs tests one at a time.
    unsafe {
        std::env::set_var(
            "FLINTVM_PLUGIN_TEST_VERSION",
            flintvm_plugin::manifest::FULL_EGRESS_SINCE,
        )
    };
    let mut lab = Lab::new();
    start_daemon(&mut lab);
    let manifest = |release: u32, egress: &'static str| {
        move |t: &str| {
            t.lines()
                .map(|l| {
                    if l.starts_with("min_flintvm = ") {
                        format!(
                            "min_flintvm = \"{}\"",
                            flintvm_plugin::manifest::FULL_EGRESS_SINCE
                        )
                    } else {
                        l.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                .replace("release = 3", &format!("release = {release}"))
                .replace(
                    "HELLO_LOG = \"info\"",
                    "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
                )
                .replace(
                    "[[files]]",
                    &format!("[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\negress = {egress}\n\n[[files]]"),
                )
        }
    };
    lab.publish(manifest(3, "[\"dev\"]"));
    lab.install();
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });

    lab.publish(manifest(4, "[\"dev\", \"full\"]"));
    lab.fails(&["plugin", "upgrade", "hello-agent"], "consent_required");
    let plan: Value =
        serde_json::from_str(&lab.ok(&["plugin", "upgrade", "hello-agent", "--plan", "--json"]))
            .unwrap();
    assert_eq!(
        plan["new_grants"],
        serde_json::json!([flintvm_plugin::plan::FULL_EGRESS_GRANT]),
        "{plan}"
    );
    let key = lab.key();
    let full = lab.ok(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &key,
        "--plan",
    ]);
    assert!(
        full.contains("Internet") && full.contains("can reach the whole internet"),
        "{full}"
    );
    lab.fails(
        &[
            "plugin",
            "upgrade",
            "hello-agent",
            "--accept-plan-digest",
            "sha256:0",
        ],
        "digest_mismatch",
    );
    let digest = plan["digest"].as_str().unwrap().to_string();
    lab.ok(&[
        "plugin",
        "upgrade",
        "hello-agent",
        "--accept-plan-digest",
        &digest,
    ]);
    let st = lab.status();
    assert!(
        st["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == flintvm_plugin::plan::FULL_EGRESS_GRANT),
        "{st}"
    );
    // The launcher's new session carries the grant; flintvmd accepts it.
    wait_page(&lab, "a daemon connection under the grant", |p| {
        p["daemon"]["status"] == "200"
    });
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
    unsafe { std::env::remove_var("FLINTVM_PLUGIN_TEST_VERSION") };
}

/// Brokered connections used the way vmd-flint uses them: several threads
/// share the plugin channel, each taking a fresh connection per request and
/// closing it after the answer. On macOS, closing the launcher's copy right
/// after passing it lost about a quarter of them to the kernel's in-flight
/// descriptor GC (EOF before any answer); see fdpass::Held. 3 s by default;
/// FLINTVM_PLUGIN_TEST_CHURN="SECS,THREADS[,PACE_MS]" for a long run, and
/// FLINTVM_PLUGIN_TEST_CLOSE_PASSED=1 to see the old behavior.
fn brokered_connections_survive_churn() {
    let spec = std::env::var("FLINTVM_PLUGIN_TEST_CHURN").unwrap_or_else(|_| "3,4,0".into());
    let mut it = spec
        .split(',')
        .map(|x| x.trim().parse::<u64>().unwrap_or(0));
    let (secs, threads, pace) = (
        it.next().unwrap_or(3).max(1),
        it.next().unwrap_or(4).max(1),
        it.next().unwrap_or(0),
    );
    let old = std::env::var("FLINTVM_PLUGIN_TEST_CLOSE_PASSED").is_ok_and(|v| v == "1");
    let mut lab = Lab::new();
    let (external, log_path) = stress_daemon(&mut lab);
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    let mut s = TcpStream::connect(("127.0.0.1", lab.port)).unwrap();
    let _ = s.set_read_timeout(Some(Duration::from_secs(secs + 120)));
    s.write_all(
        format!(
            "GET /churn?secs={secs}&threads={threads}&pace_ms={pace} HTTP/1.1\r\nHost: x\r\n\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    let counts: Value = buf
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    let total: u64 = counts
        .as_object()
        .map(|m| m.values().filter_map(Value::as_u64).sum())
        .unwrap_or(0);
    println!(
        "  {secs}s × {threads} threads{}: {total} requests, {counts}",
        if old {
            " (old: launcher closes at once)"
        } else {
            ""
        }
    );
    assert!(total > 0, "no requests: {buf:?}");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
    end_stress_daemon(external, &log_path);
    if !old {
        assert_eq!(
            counts["ok"].as_u64(),
            Some(total),
            "every request answered: {counts}"
        );
    }
}

/// Opt-in (FLINTVM_PLUGIN_TEST_HAMMER="ROUNDS,N"): the fixture, like
/// vmd-flint, takes N brokered connections one after another and sends N
/// requests on them at once, ROUNDS times. FLINTVM_PLUGIN_TEST_HAMMER_CPU=K
/// burns K threads during each round (brief, controlled load);
/// FLINTVM_PLUGIN_TEST_HAMMER_DAEMON=flintvmd runs a real daemon (fake VMM)
/// whose log is printed: every connection it closes without an answer says
/// why. FLINTVM_PLUGIN_TEST_HAMMER_DELAY_MS with a short
/// FLINTVM_PLUGIN_TEST_SESSION_TTL reproduces a starved plugin whose
/// session expires between getting connections and using them.
fn hammer_brokered_connections() {
    let Some((rounds, n)) = std::env::var("FLINTVM_PLUGIN_TEST_HAMMER")
        .ok()
        .and_then(|v| {
            let (r, n) = v.split_once(',')?;
            Some((r.parse::<usize>().ok()?, n.parse::<usize>().ok()?))
        })
    else {
        println!("  skipped (set FLINTVM_PLUGIN_TEST_HAMMER=ROUNDS,N)");
        return;
    };
    let burn: usize = std::env::var("FLINTVM_PLUGIN_TEST_HAMMER_CPU")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut lab = Lab::new();
    let (external, log_path) = stress_daemon(&mut lab);
    // FLINTVM_PLUGIN_TEST_HAMMER_DELAY_MS: the fixture holds its connections
    // that long before using them (a plugin starved for CPU).
    let delay = std::env::var("FLINTVM_PLUGIN_TEST_HAMMER_DELAY_MS").unwrap_or_default();
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            &format!(
                "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\", HELLO_HAMMER_DELAY_MS = \"{delay}\""
            ),
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    let mut totals: std::collections::BTreeMap<String, u64> = Default::default();
    for round in 0..rounds {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let burners: Vec<_> = (0..burn)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut x = 0u64;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    x
                })
            })
            .collect();
        let t0 = Instant::now();
        let mut s = TcpStream::connect(("127.0.0.1", lab.port)).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
        // One write: the fixture reads the request with a single read.
        s.write_all(format!("GET /hammer?n={n} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for b in burners {
            let _ = b.join();
        }
        let counts: Value = buf
            .split_once("\r\n\r\n")
            .and_then(|(_, b)| serde_json::from_str(b).ok())
            .unwrap_or(Value::Null);
        println!(
            "  round {round}: {counts} in {} ms",
            t0.elapsed().as_millis()
        );
        if let Some(m) = counts.as_object() {
            for (k, v) in m {
                *totals.entry(k.clone()).or_default() += v.as_u64().unwrap_or(0);
            }
        }
    }
    println!("  totals: {totals:?}");
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
    end_stress_daemon(external, &log_path);
}

/// Opt-in soak (FLINTVM_PLUGIN_TEST_SOAK_SECS): a launcher (this build, or
/// FLINTVM_PLUGIN_TEST_FLINTVM's) across a flintvmd restart, then a brokered
/// daemon request every 2 s for that long, across session renewals. Prints
/// every failure with its time since the restart.
///
/// With FLINTVM_PLUGIN_TEST_SOAK_OLD_DAEMON (an older flintvmd) and
/// FLINTVM_PLUGIN_TEST_SOAK_NEW_CLI (a newer flintvm, its flintvmd beside
/// it) the daemons are real processes (fake VMM) and the restart is that
/// CLI's `flintvm daemon restart`, as on an upgraded Mac.
fn soak_launcher_across_a_daemon_restart() {
    let Some(secs) = std::env::var("FLINTVM_PLUGIN_TEST_SOAK_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    else {
        println!("  skipped (set FLINTVM_PLUGIN_TEST_SOAK_SECS)");
        return;
    };
    let mut lab = Lab::new();
    let external = std::env::var("FLINTVM_PLUGIN_TEST_SOAK_OLD_DAEMON")
        .ok()
        .zip(std::env::var("FLINTVM_PLUGIN_TEST_SOAK_NEW_CLI").ok());
    let ddir = lab.home.path().join("d");
    let socket = ddir.join("flintvmd.sock");
    let mut old_daemon = None;
    match &external {
        Some((old, _)) => {
            std::fs::create_dir_all(&ddir).unwrap();
            let log = std::fs::File::create(lab.home.path().join("old-daemon.log")).unwrap();
            old_daemon = Command::new(old)
                .args(["serve", "--socket"])
                .arg(&socket)
                .env("FLINTVM_DATA_DIR", &ddir)
                .env("FLINTVM_FAKE_VMM", "1")
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .ok();
            flint_client::wait_for_daemon(&socket, Duration::from_secs(10)).expect("old flintvmd");
            lab.daemon = Some(socket.clone());
        }
        None => {
            start_daemon(&mut lab);
        }
    }
    lab.publish(|t| {
        t.replace(
            &format!("min_flintvm = \"{}\"", env!("CARGO_PKG_VERSION")),
            "min_flintvm = \"0.3.0\"",
        )
        .replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 1\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 512\n\n[[files]]",
        )
    });
    lab.install();
    let launcher = lab.ok(&["--version"]);
    wait_page(&lab, "a daemon connection", |p| {
        p["daemon"]["status"] == "200"
    });
    match &external {
        Some((_, cli)) => {
            let before = flint_client::Client::new(&socket).info().unwrap().version;
            let o = Command::new(cli)
                .args(["daemon", "restart"])
                .env("FLINTVM_DATA_DIR", &ddir)
                .env("FLINTVM_SOCKET", &socket)
                .env("FLINTVM_FAKE_VMM", "1")
                .env(
                    "FLINTVMD",
                    std::path::Path::new(cli).with_file_name("flintvmd"),
                )
                .output()
                .unwrap();
            let after = flint_client::Client::new(&socket).info().map(|i| i.version);
            // `daemon restart` stopped it: reap it.
            if let Some(mut c) = old_daemon.take() {
                let _ = c.wait();
            }
            println!(
                "  daemon restart: {} -> {:?} ({} {})",
                before,
                after,
                text(&o.stdout).trim(),
                text(&o.stderr).trim()
            );
        }
        None => {
            stop_daemon(&lab);
            start_daemon(&mut lab);
        }
    }
    let t0 = Instant::now();
    let (mut ok, mut failed) = (0u64, 0u64);
    while t0.elapsed() < Duration::from_secs(secs) {
        match lab.page() {
            Some(p) if p["daemon"]["status"] == "200" => ok += 1,
            other => {
                failed += 1;
                println!(
                    "  t+{:>5}s failure: {}",
                    t0.elapsed().as_secs(),
                    other
                        .map(|p| p["daemon"].to_string())
                        .unwrap_or("no page".into())
                );
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let st = lab.status();
    println!(
        "  launcher {}: {ok} ok, {failed} failed over {secs}s after a daemon restart; sessions {}",
        launcher.trim(),
        st["daemon"]["sessions"]
    );
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
}

#[path = "../../flintd/tests/support/v01.rs"]
mod v01;

/// `hatchway hosts migrate` calls this: boxes from a `hosts connect` host's
/// private flintd store (0.1 layout) move into the plugin's namespace.
fn adopt_from_another_store() {
    let mut lab = Lab::new();
    let main = start_daemon(&mut lab);
    lab.publish(|t| {
        t.replace(
            "HELLO_LOG = \"info\"",
            "HELLO_LOG = \"info\", HELLO_DAEMON = \"1\"",
        )
        .replace(
            "[[files]]",
            "[flintvmd]\nservice = \"web\"\nscope = \"owned\"\noperations = [\"health\", \"vm.list\"]\nmax_vms = 2\nmax_cpus_per_vm = 1\nmax_total_mem_mib = 1024\n\n[[files]]",
        )
    });
    lab.install();
    let src = lab.home.path().join("hosts-connect-store");
    std::fs::create_dir_all(&src).unwrap();
    let f = |n: &str, b: &[u8]| {
        let p = lab.home.path().join(n);
        std::fs::write(&p, b).unwrap();
        p
    };
    let store = v01::build(
        &src,
        &f("disk", b"box disk"),
        &f("kernel", b"kernel-0.1"),
        &f("image", b"image"),
        "hb-box",
    );
    let out = lab.ok(&[
        "plugin",
        "adopt",
        "hello-agent",
        "hb-box",
        "--from-data-dir",
        &src.display().to_string(),
    ]);
    assert!(
        out.contains("imported hb-box into hello-agent (1 snapshot)"),
        "{out}"
    );
    assert!(out.contains("marked moved"), "{out}");
    let vm = main.get_vm("hb-box").unwrap();
    let inst = lab.status()["installation"].as_str().unwrap().to_string();
    assert_eq!(vm.labels.get(flint_api::OWNER_LABEL), Some(&inst));
    let page = wait_page(&lab, "the imported box in the plugin's namespace", |p| {
        p["daemon"]["vms"] == serde_json::json!(["hb-box"])
    });
    assert_eq!(page["daemon"]["status"], "200");
    // Again: refused, the source says it moved.
    let err = lab.fails(
        &[
            "plugin",
            "adopt",
            "hello-agent",
            "hb-box",
            "--from-data-dir",
            &src.display().to_string(),
        ],
        "daemon_failed",
    );
    assert!(err.contains("already moved"), "{err}");
    assert!(
        src.join("vms")
            .join(&store.vm_id)
            .join("disk.img")
            .is_file(),
        "source files kept"
    );
    lab.ok(&["plugin", "rm", "hello-agent", "--purge", "--yes"]);
    stop_daemon(&lab);
}

/// M5 publishing: `plugin sign` creates the publisher key on first use (test
/// Keychain store), refreshes the manifest's key, signs and verifies;
/// `index add` does the same for the index; installs verify both.
fn publishing_with_sign_and_index_add() {
    let lab = Lab::new();
    let dir = lab.home.path().join("publisher");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("plugin.toml");
    // The published manifest, as a publisher would have it before signing:
    // an old key line that `sign` must replace.
    let original = lab.world.read(MANIFEST);
    std::fs::write(&manifest, &original).unwrap();
    let m = manifest.display().to_string();

    let o = lab.run(&["plugin", "sign", &m]);
    assert!(o.status.success(), "{}", text_of(&o));
    let err = text(&o.stderr);
    assert!(
        err.contains("Created a signing key for example.hello in your Keychain. Public key: RW")
            && err.contains("(also written into the manifest)"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1, "one line: {err}");
    let out = text(&o.stdout);
    assert!(
        out.contains("Signed hello-agent") && out.contains("verified"),
        "{out}"
    );
    let signed = std::fs::read_to_string(&manifest).unwrap();
    let key = lab.ok(&[
        "plugin",
        "sign",
        "--print-public-key",
        "--publisher",
        "example.hello",
    ]);
    let pubkey = key.lines().nth(1).unwrap().trim().to_string();
    assert!(
        signed.contains(&format!("minisign_key = \"{pubkey}\"  # key ID ")),
        "{signed}"
    );
    assert_eq!(
        signed.lines().count(),
        original.lines().count(),
        "only the key line changed"
    );
    // Reuse: silent, same key, same bytes.
    let o = lab.run(&["plugin", "sign", &m]);
    assert!(
        o.status.success() && text(&o.stderr).is_empty(),
        "{}",
        text_of(&o)
    );
    assert_eq!(std::fs::read_to_string(&manifest).unwrap(), signed);

    // Serve it and install by URL against the auto-filled key.
    let sig = std::fs::read(dir.join("plugin.toml.minisig")).unwrap();
    lab.world
        .server
        .put("/pub/plugin.toml", signed.clone().into_bytes());
    lab.world.server.put("/pub/plugin.toml.minisig", sig);
    let url = "https://hello.example/pub/plugin.toml";
    let plan = lab.ok(&[
        "plugin",
        "install",
        url,
        "--publisher-key",
        &pubkey,
        "--plan",
    ]);
    assert!(plan.contains("Dry run"), "{plan}");

    // The index: created key on first use, entry from the verified manifest.
    let index = dir.join("index.toml");
    let ix = index.display().to_string();
    let o = lab.run(&["plugin", "index", "add", "hello-agent", url, "--index", &ix]);
    assert!(o.status.success(), "{}", text_of(&o));
    let err = text(&o.stderr);
    assert!(
        err.contains("Created a signing key for the plugin index in your Keychain")
            && !err.contains("manifest"),
        "{err}"
    );
    assert!(
        text(&o.stdout).contains("Added hello-agent"),
        "{}",
        text_of(&o)
    );
    let ixkey = lab.ok(&["plugin", "index", "key"]);
    let ixkey = ixkey.lines().nth(1).unwrap().trim().to_string();
    assert_ne!(ixkey, pubkey, "the index has its own key");
    let shown = lab.ok(&["plugin", "index", "show", &ix]);
    assert!(
        shown.contains("index version 1")
            && shown.contains("signature valid")
            && shown.contains("hello-agent"),
        "{shown}"
    );
    // Update: version bumps; install by short name through the signed index.
    lab.ok(&["plugin", "index", "add", "hello-agent", url, "--index", &ix]);
    assert!(
        lab.ok(&["plugin", "index", "show", &ix])
            .contains("index version 2")
    );
    let plan = lab
        .cmd(&["plugin", "install", "hello-agent", "--plan"])
        .env("FLINTVM_PLUGIN_INDEX", &index)
        .env("FLINTVM_PLUGIN_INDEX_KEY", &ixkey)
        .output()
        .unwrap();
    assert!(plan.status.success(), "{}", text_of(&plan));
    // The index refuses a manifest signed by a different key for that name.
    lab.world
        .server
        .put("/pub/plugin.toml", original.clone().into_bytes());
    lab.world.server.put(
        "/pub/plugin.toml.minisig",
        lab.world
            .sign("hello-publisher", original.as_bytes())
            .into_bytes(),
    );
    lab.fails(
        &["plugin", "index", "add", "hello-agent", url, "--index", &ix],
        "key_changed",
    );

    // Backup: export is opt-in, loud, 0600, and usable as --key-file.
    let backup = dir.join("example.hello.key");
    let b = backup.display().to_string();
    let o = lab.run(&[
        "plugin",
        "sign",
        "--export-secret-key",
        &b,
        "--publisher",
        "example.hello",
    ]);
    assert!(o.status.success(), "{}", text_of(&o));
    assert!(
        text(&o.stderr).contains("WARNING: writing the UNENCRYPTED secret"),
        "{}",
        text_of(&o)
    );
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    lab.fails(
        &[
            "plugin",
            "sign",
            "--export-secret-key",
            &b,
            "--publisher",
            "example.hello",
        ],
        "sign_failed",
    );

    // CI / Linux: no Keychain. Env key, key file, or a clear error. On a
    // Mac FLINTVM_PLUGIN_TEST_NO_KEYCHAIN (kept from `lab.cmd`) stands in for
    // "no Keychain", so this never reaches the real login Keychain.
    let no_keychain = |args: &[&str]| {
        let mut c = lab.cmd(args);
        c.env_remove("FLINTVM_PLUGIN_TEST_KEYCHAIN");
        c
    };
    let o = no_keychain(&["plugin", "sign", &m]).output().unwrap();
    assert!(!o.status.success());
    let e = text(&o.stderr);
    assert!(
        e.contains("error[signing_key_unavailable]") && e.contains("FLINTVM_SIGNING_KEY"),
        "{e}"
    );
    assert!(!dir.join("plugin.toml.key").exists());
    let ci = flintvm_plugin::fixtures::generate_keypair("ci").unwrap();
    let ci_line = ci.secret_file.lines().nth(1).unwrap().to_string();
    let o = no_keychain(&["plugin", "sign", &m])
        .env("FLINTVM_SIGNING_KEY", &ci_line)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text_of(&o));
    assert!(
        text(&o.stderr).starts_with("note: signing with FLINTVM_SIGNING_KEY"),
        "{}",
        text_of(&o)
    );
    let refreshed = std::fs::read_to_string(&manifest).unwrap();
    assert!(
        refreshed.contains(&format!("minisign_key = \"{}\"", ci.public)),
        "key refreshed"
    );
    lab.ok(&["plugin", "sign", "--key-file", &b, &m]);
    assert!(
        std::fs::read_to_string(&manifest)
            .unwrap()
            .contains(&pubkey),
        "back to the Keychain key's twin"
    );
    std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = lab.fails(
        &["plugin", "sign", "--key-file", &b, &m],
        "signing_key_invalid",
    );
    assert!(e.contains("chmod 600"), "{e}");
}

fn text_of(o: &Output) -> String {
    format!("{}\n{}", text(&o.stdout), text(&o.stderr))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Started by the CLI as flintvmd (`FLINTVMD`)?
    if let [serve, flag, socket, ..] = &args[..]
        && (serve.as_str(), flag.as_str()) == ("serve", "--socket")
    {
        return serve_daemon(fake_daemon(Path::new(socket).parent().unwrap()));
    }
    // Running as the hello-agent fixture program?
    if matches!(
        args.first().map(String::as_str),
        Some("serve" | "login" | "revoke")
    ) {
        std::process::exit(flintvm_plugin::fixtures::hello_agent::run(&args));
    }
    if args.first().map(String::as_str) == Some("contract-replay") {
        std::process::exit(contract_replay(&args[1]));
    }
    let tests: &[(&str, fn())] = &[
        (
            "install_runs_and_rm_removes_everything",
            install_runs_and_rm_removes_everything,
        ),
        (
            "consent_is_required_and_bound_to_the_digest",
            consent_is_required_and_bound_to_the_digest,
        ),
        (
            "crash_at_every_step_then_resume",
            crash_at_every_step_then_resume,
        ),
        ("removal_survives_a_crash", removal_survives_a_crash),
        (
            "failed_health_check_stops_jobs_and_resumes_without_relogin",
            failed_health_check_stops_jobs_and_resumes_without_relogin,
        ),
        ("credentials_never_leak", credentials_never_leak),
        ("approval_after_an_upgrade", approval_after_an_upgrade),
        (
            "settings_change_with_plugin_set",
            settings_change_with_plugin_set,
        ),
        (
            "upgrades_restart_running_launchers",
            upgrades_restart_running_launchers,
        ),
        (
            "compressed_file_artifacts_resume_and_are_reused",
            compressed_file_artifacts_resume_and_are_reused,
        ),
        ("full_egress_needs_consent", full_egress_needs_consent),
        (
            "brokered_connections_survive_churn",
            brokered_connections_survive_churn,
        ),
        ("hammer_brokered_connections", hammer_brokered_connections),
        (
            "soak_launcher_across_a_daemon_restart",
            soak_launcher_across_a_daemon_restart,
        ),
        ("auth_logout_and_login", auth_logout_and_login),
        (
            "upgrade_rollback_and_new_grants",
            upgrade_rollback_and_new_grants,
        ),
        (
            "reconcile_restores_jobs_and_removes_orphans",
            reconcile_restores_jobs_and_removes_orphans,
        ),
        (
            "launcher_refuses_a_changed_program",
            launcher_refuses_a_changed_program,
        ),
        (
            "scoped_daemon_through_the_launcher",
            scoped_daemon_through_the_launcher,
        ),
        (
            "failed_apply_rolls_back_without_asking",
            failed_apply_rolls_back_without_asking,
        ),
        (
            "offline_removal_revokes_later",
            offline_removal_revokes_later,
        ),
        (
            "launcher_waits_for_flintvmd_and_survives_restarts",
            launcher_waits_for_flintvmd_and_survives_restarts,
        ),
        (
            "vm_plugin_commands_start_flintvmd",
            vm_plugin_commands_start_flintvmd,
        ),
        ("adopt_from_another_store", adopt_from_another_store),
        (
            "publishing_with_sign_and_index_add",
            publishing_with_sign_and_index_add,
        ),
        ("install_on_a_terminal", install_on_a_terminal),
        ("contract_transcripts", contract_transcripts),
        ("real_hatchway_host_helper", real_hatchway_host_helper),
    ];
    // Environment form of the filter, for a `cargo test` over many targets
    // (arguments after `--` would reach all of them). CI's Linux job sets it.
    let only = std::env::var("FLINTVM_PLUGIN_TEST_ONLY").ok();
    let filter = args.iter().find(|a| !a.starts_with('-')).or(only.as_ref());
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, f) in tests {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let t = Instant::now();
        eprintln!("test {name} ...");
        match std::panic::catch_unwind(f) {
            Ok(()) => eprintln!("test {name} ... ok ({:.1}s)", t.elapsed().as_secs_f32()),
            Err(_) => {
                eprintln!("test {name} ... FAILED");
                failed.push(*name);
            }
        }
    }
    // A renamed test must not turn a filtered run into a silent pass.
    assert!(only.is_none() || ran > 0, "no test matches {filter:?}");
    eprintln!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if !failed.is_empty() {
        eprintln!("failures: {}", failed.join(", "));
        std::process::exit(1);
    }
}
