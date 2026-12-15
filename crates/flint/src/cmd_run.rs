//! `flintvm run`: create + boot, then the image command, a command you passed, or
//! a shell.

use std::io::{IsTerminal, Read, Write};
use std::time::Instant;

use flint_api::{CreateVmRequest, ExecRequest, VmInfo, format_mib, format_ms, parse_size_mib};

use crate::Ctx;
use crate::error::CliError;
use crate::term;
use crate::ui::Spinner;

pub fn run(ctx: &Ctx, args: crate::RunArgs) -> Result<i32, CliError> {
    let mem_mib = match &args.mem {
        Some(m) => {
            Some(parse_size_mib(m).map_err(|e| CliError::new(e).hint("examples: 512m, 1g, 2048"))?)
        }
        None => None,
    };
    let ports = crate::publish::parse_many(&args.ports)?;
    let env = crate::parse_kv(&args.env)?;
    let labels = crate::parse_kv(&args.labels)?;
    let volumes = parse_volumes(&args.volumes)?;

    let entrypoint = args.entrypoint.as_ref().map(|s| {
        if s.is_empty() {
            Vec::new()
        } else {
            vec![s.clone()]
        }
    });
    let req = CreateVmRequest {
        disk_gib: args.disk,
        image: args.image.clone(),
        name: args.name.clone(),
        cpus: args.cpus,
        mem_mib,
        env,
        ports,
        labels,
        cmd: args.cmd.clone(),
        entrypoint,
        // Foreground `flintvm run` stays as today (it execs the command itself);
        // the supervised service is a detached `-d` feature unless disabled.
        no_cmd: args.no_cmd || !args.detach,
        restart: args.restart,
        start: Some(true),
        parent: None,
        net: args.net.clone(),
        network: args.network.clone(),
        aliases: args.aliases.clone(),
        kernel: None,
        rootfs: None,
        volumes,
        idle_secs: args.idle,
    };

    if let Some(image) = args.image.as_deref() {
        crate::cmd_build::ensure_agent_for_run(ctx, image)?;
    }

    let t0 = Instant::now();
    let mut spinner = Some(Spinner::start("booting VM", &ctx.ui));
    let vm = match ctx.client.create_vm(&req) {
        Ok(vm) => vm,
        Err(e) => {
            // Docker-like auto-pull: a missing image is not an error worth
            // teaching the user about; fetch it and retry once.
            if e.status() == Some(404) {
                if let Some(s) = spinner.take() {
                    s.stop();
                }
                crate::cmd_system::pull_missing(ctx, req.image.as_deref())?;
                ctx.client.create_vm(&req).map_err(CliError::from_client)?
            } else {
                return Err(CliError::from_client(e));
            }
        }
    };
    let boot_ms = vm
        .boot_ms
        .unwrap_or_else(|| t0.elapsed().as_millis() as u64);
    if let Some(s) = spinner.take() {
        s.stop();
    }
    banner(ctx, &vm, boot_ms);

    if args.detach {
        if args.timings {
            print_create_timings(ctx, &vm);
        }
        print_expose_hint(ctx, &vm);
        if !ctx.quiet && !ctx.json {
            println!("{}", vm.name);
        }
        if ctx.json {
            return ctx.by_json(&vm);
        }
        return Ok(0);
    }

    let explicit = !args.cmd.is_empty();
    // No CMD runs the image's entrypoint+cmd through the agent's image_exec
    // (Docker semantics). An image with no command gets a shell.
    let image_mode = !explicit && !vm.cmd.is_empty();
    let mut argv = if image_mode {
        Vec::new()
    } else if explicit {
        args.cmd.clone()
    } else {
        vm.cmd.clone()
    };
    if argv.is_empty() && !image_mode {
        argv = vec![flint_api::env::var("SHELL").unwrap_or_else(|| "/bin/sh".into())];
    }
    let tty = args.tty
        || (!explicit && std::io::stdin().is_terminal() && std::io::stdout().is_terminal());

    let exec_start = Instant::now();
    let result: Result<i32, CliError> = if tty {
        attach(ctx, &vm, &argv, image_mode, args.keep)
    } else {
        let stdin: Option<Box<dyn Read + Send>> = if std::io::stdin().is_terminal() {
            None
        } else {
            Some(Box::new(std::io::stdin()))
        };
        exec_stream(ctx, &vm, &argv, stdin, image_mode, args.keep)
    };

    let exec_ms = exec_start.elapsed().as_millis() as u64;
    let exit = match result {
        Ok(code) => code,
        Err(e) => {
            // Return before cleanup: an infrastructure/agent error keeps the VM
            // so its console can be inspected.
            ctx.ui.warn(&format!(
                "VM {} kept for inspection — `flintvm logs {}` · `flintvm rm {}`",
                vm.name, vm.name, vm.name
            ));
            return Err(e);
        }
    };
    if args.timings {
        print_create_timings(ctx, &vm);
        if !ctx.quiet {
            eprintln!(
                "{}exec{:<18} {} ms",
                ctx.ui.dim("  "),
                ctx.ui.dim(""),
                exec_ms
            );
        }
    }

    let total = t0.elapsed().as_millis() as u64;
    if !args.keep {
        // The daemon removes the VM after the exec stream ends (see the
        // `cleanup` flag), so the CLI returns the exit code immediately.
        if !ctx.quiet {
            ctx.ui.status(&ctx.ui.dim(&format!(
                "{} removed in the background · total {}",
                vm.name,
                format_ms(total)
            )));
        }
    } else if !ctx.quiet {
        ctx.ui.status(&ctx.ui.dim(&format!(
            "{} kept · flintvm stop {} / flintvm rm {}",
            vm.name, vm.name, vm.name
        )));
    }
    Ok(exit)
}

