//! `flintvm plugin …` through the real binary, against the fixture plugins
//! served over loopback HTTPS. No daemon is needed: plugin commands never
//! talk to flintvmd in milestone 1.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flintvm_plugin::fixtures::{FixtureServer, World};

const HELLO_URL: &str = "https://hello.example/hello-agent/plugin.toml";
const HATCHWAY_URL: &str = "https://hatchway.example/hatchway/plugin.toml";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/plugins")
}

struct Env {
    world: World,
    server: FixtureServer,
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let world = World::prepare(&fixtures()).unwrap();
        let server = FixtureServer::start(&world.tls).unwrap();
        server.put_dir(world.dir.path()).unwrap();
        Self {
            world,
            server,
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
        let addr = self.server.addr();
        Command::new(env!("CARGO_BIN_EXE_flintvm"))
            .args(args)
            .env("FLINTVM_DATA_DIR", self.dir.path().join("data"))
            .env("TMPDIR", self.dir.path())
            .env("FLINTVM_PLUGIN_CA_FILE", &self.world.tls.ca_file)
            .env(
                "FLINTVM_PLUGIN_RESOLVE",
                format!("hello.example:443={addr},hatchway.example:443={addr}"),
            )
            .env("NO_COLOR", "1")
            .env_remove("FLINTVM_PLUGIN_INDEX")
            .env_remove("FLINTVM_PLUGIN_INDEX_KEY")
            .output()
            .expect("run flintvm")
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
        "Dry run: installation arrives in a later flintvm release",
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
fn install_without_plan_shows_consent_and_stops() {
    let env = Env::new();
    let out = env.flintvm(&[
        "plugin",
        "install",
        HELLO_URL,
        "--publisher-key",
        &env.key("hello-publisher"),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("hello-agent 0.1.0 · release 3"), "{stdout}");
    assert!(
        stdout.contains("Agents     web; restart on failure"),
        "{stdout}"
    );
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("error[install_unavailable]: hello-agent was verified but not installed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("hint: review the full plan with: flintvm plugin install"),
        "{stderr}"
    );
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
    assert_eq!(v["installed"], false);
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
    env.server.put(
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
        !env.server.hits().iter().any(|h| h.contains("artifacts")),
        "{:?}",
        env.server.hits()
    );
}

#[test]
fn short_names_need_an_index() {
    let env = Env::new();
    let out = env.flintvm(&["plugin", "install", "hatchway", "--plan"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("error[index_unavailable]"));

    let addr = env.server.addr();
    let out = Command::new(env!("CARGO_BIN_EXE_flintvm"))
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
        help.contains("flintvm plugin install hello-agent --plan"),
        "{help}"
    );
    let out = env.flintvm(&["plugin", "install", "--help"]);
    assert!(text(&out.stdout).contains("--publisher-key"));
}
