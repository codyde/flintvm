//! flintvmd binary: `flintvmd serve [flags]`.

use std::path::PathBuf;

use flintd::Config;

fn usage() -> &'static str {
    "flintvmd — the flintvm microVM daemon

USAGE:
    flintvmd [serve] [OPTIONS]
    flintvmd migrate     move a flint 0.1 ~/.flint store to ~/.flintvm (JSON result)

OPTIONS:
    --data-dir <DIR>     state, VMs and images (default ~/.flintvm)
    --socket <PATH>      API socket (default <data-dir>/flintvmd.sock)
    --fake-vmm           simulate VMs in-process (tests, non-Apple hosts)
    --vmm-bin <PATH>     flintvm-vmm binary (default: sibling of flintvmd, then PATH)
    --kernel <PATH>      kernel image for the local dev image
    --rootfs <PATH>      ext4 rootfs for the local dev image
    --image <NAME>       default image name (default alpine)
    --budget <SIZE>      total VM memory budget (default 60% of host RAM)
    -h, --help           show this help
    -V, --version        print the version"
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|a| a == "migrate") {
        migrate_and_exit();
    }
    if args.peek().is_some_and(|a| a == "serve") {
        args.next();
    }
    let mut fake = false;
    let mut data_dir: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut budget: Option<u64> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                return;
            }
            "-V" | "--version" => {
                println!("flintvmd {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--fake-vmm" => fake = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next(&mut args, "--data-dir"))),
            "--socket" => socket = Some(PathBuf::from(next(&mut args, "--socket"))),
            "--vmm-bin" => unsafe {
                std::env::set_var("FLINTVM_VMM", next(&mut args, "--vmm-bin"))
            },
            "--kernel" => unsafe {
                std::env::set_var("FLINTVM_KERNEL", next(&mut args, "--kernel"))
            },
            "--rootfs" => unsafe {
                std::env::set_var("FLINTVM_ROOTFS", next(&mut args, "--rootfs"))
            },
            "--image" => unsafe { std::env::set_var("FLINTVM_IMAGE", next(&mut args, "--image")) },
            "--budget" => budget = Some(parse_budget(&next(&mut args, "--budget"))),
            other => {
                eprintln!("flintvmd: unknown argument {other:?}\n\n{}", usage());
                std::process::exit(2);
            }
        }
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("flintd=info,warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    // A panicking handler drops its connection: say so in the log.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));

    let default_store = data_dir.is_none() && !flint_api::env::is_set("DATA_DIR");
    if default_store {
        let paths = flintd::migrate::Paths::default_for_user();
        match flintd::migrate::migrate(&paths) {
            Ok(Some(report)) => tracing::info!("{}", report.summary(&paths)),
            Ok(None) => {}
            Err(e) => {
                eprintln!("flintvmd: {}", e.message(&paths));
                if let Some(hint) = e.hint() {
                    eprintln!("  hint: {hint}");
                }
                std::process::exit(1);
            }
        }
        // A pre-0.2 launchd job still passes `--socket ~/.flint/flintd.sock`:
        // serve on the new default instead so the CLI finds this daemon.
        if socket.as_ref().is_some_and(|s| s.starts_with(&paths.old)) {
            tracing::warn!(
                "ignoring --socket under {}; serving on the default socket",
                paths.old.display()
            );
            socket = None;
        }
    }
    let mut cfg = Config::resolve(fake, data_dir);
    if let Some(socket) = socket {
        cfg.socket = socket;
    }
    if let Some(budget) = budget {
        cfg.budget_mib = budget;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    if let Err(e) = runtime.block_on(flintd::server::serve(cfg)) {
        eprintln!("flintvmd: {}", e.body.error);
        if let Some(hint) = &e.body.hint {
            eprintln!("  hint: {hint}");
        }
        std::process::exit(1);
    }
}

/// `flintvmd migrate`: one JSON [`flintd::migrate::Outcome`] line on stdout.
/// Exit 0 when migrated or nothing to do, 3 when VMs block it, 1 on failure.
fn migrate_and_exit() -> ! {
    use flintd::migrate::{MigrateError, Outcome};
    let paths = flintd::migrate::Paths::default_for_user();
    let (outcome, code) = match flintd::migrate::migrate(&paths) {
        Ok(Some(report)) => (Outcome::Migrated { report }, 0),
        Ok(None) => (Outcome::Nothing, 0),
        Err(error @ MigrateError::VmsRunning { .. }) => (Outcome::Blocked { error }, 3),
        Err(error) => (Outcome::Blocked { error }, 1),
    };
    println!(
        "{}",
        serde_json::to_string(&outcome).expect("outcome serializes")
    );
    std::process::exit(code);
}

fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> String {
    args.next().unwrap_or_else(|| {
        eprintln!("flintvmd: {flag} needs a value");
        std::process::exit(2);
    })
}

fn parse_budget(s: &str) -> u64 {
    flint_api::parse_size_mib(s).unwrap_or_else(|e| {
        eprintln!("flintvmd: bad --budget: {e}");
        std::process::exit(2);
    })
}