/// Informational OCI ExposedPorts hint: suggest `--publish` for ports the VM
/// did not map to the host.
fn print_expose_hint(ctx: &Ctx, vm: &VmInfo) {
    if ctx.quiet || ctx.json || vm.exposed_ports.is_empty() {
        return;
    }
    let mapped: std::collections::HashSet<u16> = vm.ports.iter().map(|p| p.guest).collect();
    let unmapped: Vec<String> = vm
        .exposed_ports
        .iter()
        .filter(|ep| {
            ep.split('/')
                .next()
                .and_then(|p| p.parse::<u16>().ok())
                .is_some_and(|p| !mapped.contains(&p))
        })
        .cloned()
        .collect();
    if unmapped.is_empty() {
        return;
    }
    let first = unmapped[0].split('/').next().unwrap_or("80");
    eprintln!(
        "{} image exposes {}; publish it with `--publish HOST:{}` (e.g. `-p 8080:{}`)",
        ctx.ui.dim("hint:"),
        unmapped.join(", "),
        first,
        first
    );
}

fn banner(ctx: &Ctx, vm: &VmInfo, boot_ms: u64) {
    if ctx.quiet || ctx.json {
        return;
    }
    let check = ctx.ui.green("✓");
    let name = ctx.ui.bold(&vm.name);
    let short_image = short_image_ref(&vm.image);
    let mut meta = format!(
        "{short_image} · {} vCPU · {}",
        vm.cpus,
        format_mib(vm.mem_mib)
    );
    if let Some(net) = &vm.net
        && net != "none"
    {
        meta.push_str(&format!(" · net {net}"));
    }
    if let Some(network) = &vm.network {
        let ip = vm
            .network_ip
            .as_deref()
            .map(|ip| format!(" {ip}"))
            .unwrap_or_default();
        meta.push_str(&format!(" · network {network}{ip}"));
    }
    if !vm.ports.is_empty() {
        let ports: Vec<String> = vm.ports.iter().map(|p| p.to_string()).collect();
        meta.push_str(&format!(" · -p {}", ports.join(" ")));
    }
    let meta = ctx.ui.dim(&meta);
    let boot = ctx.ui.cyan(&format!("booted in {}", format_ms(boot_ms)));
    eprintln!("{check} {name}  {meta}  {boot}");
}

fn attach(
    ctx: &Ctx,
    vm: &VmInfo,
    argv: &[String],
    image_mode: bool,
    keep: bool,
) -> Result<i32, CliError> {
    if !vm.agent {
        return Err(no_agent(vm));
    }
    let (rows, cols) = term::size();
    let req = ExecRequest {
        argv: argv.to_vec(),
        tty: true,
        rows: Some(rows),
        cols: Some(cols),
        image_exec: image_mode,
        cleanup: !keep,
        ..Default::default()
    };
    let session = ctx
        .client
        .shell(&vm.name, &req)
        .map_err(CliError::from_client)?;
    term::attach(session, &ctx.ui)?;
    Ok(0)
}

