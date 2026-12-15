//! Named userspace networks: `flintvm network create|ls|rm`.

use flint_api::format_age;

use crate::error::CliError;
use crate::ui::Table;
use crate::{Ctx, NetworkArgs, NetworkCmd};

pub fn network(ctx: &Ctx, args: NetworkArgs) -> Result<i32, CliError> {
    match args.cmd {
        NetworkCmd::Create { name } => {
            let info = ctx
                .client
                .create_network(&name)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&info);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&info.name),
                    ctx.ui.dim(&info.subnet)
                ));
            }
            Ok(0)
        }
        NetworkCmd::Ls => {
            let nets = ctx.client.list_networks().map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&nets);
            }
            if nets.is_empty() {
                ctx.ui.say("no named networks yet");
                ctx.ui
                    .say(&ctx.ui.dim("create one: flintvm network create app"));
                return Ok(0);
            }
            let now = flint_api::now_ms();
            let mut t = Table::new(&["NAME", "SUBNET", "VMS", "AGE"]).right_align(&[3]);
            for n in &nets {
                t.row(vec![
                    ctx.ui.bold(&n.name),
                    n.subnet.clone(),
                    if n.vms.is_empty() {
                        ctx.ui.dim("-")
                    } else {
                        n.vms.join(", ")
                    },
                    format_age(n.created_at_ms, now),
                ]);
            }
            ctx.ui.say(&t.render());
            Ok(0)
        }
        NetworkCmd::Rm { name } => {
            ctx.client
                .remove_network(&name)
                .map_err(CliError::from_client)?;
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  removed",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&name)
                ));
            }
            Ok(0)
        }
    }
}
