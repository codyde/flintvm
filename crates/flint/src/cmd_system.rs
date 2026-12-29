//! Info, images, events and daemon management.

use std::time::{Duration, Instant};

use flint_api::{format_age, format_mib, format_ms};

use crate::Ctx;
use crate::daemon;
use crate::error::CliError;
use crate::ui::Table;

/// Bundled and linked third-party components shown by `flintvm licenses`.
struct Component {
    name: &'static str,
    license: &'static str,
    source: &'static str,
    note: &'static str,
}

const COMPONENTS: &[Component] = &[
    Component {
        name: "flintvm",
        license: "Apache-2.0",
        source: "https://flintvm.buildwithcode.io/",
        note: "CLI, daemon, API client, image pipeline, guest agent, workspaces, MCP server",
    },
    Component {
        name: "ignition (commit 0282ea0f317e6fc8992acc330af797d857422888)",
        license: "Apache-2.0 (Copyright 2026 Vadim Likholetov)",
        source: "https://github.com/vadika/ignition/tree/0282ea0f317e6fc8992acc330af797d857422888",
        note: "Most VMM crate code derives from ignition (arch, hvf, devices, vmm, vmnet, sandbox, flintvm-vmm launcher); modified by flintvm",
    },
    Component {
        name: "libkrun (commit 5b6dc943c3534649b98721cbf9ce241280d817b0)",
        license: "Apache-2.0 (Copyright the libkrun authors)",
        source: "https://github.com/containers/libkrun/tree/5b6dc943c3534649b98721cbf9ce241280d817b0",
        note: "HVF backend (via ignition); virtio-fs device and macOS passthrough FUSE server; modified by flintvm",
    },
    Component {
        name: "crosvm",
        license: "BSD-3-Clause (Copyright 2019 The Chromium OS Authors)",
        source: "https://github.com/google/crosvm",
        note: "FUSE protocol/server code underlying the virtio-fs port; full text in third_party/licenses/crosvm-LICENSE.txt",
    },
    Component {
        name: "AWS Firecracker",
        license: "Apache-2.0 (Copyright Amazon.com, Inc. or its affiliates)",
        source: "https://github.com/firecracker-microvm/firecracker",
        note: "Guest kernel config base (microvm-kernel-ci-aarch64-6.1.config) and hybrid-vsock protocol compatibility",
    },
    Component {
        name: "rust-vmm (vm-fdt 0.3.0, vm-superio 0.8.2 and virtio/vhost crates)",
        license: "Apache-2.0 OR BSD-3-Clause (per crate)",
        source: "https://github.com/rust-vmm",
        note: "Device tree, serial console and virtio building blocks",
    },
    Component {
        name: "smoltcp 0.12.0",
        license: "0BSD",
        source: "https://github.com/smoltcp-rs/smoltcp",
        note: "User-space TCP/IP stack in flint-net",
    },
    Component {
        name: "Linux kernel 6.18.67-flint",
        license: "GPL-2.0 (with Linux syscall note)",
        source: "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.67.tar.xz",
        note: "Guest kernel Image; complete corresponding source in flint-kernel-6.18.67-source.tar.xz and -source-metadata.tar.xz shipped/attached with every release",
    },
    Component {
        name: "e2fsprogs 1.47.3 (mke2fs, debugfs)",
        license: "GPL-2.0 with library exceptions",
        source: "https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v1.47.3/",
        note: "Separate host programs invoked by the image builder; source, NOTICE and build script ship in share/flintvm and as e2fsprogs-1.47.3.tar.xz",
    },
];

/// `flintvm licenses`: bundled components, licenses and corresponding-source locations.
pub fn licenses(ctx: &Ctx) -> Result<i32, CliError> {
    if ctx.json {
        let items: Vec<serde_json::Value> = COMPONENTS
            .iter()
            .map(|c| {
                serde_json::json!({
                    "name": c.name,
                    "license": c.license,
                    "source": c.source,
                    "note": c.note,
                })
            })
            .collect();
        return ctx.by_json(&serde_json::json!({
            "flintvm": {
                "version": env!("CARGO_PKG_VERSION"),
                "license": "Apache-2.0",
            },
            "components": items,
            "rust_dependencies": "third_party/dependency-licenses.tsv (audited in docs/license-audit.md)",
        }));
    }
    let ui = &ctx.ui;
    println!("{} {}", ui.bold("flintvm"), env!("CARGO_PKG_VERSION"));
    println!("flintvm is licensed under Apache-2.0 (see LICENSE).");
    println!();
    println!("{}", ui.bold("Bundled and linked components"));
    for c in COMPONENTS {
        println!("  {} — {}", ui.bold(c.name), c.license);
        println!("    source: {}", c.source);
        if !c.note.is_empty() {
            println!("    {}", c.note);
        }
    }
    println!();
    println!(
        "Rust dependencies: third_party/dependency-licenses.tsv (audited in docs/license-audit.md)."
    );
    println!("Full notices and license texts: NOTICE, THIRD_PARTY.md, third_party/licenses/.");
    println!("Guest OCI images pulled at runtime are third-party works under their own licenses.");
    Ok(0)
}