fn exec_stream(
    ctx: &Ctx,
    vm: &VmInfo,
    argv: &[String],
    stdin: Option<Box<dyn Read + Send>>,
    image_mode: bool,
    keep: bool,
) -> Result<i32, CliError> {
    if !vm.agent {
        return Err(no_agent(vm));
    }
    let req = ExecRequest {
        argv: argv.to_vec(),
        image_exec: image_mode,
        cleanup: !keep,
        ..Default::default()
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let mut broken_pipe = false;
    let mut agent_error: Option<String> = None;
    let mut on = |ev| match ev {
        flint_api::ExecEvent::Stdout(data) => {
            if !broken_pipe && out.write_all(&data).is_err() {
                broken_pipe = true;
            }
            let _ = out.flush();
        }
        flint_api::ExecEvent::Stderr(data) => {
            if !broken_pipe && err.write_all(&data).is_err() {
                broken_pipe = true;
            }
            let _ = err.flush();
        }
        flint_api::ExecEvent::Error(msg) => agent_error = Some(msg),
        flint_api::ExecEvent::Exit { .. } => {}
    };
    let status = ctx
        .client
        .exec_streaming(&vm.name, &req, stdin, &mut on)
        .map_err(CliError::from_client)?;
    let _ = out.flush();
    let _ = err.flush();
    if let Some(msg) = agent_error {
        return Err(
            CliError::new(msg).hint(format!("`flintvm logs {}` shows the console", vm.name))
        );
    }
    Ok(if broken_pipe { 0 } else { status.code() })
}

fn print_create_timings(ctx: &Ctx, vm: &VmInfo) {
    if ctx.quiet {
        return;
    }
    let Some(t) = &vm.timings else { return };
    let row = |label: &str, ms: u64| eprintln!("  {label:<18} {ms} ms");
    eprintln!("{}", ctx.ui.dim("create timings"));
    row("image", t.image_ms);
    row("disk clone", t.disk_clone_ms);
    row("db insert", t.db_insert_ms);
    row("vmm spawn", t.spawn_ms);
    row("vmm running", t.vmm_running_ms);
    row("agent ready", t.agent_ready_ms);
    row("finalize", t.finalize_ms);
    row("boot total", t.boot_ms);
}

/// `docker.io/library/alpine:latest` -> `alpine:latest`, for the one-line banner.
fn short_image_ref(image: &str) -> String {
    let mut s = image.strip_prefix("docker.io/").unwrap_or(image);
    if let Some(rest) = s.strip_prefix("library/") {
        s = rest;
    }
    s.to_string()
}

fn no_agent(vm: &VmInfo) -> CliError {
    CliError::new(format!("VM {} has no reachable guest agent", vm.name)).hint(format!(
        "the VM is running — `flintvm logs {}` shows the console; the image may need pulling again",
        vm.name
    ))
}

/// Parse `-v HOST:GUEST[:ro]` into the API volume shape. Relative host paths
/// are resolved against the caller's working directory (the daemon's cwd may
/// be the data dir).
fn parse_volumes(specs: &[String]) -> Result<Vec<flint_api::Volume>, CliError> {
    let mut out = Vec::new();
    for spec in specs {
        let (rest, read_only) = match spec.rsplit_once(':') {
            Some((r, "ro")) => (r, true),
            _ => (spec.as_str(), false),
        };
        let (host, guest) = rest.rsplit_once(':').ok_or_else(|| {
            CliError::new(format!("invalid --volume {spec:?}"))
                .hint("use HOST:GUEST or HOST:GUEST:ro, e.g. -v ./repo:/work")
        })?;
        if host.is_empty() || guest.is_empty() {
            return Err(CliError::new(format!("invalid --volume {spec:?}"))
                .hint("use HOST:GUEST or HOST:GUEST:ro, e.g. -v ./repo:/work"));
        }
        let guest = if guest.starts_with('/') {
            guest.to_string()
        } else {
            format!("/{guest}")
        };
        let host_path = std::path::Path::new(host);
        let abs = if host_path.is_absolute() {
            host_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| CliError::new(format!("current directory: {e}")))?
                .join(host_path)
        };
        let abs = std::fs::canonicalize(&abs)
            .map_err(|e| CliError::new(format!("--volume {host}: {e}")))?
            .display()
            .to_string();
        out.push(flint_api::Volume {
            host: abs,
            guest,
            read_only,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_volume_specs() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().display().to_string();
        let vols = parse_volumes(&[format!("{h}:/work"), format!("{h}:/src:ro")]).unwrap();
        assert_eq!(vols.len(), 2);
        assert_eq!(vols[0].guest, "/work");
        assert!(!vols[0].read_only);
        assert_eq!(vols[1].guest, "/src");
        assert!(vols[1].read_only);
        assert!(
            vols[0]
                .host
                .ends_with(dir.path().file_name().unwrap().to_str().unwrap())
        );
        assert!(parse_volumes(&["/no/colon".to_string()]).is_err());
    }
}
