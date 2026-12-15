//! Serve the fixture plugins over loopback HTTPS for manual testing, then
//! exit after a timeout (default 300 s) so it never lingers. Publisher keys,
//! the index key and the TLS CA are generated for this run into a temporary
//! directory that is removed on exit; no secret key is written to disk.
//!
//!     scripts/plugin-serve.sh [--timeout SECS] [DIR]
//!
//! Prints the environment `flintvm plugin install` needs to trust the
//! throwaway CA and resolve the fixture hostnames to this server.

use std::path::PathBuf;
use std::time::Duration;

use flintvm_plugin::fixtures::{FIXTURE_HOSTS, FixtureServer, World};

fn main() {
    let mut timeout = 300u64;
    let mut dir = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/plugins"
    ));
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--timeout" => {
                timeout = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v| *v > 0 && *v <= 3600)
                    .unwrap_or_else(|| die("--timeout takes 1-3600 seconds"));
            }
            "-h" | "--help" => {
                println!("usage: serve [--timeout SECS] [FIXTURE_DIR]");
                return;
            }
            other => dir = PathBuf::from(other),
        }
    }
    let world = World::prepare(&dir).unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let server = FixtureServer::start(&world.tls).unwrap_or_else(|e| die(&e.to_string()));
    let n = server
        .put_dir(world.dir.path())
        .unwrap_or_else(|e| die(&e.to_string()));
    let addr = server.addr();
    let resolve = FIXTURE_HOSTS
        .iter()
        .map(|h| format!("{h}:443={addr}"))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "# serving {n} fixture files on https://{addr} for {timeout}s (throwaway keys and CA)"
    );
    println!(
        "export FLINTVM_PLUGIN_CA_FILE={}",
        world.tls.ca_file.display()
    );
    println!("export FLINTVM_PLUGIN_RESOLVE={resolve}");
    println!(
        "export FLINTVM_PLUGIN_INDEX={} FLINTVM_PLUGIN_INDEX_KEY={}",
        world.path("index.toml").display(),
        world.public("fixture-index")
    );
    println!(
        "# flintvm plugin install https://hatchway.example/hatchway/plugin.toml --publisher-key {} --plan",
        world.public_file("hatchway-publisher").display()
    );
    println!("# flintvm plugin install hello-agent --plan");
    std::thread::sleep(Duration::from_secs(timeout));
    drop(server);
    drop(world);
    eprintln!("# fixture server stopped after {timeout}s");
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1)
}