pub fn info(ctx: &Ctx) -> Result<i32, CliError> {
    let info = ctx.client.info().map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&info);
    }
    let ui = &ctx.ui;
    let host = &info.host;
    let chip = if host.chip.is_empty() {
        host.arch.clone()
    } else {
        host.chip.clone()
    };
    let host_line = if host.os == "macOS" {
        format!(
            "macOS {} · {chip} · {} CPU · {}",
            host.os_version,
            host.cpus,
            format_mib(host.mem_mib)
        )
    } else {
        format!(
            "{} {} · {chip} · {} CPU · {}",
            host.os,
            host.os_version,
            host.cpus,
            format_mib(host.mem_mib)
        )
    };
    let mut lines: Vec<(&str, String)> = vec![
        (
            "flintvm",
            format!("{} (api {})", info.version, info.api_version),
        ),
        (
            "daemon",
            format!(
                "pid {} · up {} · {}",
                info.pid,
                format_uptime(info.uptime_s),
                crate::cmd_vm::shorten(&info.socket)
            ),
        ),
        (
            "vmm",
            match &info.vmm.path {
                Some(p) => format!("{} ({})", info.vmm.backend, crate::cmd_vm::shorten(p)),
                None => info.vmm.backend.clone(),
            },
        ),
        ("host", host_line),
        (
            "memory",
            format!(
                "{} used of {} budget",
                format_mib(info.used_mib),
                format_mib(info.budget_mib)
            ),
        ),
        ("image", info.default_image.clone()),
        ("kernel", crate::cmd_vm::shorten(&info.kernel)),
        ("agent", crate::cmd_vm::shorten(&info.agent)),
        ("init", info.init.clone()),
        (
            "images",
            format!(
                "{} ({})",
                crate::cmd_vm::shorten(&info.image_store),
                if info.image_store.is_empty() {
                    "unset"
                } else {
                    "OCI store"
                }
            ),
        ),
        ("data", crate::cmd_vm::shorten(&info.data_dir)),
        ("capabilities", info.capabilities.join(" ")),
    ];
    let width = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in lines.drain(..) {
        println!("{}  {}", ui.dim(&format!("{k:width$}")), v);
    }
    Ok(0)
}

fn format_uptime(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h{}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d", s / 86_400),
    }
}

pub fn images(ctx: &Ctx, args: crate::ImagesArgs) -> Result<i32, CliError> {
    match args.cmd.unwrap_or(crate::ImagesCmd::Ls) {
        crate::ImagesCmd::Ls => list_images(ctx),
        crate::ImagesCmd::Import { name, path, label } => {
            let labels = crate::parse_kv(&label)?;
            let abs = std::fs::canonicalize(&path).map_err(|e| {
                CliError::new(format!("cannot read {}: {e}", path.display()))
                    .hint("pass a path to an ext4 disk on this Mac")
            })?;
            let info = ctx
                .client
                .import_image(&name, &abs.display().to_string(), labels)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&info);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  imported · {} · {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&info.reference),
                    crate::cmd_exec::human_bytes(info.size_bytes),
                    ctx.ui.dim(&info.id)
                ));
                ctx.ui.status(
                    &ctx.ui
                        .dim(&format!("run it with `flintvm run {}`", info.reference)),
                );
            }
            Ok(0)
        }
        crate::ImagesCmd::Rm { reference } => {
            ctx.client
                .delete_image(&reference)
                .map_err(CliError::from_client)?;
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&reference),
                    ctx.ui.dim("removed")
                ));
            }
            Ok(0)
        }
    }
}

