//! flintd binary: `flintd serve [flags]`.

use std::path::PathBuf;

use flintd::Config;

fn usage() -> &'static str {
    "flintd — the flint microVM daemon

USAGE:
    flintd [serve] [OPTIONS]

OPTIONS:
    --data-dir <DIR>     state, VMs and images (default ~/.flint)
    --socket <PATH>      API socket (default <data-dir>/flintd.sock)
    --fake-vmm           simulate VMs in-process (tests, non-Apple hosts)
    --vmm-bin <PATH>     flint-vmm binary (default: sibling of flintd, then PATH)
    --kernel <PATH>      kernel image for the local dev image
    --rootfs <PATH>      ext4 rootfs for the local dev image
    --image <NAME>       default image name (default alpine)
    --budget <SIZE>      total VM memory budget (default 60% of host RAM)
    -h, --help           show this help
    -V, --version        print the version"
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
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
                println!("flintd {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--fake-vmm" => fake = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next(&mut args, "--data-dir"))),
            "--socket" => socket = Some(PathBuf::from(next(&mut args, "--socket"))),
            "--vmm-bin" => unsafe { std::env::set_var("FLINT_VMM", next(&mut args, "--vmm-bin")) },
            "--kernel" => unsafe { std::env::set_var("FLINT_KERNEL", next(&mut args, "--kernel")) },
            "--rootfs" => unsafe { std::env::set_var("FLINT_ROOTFS", next(&mut args, "--rootfs")) },
            "--image" => unsafe { std::env::set_var("FLINT_IMAGE", next(&mut args, "--image")) },
            "--budget" => budget = Some(parse_budget(&next(&mut args, "--budget"))),
            other => {
                eprintln!("flintd: unknown argument {other:?}\n\n{}", usage());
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
        eprintln!("flintd: {}", e.body.error);
        if let Some(hint) = &e.body.hint {
            eprintln!("  hint: {hint}");
        }
        std::process::exit(1);
    }
}

fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> String {
    args.next().unwrap_or_else(|| {
        eprintln!("flintd: {flag} needs a value");
        std::process::exit(2);
    })
}

fn parse_budget(s: &str) -> u64 {
    flint_api::parse_size_mib(s).unwrap_or_else(|e| {
        eprintln!("flintd: bad --budget: {e}");
        std::process::exit(2);
    })
}
