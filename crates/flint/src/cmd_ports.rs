//! `flintvm port add|rm|ls`: live per-VM published port management.

use flint_api::PortList;

use crate::Ctx;
use crate::error::CliError;
use crate::ui::Table;

pub fn run(ctx: &Ctx, args: crate::PortArgs) -> Result<i32, CliError> {
    match args.cmd {
        crate::PortCmd::Add { vm, publish } => {
            let port = crate::publish::parse_one(&publish)?;
            let info = ctx
                .client
                .add_vm_port(&vm, &port)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&info);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&info.name),
                    ctx.ui.dim(&format!("published {}", port.spec()))
                ));
            }
            Ok(0)
        }
        crate::PortCmd::Rm { vm, host } => {
            let info = ctx
                .client
                .remove_vm_port(&vm, host)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&info);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {}  {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&info.name),
                    ctx.ui.dim(&format!("unpublished port {host}"))
                ));
            }
            Ok(0)
        }
        crate::PortCmd::Ls { vm } => {
            let PortList { ports } = ctx
                .client
                .list_vm_ports(&vm)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&ports);
            }
            if ports.is_empty() {
                println!("{}", ctx.ui.dim("no published ports"));
                return Ok(0);
            }
            let mut t = Table::new(&["PORT"]);
            for p in &ports {
                t.row(vec![p.spec()]);
            }
            print!("{}", t.render());
            Ok(0)
        }
    }
}