fn list_images(ctx: &Ctx) -> Result<i32, CliError> {
    let images = ctx.client.list_images().map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&images);
    }
    if images.is_empty() {
        ctx.ui.say(
            &ctx.ui.dim(
                "no images — `flintvm pull alpine` or `flintvm images import NAME ./disk.ext4`",
            ),
        );
        return Ok(0);
    }
    let mut t = Table::new(&["REFERENCE", "KIND", "ID", "SIZE (LOGICAL)", "LABELS", "AGE"])
        .right_align(&[3]);
    for img in &images {
        let labels = img
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        t.row(vec![
            ctx.ui.bold(&img.reference),
            img.kind.clone(),
            ctx.ui.dim(&img.id),
            crate::cmd_exec::human_bytes(img.size_bytes),
            if labels.is_empty() {
                ctx.ui.dim("-")
            } else {
                labels
            },
            format_age(img.created_at_ms, flint_api::now_ms()),
        ]);
    }
    print!("{}", t.render());
    Ok(0)
}

pub fn pull(ctx: &Ctx, args: crate::PullArgs) -> Result<i32, CliError> {
    let t0 = Instant::now();
    if args.refresh {
        match ctx.client.delete_image(&args.image) {
            Ok(()) => {}
            Err(e) if e.status() == Some(404) => {}
            Err(e) => return Err(CliError::from_client(e)),
        }
    }
    let resp = pull_into(ctx, &args.image)?;
    if ctx.json {
        return ctx.by_json(&resp);
    }
    if !ctx.quiet {
        let what = if args.image == "agent" {
            "ready"
        } else if resp.pulled {
            "pulled"
        } else {
            "already available"
        };
        ctx.ui.say(&format!(
            "{} {}  {} · {} logical · {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&resp.image.reference),
            ctx.ui.dim(what),
            crate::cmd_exec::human_bytes(resp.image.size_bytes),
            ctx.ui.cyan(&format_ms(t0.elapsed().as_millis() as u64))
        ));
    }
    Ok(0)
}

pub fn pull_missing(ctx: &Ctx, image: Option<&str>) -> Result<(), CliError> {
    let image = match image {
        Some(image) => image.to_owned(),
        None => {
            ctx.client
                .info()
                .map_err(CliError::from_client)?
                .default_image
        }
    };
    if !ctx.json {
        ctx.ui.status(&ctx.ui.dim(&format!(
            "First use: downloading {image} and preparing its Linux disk. Later runs use the local copy."
        )));
    }
    pull_into(ctx, &image)?;
    Ok(())
}

/// Pull with live progress (used by `flintvm pull` and by `flintvm run` auto-pull).
pub fn pull_into(ctx: &Ctx, image: &str) -> Result<flint_api::PullImageResponse, CliError> {
    use std::io::IsTerminal;
    let agent = image == "agent";
    let tty = !agent && std::io::stderr().is_terminal() && !ctx.quiet && !ctx.json;
    let mut last_phase = String::new();
    let mut last_step = None;
    let start = Instant::now();
    let resp = ctx
        .client
        .pull_image_stream(image, |p| {
            if ctx.quiet || ctx.json {
                return;
            }
            if agent {
                // The daemon serializes first-use builds and emits no events
                // for cache hits. Each step starts with its description, then
                // streams package logs under the same index.
                if last_step.is_none() {
                    eprintln!("One-time agent build: about 2–3 minutes and ~3 GB on disk. Later workspaces reuse it.");
                }
                if last_step == Some(p.layer_index) {
                    return;
                }
                last_step = Some(p.layer_index);
                let msg = p.message.as_deref().unwrap_or_default();
                if p.layer_index == 0 {
                    eprintln!("Preparing the Ubuntu base image…");
                } else if msg.starts_with("RUN ") {
                    let label = agent_step(msg);
                    eprintln!("[{}/{} · {}s] {label}", p.layer_index, p.layer_count, start.elapsed().as_secs());
                } else if p.layer_index == p.layer_count {
                    eprintln!("Saving the agent image…");
                }
            } else if tty {
                render_progress(&p);
            } else if p.phase != last_phase {
                last_phase = p.phase.clone();
                if let Some(msg) = &p.message {
                    eprintln!("{}: {msg}", p.phase);
                }
            }
        })
        .map_err(|e| {
            if tty {
                eprint!("\r\x1b[2K");
                let _ = std::io::Write::flush(&mut std::io::stderr());
            }
            CliError::from_client(e)
        })?;
    if tty {
        eprint!("\r\x1b[2K");
        let _ = std::io::Write::flush(&mut std::io::stderr());
    }
    Ok(resp)
}

