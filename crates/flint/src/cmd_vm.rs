//! VM inspection and lifecycle commands.

use flint_api::{VmInfo, VmList, VmState, format_age, format_mib, format_ms};

use crate::Ctx;
use crate::error::CliError;
use crate::ui::Table;

pub fn ls(ctx: &Ctx, args: crate::LsArgs) -> Result<i32, CliError> {
    // `--filter label=k=v` asks the daemon; state filters stay client-side.
    let (label_filter, state_filter) = match args.filter.as_deref() {
        Some(filter) => match filter
            .strip_prefix("label=")
            .and_then(|s| s.split_once('='))
        {
            Some((k, v)) => (
                std::collections::BTreeMap::from([(k.to_string(), v.to_string())]),
                None,
            ),
            None => (std::collections::BTreeMap::new(), Some(filter.to_string())),
        },
        None => (std::collections::BTreeMap::new(), None),
    };
    let mut vms = if label_filter.is_empty() {
        ctx.client.list_vms()
    } else {
        ctx.client.list_vms_with_labels(&label_filter)
    }
    .map_err(CliError::from_client)?;
    if args.running {
        vms.retain(|v| v.state.is_active());
    }
    if let Some(filter) = &state_filter {
        let wanted: VmState = filter.parse().map_err(|e: String| {
            CliError::new(e).hint("states: running, paused, stopped, error; or label=k=v")
        })?;
        vms.retain(|v| v.state == wanted);
    }
    if ctx.json {
        return ctx.by_json(&vms);
    }
    if vms.is_empty() {
        ctx.ui
            .say(&ctx.ui.dim("no VMs — create one with `flint run alpine`"));
        return Ok(0);
    }
    let headers: &[&str] = if args.wide {
        &[
            "NAME", "STATE", "IMAGE", "CPUS", "MEM", "PORTS", "AGE", "ID", "REASON",
        ]
    } else {
        &[
            "NAME", "STATE", "IMAGE", "CPUS", "MEM", "PORTS", "AGE", "ID",
        ]
    };
    let mut t = Table::new(headers).right_align(&[3, 4]);
    for vm in &vms {
        let ports = if vm.ports.is_empty() {
            ctx.ui.dim("-")
        } else {
            vm.ports
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut cells = vec![
            ctx.ui.bold(&vm.name),
            ctx.ui.vm_state(vm.state, vm.paused_reason.as_deref()),
            vm.image.clone(),
            vm.cpus.to_string(),
            format_mib(vm.mem_mib),
            ports,
            format_age(vm.created_at_ms, flint_api::now_ms()),
            ctx.ui.dim(&vm.id),
        ];
        if args.wide {
            cells.push(ctx.ui.dim(vm.last_error.as_deref().unwrap_or("")));
        }
        t.row(cells);
    }
    print!("{}", t.render());
    Ok(0)
}

pub fn start(ctx: &Ctx, args: crate::NamesArgs) -> Result<i32, CliError> {
    let mut out = Vec::new();
    for name in &args.names {
        let vm = ctx.client.start_vm(name).map_err(CliError::from_client)?;
        if vm.rng_reseed.as_deref() == Some("vmgenid-only") {
            ctx.ui.warn(&format!(
                "clone RNG reseeded by kernel VMGenID only; rebuild the image (flint pull {} --refresh) for host-entropy reseed",
                vm.image
            ));
        }
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} {}  {}",
                ctx.ui.green("✓"),
                ctx.ui.bold(&vm.name),
                ctx.ui.cyan(&format!(
                    "booted in {}",
                    format_ms(vm.boot_ms.unwrap_or_default())
                ))
            ));
        }
        out.push(vm);
    }
    if ctx.json {
        print_json(&out)?;
    }
    Ok(0)
}

pub fn stop(ctx: &Ctx, args: crate::NamesArgs) -> Result<i32, CliError> {
    let mut out = Vec::new();
    for name in &args.names {
        let vm = ctx.client.stop_vm(name).map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} {}  {}",
                ctx.ui.green("✓"),
                ctx.ui.bold(&vm.name),
                ctx.ui.dim("stopped")
            ));
        }
        out.push(vm);
    }
    if ctx.json {
        print_json(&out)?;
    }
    Ok(0)
}

