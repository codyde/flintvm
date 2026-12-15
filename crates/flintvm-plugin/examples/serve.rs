//! Serve the fixture plugins over loopback HTTPS for manual testing, then
//! exit after a timeout (default 300 s) so it never lingers. Publisher keys,
//! the index key and the TLS CA are generated for this run into a temporary
//! directory that is removed on exit; no secret key is written to disk.
//!
//!     scripts/plugin-serve.sh [--timeout SECS] [--hello-agent BIN] [DIR]
//!
//! `--hello-agent` (default: the `hello-agent` example next to this binary,
//! if built) replaces the fake hello-agent artifact with a runnable one, so
//! `flintvm plugin install` can really install it.
//!
//! Prints the environment `flintvm plugin install` needs to trust the
//! throwaway CA and resolve the fixture hostnames to this server.

use std::path::PathBuf;
use std::time::Duration;

use flintvm_plugin::fixtures::World;

fn main() {
    let mut timeout = 300u64;
    let mut hello = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join("hello-agent")))
        .filter(|p| p.is_file());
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
            "--hello-agent" => hello = args.next().map(PathBuf::from),
            "-h" | "--help" => {
                println!("usage: serve [--timeout SECS] [--hello-agent BIN] [FIXTURE_DIR]");
                return;
            }
            other => dir = PathBuf::from(other),
        }
    }
    let world = World::prepare_with(&dir, hello.as_deref())
        .unwrap_or_else(|e| die(&format!("{}: {e}", dir.display())));
    let addr = world.server.addr();
    let resolve = world.resolve();
    println!(
        "# serving the fixture plugins on https://{addr} for {timeout}s (throwaway keys and CA; hello-agent {})",
        if hello.is_some() {
            "runnable"
        } else {
            "fake, not runnable"
        }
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
    println!(
        "# flintvm plugin install https://hello.example/hello-agent/plugin.toml --publisher-key {}",
        world.public_file("hello-publisher").display()
    );
    std::thread::sleep(Duration::from_secs(timeout));
    let d = world.device.state();
    eprintln!(
        "# device server: {} approvals, {} remote records, {} revocations",
        d.approvals,
        d.records.len(),
        d.revocations
    );
    drop(d);
    drop(world);
    eprintln!("# fixture server stopped after {timeout}s");
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1)
}