fn agent_step(msg: &str) -> &str {
    if msg.starts_with("RUN apt-get ") {
        "Installing Git, compilers, Python and Go"
    } else if msg.contains("deb.nodesource.com") {
        "Installing Node.js"
    } else if msg.starts_with("RUN python3 -m pip ") {
        "Installing uv"
    } else if msg.contains("docker.tgz") {
        "Installing the Docker CLI"
    } else if msg.starts_with("RUN npm install ") {
        "Installing pnpm, Claude Code, Codex and opencode"
    } else if msg.starts_with("RUN useradd ") {
        "Creating the agent user and /work"
    } else {
        msg
    }
}

fn render_progress(p: &flint_api::ImageProgress) {
    use std::io::Write;
    let width = 26usize;
    if p.overall_total == 0 {
        eprint!(
            "\r\x1b[2K{}: {}",
            p.phase,
            p.message.as_deref().unwrap_or_default()
        );
        let _ = std::io::stderr().flush();
        return;
    }
    let frac = (p.overall_done as f64 / p.overall_total as f64).clamp(0.0, 1.0);
    let filled = (frac * width as f64).round() as usize;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(width - filled));
    let size = format!(
        "{} / {}",
        crate::cmd_exec::human_bytes(p.overall_done),
        crate::cmd_exec::human_bytes(p.overall_total)
    );
    let detail = p
        .message
        .as_deref()
        .map(|m| format!("  {m}"))
        .unwrap_or_default();
    eprint!(
        "\r\x1b[2K{} {:>3.0}% {bar} {size}{detail}",
        p.phase,
        frac * 100.0
    );
    let _ = std::io::stderr().flush();
}

pub fn events(ctx: &Ctx) -> Result<i32, CliError> {
    let ui = &ctx.ui;
    ctx.client
        .events(|ev| {
            if ctx.json {
                println!("{}", serde_json::to_string(&ev).unwrap());
                return;
            }
            let clock = clock_time(ev.at_ms);
            let kind = ui.dim(&format!("{:<16}", ev.kind));
            let name = ev
                .vm_name
                .as_deref()
                .map(|n| ui.bold(n))
                .unwrap_or_default();
            let state = ev.state.map(|s| ui.state(s)).unwrap_or_default();
            let msg = ev.message.as_deref().map(|m| ui.dim(m)).unwrap_or_default();
            println!("{}  {}  {}  {}  {}", ui.dim(&clock), kind, name, state, msg);
        })
        .map_err(CliError::from_client)?;
    Ok(0)
}

fn clock_time(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    let local_offset = 0; // UTC keeps output stable in tests and pipes.
    let t = secs + local_offset;
    format!("{:02}:{:02}:{:02}", (t / 3600) % 24, (t / 60) % 60, t % 60)
}

pub fn daemon(
    ctx: &Ctx,
    socket: &std::path::Path,
    args: crate::DaemonArgs,
) -> Result<i32, CliError> {
    match args.cmd.unwrap_or(crate::DaemonCmd::Status) {
        crate::DaemonCmd::Status => status(ctx, socket),
        crate::DaemonCmd::Start => start(ctx, socket),
        crate::DaemonCmd::Stop => stop(ctx, socket),
        crate::DaemonCmd::Restart => {
            let _ = stop_inner(socket);
            start(ctx, socket)
        }
        crate::DaemonCmd::Install => install(ctx, socket),
        crate::DaemonCmd::Uninstall => {
            let removed = daemon::uninstall_agent()?;
            if removed {
                ctx.ui.say(&format!(
                    "{} {}",
                    ctx.ui.green("✓"),
                    ctx.ui.dim("launchd agent removed")
                ));
            } else {
                ctx.ui.say(&ctx.ui.dim("no launchd agent installed"));
            }
            Ok(0)
        }
        crate::DaemonCmd::Config(args) => config(ctx, args),
    }
}

