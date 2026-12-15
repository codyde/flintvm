//! Snapshots and forks.

use std::collections::BTreeMap;
use std::time::Instant;

use flint_api::{ForkRequest, format_age, format_mib, format_ms, parse_size_mib};

use crate::Ctx;
use crate::cmd_exec::human_bytes;
use crate::error::CliError;
use crate::ui::Table;

pub fn snapshot(ctx: &Ctx, args: crate::SnapshotArgs) -> Result<i32, CliError> {
    let labels = crate::parse_kv(&args.labels)?;
    let env = crate::parse_kv(&args.env)?;
    let t0 = Instant::now();
    let snap = ctx
        .client
        .snapshot_vm_with_hooks(
            &args.name,
            args.snapshot_name.as_deref(),
            labels,
            args.allow_secrets_in_snapshot,
            args.on_fork.clone(),
            env,
        )
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&snap);
    }
    if !ctx.quiet {
        ctx.ui.say(&format!(
            "{} {}  snapshot {} saved in {} · {} logical",
            ctx.ui.green("✓"),
            ctx.ui.bold(&snap.vm_name),
            ctx.ui.bold(&snap.name),
            ctx.ui.cyan(&format_ms(t0.elapsed().as_millis() as u64)),
            ctx.ui.dim(&human_bytes(snap.size_bytes))
        ));
    }
    Ok(0)
}

pub fn snapshots(ctx: &Ctx, args: crate::SnapshotsArgs) -> Result<i32, CliError> {
    match args.cmd.unwrap_or(crate::SnapshotsCmd::Ls {
        vm: None,
        label: Vec::new(),
    }) {
        crate::SnapshotsCmd::Ls { vm, label } => {
            let labels = crate::parse_kv(&label)?;
            list(ctx, vm.as_deref(), &labels)
        }
        crate::SnapshotsCmd::Inspect { key } => inspect(ctx, &key),
        crate::SnapshotsCmd::Rm { key, force } => {
            ctx.client
                .delete_snapshot(&key, force)
                .map_err(CliError::from_client)?;
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&key),
                    ctx.ui.dim("removed")
                ));
            }
            Ok(0)
        }
        crate::SnapshotsCmd::Prune { dry_run } => {
            let pruned = ctx
                .client
                .prune_snapshots(dry_run)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&pruned);
            }
            if pruned.is_empty() {
                ctx.ui.say(&ctx.ui.dim("nothing to prune"));
            } else {
                for name in &pruned {
                    ctx.ui.say(&format!(
                        "{} {}  {}",
                        ctx.ui.green(if dry_run { "·" } else { "✓" }),
                        ctx.ui.bold(name),
                        ctx.ui.dim(if dry_run { "would remove" } else { "removed" })
                    ));
                }
                if !ctx.quiet {
                    ctx.ui.status(&ctx.ui.dim(&format!(
                        "{} snapshot{}{}",
                        pruned.len(),
                        if pruned.len() == 1 { "" } else { "s" },
                        if dry_run {
                            " would be pruned"
                        } else {
                            " pruned"
                        }
                    )));
                }
            }
            Ok(0)
        }
    }
}

fn inspect(ctx: &Ctx, key: &str) -> Result<i32, CliError> {
    let s = ctx
        .client
        .get_snapshot(key)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&s);
    }
    let ui = &ctx.ui;
    let mut lines: Vec<(&str, String)> = vec![
        ("vm", ui.bold(&s.vm_name)),
        ("name", ui.bold(&s.name)),
        ("id", s.id.clone()),
        ("kind", s.kind.clone()),
        ("memory", format_mib(s.mem_mib)),
        ("cpus", s.cpus.to_string()),
        ("size", format!("{} logical", human_bytes(s.size_bytes))),
        (
            "created",
            format!("{} ago", format_age(s.created_at_ms, flint_api::now_ms())),
        ),
        ("image", s.image.clone()),
        ("path", crate::cmd_vm::shorten(&s.path)),
    ];
    if let Some(parent) = &s.parent {
        lines.push(("parent", parent.clone()));
    }
    if let Some(net) = &s.net {
        lines.push(("network", net.clone()));
    }
    if !s.labels.is_empty() {
        let labels: Vec<String> = s.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        lines.push(("labels", labels.join(" ")));
    }
    let width = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in lines {
        println!("{}  {}", ui.dim(&format!("{k:width$}")), v);
    }
    Ok(0)
}

