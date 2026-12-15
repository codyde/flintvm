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
            .say(&ctx.ui.dim("no VMs — create one with `flintvm run alpine`"));
        return Ok(0);
    }
    if args.tree {
        return render_tree(ctx, &vms);
    }
    let headers: &[&str] = if args.wide {
        &[
            "NAME", "FROM", "STATE", "IMAGE", "CPUS", "MEM", "PORTS", "AGE", "ID", "REASON",
        ]
    } else {
        &[
            "NAME", "FROM", "STATE", "IMAGE", "CPUS", "MEM", "PORTS", "AGE", "ID",
        ]
    };
    let mut t = Table::new(headers).right_align(&[4, 5]);
    for vm in &vms {
        let ports = if vm.ports.is_empty() {
            ctx.ui.dim("-")
        } else {
            vm.ports
                .iter()
                .map(|p| p.spec())
                .collect::<Vec<_>>()
                .join(",")
        };
        let from = match &vm.lineage {
            Some(l) => l.clone(),
            None => ctx.ui.dim("-"),
        };
        let mut cells = vec![
            ctx.ui.bold(&vm.name),
            from,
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

fn render_tree(ctx: &Ctx, vms: &[VmInfo]) -> Result<i32, CliError> {
    use std::collections::BTreeMap;
    let names: std::collections::BTreeSet<&str> = vms.iter().map(|v| v.name.as_str()).collect();
    let mut children: BTreeMap<Option<String>, Vec<&VmInfo>> = BTreeMap::new();
    for vm in vms {
        let parent = vm
            .labels
            .get("forked-from")
            .and_then(|s| s.split_once('/'))
            .map(|(p, _)| p.to_string())
            .filter(|p| names.contains(p.as_str()) && p != &vm.name);
        children.entry(parent).or_default().push(vm);
    }
    fn walk<'a>(
        parent: Option<&str>,
        depth: usize,
        children: &BTreeMap<Option<String>, Vec<&'a VmInfo>>,
        rows: &mut Vec<(&'a VmInfo, usize)>,
        seen: &mut std::collections::HashSet<&'a str>,
    ) {
        if let Some(list) = children.get(&parent.map(str::to_string)) {
            for vm in list {
                if !seen.insert(vm.name.as_str()) {
                    continue;
                }
                rows.push((vm, depth));
                walk(Some(&vm.name), depth + 1, children, rows, seen);
            }
        }
    }
    let mut ordered: Vec<(&VmInfo, usize)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    walk(None, 0, &children, &mut ordered, &mut seen);
    for vm in vms {
        if seen.insert(vm.name.as_str()) {
            ordered.push((vm, 0));
        }
    }
    let mut t = Table::new(&["NAME", "FROM", "STATE", "IMAGE", "PORTS", "AGE"]).right_align(&[5]);
    for (vm, depth) in ordered {
        let ports = if vm.ports.is_empty() {
            ctx.ui.dim("-")
        } else {
            vm.ports
                .iter()
                .map(|p| p.spec())
                .collect::<Vec<_>>()
                .join(",")
        };
        let indent = if depth == 0 {
            String::new()
        } else {
            format!("{}└─ ", "  ".repeat(depth - 1))
        };
        t.row(vec![
            format!("{indent}{}", ctx.ui.bold(&vm.name)),
            vm.lineage.clone().unwrap_or_else(|| ctx.ui.dim("-")),
            ctx.ui.vm_state(vm.state, vm.paused_reason.as_deref()),
            vm.image.clone(),
            ports,
            format_age(vm.created_at_ms, flint_api::now_ms()),
        ]);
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
                "clone RNG reseeded by kernel VMGenID only; rebuild the image (flintvm pull {} --refresh) for host-entropy reseed",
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

pub fn stop(ctx: &Ctx, args: crate::StopArgs) -> Result<i32, CliError> {
    let names = if args.all {
        let vms = ctx.client.list_vms().map_err(CliError::from_client)?;
        let live: Vec<String> = vms
            .into_iter()
            .filter(|vm| !matches!(vm.state, VmState::Stopped | VmState::Error))
            .map(|vm| vm.name)
            .collect();
        if live.is_empty() && !ctx.quiet && !ctx.json {
            ctx.ui.say(&ctx.ui.dim("no running VMs"));
        }
        live
    } else {
        args.names
    };
    let mut out = Vec::new();
    for name in &names {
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
        let snapshots = ctx
            .client
            .get_vm(name)
            .ok()
            .and_then(|vm| ctx.client.list_snapshots(Some(&vm.id)).ok())
            .unwrap_or_default();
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
            if !snapshots.is_empty() {
                let names: Vec<&str> = snapshots.iter().map(|s| s.name.as_str()).collect();
                ctx.ui.say(&format!(
                    "  removed {} snapshot{}: {}",
                    names.len(),
                    if names.len() == 1 { "" } else { "s" },
                    names.join(", ")
                ));
            }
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
    if let Some(gib) = vm.disk_gib {
        lines.push(("disk", format!("{gib} GiB")));
    }
    if let Some(boot) = vm.boot_ms {
        lines.push(("boot", format_ms(boot)));
    }
    if let Some(pid) = vm.pid {
        lines.push(("pid", pid.to_string()));
    }
    if let Some(code) = vm.exit_code {
        lines.push(("exit", code.to_string()));
    }
    if let Some(svc) = &vm.service {
        lines.push(("service", svc.status_text()));
    } else if let Some(spec) = &vm.service_spec {
        lines.push(("service", format!("starting ({})", spec.argv.join(" "))));
    }
    if !vm.cmd.is_empty() {
        lines.push(("cmd", format!("[{}]", vm.cmd.join(", "))));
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
    if let Some(lineage) = &vm.lineage {
        lines.push(("from", lineage.clone()));
    }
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
