//! `flintvm plugin …` through the real binary, against the fixture plugins
//! served over loopback HTTPS. No daemon is needed: plugin commands never
//! talk to flintvmd in milestone 1.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flintvm_plugin::fixtures::World;

const HELLO_URL: &str = "https://hello.example/hello-agent/plugin.toml";
const HATCHWAY_URL: &str = "https://hatchway.example/hatchway/plugin.toml";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/plugins")
}

struct Env {
    world: World,
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let world = World::prepare(&fixtures()).unwrap();
        Self {
            world,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// Path to a fixture key's generated `.pub` file.
    fn key(&self, name: &str) -> String {
        self.world.public_file(name).display().to_string()
    }

    fn key_id(&self, name: &str) -> String {
        flintvm_plugin::PublicKey::parse(&self.world.public(name))
            .unwrap()
            .key_id()
    }

    fn flintvm(&self, args: &[&str]) -> Output {
        self.flintvm_env(args, &[])
    }

    /// Like `flintvm`, with extra environment (set after the defaults).
    fn flintvm_env(&self, args: &[&str], envs: &[(&str, String)]) -> Output {
        let addr = self.world.server.addr();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_flintvm"));
        cmd.args(args)
            // Never the real login Keychain (or its owner's signing keys).
            .env("FLINTVM_PLUGIN_TEST_NO_KEYCHAIN", "1")
            .env("FLINTVM_DATA_DIR", self.dir.path().join("data"))
            .env("TMPDIR", self.dir.path())
            .env("FLINTVM_PLUGIN_CA_FILE", &self.world.tls.ca_file)
            .env(
                "FLINTVM_PLUGIN_RESOLVE",
                format!("hello.example:443={addr},hatchway.example:443={addr}"),
            )
            .env("NO_COLOR", "1")
            .env(
                "FLINTVM_PLUGIN_TEST_LAUNCHD",
                self.dir.path().join("launchd"),
            )
            .env(
                "FLINTVM_PLUGIN_TEST_LAUNCH_AGENTS",
                self.dir.path().join("agents"),
            )
            .env(
                "FLINTVM_PLUGIN_TEST_KEYCHAIN",
                self.dir.path().join("keychain"),
            )
            .stdin(std::process::Stdio::null())
            .env_remove("FLINTVM_PLUGIN_INDEX")
            .env_remove("FLINTVM_PLUGIN_INDEX_KEY");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("run flintvm")
    }
}

fn text(o: &[u8]) -> String {
    String::from_utf8_lossy(o).into_owned()
}

#[test]
fn plan_by_url_prints_the_computed_plan() {
    let env = Env::new();
    let out = env.flintvm(&[
        "plugin",
        "install",
        HATCHWAY_URL,
        "--publisher-key",
        &env.key("hatchway-publisher"),
        "--plan",
    ]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", text(&out.stderr));
    let header = format!(
        "hatchway 1.2.0 · release 12 · example.hatchway · verified publisher key {}",
        env.key_id("hatchway-publisher")
    );
    assert!(stdout.contains(&header), "missing {header:?} in:\n{stdout}");
    for needle in [
        "Native software runs as you, at login. Install only if you trust this publisher.",
        "releases/12/vmlink",
        "0500 executable sha256:6769b674286cc2b506ec724c977fb806f4f40d1ea78c32892f0c28721a267c9a",
        "configd  org.flintvm.plugin.hatchway.configd",
        "vmlink  org.flintvm.plugin.hatchway.vmlink",
        "RUST_LOG=info (nothing else inherited)",
        "Remote     hatchway.example:443",
        "Host network destinations are declarations, not an OS firewall.",
        "Up to 4, 2 CPUs each, 4096 MiB total; images: runner",
        "runner-identity: written by login, read by vmlink",
        "model-keys: written by configd, read by nobody (stored only)",
        "No \"full\" guest egress",
        "Verified   5 of 5 artifacts",
        "Dry run: nothing was executed, installed or started.",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in:\n{stdout}");
    }
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("note: publisher testing overrides are active"),
        "{stderr}"
    );
    // Nothing was installed and the staging directory is gone.
    assert!(!env.dir.path().join("data/plugins").exists());
    let left: Vec<_> = std::fs::read_dir(env.dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("flintvm-plugin-")
        })
        .collect();
    assert!(left.is_empty(), "staging left behind: {left:?}");
}

