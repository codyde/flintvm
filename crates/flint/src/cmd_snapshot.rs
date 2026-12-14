//! Snapshots and forks.

use std::time::Instant;

use flint_api::{ForkRequest, SnapshotList, VmList, format_age, format_mib, format_ms};

use crate::Ctx;
use crate::cmd_exec::human_bytes;
use crate::error::CliError;
use crate::ui::Table;

pub fn snapshot(ctx: &Ctx, args: crate::SnapshotArgs) -> Result<i32, CliError> {
    let t0 = Instant::now();
    let snap = ctx
        .client
        .snapshot_vm(&args.name, args.snapshot_name.as_deref())
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&snap);
    }
    if !ctx.quiet {
        ctx.ui.say(&format!(
            "{} {}  snapshot {} saved in {} · {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&snap.vm_name),
            ctx.ui.bold(&snap.name),
            ctx.ui.cyan(&format_ms(t0.elapsed().as_millis() as u64)),
            ctx.ui
                .dim(&format!("{} logical", human_bytes(snap.size_bytes)))
        ));
    }
    Ok(0)
}

pub fn snapshots(ctx: &Ctx, args: crate::SnapshotsArgs) -> Result<i32, CliError> {
    match args.cmd.unwrap_or(crate::SnapshotsCmd::Ls { vm: None }) {
        crate::SnapshotsCmd::Ls { vm } => list(ctx, vm.as_deref()),
        crate::SnapshotsCmd::Rm { key } => {
            ctx.client
                .delete_snapshot(&key)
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
    }
}

fn list(ctx: &Ctx, vm: Option<&str>) -> Result<i32, CliError> {
    let snapshots = ctx
        .client
        .list_snapshots(vm)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&SnapshotList { snapshots });
    }
    if snapshots.is_empty() {
        ctx.ui.say(
            &ctx.ui
                .dim("no snapshots — take one with `flint snapshot NAME --name clean`"),
        );
        return Ok(0);
    }
    let mut t = Table::new(&["VM", "NAME", "KIND", "MEM", "SIZE (LOGICAL)", "AGE", "ID"])
        .right_align(&[3, 4]);
    for s in &snapshots {
        t.row(vec![
            ctx.ui.bold(&s.vm_name),
            s.name.clone(),
            s.kind.clone(),
            format_mib(s.mem_mib),
            human_bytes(s.size_bytes),
            format_age(s.created_at_ms, flint_api::now_ms()),
            ctx.ui.dim(&s.id),
        ]);
    }
    print!("{}", t.render());
    Ok(0)
}

pub fn fork(ctx: &Ctx, args: crate::ForkArgs) -> Result<i32, CliError> {
    let t0 = Instant::now();
    let req = ForkRequest {
        count: Some(args.count),
        name: args.name.clone(),
        start: Some(!args.no_start),
    };
    let vms = ctx
        .client
        .fork_vm(&args.source, &req)
        .map_err(CliError::from_client)?;
    let elapsed = t0.elapsed().as_millis() as u64;
    if ctx.json {
        return ctx.by_json(&VmList { vms });
    }
    let mut t = Table::new(&["NAME", "STATE", "BOOT"]).right_align(&[2]);
    for vm in &vms {
        t.row(vec![
            ctx.ui.bold(&vm.name),
            ctx.ui.state(vm.state),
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