fn status(ctx: &Ctx, socket: &std::path::Path) -> Result<i32, CliError> {
    match daemon::connect_if_running(socket) {
        Some(client) => {
            let info = client.info().map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&info);
            }
            ctx.ui.say(&format!(
                "{} flintvmd {}  pid {} · up {} · {}",
                ctx.ui.green("●"),
                ctx.ui.dim(&info.version),
                info.pid,
                format_uptime(info.uptime_s),
                crate::cmd_vm::shorten(&info.socket)
            ));
            let vmm = match &info.vmm.version {
                Some(v) => format!("{} {v}", info.vmm.backend),
                None => info.vmm.backend.clone(),
            };
            ctx.ui.say(&format!(
                "  {} · {} of {} memory in use",
                vmm,
                format_mib(info.used_mib),
                format_mib(info.budget_mib)
            ));
            Ok(0)
        }
        None => {
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({"running": false, "socket": socket})
                );
            } else {
                ctx.ui.say(&format!(
                    "{} flintvmd is not running ({})",
                    ctx.ui.dim("○"),
                    crate::cmd_vm::shorten(&socket.display().to_string())
                ));
                ctx.ui.status(
                    &ctx.ui
                        .dim("start it with `flintvm daemon start` (or any flintvm command)"),
                );
            }
            Ok(1)
        }
    }
}

fn start(ctx: &Ctx, socket: &std::path::Path) -> Result<i32, CliError> {
    if let Some(client) = daemon::connect_if_running(socket) {
        let info = client.info().map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} flintvmd already running (pid {})",
                ctx.ui.dim("●"),
                info.pid
            ));
        }
        return Ok(0);
    }
    // Only the owned store's daemon is ours to start; another socket belongs
    // to a daemon with its own data dir and launchd job.
    if !daemon::is_owned(socket) {
        return Err(daemon::not_answering(socket));
    }
    // If our launchd agent serves this socket, let launchd own the process.
    if daemon::agent_serves(socket) && try_launchd_start(socket) {
        let info = flint_client::wait_for_daemon(socket, Duration::from_secs(10))
            .map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} flintvmd started by launchd  pid {} · {}",
                ctx.ui.green("✓"),
                info.pid,
                crate::cmd_vm::shorten(&info.socket)
            ));
        }
        refresh_plugins(ctx);
        return Ok(0);
    }
    // A stale socket from a crashed daemon would block bind; a live one stays.
    daemon::prepare_spawn(socket)?;
    let t0 = Instant::now();
    let pid = daemon::spawn_detached(socket)?;
    match flint_client::wait_for_daemon(socket, Duration::from_secs(10)) {
        Ok(info) => {
            if ctx.json {
                return ctx.by_json(&info);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} flintvmd started  pid {} · {} · {}",
                    ctx.ui.green("✓"),
                    pid,
                    crate::cmd_vm::shorten(&info.socket),
                    ctx.ui.dim(&format!(
                        "ready in {}",
                        format_ms(t0.elapsed().as_millis() as u64)
                    ))
                ));
            }
            refresh_plugins(ctx);
            Ok(0)
        }
        Err(e) => Err(
            CliError::new(format!("flintvmd did not start (pid {pid})")).hint(format!(
                "{} — see {}",
                e.hint().unwrap_or("check the daemon log"),
                crate::cmd_vm::shorten(&daemon::log_path().display().to_string())
            )),
        ),
    }
}

/// `kickstart -k` restarts our agent's daemon (SIGTERM first): callers check
/// `daemon::agent_serves(socket)`, so it is never another store's.
/// A (re)started flintvmd: plugin services still running an older launcher
/// (an upgrade replaced flintvm under them) restart now, like `flintvm
/// plugin restart`. Best effort; problems are warnings.
fn refresh_plugins(ctx: &Ctx) {
    // Plugins live in the default store only.
    // (Test builds keep plugins in their test data dir.)
    if flint_api::env::is_set("DATA_DIR") && !cfg!(feature = "plugin-test-hooks") {
        return;
    }
    if let Err(e) = crate::cmd_plugin::restart_stale(ctx, false) {
        eprintln!(
            "{} checking plugin services failed: {} (run `flintvm plugin restart --stale`)",
            ctx.ui.yellow("warning:"),
            e.message
        );
    }
}

fn try_launchd_start(socket: &std::path::Path) -> bool {
    let uid = unsafe { libc::getuid() };
    let _ = std::process::Command::new("launchctl")
        .args([
            "kickstart",
            "-k",
            &format!("gui/{uid}/com.flintvm.flintvmd"),
        ])
        .output();
    flint_client::wait_for_daemon(socket, Duration::from_secs(8)).is_ok()
}

