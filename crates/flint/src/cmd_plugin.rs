//! `flintvm plugin …`: resolve, verify and plan publisher-hosted plugins.
//! Milestone 1 stops at the plan: nothing is executed or installed.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use flintvm_plugin::fetch::{FetchOptions, HttpsFetcher};
use flintvm_plugin::render::{self, Style};
use flintvm_plugin::{IndexSource, Request};

use crate::Ctx;
use crate::error::CliError;

#[derive(Args, Debug)]
#[command(after_help = "Examples:\n  \
    flintvm plugin install hello-agent --plan\n  \
    flintvm plugin install https://example.com/flintvm/plugin.toml --publisher-key RW… --plan\n  \
    flintvm plugin install hatchway --set host_name=studio --plan --json\n  \
    flintvm plugin ls\n\n\
    Plugins are native programs from a publisher you trust. `install --plan` shows\n\
    exactly what would be installed, computed from the signed manifest.\n\
    Docs: https://flint.hatchway.run/ (docs/plugins.md)")]
pub struct PluginArgs {
    #[command(subcommand)]
    pub cmd: PluginCmd,
}

#[derive(Subcommand, Debug)]
pub enum PluginCmd {
    /// Resolve, verify and show the install plan for a plugin (this release
    /// stops at the plan; installation arrives in a later release).
    Install(InstallArgs),
    /// List installed plugins (no network).
    #[command(visible_alias = "list")]
    Ls,
}

#[derive(Args, Debug)]
pub struct InstallArgs {
    /// A plugin name from the signed index, or the publisher's https:// manifest URL.
    #[arg(value_name = "NAME|URL")]
    pub source: String,
    /// The publisher's minisign public key (RW…) or a path to its .pub file.
    /// Required for URLs; obtain it from a source you trust.
    #[arg(long, value_name = "KEY")]
    pub publisher_key: Option<String>,
    /// Print the complete plan (argv, env, paths, grants, hashes, job
    /// definitions) without executing or installing anything.
    #[arg(long)]
    pub plan: bool,
    /// Set a declared plugin setting, KEY=VALUE (repeatable).
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub sets: Vec<String>,
}

fn plugin_error(e: flintvm_plugin::Error) -> CliError {
    let mut err = CliError::new(e.message).code(e.code);
    err.hint = e.hint;
    err
}

fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates on success.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec())
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn run(ctx: &Ctx, args: PluginArgs) -> Result<i32, CliError> {
    match args.cmd {
        PluginCmd::Install(a) => install(ctx, a),
        PluginCmd::Ls => ls(ctx),
    }
}

fn install(ctx: &Ctx, a: InstallArgs) -> Result<i32, CliError> {
    let data_dir = flint_api::data_dir();
    let sets = flintvm_plugin::plan::parse_sets(&a.sets).map_err(plugin_error)?;
    let opts = FetchOptions::from_env().map_err(plugin_error)?;
    let overrides = opts.describe();
    let progress = !ctx.json && !ctx.quiet;
    // Always shown, even with -q: these change what is trusted.
    if !overrides.is_empty() && !ctx.json {
        eprintln!(
            "{} publisher testing overrides are active: {}",
            ctx.ui.yellow("note:"),
            overrides.join("; ")
        );
    }
    let fetcher = HttpsFetcher::new(&opts).map_err(plugin_error)?;
    let launcher = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flintvm"));
    let req = Request {
        source: &a.source,
        publisher_key: a.publisher_key.as_deref(),
        sets: &sets,
        data_dir: &data_dir,
        launcher: &launcher,
        local_hostname: local_hostname(),
        flintvm_version: env!("CARGO_PKG_VERSION"),
        index: IndexSource::from_env().map_err(plugin_error)?,
        now: flintvm_plugin::index::now_unix(),
        stage: true,
        staging_parent: None,
    };
    let mut say = |msg: &str| {
        if progress {
            eprintln!("{}", ctx.ui.dim(&flintvm_plugin::text::escape(msg)));
        }
    };
    let mut outcome = flintvm_plugin::resolve(&req, &fetcher, &mut say).map_err(plugin_error)?;
    outcome.overrides = overrides;

    let not_yet = "installation arrives in a later flintvm release; nothing was executed, installed or started";
    if ctx.json {
        let mut v = serde_json::to_value(&outcome).unwrap_or_default();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("dry_run".into(), true.into());
            obj.insert("installed".into(), false.into());
            obj.insert("note".into(), not_yet.into());
        }
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        let style = Style::from_env();
        if a.plan {
            print!("{}", render::full(&outcome.plan, &outcome.digest, &style));
            println!(
                "{:<11}{} of {} artifacts downloaded to a private temporary directory, verified (size, sha256, type) and discarded",
                "Verified",
                outcome.verified.len(),
                outcome.plan.artifacts.len()
            );
        } else {
            print!("{}", render::summary(&outcome.plan, &style));
            let n = outcome.verified.len();
            println!(
                "Verified {n} artifact{}: sha256 and architecture match the signed manifest.",
                if n == 1 { "" } else { "s" }
            );
        }
        println!();
        println!("Dry run: {not_yet}.");
    }
    if a.plan {
        return Ok(0);
    }
    Err(CliError::new(format!(
        "{} was verified but not installed: {not_yet}",
        outcome.plan.plugin.name
    ))
    .code("install_unavailable")
    .hint(format!(
        "review the full plan with: flintvm plugin install {} --plan",
        flintvm_plugin::text::escape(&a.source)
    )))
}

fn ls(ctx: &Ctx) -> Result<i32, CliError> {
    let store = flintvm_plugin::state::Store::new(&flint_api::data_dir());
    let receipts = store.list().map_err(plugin_error)?;
    if ctx.json {
        return ctx.by_json(&receipts);
    }
    if receipts.is_empty() {
        println!("No plugins installed.");
        if !ctx.quiet {
            println!("Review one with: flintvm plugin install NAME|URL --plan");
        }
        return Ok(0);
    }
    let mut table = crate::ui::Table::new(&["NAME", "VERSION", "RELEASE", "PUBLISHER", "STATE"]);
    for r in receipts {
        table.row(vec![
            flintvm_plugin::text::escape(&r.name),
            flintvm_plugin::text::escape(&r.version),
            r.release.to_string(),
            flintvm_plugin::text::escape(&r.publisher_id),
            flintvm_plugin::text::escape(&r.state),
        ]);
    }
    print!("{}", table.render());
    Ok(0)
}