pub fn pause(ctx: &Ctx, args: crate::NamesArgs) -> Result<i32, CliError> {
    for name in &args.names {
        let vm = ctx.client.pause_vm(name).map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} {}  {}",
                ctx.ui.green("✓"),
                ctx.ui.bold(&vm.name),
                ctx.ui.yellow("paused")
            ));
        }
    }
    Ok(0)
}

pub fn resume(ctx: &Ctx, args: crate::NamesArgs) -> Result<i32, CliError> {
    for name in &args.names {
        let vm = ctx.client.resume_vm(name).map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} {}  {}",
                ctx.ui.green("✓"),
                ctx.ui.bold(&vm.name),
                ctx.ui.green("resumed")
            ));
        }
    }
    Ok(0)
}

pub fn remove(ctx: &Ctx, args: crate::RmArgs) -> Result<i32, CliError> {
    for name in &args.names {
        ctx.client
            .remove_vm(name, args.force)
            .map_err(CliError::from_client)?;
        if !ctx.quiet {
            ctx.ui.say(&format!(
                "{} {}  {}",
                ctx.ui.green("✓"),
                ctx.ui.bold(name),
                ctx.ui.dim("removed")
            ));
        }
    }
    Ok(0)
}

pub fn inspect(ctx: &Ctx, args: crate::NamesArgs) -> Result<i32, CliError> {
    if args.names.len() > 1 {
        return Err(CliError::new("inspect takes one VM at a time"));
    }
    let vm = ctx
        .client
        .get_vm(&args.names[0])
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&vm);
    }
    let ui = &ctx.ui;
    let now = flint_api::now_ms();
    let mut lines: Vec<(&str, String)> = vec![
        ("name", ui.bold(&vm.name)),
        ("id", vm.id.clone()),
        ("image", vm.image.clone()),
        ("state", ui.vm_state(vm.state, vm.paused_reason.as_deref())),
        ("cpus", vm.cpus.to_string()),
        ("memory", format_mib(vm.mem_mib)),
        (
            "created",
            format!("{} ago", format_age(vm.created_at_ms, now)),
        ),
    ];
    if let Some(boot) = vm.boot_ms {
        lines.push(("boot", format_ms(boot)));
    }
    if let Some(pid) = vm.pid {
        lines.push(("pid", pid.to_string()));
    }
    if let Some(code) = vm.exit_code {
        lines.push(("exit", code.to_string()));
    }
    if let Some(secs) = vm.idle_secs {
        lines.push((
            "idle",
            if secs == 0 {
                "off".into()
            } else {
                format!("{secs}s")
            },
        ));
    }
    lines.push((
        "agent",
        if vm.agent {
            ui.green("yes")
        } else {
            ui.dim("no (bootstrap init)")
        }
        .to_string(),
    ));
    if let Some(parent) = &vm.parent {
        lines.push(("forked from", parent.clone()));
    }
    if !vm.labels.is_empty() {
        let labels: Vec<String> = vm.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        lines.push(("labels", labels.join(" ")));
    }
    if !vm.env.is_empty() {
        let env: Vec<String> = vm.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        lines.push(("env", env.join(" ")));
    }
    if let Some(net) = &vm.net {
        lines.push(("network", net.clone()));
    }
    if let Some(r) = &vm.rng_reseed {
        lines.push(("rng reseed", r.clone()));
    }
    if let Some(err) = &vm.last_error {
        lines.push(("last error", ui.red(err)));
    }
    if !vm.ports.is_empty() {
        let ports: Vec<String> = vm.ports.iter().map(|p| p.to_string()).collect();
        lines.push(("ports", ports.join(" ")));
    }
    lines.push(("dir", shorten(&vm.vm_dir)));
    lines.push(("console", shorten(&vm.console_log)));

    let width = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in lines {
        println!("{}  {}", ui.dim(&format!("{k:width$}")), v);
    }
    Ok(0)
}

pub fn shorten(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Some(rest) = path.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    path.to_string()
}

fn print_json(vms: &[VmInfo]) -> Result<(), CliError> {
    if vms.len() == 1 {
        println!("{}", serde_json::to_string_pretty(&vms[0]).unwrap());
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&VmList { vms: vms.to_vec() }).unwrap()
        );
    }
    Ok(())
}