fn list(ctx: &Ctx, vm: Option<&str>, labels: &BTreeMap<String, String>) -> Result<i32, CliError> {
    let snapshots = ctx
        .client
        .list_snapshots_labeled(vm, labels)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&snapshots);
    }
    if snapshots.is_empty() {
        ctx.ui.say(
            &ctx.ui
                .dim("no snapshots — take one with `flintvm snapshot NAME --name clean`"),
        );
        return Ok(0);
    }
    let mut t = Table::new(&[
        "VM",
        "NAME",
        "KIND",
        "MEM",
        "SIZE (LOGICAL)",
        "LABELS",
        "AGE",
        "ID",
    ])
    .right_align(&[3, 4]);
    for s in &snapshots {
        let labels = s
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        t.row(vec![
            ctx.ui.bold(&s.vm_name),
            s.name.clone(),
            s.kind.clone(),
            format_mib(s.mem_mib),
            human_bytes(s.size_bytes),
            if labels.is_empty() {
                ctx.ui.dim("-")
            } else {
                labels
            },
            format_age(s.created_at_ms, flint_api::now_ms()),
            ctx.ui.dim(&s.id),
        ]);
    }
    print!("{}", t.render());
    Ok(0)
}

pub fn fork(ctx: &Ctx, args: crate::ForkArgs) -> Result<i32, CliError> {
    let t0 = Instant::now();
    let labels = crate::parse_kv(&args.labels)?;
    let env = crate::parse_kv(&args.env)?;
    let mem_mib = match &args.mem {
        Some(m) => {
            Some(parse_size_mib(m).map_err(|e| CliError::new(e).hint("examples: 512m, 1g"))?)
        }
        None => None,
    };
    let ports = crate::publish::parse_for_fork(&args.ports, args.count)?;
    let req = ForkRequest {
        disk_gib: args.disk,
        count: Some(args.count),
        name: args.name.clone(),
        name_prefix: args.name_prefix.clone(),
        labels,
        cpus: args.cpus,
        mem_mib,
        start: Some(!args.no_start),
        allow_shared_writes: args.allow_shared_writes.then_some(true),
        idle_secs: args.idle,
        on_fork: args.on_fork.clone(),
        env,
        network: args.network.clone(),
        aliases: args.aliases.clone(),
        ports,
    };
    let resp = ctx
        .client
        .fork_vm(&args.source, &req)
        .map_err(CliError::from_client)?;
    let elapsed = t0.elapsed().as_millis() as u64;
    let vms = &resp.vms;
    if let Some(vm) = vms
        .iter()
        .find(|v| v.rng_reseed.as_deref() == Some("vmgenid-only"))
    {
        ctx.ui.warn(&format!(
            "clone RNG reseeded by kernel VMGenID only; rebuild the image (flintvm pull {} --refresh) for host-entropy reseed",
            vm.image
        ));
    }
    if ctx.json {
        return ctx.by_json(vms);
    }
    if args.timings && !ctx.quiet {
        let mut t = Table::new(&[
            "NAME", "TOTAL", "COPY", "DB", "SPAWN", "RUNNING", "SYNC", "FINAL",
        ])
        .right_align(&[1, 2, 3, 4, 5, 6, 7]);
        for c in &resp.timings {
            t.row(vec![
                c.name.clone(),
                format!("{} ms", c.total_ms),
                format!("{} ms", c.chain_copy_ms),
                format!("{} ms", c.db_insert_ms),
                format!("{} ms", c.spawn_ms),
                format!("{} ms", c.vmm_running_ms),
                format!("{} ms", c.agent_sync_ms),
                format!("{} ms", c.finalize_ms),
            ]);
        }
        eprint!("{}", t.render());
    }
    let mut t = Table::new(&["NAME", "STATE", "PORTS", "BOOT"]).right_align(&[3]);
    for vm in vms {
        let ports = if vm.ports.is_empty() {
            "-".to_string()
        } else {
            vm.ports
                .iter()
                .map(|p| p.spec())
                .collect::<Vec<_>>()
                .join(",")
        };
        t.row(vec![
            ctx.ui.bold(&vm.name),
            ctx.ui.state(vm.state),
            ports,
            vm.boot_ms.map(format_ms).unwrap_or_else(|| "-".into()),
        ]);
    }
    print!("{}", t.render());
    if !ctx.quiet {
        ctx.ui.status(&ctx.ui.dim(&format!(
            "forked {} VM{} from {} in {}",
            vms.len(),
            if vms.len() == 1 { "" } else { "s" },
            args.source,
            format_ms(elapsed)
        )));
    }
    Ok(0)
}