#[test]
fn install_without_a_terminal_needs_the_reviewed_digest() {
    let env = Env::new();
    let out = env.flintvm(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &env.key("hello-publisher"),
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).is_empty());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("error[consent_required]: hello-agent needs your consent"),
        "{stderr}"
    );
    assert!(stderr.contains("--accept-plan-digest sha256:"), "{stderr}");
    assert!(!env.dir.path().join("data/plugins/hello-agent").exists());
}

#[test]
fn json_plan_and_json_errors() {
    let env = Env::new();
    let out = env.flintvm(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &env.key("hello-publisher"),
        "--plan",
        "--json",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["plan"]["plugin"]["name"], "hello-agent");
    assert_eq!(
        v["plan"]["agents"][0]["label"],
        "org.flintvm.plugin.hello-agent.web"
    );
    assert!(
        v["plan"]["agents"][0]["plist"]
            .as_str()
            .unwrap()
            .contains("<plist")
    );
    assert!(v["digest"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(v["verified"][0]["detected"], "Mach-O arm64 executable");

    let out = env.flintvm(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &env.key("hatchway-publisher"),
        "--plan",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "signature_wrong_key");
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains(&env.key_id("hello-publisher"))
    );
    assert!(err["hint"].is_string());
}

#[test]
fn tampered_manifest_fails_with_a_coded_error() {
    let env = Env::new();
    let original = env.world.read("hello-agent/plugin.toml");
    env.world.server.put(
        "/hello-agent/plugin.toml",
        original.replace("release = 3", "release = 4"),
    );
    let out = env.flintvm(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &env.key("hello-publisher"),
        "--plan",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("error[signature_invalid]:"), "{stderr}");
    assert!(stderr.contains("hint: do not install it"), "{stderr}");
    assert!(out.stdout.is_empty());
    assert!(
        !env.world
            .server
            .hits()
            .iter()
            .any(|h| h.contains("artifacts")),
        "{:?}",
        env.world.server.hits()
    );
}

#[test]
fn short_names_need_an_index() {
    let env = Env::new();
    // The built-in index, with its host pointed at a closed port so the test
    // never leaves the machine.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = closed.local_addr().unwrap();
    drop(closed);
    let out = env.flintvm_env(
        &["plugin", "install", "hatchway", "--plan"],
        &[(
            "FLINTVM_PLUGIN_RESOLVE",
            format!("flint.hatchway.run:443={dead}"),
        )],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("error[index_unavailable]"), "{err}");
    if flintvm_plugin::index_key::default_key().is_err() {
        assert!(
            err.contains("no default index key configured in this build"),
            "{err}"
        );
    } else {
        assert!(
            err.contains("cannot reach the flintvm index (flint.hatchway.run)"),
            "{err}"
        );
    }

    let addr = env.world.server.addr();
    let out = Command::new(env!("CARGO_BIN_EXE_flintvm"))
        .env("FLINTVM_PLUGIN_TEST_NO_KEYCHAIN", "1")
        .args([
            "plugin",
            "install",
            "hatchway",
            "--plan",
            "--set",
            "host_name=studio",
        ])
        .env("FLINTVM_DATA_DIR", env.dir.path().join("data"))
        .env("FLINTVM_PLUGIN_CA_FILE", &env.world.tls.ca_file)
        .env(
            "FLINTVM_PLUGIN_RESOLVE",
            format!("hatchway.example:443={addr}"),
        )
        .env("FLINTVM_PLUGIN_INDEX", env.world.path("index.toml"))
        .env("FLINTVM_PLUGIN_INDEX_KEY", env.key("fixture-index"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("via plugin index"), "{stdout}");
    assert!(
        stdout.contains("host_name = \"studio\" (--set;"),
        "{stdout}"
    );
}

#[test]
fn ls_is_empty_and_help_explains() {
    let env = Env::new();
    let out = env.flintvm(&["plugin", "ls"]);
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("No plugins installed."));
    let out = env.flintvm(&["plugin", "ls", "--json"]);
    assert_eq!(text(&out.stdout).trim(), "[]");
    let out = env.flintvm(&["plugin", "--help"]);
    let help = text(&out.stdout);
    assert!(help.contains("install") && help.contains("ls"), "{help}");
    assert!(
        help.contains("--publisher-key RW… --plan") && help.contains("flintvm plugin rm"),
        "{help}"
    );
    let out = env.flintvm(&["plugin", "install", "--help"]);
    assert!(text(&out.stdout).contains("--publisher-key"));
}

/// `install NAME`, `search` and `index show` through the built-in index URL,
/// served by the fixtures (FLINTVM_PLUGIN_RESOLVE) and verified with the
/// fixture index key (FLINTVM_PLUGIN_INDEX_KEY replaces only the key).
#[test]
fn the_builtin_index_installs_by_name_and_lists_plugins() {
    let env = Env::new();
    let index = env.world.read("index.toml");
    env.world
        .server
        .put("/plugins/index.toml", index.as_bytes().to_vec());
    env.world.server.put(
        "/plugins/index.toml.minisig",
        env.world.sign("fixture-index", index.as_bytes()),
    );
    let addr = env.world.server.addr();
    let envs = [
        (
            "FLINTVM_PLUGIN_RESOLVE",
            format!("hatchway.example:443={addr},flint.hatchway.run:443={addr}"),
        ),
        ("FLINTVM_PLUGIN_INDEX_KEY", env.key("fixture-index")),
    ];
    let out = env.flintvm_env(
        &[
            "plugin",
            "install",
            "hatchway",
            "--plan",
            "--set",
            "host_name=studio",
        ],
        &envs,
    );
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(
        stdout.contains("from the flintvm index (flint.hatchway.run) v4"),
        "{stdout}"
    );

    let out = env.flintvm_env(&["plugin", "search"], &envs);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.contains("hatchway") && stdout.contains("hello-agent"),
        "{stdout}"
    );
    assert!(
        stderr.contains("the flintvm index (flint.hatchway.run) · version 4"),
        "{stderr}"
    );
    let out = env.flintvm_env(&["plugin", "search", "hatch"], &envs);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("hatchway") && !stdout.contains("hello-agent"),
        "{stdout}"
    );
    let out = env.flintvm_env(&["plugin", "search", "nothing-like-it"], &envs);
    assert!(
        text(&out.stdout).contains("no plugins matching \"nothing-like-it\""),
        "{}",
        text(&out.stdout)
    );
    let out = env.flintvm_env(&["--json", "plugin", "search"], &envs);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], 4);
    assert_eq!(v["plugins"].as_array().unwrap().len(), 2);

    let out = env.flintvm_env(&["plugin", "index", "show"], &envs);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(
        stdout.contains("the flintvm index (flint.hatchway.run) · version 4")
            && stdout.contains(&format!(
                "signature valid (index key {})",
                env.key_id("fixture-index")
            ))
            && stdout.contains("https://hatchway.example/hatchway/plugin.toml"),
        "{stdout}"
    );

    // An index signed by another key is refused, not listed.
    let out = env.flintvm_env(
        &["plugin", "search"],
        &[
            envs[0].clone(),
            ("FLINTVM_PLUGIN_INDEX_KEY", env.key("hello-publisher")),
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("error[signature_wrong_key]"),
        "{}",
        text(&out.stderr)
    );
}
