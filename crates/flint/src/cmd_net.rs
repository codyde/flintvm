//! Network egress policy and audit log (`flint net log|policy`).

use flint_api::format_age;

use crate::error::CliError;
use crate::ui::Table;
use crate::{Ctx, NetArgs, NetCmd, NetLogArgs, NetPolicyArgs};

pub fn net(ctx: &Ctx, args: NetArgs) -> Result<i32, CliError> {
    match args.cmd {
        NetCmd::Log(a) => log(ctx, a),
        NetCmd::Policy(a) => policy(ctx, a),
    }
}

fn log(ctx: &Ctx, args: NetLogArgs) -> Result<i32, CliError> {
    let v = ctx
        .client
        .net_log(&args.name, args.since, args.limit)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&v);
    }
    let entries = v
        .get("entries")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default();
    if entries.is_empty() {
        ctx.ui
            .say("no network activity recorded (the VM must be running under `--net user`)");
        return Ok(0);
    }
    let now = flint_net_now_ms();
    let mut t = Table::new(&[
        "SEQ",
        "AGE",
        "ACTION",
        "PROTO",
        "DESTINATION",
        "DOMAIN",
        "REASON",
        "TX",
        "RX",
    ])
    .right_align(&[0, 1, 7, 8]);
    for e in entries {
        let at = e.get("at_ms").and_then(|x| x.as_u64()).unwrap_or(now) as i64;
        let action = e.get("action").and_then(|x| x.as_str()).unwrap_or("?");
        let action = if action == "allow" {
            ctx.ui.green("allow")
        } else {
            ctx.ui.red("deny")
        };
        let ip = e.get("ip").and_then(|x| x.as_str()).unwrap_or("");
        let port = e.get("port").and_then(|x| x.as_u64()).unwrap_or(0);
        t.row(vec![
            e.get("seq")
                .and_then(|x| x.as_u64())
                .unwrap_or(0)
                .to_string(),
            format!("{} ago", format_age(at, now as i64)),
            action,
            e.get("proto")
                .and_then(|x| x.as_str())
                .unwrap_or("?")
                .to_string(),
            if ip.is_empty() {
                "-".to_string()
            } else {
                format!("{ip}:{port}")
            },
            e.get("domain")
                .and_then(|x| x.as_str())
                .unwrap_or("-")
                .to_string(),
            e.get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            crate::cmd_exec::human_bytes(e.get("bytes_tx").and_then(|x| x.as_u64()).unwrap_or(0)),
            crate::cmd_exec::human_bytes(e.get("bytes_rx").and_then(|x| x.as_u64()).unwrap_or(0)),
        ]);
    }
    ctx.ui.say(&t.render());
    let stored = v.get("stored").and_then(|x| x.as_u64()).unwrap_or(0);
    let dropped = v.get("dropped").and_then(|x| x.as_u64()).unwrap_or(0);
    if dropped > 0 {
        ctx.ui.say(&format!(
            "{}",
            ctx.ui.dim(&format!(
                "{stored} entries kept, {dropped} older entries dropped"
            ))
        ));
    }
    Ok(0)
}

fn policy(ctx: &Ctx, args: NetPolicyArgs) -> Result<i32, CliError> {
    let v = match &args.spec {
        Some(spec) => ctx
            .client
            .set_net_policy(&args.name, &serde_json::json!({ "spec": spec }))
            .map_err(CliError::from_client)?,
        None => ctx
            .client
            .net_policy(&args.name)
            .map_err(CliError::from_client)?,
    };
    if ctx.json {
        return ctx.by_json(&v);
    }
    let policy = v.get("policy").unwrap_or(&v);
    let summary = policy
        .get("summary")
        .and_then(|s| s.as_str())
        .unwrap_or("?");
    let generation = policy
        .get("generation")
        .and_then(|g| g.as_u64())
        .unwrap_or(0);
    ctx.ui.say(&format!(
        "{} {}  policy {}  {}",
        ctx.ui.green("✓"),
        ctx.ui.bold(&args.name),
        ctx.ui.cyan(summary),
        ctx.ui.dim(&format!("generation {generation}"))
    ));
    if let Some(domains) = policy
        .get("allow")
        .and_then(|a| a.get("domains"))
        .and_then(|d| d.as_array())
        && !domains.is_empty()
    {
        let list: Vec<String> = domains
            .iter()
            .filter_map(|d| d.as_str().map(str::to_string))
            .collect();
        ctx.ui.say(&format!(
            "  domains: {}",
            if list.len() > 12 {
                format!("{} … (+{} more)", list[..12].join(", "), list.len() - 12)
            } else {
                list.join(", ")
            }
        ));
    }
    if let Some(cidrs) = policy
        .get("allow")
        .and_then(|a| a.get("cidrs"))
        .and_then(|c| c.as_array())
        && !cidrs.is_empty()
    {
        let list: Vec<String> = cidrs
            .iter()
            .filter_map(|c| c.as_str().map(str::to_string))
            .collect();
        ctx.ui.say(&format!("  cidrs:   {}", list.join(", ")));
    }
    Ok(0)
}

/// Wall-clock milliseconds since the epoch (the audit entries' time base).
fn flint_net_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