fn stop(ctx: &Ctx, socket: &std::path::Path) -> Result<i32, CliError> {
    match stop_inner(socket)? {
        true => {
            if !ctx.quiet {
                ctx.ui
                    .say(&format!("{} flintvmd stopped", ctx.ui.green("✓")));
            }
            Ok(0)
        }
        false => {
            if !ctx.quiet {
                ctx.ui.say(&ctx.ui.dim("flintvmd is not running"));
            }
            Ok(0)
        }
    }
}

fn stop_inner(socket: &std::path::Path) -> Result<bool, CliError> {
    let Some(client) = daemon::connect_if_running(socket) else {
        return Ok(false);
    };
    // The pid of the daemon answering on *this* socket. Never a pid file: the
    // default store's names another daemon (or a reused pid) when `socket`
    // belongs to someone else.
    let pid = client.info().ok().map(|i| i.pid);
    client.shutdown().map_err(CliError::from_client)?;
    let stopped = daemon::wait_down(socket, Duration::from_secs(5));
    if !stopped && let Some(pid) = pid.and_then(signalable) {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    Ok(true)
}

/// A pid it is sane to signal: not 0 (our group), 1 or ourselves.
fn signalable(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    (pid > 1 && pid as u32 != std::process::id()).then_some(pid)
}

fn install(ctx: &Ctx, socket: &std::path::Path) -> Result<i32, CliError> {
    // The one launchd agent (com.flintvm.flintvmd) runs the default store; it
    // must not be pointed at another store's socket or data dir.
    if !daemon::is_owned(socket) || flint_api::env::is_set("DATA_DIR") {
        return Err(CliError::new(
            "`flintvm daemon install` sets up launchd for your default store (~/.flintvm) only",
        )
        .hint("drop --socket, FLINTVM_SOCKET and FLINTVM_DATA_DIR; another store needs its own launchd job"));
    }
    // Hand the running daemon over to launchd instead of leaving two processes
    // fighting over the socket.
    if daemon::connect_if_running(socket).is_some() {
        let _ = stop_inner(socket);
        daemon::wait_down(socket, Duration::from_secs(5));
    }
    let path = daemon::install_agent(socket, &ctx.ui)?;
    match flint_client::wait_for_daemon(socket, Duration::from_secs(10)) {
        Ok(info) => {
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} launchd agent installed  {}",
                    ctx.ui.green("✓"),
                    ctx.ui
                        .dim(&crate::cmd_vm::shorten(&path.display().to_string()))
                ));
                ctx.ui.say(&format!(
                    "  flintvmd pid {} will start at login · socket {}",
                    info.pid,
                    crate::cmd_vm::shorten(&info.socket)
                ));
            }
            Ok(0)
        }
        Err(e) => Err(
            CliError::new("launchd agent installed, but flintvmd did not answer").hint(format!(
                "{} — check `launchctl print gui/$UID/com.flintvm.flintvmd`",
                e.hint().unwrap_or("see the daemon log")
            )),
        ),
    }
}

fn config(ctx: &Ctx, args: crate::ConfigArgs) -> Result<i32, CliError> {
    match args.action.unwrap_or(crate::ConfigCmd::Ls) {
        crate::ConfigCmd::Ls => {
            let cfg = daemon::get_config();
            println!("{}", serde_json::to_string_pretty(&cfg).unwrap());
            Ok(0)
        }
        crate::ConfigCmd::Get { key } => {
            let cfg = daemon::get_config();
            let key = key.replace('-', "_");
            match cfg.get(&key) {
                Some(v) => {
                    println!(
                        "{}",
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    );
                    Ok(0)
                }
                None => Err(CliError::new(format!("{key} is not set"))
                    .hint("`flintvm daemon config ls` shows the file")),
            }
        }
        crate::ConfigCmd::Set { key, value } => {
            let rendered = daemon::set_config(&key, &value)?;
            if !ctx.quiet {
                ctx.ui
                    .say(&format!("{} {key} = {rendered}", ctx.ui.green("✓")));
                ctx.ui.status(
                    &ctx.ui
                        .dim("restart flintvmd for this to take effect: `flintvm daemon restart`"),
                );
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_real_other_pids_are_signalled() {
        assert_eq!(super::signalable(0), None, "0 is our process group");
        assert_eq!(super::signalable(1), None);
        assert_eq!(super::signalable(std::process::id()), None);
        assert_eq!(super::signalable(u32::MAX), None, "-1 is every process");
        assert_eq!(super::signalable(4242), Some(4242));
    }
}
