//! `flint run`: create + boot, then a shell or a command.

use std::io::{IsTerminal, Read, Write};
use std::time::Instant;

use flint_api::{CreateVmRequest, ExecRequest, PortMapping, VmInfo, format_mib, format_ms, parse_size_mib};

use crate::Ctx;
use crate::error::CliError;
use crate::term;
use crate::ui::Spinner;

pub fn run(ctx: &Ctx, args: crate::RunArgs) -> Result<i32, CliError> {
    let mem_mib = match &args.mem {
        Some(m) => Some(
            parse_size_mib(m)
                .map_err(|e| CliError::new(e).hint("examples: 512m, 1g, 2048"))?,
        ),
        None => None,
    };
    let mut ports = Vec::new();
    for p in &args.ports {
        ports.push(
            p.parse::<PortMapping>()
                .map_err(|e| CliError::new(e).hint("use -p HOST:GUEST, e.g. -p 8080:80"))?,
        );
    }
    let env = crate::parse_kv(&args.env)?;
    let labels = crate::parse_kv(&args.labels)?;

    if args.detach && !args.cmd.is_empty() {
        return Err(CliError::new("--detach cannot run a command")
            .hint("use `flint run -d` to boot, then `flint exec NAME -- CMD`"));
    }
    let req = CreateVmRequest {
        image: args.image.clone(),
        name: args.name.clone(),
        cpus: args.cpus,
        mem_mib,
        env,
        ports,
        labels,
        cmd: args.cmd.clone(),
        start: Some(true),
        parent: None,
        kernel: None,
        rootfs: None,
    };

    let t0 = Instant::now();
    let spinner = Spinner::start("booting VM", &ctx.ui);
    let vm = ctx
        .client
        .create_vm(&req)
        .map_err(CliError::from_client)?;
    let boot_ms = vm
        .boot_ms
        .unwrap_or_else(|| t0.elapsed().as_millis() as u64);
    spinner.stop();
    banner(ctx, &vm, boot_ms);

    if args.detach {
        if !ctx.quiet && !ctx.json {
            println!("{}", vm.name);
        }
        if ctx.json {
            return ctx.by_json(&vm);
        }
        return Ok(0);
    }

    if !vm.agent {
        return Err(CliError::new(format!(
            "{} booted, but this image has no guest agent, so flint cannot attach a shell or exec",
            vm.name
        ))
        .hint(format!(
            "the VM is running: `flint logs {}`, `flint snapshot {}`, `flint stop {}`; boot without attaching with `flint run -d`",
            vm.name, vm.name, vm.name
        )));
    }

    let shell = default_shell();
    let interactive = args.cmd.is_empty();
    let keep = args.keep;

    let result: Result<i32, CliError> = if interactive && args.tty {
        // Explicit TTY with no command is the same as the default shell.
        attach_shell(ctx, &vm, &shell, None)
    } else if interactive {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            attach_shell(ctx, &vm, &shell, None)
        } else {
            // Piped stdin: behave like `sh` reading a script.
            let mut stdin = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut stdin);
            exec_stream(ctx, &vm, &shell, Some(stdin), None)
        }
    } else if args.tty {
        attach_shell(ctx, &vm, &args.cmd, None)
    } else {
        let piped = if !std::io::stdin().is_terminal() {
            let mut buf = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut buf);
            Some(buf)
        } else {
            None
        };
        exec_stream(ctx, &vm, &args.cmd, piped, None)
    };

    let exit = match result {
        Ok(code) => code,
        Err(e) => {
            // Return before the cleanup below: an infrastructure error keeps the
            // VM so its console can be inspected.
            ctx.ui.warn(&format!(
                "VM {} kept for inspection — `flint logs {}` · `flint rm {}`",
                vm.name, vm.name, vm.name
            ));
            return Err(e);
        }
    };

    if !keep {
        match ctx.client.remove_vm(&vm.name, true) {
            Ok(()) => ctx.ui.status(&ctx.ui.dim(&format!(
                "{} removed · total {}",
                vm.name,
                format_ms(t0.elapsed().as_millis() as u64)
            ))),
            Err(e) => ctx.ui.warn(&format!(
                "could not remove {}: {} (flint rm -f {})",
                vm.name, e, vm.name
            )),
        }
    } else if !ctx.quiet {
        ctx.ui
            .status(&ctx.ui.dim(&format!("{} kept · flint stop {} / flint rm {}", vm.name, vm.name, vm.name)));
    }
    Ok(exit)
}

fn banner(ctx: &Ctx, vm: &VmInfo, boot_ms: u64) {
    if ctx.quiet || ctx.json {
        return;
    }
    let check = ctx.ui.green("✓");
    let name = ctx.ui.bold(&vm.name);
    let meta = ctx.ui.dim(&format!(
        "{} · {} vCPU · {}",
        vm.image,
        vm.cpus,
        format_mib(vm.mem_mib)
    ));
    let boot = ctx.ui.cyan(&format!("booted in {}", format_ms(boot_ms)));
    eprintln!("{check} {name}  {meta}  {boot}");
}

fn default_shell() -> Vec<String> {
    let shell = std::env::var("FLINT_SHELL").unwrap_or_else(|_| "/bin/sh".into());
    vec![shell]
}

fn attach_shell(ctx: &Ctx, vm: &VmInfo, argv: &[String], workdir: Option<&str>) -> Result<i32, CliError> {
    let (rows, cols) = term::size();
    let req = ExecRequest {
        argv: argv.to_vec(),
        tty: true,
        rows: Some(rows),
        cols: Some(cols),
        cwd: workdir.map(str::to_string),
        ..Default::default()
    };
    let session = ctx.client.shell(&vm.name, &req).map_err(CliError::from_client)?;
    term::attach(session, &ctx.ui)?;
    Ok(0)
}

fn exec_stream(
    ctx: &Ctx,
    vm: &VmInfo,
    argv: &[String],
    stdin: Option<Vec<u8>>,
    workdir: Option<&str>,
) -> Result<i32, CliError> {
    let req = ExecRequest {
        argv: argv.to_vec(),
        stdin: stdin.map(|b| flint_api::b64_encode(&b)),
        cwd: workdir.map(str::to_string),
        ..Default::default()
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let mut broken_pipe = false;
    let mut agent_error: Option<String> = None;
    let status = ctx
        .client
        .exec(&vm.name, &req, |ev| match ev {
            flint_api::ExecEvent::Stdout(data) => {
                if !broken_pipe && out.write_all(&data).is_err() {
                    broken_pipe = true;
                }
            }
            flint_api::ExecEvent::Stderr(data) => {
                if !broken_pipe && err.write_all(&data).is_err() {
                    broken_pipe = true;
                }
            }
            flint_api::ExecEvent::Error(msg) => agent_error = Some(msg),
            flint_api::ExecEvent::Exit { .. } => {}
        })
        .map_err(CliError::from_client)?;
    let _ = out.flush();
    let _ = err.flush();
    if let Some(msg) = agent_error {
        return Err(CliError::new(msg)
            .hint(format!("`flint logs {}` shows the console", vm.name)));
    }
    if broken_pipe {
        // Downstream (`head`, `grep -q`) closed the pipe: normal Unix exit.
        return Ok(0);
    }
    Ok(status.code())
}
