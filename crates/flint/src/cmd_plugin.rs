//! `flintvm plugin …`: install, run and remove publisher plugins as
//! per-user LaunchAgents. The lifecycle lives in `flintvm_plugin`; this file
//! is the command line: arguments, consent, progress and output.

use std::io::{BufRead, IsTerminal, Read, Seek, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use flintvm_plugin::fetch::{FetchOptions, HttpsFetcher};
use flintvm_plugin::lifecycle::{self, Event, Machine, Ui};
use flintvm_plugin::plan::Plan;
use flintvm_plugin::render::{self, Style, Tone};
use flintvm_plugin::stage::{Phase, Progress};
use flintvm_plugin::text::escape;
use flintvm_plugin::{IndexSource, Request};

use crate::Ctx;
use crate::error::CliError;
use crate::progress::Live;

#[derive(Args, Debug)]
#[command(after_help = "Examples:\n  \
    flintvm plugin search\n  \
    flintvm plugin install hatchway --plan        # by name, from the flintvm index\n  \
    flintvm plugin install https://example.com/flintvm/plugin.toml --publisher-key RW… --plan\n  \
    flintvm plugin install https://example.com/flintvm/plugin.toml --publisher-key RW…\n  \
    flintvm plugin status hello-agent\n  \
    flintvm plugin logs hello-agent --service web -f\n  \
    flintvm plugin upgrade hello-agent --plan\n  \
    flintvm plugin rm hello-agent\n\n\
    Plugins are native programs from a publisher you trust. They run as you, at login,\n\
    as LaunchAgents started through flintvm. `install --plan` shows exactly what would\n\
    be installed, computed from the signed manifest.\n\
    Docs: https://flintvm.buildwithcode.io/ (docs/plugins.md)")]
pub struct PluginArgs {
    #[command(subcommand)]
    pub cmd: PluginCmd,
}

#[derive(Subcommand, Debug)]
pub enum PluginCmd {
    /// Verify a plugin, show its plan, ask, then install and start it
    /// (resumes an interrupted install; repairs an installed one).
    Install(InstallArgs),
    /// List installed plugins (no network).
    #[command(visible_alias = "list")]
    Ls,
    /// List plugins in the flintvm index (fetched and verified), optionally
    /// only names containing QUERY.
    Search { query: Option<String> },
    /// Show a plugin's jobs, health, identity, credentials and next step.
    Status { name: String },
    /// Show a plugin's service logs (redacted).
    Logs(LogsArgs),
    /// Log in again, check, or log out (revoke and forget keys; files stay).
    Auth {
        name: String,
        #[arg(value_enum, default_value = "login")]
        action: AuthAction,
    },
    /// Install the publisher's newer release; asks again only for new grants.
    Upgrade(UpgradeArgs),
    /// Change a plugin's settings (e.g. `max_boxes=2`): checked against the
    /// publisher's bounds, asks for any grants they add, then restarts the
    /// services affected. No network.
    Set(SetArgs),
    /// Show a plugin's settings: current values and what each accepts.
    Config { name: String },
    /// Stop and remove a plugin: jobs, programs, config, Keychain items.
    #[command(visible_alias = "remove")]
    Rm(RmArgs),
    /// Make LaunchAgents match installed plugins and retry pending remote
    /// revokes (runs at login).
    Reconcile,
    /// Let this flintvm read a plugin's Keychain items without prompts:
    /// run once in Terminal after upgrading from flintvm 0.3.4 or earlier.
    /// macOS asks at most once per item (choose Allow); each is then stored
    /// again for this flintvm, and services waiting on it start.
    Approve {
        /// The plugin (default with --signing: none).
        name: Option<String>,
        /// Also your publisher and index signing keys (`plugin sign`).
        #[arg(long)]
        signing: bool,
    },
    /// Start a plugin's jobs again (clears a crash loop), waiting until ready.
    /// With --stale and no NAME: every plugin whose services still run a
    /// different flintvm than this one or flintvmd (after an upgrade).
    Restart {
        #[arg(required_unless_present = "stale")]
        name: Option<String>,
        /// Only this service.
        #[arg(long, value_name = "ID")]
        service: Option<String>,
        /// Only plugins whose launchers are out of date.
        #[arg(long)]
        stale: bool,
    },
    /// Explicitly move existing VMs (and their snapshots) into a plugin's
    /// namespace, e.g. boxes of a host connected before the plugin existed.
    /// With --from-data-dir, import stopped VMs from another flint/flintvm
    /// store (disks, snapshots, image bases) in the same step.
    Adopt {
        name: String,
        #[arg(value_name = "VM", required = true)]
        vms: Vec<String>,
        /// Another flint/flintvm data directory holding the VMs (its daemon
        /// stopped), e.g. a `hosts connect` host's private flintd store.
        #[arg(long, value_name = "DIR")]
        from_data_dir: Option<PathBuf>,
        /// That store's image directory, if not DIR/images.
        #[arg(long, value_name = "DIR", requires = "from_data_dir")]
        from_image_store: Option<PathBuf>,
    },
    /// Publishers: sign a manifest. Creates your signing key in the login
    /// Keychain the first time, reuses it after; writes the public key into
    /// the manifest and MANIFEST.minisig, then verifies both.
    Sign(SignArgs),
    /// The signed short-name index (index owner).
    #[command(subcommand)]
    Index(IndexCmd),
    /// Run one plugin service (what each LaunchAgent runs).
    #[command(hide = true)]
    Launch {
        #[arg(long)]
        plugin: String,
        #[arg(long)]
        release: u64,
        #[arg(long)]
        service: String,
    },
}

#[derive(Args, Debug)]
#[command(after_help = "Examples:\n  \
    flintvm plugin sign dist/plugin.toml\n  \
    flintvm plugin sign --print-public-key --publisher run.example\n  \
    FLINTVM_SIGNING_KEY=… flintvm plugin sign plugin.toml        # CI\n\n\
    The secret key lives only in your login Keychain (service org.flintvm.plugin-signing).\n\
    Losing it means rotating keys: back up the public key with --print-public-key, and the\n\
    secret only deliberately, with --export-secret-key, to offline storage.")]
pub struct SignArgs {
    /// The manifest to sign (plugin.toml).
    #[arg(
        value_name = "MANIFEST",
        required_unless_present_any = ["print_public_key", "export_secret_key"]
    )]
    pub manifest: Option<PathBuf>,
    /// The publisher ID whose key signs (default: the manifest's publisher.id).
    #[arg(long, value_name = "ID")]
    pub publisher: Option<String>,
    /// Use this unencrypted minisign secret key file (mode 0600) instead of
    /// the Keychain or FLINTVM_SIGNING_KEY.
    #[arg(long, value_name = "FILE")]
    pub key_file: Option<PathBuf>,
    /// Print the publisher's public key (minisign .pub format) and exit.
    #[arg(long, conflicts_with = "export_secret_key")]
    pub print_public_key: bool,
    /// Write the UNENCRYPTED secret key to FILE (mode 0600) for an offline
    /// backup, and exit. Anyone with the file can publish as you.
    #[arg(long, value_name = "FILE")]
    pub export_secret_key: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum IndexCmd {
    /// Add or update NAME → URL: verifies the manifest at URL, takes its
    /// release as min_release, bumps the version and expiry, and signs with
    /// the index key (created in the Keychain on first use).
    Add {
        name: String,
        url: String,
        /// The index file (created if missing); FILE.minisig is written beside it.
        #[arg(long, value_name = "FILE", default_value = "index.toml")]
        index: PathBuf,
        /// Pin a new entry to this publisher key (default: the manifest's own, shown for review).
        #[arg(long, value_name = "KEY")]
        publisher_key: Option<String>,
        /// Sign with this unencrypted minisign secret key file (mode 0600).
        #[arg(long, value_name = "FILE")]
        key_file: Option<PathBuf>,
        /// Days until the signed index expires.
        #[arg(long, value_name = "N", default_value_t = flintvm_plugin::signing::INDEX_DAYS)]
        days: u64,
    },
    /// Show an index: version, expiry, entries, and whether its signature
    /// checks out against the index key. Without FILE: the flintvm index
    /// that short names resolve through, fetched and verified.
    Show {
        file: Option<PathBuf>,
        /// The index public key (default: FLINTVM_PLUGIN_INDEX_KEY; for FILE,
        /// else the built-in key if it verifies FILE, else your Keychain's;
        /// without FILE, else the built-in key).
        #[arg(long, value_name = "KEY")]
        index_key: Option<String>,
    },
    /// Print the index public key, or export its secret for an offline backup.
    Key {
        #[arg(long, value_name = "FILE")]
        export_secret_key: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        key_file: Option<PathBuf>,
    },
}

#[derive(clap::ValueEnum, Clone, Debug)]
pub enum AuthAction {
    Login,
    Status,
    Logout,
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
    /// Install without asking if the plan's consent digest is exactly this
    /// (shown by --plan). A different release or --set gives a different digest.
    #[arg(long, value_name = "DIGEST")]
    pub accept_plan_digest: Option<String>,
    /// Set a declared plugin setting, KEY=VALUE (repeatable).
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub sets: Vec<String>,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    pub name: String,
    /// One service (default: all, plus the launcher and login logs).
    #[arg(long, value_name = "ID")]
    pub service: Option<String>,
    /// Show the last N lines of each log.
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub tail: usize,
    /// Keep printing new lines.
    #[arg(short, long)]
    pub follow: bool,
}

#[derive(Args, Debug)]
pub struct UpgradeArgs {
    pub name: String,
    /// Show the new release and what it adds; change nothing.
    #[arg(long)]
    pub plan: bool,
    /// Accept new grants without asking if the digest matches.
    #[arg(long, value_name = "DIGEST")]
    pub accept_plan_digest: Option<String>,
    /// Change a setting too, KEY=VALUE (repeatable). With the release
    /// already installed this is `flintvm plugin set`.
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub sets: Vec<String>,
}

#[derive(Args, Debug)]
pub struct SetArgs {
    pub name: String,
    /// The settings to change.
    #[arg(value_name = "KEY=VALUE", required = true)]
    pub settings: Vec<String>,
    /// Show what changes (values, grants, services restarted); change nothing.
    #[arg(long)]
    pub plan: bool,
    /// Accept added grants without asking if the digest matches.
    #[arg(long, value_name = "DIGEST")]
    pub accept_plan_digest: Option<String>,
}

#[derive(Args, Debug)]
pub struct RmArgs {
    pub name: String,
    /// Also delete the data the plugin keeps on removal (asks first).
    #[arg(long)]
    pub purge: bool,
    /// Don't ask before --purge.
    #[arg(short, long)]
    pub yes: bool,
    /// Give up on a pending remote revoke (the publisher's hub was
    /// unreachable at removal): delete the identity kept for it.
    #[arg(long)]
    pub abandon_revoke: bool,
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

fn launcher_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("flintvm"))
}

pub(crate) fn machine() -> Result<Machine, CliError> {
    // LaunchAgents start at login without this shell's environment, so a
    // custom data directory would not follow them. v1 refuses it rather than
    // persisting an override (docs/design/plugins.md).
    if !flintvm_plugin::launchd::is_fake()
        && std::env::var_os("FLINTVM_DATA_DIR").is_some()
        && flint_api::data_dir() != flint_api::default_data_dir()
    {
        return Err(CliError::new(
            "plugins live in ~/.flintvm/plugins; a custom FLINTVM_DATA_DIR is not supported for plugin installs",
        )
        .code("data_dir_unsupported")
        .hint("unset FLINTVM_DATA_DIR for flintvm plugin commands"));
    }
    let mut mc = Machine::new(
        flint_api::data_dir(),
        launcher_path(),
        local_hostname(),
        flintvm_version(),
    )
    .map_err(plugin_error)?;
    mc.start_daemon = Some(Box::new(start_daemon));
    Ok(mc)
}

/// Start flintvmd for a plugin that manages VMs, unless it already answers.
fn start_daemon(socket: &std::path::Path) -> flintvm_plugin::Result<Option<String>> {
    use crate::daemon;
    if daemon::connect_if_running(socket).is_some() {
        return Ok(None);
    }
    daemon::connect(socket, &crate::ui::Ui::new(true, true)).map_err(|e| {
        let mut err = flintvm_plugin::Error::new(
            flintvm_plugin::error::code::DAEMON_UNAVAILABLE,
            format!("this plugin manages VMs and needs flintvmd: {}", e.message),
        );
        err.hint = e.hint;
        err
    })?;
    Ok(Some(if daemon::agent_serves(socket) {
        "flintvmd was not running; started it".into()
    } else {
        "flintvmd was not running; started it (`flintvm daemon install` starts it at every login)"
            .into()
    }))
}

/// This flintvm's version, as plugin compatibility checks see it.
fn flintvm_version() -> &'static str {
    flintvm_plugin::hooks::flintvm_version(env!("CARGO_PKG_VERSION"))
}

fn fetcher(ctx: &Ctx) -> Result<HttpsFetcher, CliError> {
    let opts = FetchOptions::from_env().map_err(plugin_error)?;
    let overrides = opts.describe();
    // Always shown, even with -q: these change what is trusted.
    if !overrides.is_empty() && !ctx.json {
        eprintln!(
            "{} publisher testing overrides are active: {}",
            ctx.ui.yellow("note:"),
            overrides.join("; ")
        );
    }
    HttpsFetcher::new(&opts).map_err(plugin_error)
}

struct CliUi<'a> {
    ctx: &'a Ctx,
    /// Steps drawn live, on a terminal. `None`: plain lines.
    live: Option<Live>,
    /// What `plugin install` was given, to repeat in hints.
    source: Option<&'a str>,
}

impl<'a> CliUi<'a> {
    fn new(ctx: &'a Ctx) -> Self {
        let live = !ctx.json
            && !ctx.quiet
            && std::io::stderr().is_terminal()
            && std::env::var("TERM").is_ok_and(|t| t != "dumb");
        Self {
            ctx,
            live: live.then(|| Live::new(ctx.ui)),
            source: None,
        }
    }

    /// Take the live line away before printing or asking something.
    fn settle(&self) {
        if let Some(l) = &self.live {
            l.clear();
        }
    }

    fn plan_summary(&self, plan: &Plan) -> String {
        let ui = &self.ctx.ui;
        render::summary_styled(
            plan,
            &Style::from_env(),
            crate::term::stderr_cols(),
            &|tone, s| match tone {
                Tone::Heading => ui.bold(s),
                Tone::Text => s.to_string(),
                Tone::Warn => ui.yellow(s),
                Tone::Dim => ui.dim(s),
            },
        )
    }

    fn draw(&self, live: &Live, e: Event<'_>) {
        let ui = &self.ctx.ui;
        let head = |s: &str| {
            live.clear();
            live.print(&format!("\n{}", ui.bold(s)));
        };
        let done = |name: &str, what: &str| {
            live.clear();
            live.print(&format!(
                "  {} {:<12} {}",
                ui.green("✓"),
                escape(name),
                ui.dim(&escape(what))
            ));
        };
        match e {
            // Its result heads the consent screen.
            Event::Checking(_) => live.spin("Checking the plugin's signature"),
            Event::Staging(Progress::Downloading {
                artifact,
                index,
                total,
            }) => {
                if index == 1 {
                    head("Downloading");
                }
                live.spin(format!("{} ({index}/{total})", escape(&artifact.id)));
            }
            Event::Staging(Progress::Bytes {
                artifact,
                phase,
                done,
                total,
            }) => live.bytes(
                &format!(
                    "{}{}",
                    match phase {
                        Phase::Download => "",
                        Phase::Unpack => "unpacking ",
                    },
                    escape(&artifact.id)
                ),
                done,
                total,
            ),
            Event::Staging(Progress::Verified(v)) => done(
                &v.id,
                &match (v.source.as_str(), v.downloaded) {
                    (_, n) if n > 0 && n != v.bytes => format!(
                        "verified · {} (downloaded {})",
                        render::size(v.bytes),
                        render::size(n)
                    ),
                    (_, n) if n > 0 => format!("verified · {}", render::size(v.bytes)),
                    (from, _) => {
                        format!("verified · {} (from {from})", render::size(v.bytes))
                    }
                },
            ),
            Event::LoggingIn { .. } => {
                head("Signing in");
                live.spin("Starting the login");
            }
            Event::LoggedIn => {
                live.clear();
                live.print(&format!("  {} Approved", ui.green("✓")));
            }
            Event::RegisteringImage(id) => {
                live.spin(format!("Preparing the {} VM image", escape(id)));
            }
            Event::StartingServices => head("Starting services"),
            Event::ServiceStarting(s) => live.spin(format!("Starting {}", escape(s))),
            Event::ServiceReady(s) => done(s, "ready"),
        }
    }

    fn interactive(&self) -> bool {
        !self.ctx.json && std::io::stdin().is_terminal()
    }

    fn ask(&self, question: &str) -> bool {
        self.settle();
        eprint!("{question} [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        matches!(line.trim(), "y" | "Y" | "yes" | "YES" | "Yes")
    }
}

impl Ui for CliUi<'_> {
    fn choose_image(
        &mut self,
        v: &flintvm_plugin::plan::PlanVms,
    ) -> flintvm_plugin::Result<Option<String>> {
        if !self.interactive() {
            return Ok(None);
        }
        self.settle();
        eprintln!("Guest images (publisher-declared capabilities):");
        let choices = v.images.iter().chain(&v.alternatives).collect::<Vec<_>>();
        for (n, image) in choices.iter().enumerate() {
            let size = image
                .size
                .map(|n| format!(" · {n} bytes"))
                .unwrap_or_default();
            eprintln!(
                "  {}. {}{}  {}",
                n + 1,
                escape(&image.id),
                size,
                escape(&image.capabilities.join(", "))
            );
        }
        loop {
            eprint!("Choose image [1], or q to cancel: ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 || line.trim() == "q"
            {
                return Err(flintvm_plugin::Error::new(
                    flintvm_plugin::error::code::CONSENT_DECLINED,
                    "nothing was installed",
                ));
            }
            if line.trim().is_empty() {
                return Ok(None);
            }
            if let Some(i) = line
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| choices.get(n))
            {
                return Ok(Some(i.id.clone()));
            }
        }
    }

    fn say(&mut self, msg: &str) {
        let line = self.ctx.ui.dim(&escape(msg));
        match &self.live {
            Some(l) => l.print(&line),
            None if !self.ctx.json && !self.ctx.quiet => eprintln!("{line}"),
            None => {}
        }
    }

    fn event(&mut self, e: Event<'_>) {
        match &self.live {
            Some(l) => self.draw(l, e),
            None => {
                if let Some(line) = e.line() {
                    self.say(&line);
                }
            }
        }
    }

    fn consent(
        &mut self,
        plan: &Plan,
        digest: &str,
        new_grants: Option<&[String]>,
    ) -> flintvm_plugin::Result<bool> {
        if !self.interactive() {
            return Err(flintvm_plugin::Error::new(
                flintvm_plugin::error::code::CONSENT_REQUIRED,
                format!(
                    "{} needs your consent and there is no terminal to ask",
                    plan.plugin.name
                ),
            )
            .hint(format!(
                "review the plan with --plan, then rerun with --accept-plan-digest {digest}"
            )));
        }
        self.settle();
        match new_grants {
            None => {
                eprint!("{}", self.plan_summary(plan));
                eprintln!(
                    "{}",
                    self.ctx.ui.dim(&format!(
                        "Every path, program and permission: flintvm plugin install {} --plan\nPlan digest {digest}",
                        escape(self.source.unwrap_or(&plan.plugin.name))
                    ))
                );
                Ok(
                    self.ask(if plan.vms.as_ref().is_some_and(|v| !v.images.is_empty()) {
                        "Prepare images, install and enable at login?"
                    } else {
                        "Install and enable at login?"
                    }),
                )
            }
            Some(grants) => {
                eprintln!(
                    "{} {} adds:",
                    escape(&plan.plugin.name),
                    escape(&plan.plugin.version)
                );
                if plan.vms.as_ref().is_some_and(|v| !v.images.is_empty()) {
                    eprint!("{}", self.plan_summary(plan));
                }
                for g in grants {
                    eprintln!("  + {}", escape(g));
                }
                eprintln!("Plan digest {digest}");
                Ok(self.ask("Accept these changes?"))
            }
        }
    }

    fn verify(&mut self, uri: &str, code: &str, expires_in: u64) {
        // Codes go to the terminal only, never to --json output or CI logs.
        let open = std::io::stderr().is_terminal()
            && cfg!(target_os = "macos")
            && std::env::var_os("FLINTVM_NO_BROWSER").is_none();
        let opened = open
            && std::process::Command::new("/usr/bin/open")
                .arg(uri)
                .status()
                .is_ok_and(|s| s.success());
        let mins = expires_in.div_ceil(60).max(1);
        if let Some(l) = &self.live {
            let ui = &self.ctx.ui;
            l.clear();
            l.print(&format!(
                "  {}\n    {}\n  Check that it shows this code (expires in {mins} min)\n    {}",
                if opened {
                    "Approve this Mac in the browser page that just opened"
                } else {
                    "Open this page and approve this Mac"
                },
                ui.cyan(&escape(uri)),
                ui.bold(&escape(code))
            ));
            l.spin("Waiting for your approval");
            return;
        }
        if opened {
            eprintln!(
                "Opening {} — confirm code {} (expires in {mins} min)",
                escape(uri),
                self.ctx.ui.bold(&escape(code))
            );
        } else {
            eprintln!(
                "Open {} and confirm code {} (expires in {mins} min)",
                escape(uri),
                self.ctx.ui.bold(&escape(code))
            );
        }
    }
}

pub fn run(ctx: &Ctx, args: PluginArgs) -> Result<i32, CliError> {
    match args.cmd {
        PluginCmd::Install(a) => install(ctx, a),
        PluginCmd::Ls => ls(ctx),
        PluginCmd::Search { query } => search(ctx, query.as_deref()),
        PluginCmd::Status { name } => status(ctx, &name),
        PluginCmd::Logs(a) => logs(ctx, a),
        PluginCmd::Auth { name, action } => auth(ctx, &name, action),
        PluginCmd::Upgrade(a) => upgrade(ctx, a),
        PluginCmd::Set(a) => set(ctx, a),
        PluginCmd::Config { name } => config(ctx, &name),
        PluginCmd::Rm(a) => remove(ctx, a),
        PluginCmd::Reconcile => reconcile(ctx),
        PluginCmd::Sign(a) => sign(ctx, a),
        PluginCmd::Index(c) => index(ctx, c),
        PluginCmd::Approve { name, signing } => approve(ctx, name.as_deref(), signing),
        PluginCmd::Restart {
            name: None, stale, ..
        } => {
            debug_assert!(stale);
            restart_stale(ctx, true).map(|_| 0)
        }
        PluginCmd::Restart {
            name: Some(name),
            service,
            stale,
        } => {
            let mc = machine()?;
            if stale
                && !lifecycle::stale_plugins(&mc)
                    .map_err(plugin_error)?
                    .iter()
                    .any(|(n, _)| *n == name)
            {
                if !ctx.quiet {
                    println!("{} {} is up to date", ctx.ui.dim("·"), escape(&name));
                }
                return Ok(0);
            }
            let started =
                lifecycle::restart(&mc, &name, service.as_deref()).map_err(plugin_error)?;
            if ctx.json {
                return ctx.by_json(&serde_json::json!({ "restarted": started }));
            }
            println!(
                "{} Restarted {} · {} ready",
                ctx.ui.green("✓"),
                escape(&name),
                started.join(", ")
            );
            Ok(0)
        }
        PluginCmd::Adopt {
            name,
            vms,
            from_data_dir: Some(dir),
            from_image_store,
        } => {
            let mc = machine()?;
            let r = lifecycle::adopt_from(&mc, &name, &dir, from_image_store.as_deref(), &vms)
                .map_err(plugin_error)?;
            if ctx.json {
                return ctx.by_json(&r);
            }
            for v in &r.imported {
                println!(
                    "{} imported {} into {} ({} snapshot{}{})",
                    ctx.ui.green("✓"),
                    escape(&v.name),
                    escape(&name),
                    v.snapshots,
                    if v.snapshots == 1 { "" } else { "s" },
                    if v.image_copied {
                        format!(", image {} copied", escape(&v.image))
                    } else {
                        String::new()
                    }
                );
            }
            for n in &r.notes {
                println!("  {} {}", ctx.ui.yellow("note:"), escape(n));
            }
            println!(
                "  the source rows are marked moved; delete {} when you no longer need it",
                escape(&dir.display().to_string())
            );
            Ok(0)
        }
        PluginCmd::Adopt { name, vms, .. } => {
            let mc = machine()?;
            let r = lifecycle::adopt(&mc, &name, &vms).map_err(plugin_error)?;
            if ctx.json {
                return ctx.by_json(&r);
            }
            println!(
                "{} {} now manages {} ({} snapshot{})",
                ctx.ui.green("✓"),
                escape(&name),
                r.adopted.join(", "),
                r.snapshots,
                if r.snapshots == 1 { "" } else { "s" }
            );
            Ok(0)
        }
        PluginCmd::Launch {
            plugin,
            release,
            service,
        } => {
            let mc = machine()?;
            Ok(flintvm_plugin::launcher::launch(
                &mc, &plugin, release, &service,
            ))
        }
    }
}

fn export_warning(what: &str, to: &std::path::Path) {
    eprintln!(
        "WARNING: writing the UNENCRYPTED secret signing key for {what} to {}.\n\
         Anyone with this file can sign as {what}. Store it offline (an encrypted disk or a\n\
         password manager), never in a repository or CI log, and delete it here once stored.",
        to.display()
    );
}

fn sign(ctx: &Ctx, a: SignArgs) -> Result<i32, CliError> {
    use flintvm_plugin::signing;
    let publisher = match (&a.publisher, &a.manifest) {
        (Some(p), _) => p.clone(),
        (None, Some(m)) => {
            let text = std::fs::read_to_string(m)
                .map_err(|e| CliError::new(format!("{}: {e}", m.display())).code("sign_failed"))?;
            signing::manifest_publisher(&text).map_err(plugin_error)?
        }
        (None, None) => {
            return Err(
                CliError::new("which publisher? pass --publisher ID or a manifest").code("usage"),
            );
        }
    };
    if let Some(to) = &a.export_secret_key {
        let key = signing::load(&publisher, a.key_file.as_deref(), false).map_err(plugin_error)?;
        export_warning(&publisher, to);
        signing::export_secret(&key, to).map_err(plugin_error)?;
        eprintln!("wrote {} (mode 0600)", to.display());
        return Ok(0);
    }
    let key = signing::load(&publisher, a.key_file.as_deref(), true).map_err(plugin_error)?;
    if let Some(n) = key.notice(&publisher) {
        let n = if a.print_public_key {
            n.replace(" (also written into the manifest)", "")
        } else {
            n
        };
        eprintln!("{}", escape(&n));
    }
    if a.print_public_key {
        print!("{}", key.public_file());
        return Ok(0);
    }
    let manifest = a.manifest.expect("clap requires MANIFEST");
    let s =
        signing::sign_manifest(&manifest, a.publisher.as_deref(), &key).map_err(plugin_error)?;
    if ctx.json {
        return ctx.by_json(&s);
    }
    println!(
        "{} Signed {} {} (release {}) as {} · key ID {}{} · {} · verified",
        ctx.ui.green("✓"),
        escape(&s.name),
        escape(&s.version),
        s.release,
        escape(&s.publisher),
        s.key_id,
        if s.key_updated {
            " (written into the manifest)"
        } else {
            ""
        },
        escape(&s.signature)
    );
    Ok(0)
}

fn index(ctx: &Ctx, c: IndexCmd) -> Result<i32, CliError> {
    use flintvm_plugin::signing::{self, INDEX_ACCOUNT};
    match c {
        IndexCmd::Add {
            name,
            url,
            index,
            publisher_key,
            key_file,
            days,
        } => {
            let pinned = publisher_key
                .as_deref()
                .map(flintvm_plugin::PublicKey::from_arg)
                .transpose()
                .map_err(plugin_error)?;
            let fetcher = fetcher(ctx)?;
            let key =
                signing::load(INDEX_ACCOUNT, key_file.as_deref(), true).map_err(plugin_error)?;
            if let Some(n) = key.notice("the plugin index") {
                eprintln!(
                    "{}",
                    escape(&n.replace(" (also written into the manifest)", ""))
                );
            }
            let u = signing::index_add(
                &index,
                &name,
                &url,
                pinned.as_ref(),
                &fetcher,
                &key,
                flintvm_plugin::index::now_unix(),
                days,
            )
            .map_err(plugin_error)?;
            if ctx.json {
                return ctx.by_json(&u);
            }
            println!(
                "{} {} {} → {} (publisher key {}, min_release {}) · index version {} · expires {} · signed with index key {} · verified",
                ctx.ui.green("✓"),
                if u.added { "Added" } else { "Updated" },
                escape(&u.entry.name),
                escape(&u.entry.url),
                u.publisher_key_id,
                u.entry.min_release,
                u.version,
                u.expires,
                u.index_key_id
            );
            Ok(0)
        }
        IndexCmd::Show {
            file: None,
            index_key,
        } => {
            let (src, idx, info) = live_index(ctx, index_key.as_deref())?;
            if ctx.json {
                return ctx.by_json(&serde_json::json!({
                    "index": src.describe(), "url": info.url, "version": idx.version,
                    "expires": info.expires, "expired": false,
                    "signature": format!("valid (index key {})", info.key_id),
                    "plugins": idx.plugins,
                }));
            }
            println!(
                "{} · version {} · expires {} · signature valid (index key {})",
                escape(&src.describe()),
                idx.version,
                info.expires,
                info.key_id
            );
            print!("{}", index_table(&idx.plugins));
            Ok(0)
        }
        IndexCmd::Show {
            file: Some(file),
            index_key,
        } => {
            let idx = signing::read_index(&file).map_err(plugin_error)?;
            let mut sig_path = file.as_os_str().to_owned();
            sig_path.push(".minisig");
            let key = match index_key.or_else(|| std::env::var("FLINTVM_PLUGIN_INDEX_KEY").ok()) {
                Some(k) => Some(flintvm_plugin::PublicKey::from_arg(&k).map_err(plugin_error)?),
                None => {
                    // The flintvm index's built-in key if it verifies, else
                    // your own index key (read without any Keychain prompt).
                    let bytes = std::fs::read(&file).unwrap_or_default();
                    let sig = std::fs::read(&sig_path).unwrap_or_default();
                    flintvm_plugin::index_key::default_key()
                        .ok()
                        .filter(|k| k.verify(&bytes, &sig, "index").is_ok())
                        .or_else(|| {
                            signing::load(INDEX_ACCOUNT, None, false)
                                .ok()
                                .map(|k| k.public)
                        })
                }
            };
            let signature = match (&key, std::fs::read(&sig_path)) {
                (_, Err(_)) => "unsigned (no .minisig beside it)".to_string(),
                (None, Ok(_)) => "not checked (no index key: --index-key KEY)".to_string(),
                (Some(k), Ok(sig)) => {
                    let bytes = std::fs::read(&file).unwrap_or_default();
                    match k.verify(&bytes, &sig, "index") {
                        Ok(()) => format!("valid (index key {})", k.key_id()),
                        Err(e) => format!("INVALID: {}", e.message),
                    }
                }
            };
            let expires = flintvm_plugin::index::datetime_to_unix(&idx.expires);
            let expired = expires.is_some_and(|t| t <= flintvm_plugin::index::now_unix());
            if ctx.json {
                return ctx.by_json(&serde_json::json!({
                    "version": idx.version, "expires": idx.expires.to_string(), "expired": expired,
                    "signature": signature, "plugins": idx.plugins,
                }));
            }
            println!(
                "index version {} · expires {}{} · signature {}",
                idx.version,
                idx.expires,
                if expired { " (EXPIRED)" } else { "" },
                signature
            );
            print!("{}", index_table(&idx.plugins));
            Ok(0)
        }
        IndexCmd::Key {
            export_secret_key,
            key_file,
        } => {
            if let Some(to) = export_secret_key {
                let key = signing::load(INDEX_ACCOUNT, key_file.as_deref(), false)
                    .map_err(plugin_error)?;
                export_warning("the plugin index", &to);
                signing::export_secret(&key, &to).map_err(plugin_error)?;
                eprintln!("wrote {} (mode 0600)", to.display());
                return Ok(0);
            }
            let key =
                signing::load(INDEX_ACCOUNT, key_file.as_deref(), true).map_err(plugin_error)?;
            if let Some(n) = key.notice("the plugin index") {
                eprintln!(
                    "{}",
                    escape(&n.replace(" (also written into the manifest)", ""))
                );
            }
            print!("{}", key.public_file());
            Ok(0)
        }
    }
}

/// Restart every plugin whose services still run a different flintvm than
/// this one or flintvmd (an upgrade replaced the binary under them). After
/// `daemon start`/`restart`, and `plugin restart --stale` (install.sh).
/// Returns how many plugins were restarted.
pub fn restart_stale(ctx: &Ctx, say_none: bool) -> Result<usize, CliError> {
    let mc = machine()?;
    let stale = lifecycle::stale_plugins(&mc).map_err(plugin_error)?;
    if stale.is_empty() {
        if say_none && !ctx.quiet && !ctx.json {
            println!("{} plugin services are up to date", ctx.ui.dim("·"));
        }
        return Ok(0);
    }
    let mut n = 0;
    for (name, why) in &stale {
        if !ctx.quiet && !ctx.json {
            eprintln!(
                "{} restarting plugin {} ({})",
                ctx.ui.dim("→"),
                escape(name),
                escape(&why.join("; "))
            );
        }
        match lifecycle::restart(&mc, name, None) {
            Ok(started) => {
                n += 1;
                if !ctx.quiet && !ctx.json {
                    println!(
                        "{} Restarted {} · {} ready",
                        ctx.ui.green("✓"),
                        escape(name),
                        started.join(", ")
                    );
                }
            }
            Err(e) => eprintln!(
                "{} plugin {} did not restart: {} (run `flintvm plugin status {}`)",
                ctx.ui.yellow("warning:"),
                escape(name),
                escape(&e.message),
                escape(name)
            ),
        }
    }
    Ok(n)
}

fn approve(ctx: &Ctx, name: Option<&str>, signing: bool) -> Result<i32, CliError> {
    if name.is_none() && !signing {
        return Err(CliError::new("approve what?")
            .hint("flintvm plugin approve NAME (a plugin), and/or --signing (your signing keys)"));
    }
    if !ctx.quiet && !ctx.json {
        eprintln!(
            "{}",
            ctx.ui.dim(
                "macOS may ask once per Keychain item stored by an older flintvm; choose Allow. \
                 After this, flintvm reads them without asking."
            )
        );
    }
    let mut out = serde_json::Map::new();
    let say = |what: &str, result: &str, left: bool| {
        if ctx.json || ctx.quiet {
            return;
        }
        let (mark, text) = match result {
            "approved" => (ctx.ui.green("✓"), "approved; stored for this flintvm"),
            "already-readable" => (ctx.ui.green("✓"), "already readable"),
            _ => (ctx.ui.dim("·"), "not stored"),
        };
        println!("{mark} {}  {text}", escape(what));
        if left {
            println!(
                "  {}",
                ctx.ui.dim("the older copy stays in the Keychain (unused); remove it in Keychain Access if you like")
            );
        }
    };
    if let Some(name) = name {
        let mc = machine()?;
        let (items, restarted) = lifecycle::approve(&mc, name).map_err(plugin_error)?;
        for i in &items {
            say(&i.id, i.result, i.legacy_left);
        }
        if !restarted.is_empty() && !ctx.json && !ctx.quiet {
            println!(
                "{} Restarted {} · {} ready",
                ctx.ui.green("✓"),
                escape(name),
                restarted.join(", ")
            );
        }
        out.insert(
            "credentials".into(),
            serde_json::to_value(&items).unwrap_or_default(),
        );
        out.insert("restarted".into(), restarted.into());
    }
    if signing {
        let store = flintvm_plugin::keychain::signing_store()
            .ok_or_else(|| CliError::new("there is no Keychain on this system"))?;
        let mut keys = Vec::new();
        for account in store.accounts().map_err(plugin_error)? {
            let (result, left) = match store.approve(&account).map_err(plugin_error)? {
                flintvm_plugin::keychain::Approved::Missing => ("missing", false),
                flintvm_plugin::keychain::Approved::AlreadyReadable => ("already-readable", false),
                flintvm_plugin::keychain::Approved::Migrated { legacy_left } => {
                    ("approved", legacy_left)
                }
            };
            if result == "missing" {
                continue; // an emptied (deleted) key
            }
            say(&format!("signing key {account}"), result, left);
            keys.push(
                serde_json::json!({"account": account, "result": result, "legacy_left": left}),
            );
        }
        if keys.is_empty() && !ctx.json && !ctx.quiet {
            println!("{}", ctx.ui.dim("no signing keys in the Keychain"));
        }
        out.insert("signing_keys".into(), keys.into());
    }
    if ctx.json {
        return ctx.by_json(&serde_json::Value::Object(out));
    }
    Ok(0)
}

fn index_table(entries: &[flintvm_plugin::index::Entry]) -> String {
    let mut table = crate::ui::Table::new(&["NAME", "URL", "PUBLISHER KEY", "MIN RELEASE"]);
    for e in entries {
        table.row(vec![
            escape(&e.name),
            escape(&e.url),
            flintvm_plugin::PublicKey::parse(&e.publisher_key)
                .map(|k| k.key_id())
                .unwrap_or_else(|_| "invalid".into()),
            e.min_release.to_string(),
        ]);
    }
    table.render()
}

/// The index short names resolve through (the flintvm index unless
/// FLINTVM_PLUGIN_INDEX overrides it), fetched, verified and checked for
/// expiry and rollback. `key` (`--index-key`) replaces its key.
fn live_index(
    ctx: &Ctx,
    key: Option<&str>,
) -> Result<
    (
        IndexSource,
        flintvm_plugin::index::Index,
        flintvm_plugin::index::IndexInfo,
    ),
    CliError,
> {
    let mut src = IndexSource::from_env()
        .map_err(plugin_error)?
        .unwrap_or_else(|| IndexSource::builtin(None));
    if let Some(k) = key {
        src.key = Some(flintvm_plugin::PublicKey::from_arg(k).map_err(plugin_error)?);
    }
    let fetcher = fetcher(ctx)?;
    let (idx, info) = flintvm_plugin::resolve::fetch_index(
        &src,
        &fetcher,
        &flint_api::data_dir(),
        flintvm_plugin::index::now_unix(),
    )
    .map_err(plugin_error)?;
    Ok((src, idx, info))
}

fn search(ctx: &Ctx, query: Option<&str>) -> Result<i32, CliError> {
    let (src, idx, info) = live_index(ctx, None)?;
    let q = query.map(str::to_ascii_lowercase);
    let hits: Vec<_> = idx
        .plugins
        .iter()
        .filter(|e| q.as_deref().is_none_or(|q| e.name.contains(q)))
        .cloned()
        .collect();
    if ctx.json {
        return ctx.by_json(&serde_json::json!({
            "index": src.describe(), "url": info.url, "version": idx.version,
            "expires": info.expires, "plugins": hits,
        }));
    }
    eprintln!(
        "{}",
        ctx.ui.dim(&format!(
            "{} · version {} · expires {} · signed by index key {}",
            escape(&src.describe()),
            idx.version,
            info.expires,
            info.key_id
        ))
    );
    if hits.is_empty() {
        println!(
            "no plugins{} in {}",
            q.map(|q| format!(" matching {:?}", escape(&q)))
                .unwrap_or_default(),
            escape(&src.describe())
        );
        return Ok(0);
    }
    print!("{}", index_table(&hits));
    if !ctx.quiet {
        eprintln!(
            "{}",
            ctx.ui
                .dim("install one with: flintvm plugin install NAME --plan")
        );
    }
    Ok(0)
}

fn install(ctx: &Ctx, a: InstallArgs) -> Result<i32, CliError> {
    let data_dir = flint_api::data_dir();
    let sets = flintvm_plugin::plan::parse_sets(&a.sets).map_err(plugin_error)?;
    let fetcher = fetcher(ctx)?;
    let launcher = launcher_path();
    let agents = flintvm_plugin::launchd::agents_dir();
    let req = Request {
        source: &a.source,
        publisher_key: a.publisher_key.as_deref(),
        sets: &sets,
        data_dir: &data_dir,
        launcher: &launcher,
        local_hostname: local_hostname(),
        flintvm_version: flintvm_version(),
        launch_agents_dir: &agents,
        index: IndexSource::from_env().map_err(plugin_error)?,
        now: flintvm_plugin::index::now_unix(),
        stage: true,
        staging_parent: None,
    };
    if a.plan {
        let progress = !ctx.json && !ctx.quiet;
        let mut say = |msg: &str| {
            if progress {
                eprintln!("{}", ctx.ui.dim(&escape(msg)));
            }
        };
        let mut outcome =
            flintvm_plugin::resolve(&req, &fetcher, &mut say).map_err(plugin_error)?;
        outcome.overrides = FetchOptions::from_env()
            .map(|o| o.describe())
            .unwrap_or_default();
        if ctx.json {
            let mut v = serde_json::to_value(&outcome).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("dry_run".into(), true.into());
            }
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        } else {
            print!(
                "{}",
                render::full(&outcome.plan, &outcome.digest, &Style::from_env())
            );
            println!(
                "{:<11}{} of {} artifacts verified (size, sha256, type) in a private temporary directory and discarded",
                "Verified",
                outcome.verified.len(),
                outcome.plan.artifacts.len()
            );
            println!();
            println!(
                "Dry run: nothing was executed, installed or started. To install without a prompt:\n  flintvm plugin install {} --accept-plan-digest {}",
                escape(&a.source),
                outcome.digest
            );
        }
        return Ok(0);
    }
    let mc = machine()?;
    let mut ui = CliUi::new(ctx);
    ui.source = Some(&a.source);
    let s = lifecycle::install(
        &mc,
        &req,
        a.accept_plan_digest.as_deref(),
        &fetcher,
        &mut ui,
    )
    .map_err(plugin_error)?;
    let live = ui.live.is_some();
    drop(ui);
    if ctx.json {
        return ctx.by_json(&s);
    }
    let label = s
        .outputs
        .get("label")
        .and_then(|v| v.as_str())
        .map(|l| format!(" · enrolled as {}", escape(l)))
        .unwrap_or_default();
    let verb = match s.outcome {
        "repaired" => "Verified",
        "resumed" => "Resumed and installed",
        _ => "Installed",
    };
    if live && s.outcome != "repaired" {
        // The services were each shown becoming ready.
        println!(
            "\n{} {} {} plugin {}{label}",
            ctx.ui.green("✓"),
            ctx.ui.bold(verb),
            escape(&s.name),
            escape(&s.version)
        );
        println!("  flintvm plugin status {}", escape(&s.name));
        return Ok(0);
    }
    println!(
        "{} {verb} {} {}{label} · {} ready",
        ctx.ui.green("✓"),
        escape(&s.name),
        escape(&s.version),
        s.services.join(", ")
    );
    println!("  flintvm plugin status {}", escape(&s.name));
    Ok(0)
}

fn ls(ctx: &Ctx) -> Result<i32, CliError> {
    let store = flintvm_plugin::state::Store::new(&flint_api::data_dir());
    let receipts = store.list().map_err(plugin_error)?;
    let pending = machine()
        .map(|mc| flintvm_plugin::pending::list(&mc))
        .unwrap_or_default();
    if ctx.json {
        return ctx.by_json(&receipts);
    }
    for p in &pending {
        println!(
            "{} {} (removed) · remote revoke pending · {} attempt{} · {}",
            ctx.ui.yellow("!"),
            escape(&p.name),
            p.attempts,
            if p.attempts == 1 { "" } else { "s" },
            escape(&p.last_error)
        );
    }
    if receipts.is_empty() {
        println!("No plugins installed.");
        if !ctx.quiet {
            println!("Review one with: flintvm plugin install NAME|URL --plan");
        }
        return Ok(0);
    }
    let mut table = crate::ui::Table::new(&[
        "NAME",
        "VERSION",
        "RELEASE",
        "PUBLISHER",
        "STATE",
        "IDENTITY",
    ]);
    for r in receipts {
        table.row(vec![
            escape(&r.name),
            escape(&r.version),
            r.release.to_string(),
            escape(&r.publisher_id),
            r.state.as_str().to_string(),
            r.outputs
                .get("label")
                .and_then(|v| v.as_str())
                .map(escape)
                .unwrap_or_else(|| "-".into()),
        ]);
    }
    print!("{}", table.render());
    Ok(0)
}

fn ago(ms: u64) -> String {
    let now = flintvm_plugin::launcher::now_ms();
    let s = now.saturating_sub(ms) / 1000;
    match s {
        0..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m ago", s / 60),
        _ => format!("{}h ago", s / 3600),
    }
}

fn status(ctx: &Ctx, name: &str) -> Result<i32, CliError> {
    let mc = machine()?;
    let st = lifecycle::status(&mc, name).map_err(plugin_error)?;
    if ctx.json {
        return ctx.by_json(&st);
    }
    let state = match st.state {
        flintvm_plugin::state::InstallState::Active => ctx.ui.green("active"),
        other => ctx.ui.yellow(other.as_str()),
    };
    println!(
        "{} {} (release {}) · {state} · {} · key {}",
        escape(&st.name),
        escape(&st.version),
        st.release,
        escape(&st.publisher_id),
        st.key_id
    );
    let label = st
        .outputs
        .get("label")
        .and_then(|v| v.as_str())
        .map(|l| format!(" · enrolled as {}", escape(l)))
        .unwrap_or_default();
    println!("installation {}{label}", st.installation);
    for s in &st.services {
        let run = match (s.loaded, s.pid) {
            (true, Some(pid)) => format!("running pid {pid}"),
            (true, None) => "loaded, not running".into(),
            (false, _) => "not loaded".into(),
        };
        let health = s
            .health
            .as_ref()
            .map(|h| {
                format!(
                    "{}{} since {} (last report {})",
                    escape(&h.state),
                    h.detail
                        .as_deref()
                        .map(|d| format!(": {}", escape(d)))
                        .unwrap_or_default(),
                    ago(h.since_ms),
                    ago(h.at_ms)
                )
            })
            .unwrap_or_else(|| "no report".into());
        println!("  {:<10} {run} · {health}", escape(&s.service));
        if let Some(h) = &s.health {
            let mut extra = Vec::new();
            extra.push(format!(
                "launcher {}",
                h.launcher_version.as_deref().unwrap_or("0.3.5 or older")
            ));
            if let Some(c) = &h.channel {
                extra.push(format!("channel {c}"));
            }
            if let Some(d) = &h.daemon {
                extra.push(format!(
                    "flintvmd {}{} · {} connection{}{}",
                    match (d.state.as_str(), d.verified_ms) {
                        ("connected", Some(t)) => format!("works (a request answered {})", ago(t)),
                        ("connected", None) => "connected (not verified by this launcher)".into(),
                        ("failing", _) => ctx.ui.yellow("failing"),
                        (s, _) => escape(s),
                    },
                    d.detail
                        .as_deref()
                        .map(|x| format!(" ({})", escape(x)))
                        .unwrap_or_default(),
                    d.connections,
                    if d.connections == 1 { "" } else { "s" },
                    d.session_expires_ms
                        .map(|t| format!(
                            " · session renews in {}s",
                            t.saturating_sub(flintvm_plugin::launcher::now_ms()) / 1000
                        ))
                        .unwrap_or_default()
                ));
            }
            if !extra.is_empty() {
                println!("  {:<10} {}", "", extra.join(" · "));
            }
        }
    }
    if let Some(d) = &st.daemon {
        if d.running {
            let open: u64 = d.sessions.iter().map(|x| x.connections_open).sum();
            println!(
                "  flintvmd   {}running · {} session{} · {open} open connection{}",
                d.version
                    .as_deref()
                    .map(|v| format!("{v} "))
                    .unwrap_or_default(),
                d.sessions.len(),
                if d.sessions.len() == 1 { "" } else { "s" },
                if open == 1 { "" } else { "s" }
            );
        } else {
            println!("  flintvmd   {}", ctx.ui.yellow("not running"));
        }
    }
    if !st.settings.is_empty() {
        println!("settings");
        print_settings(&st.settings, "  ");
    }
    for c in &st.credentials {
        let readers = if c.readers.is_empty() {
            "nobody".to_string()
        } else {
            c.readers.join(", ")
        };
        let state = match c.state {
            "needs-approval" => ctx.ui.yellow("needs approval"),
            s => s.to_string(),
        };
        println!(
            "  key {:<14} {state} ({}), read by {readers}",
            escape(&c.id),
            st.keychain
        );
    }
    if !st.retained.is_empty() {
        println!("  kept on removal: {}", st.retained.join(", "));
    }
    if let Some(i) = &st.interrupted {
        println!("  {} an {i} was interrupted", ctx.ui.yellow("note:"));
    }
    if let Some(f) = &st.last_failure {
        println!(
            "  {} {} (release {}) failed {} and was {}: {}",
            ctx.ui.yellow("note:"),
            escape(&f.version),
            f.release,
            ago(f.at.max(0) as u64 * 1000),
            if f.restored {
                "rolled back"
            } else {
                "rolled back, but the previous release did not come back"
            },
            escape(&f.error)
        );
    }
    for p in &st.problems {
        println!("  {} {}", ctx.ui.yellow("!"), escape(p));
    }
    if let Some(n) = &st.next {
        println!("  next: {n}");
    }
    Ok(0)
}

/// The last `n` lines, reading back through rotated files as needed.
fn tail_lines(path: &std::path::Path, n: usize) -> Vec<String> {
    use flintvm_plugin::logs;
    let mut lines: Vec<String> = Vec::new();
    let files =
        std::iter::once(path.to_path_buf()).chain((1..=logs::KEEP).map(|i| logs::rotated(path, i)));
    for p in files {
        if lines.len() >= n {
            break;
        }
        if let Ok(f) = std::fs::File::open(&p) {
            let mut older: Vec<String> = std::io::BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .map(|l| escape(&l))
                .collect();
            older.append(&mut lines);
            lines = older;
        }
    }
    let skip = lines.len().saturating_sub(n);
    lines.split_off(skip)
}

fn logs(ctx: &Ctx, a: LogsArgs) -> Result<i32, CliError> {
    let store = flintvm_plugin::state::Store::new(&flint_api::data_dir());
    if !flintvm_plugin::text::is_id(&a.name)
        || store.receipt(&a.name).map_err(plugin_error)?.is_none()
            && !store.layout(&a.name).logs().is_dir()
    {
        return Err(
            CliError::new(format!("{} is not installed", escape(&a.name)))
                .code("not_installed")
                .hint("flintvm plugin ls lists installed plugins"),
        );
    }
    let layout = store.layout(&a.name);
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    match &a.service {
        Some(s) => {
            let p = layout.log(s);
            if !p.exists() {
                return Err(CliError::new(format!(
                    "{} has no log for service {}",
                    escape(&a.name),
                    escape(s)
                ))
                .code("service_unknown"));
            }
            files.push((s.clone(), p));
        }
        None => {
            if let Ok(rd) = std::fs::read_dir(layout.logs()) {
                let mut names: Vec<String> = rd
                    .flatten()
                    .filter_map(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .strip_suffix(".log")
                            .map(str::to_string)
                    })
                    .collect();
                names.sort();
                files = names
                    .into_iter()
                    .map(|n| (n.clone(), layout.log(&n)))
                    .collect();
            }
        }
    }
    let prefix = files.len() > 1;
    for (name, path) in &files {
        for l in tail_lines(path, a.tail) {
            if prefix {
                println!("{} {l}", ctx.ui.dim(&format!("{name:>10} |")));
            } else {
                println!("{l}");
            }
        }
    }
    if a.follow {
        let mut pos: Vec<u64> = files
            .iter()
            .map(|(_, p)| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            .collect();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            for (i, (name, path)) in files.iter().enumerate() {
                let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                if len < pos[i] {
                    pos[i] = 0; // rotated
                }
                if len > pos[i]
                    && let Ok(mut f) = std::fs::File::open(path)
                {
                    let _ = f.seek(std::io::SeekFrom::Start(pos[i]));
                    let mut buf = String::new();
                    let _ = f.read_to_string(&mut buf);
                    for l in buf.lines() {
                        if prefix {
                            println!("{} {}", ctx.ui.dim(&format!("{name:>10} |")), escape(l));
                        } else {
                            println!("{}", escape(l));
                        }
                    }
                    pos[i] = len;
                }
            }
        }
    }
    Ok(0)
}

fn auth(ctx: &Ctx, name: &str, action: AuthAction) -> Result<i32, CliError> {
    let mc = machine()?;
    let mut ui = CliUi::new(ctx);
    match action {
        AuthAction::Login => {
            let outputs = lifecycle::auth_login(&mc, name, &mut ui).map_err(plugin_error)?;
            drop(ui);
            if ctx.json {
                return ctx.by_json(&outputs);
            }
            let label = outputs.get("label").and_then(|v| v.as_str()).unwrap_or("-");
            println!(
                "{} Logged in · enrolled as {} · services restarted",
                ctx.ui.green("✓"),
                escape(label)
            );
        }
        AuthAction::Status => {
            let st = lifecycle::status(&mc, name).map_err(plugin_error)?;
            if ctx.json {
                return ctx.by_json(&serde_json::json!({
                    "state": st.state, "outputs": st.outputs, "credentials": st.credentials,
                }));
            }
            let label = st.outputs.get("label").and_then(|v| v.as_str()).map(escape);
            match label {
                Some(l) => println!(
                    "{} is enrolled as {l} ({})",
                    escape(name),
                    st.state.as_str()
                ),
                None => println!("{} is not logged in ({})", escape(name), st.state.as_str()),
            }
            for c in &st.credentials {
                println!("  {} {}", escape(&c.id), c.state.replace('-', " "));
            }
        }
        AuthAction::Logout => {
            let remote = lifecycle::auth_logout(&mc, name, &mut ui).map_err(plugin_error)?;
            drop(ui);
            if ctx.json {
                return ctx.by_json(&serde_json::json!({ "remote": remote }));
            }
            println!(
                "{} Logged out: jobs stopped, Keychain items deleted, remote identity {}",
                ctx.ui.green("✓"),
                escape(&remote)
            );
            println!(
                "  flintvm plugin auth {} login   # to reconnect",
                escape(name)
            );
        }
    }
    Ok(0)
}

fn upgrade(ctx: &Ctx, a: UpgradeArgs) -> Result<i32, CliError> {
    let mc = machine()?;
    let fetcher = fetcher(ctx)?;
    let mut ui = CliUi::new(ctx);
    let sets = flintvm_plugin::plan::parse_sets(&a.sets).map_err(plugin_error)?;
    let s = lifecycle::upgrade(
        &mc,
        &a.name,
        &sets,
        a.plan,
        a.accept_plan_digest.as_deref(),
        &fetcher,
        &mut ui,
    )
    .map_err(plugin_error)?;
    drop(ui);
    if ctx.json {
        return ctx.by_json(&s);
    }
    match s.outcome {
        "up-to-date" => println!(
            "{} {} (release {}) is up to date",
            escape(&s.name),
            escape(&s.from_version),
            s.from_release
        ),
        "planned" => {
            println!(
                "{} {} → {} (release {} → {})",
                escape(&s.name),
                escape(&s.from_version),
                escape(&s.to_version),
                s.from_release,
                s.to_release
            );
            if s.new_grants.is_empty() {
                println!("  grants unchanged; upgrading will not ask again");
            } else {
                for g in &s.new_grants {
                    println!("  + {}", escape(g));
                }
            }
            println!("  digest {}", s.digest);
        }
        _ => println!(
            "{} Upgraded {} {} → {} · healthy",
            ctx.ui.green("✓"),
            escape(&s.name),
            escape(&s.from_version),
            escape(&s.to_version)
        ),
    }
    Ok(0)
}

fn set(ctx: &Ctx, a: SetArgs) -> Result<i32, CliError> {
    let mc = machine()?;
    let mut ui = CliUi::new(ctx);
    let sets = flintvm_plugin::plan::parse_sets(&a.settings).map_err(plugin_error)?;
    let s = lifecycle::set(
        &mc,
        &a.name,
        &sets,
        a.plan,
        a.accept_plan_digest.as_deref(),
        &mut ui,
    )
    .map_err(plugin_error)?;
    drop(ui);
    if ctx.json {
        return ctx.by_json(&s);
    }
    if s.outcome == "unchanged" {
        println!("{} already has these settings", escape(&s.name));
        return Ok(0);
    }
    if s.outcome == "applied" {
        println!(
            "{} Applied to {} · {}",
            ctx.ui.green("✓"),
            escape(&s.name),
            if s.restart.is_empty() {
                "nothing needed a restart".to_string()
            } else {
                format!("restarted {} · healthy", s.restart.join(", "))
            }
        );
    }
    for (k, (from, to)) in &s.changed {
        println!("  {} {} → {}", escape(k), escape(from), escape(to));
    }
    if s.outcome == "planned" {
        for g in &s.new_grants {
            println!("  + {}", escape(g));
        }
        for g in &s.removed_grants {
            println!("  - {}", escape(g));
        }
        if s.new_grants.is_empty() {
            println!("  adds no grants; applying will not ask");
        }
        if !s.restart.is_empty() {
            println!("  restarts {}", s.restart.join(", "));
        }
        println!("  digest {}", s.digest);
    }
    Ok(0)
}

fn print_settings(settings: &[lifecycle::SettingStatus], indent: &str) {
    for x in settings {
        let value = match &x.value {
            serde_json::Value::String(v) => v.clone(),
            v => v.to_string(),
        };
        println!(
            "{indent}{:<14} {:<10} {} · allowed: {}",
            escape(&x.key),
            escape(&value),
            x.source,
            escape(&x.allowed)
        );
    }
}

fn config(ctx: &Ctx, name: &str) -> Result<i32, CliError> {
    let mc = machine()?;
    let st = lifecycle::status(&mc, name).map_err(plugin_error)?;
    if ctx.json {
        return ctx.by_json(&st.settings);
    }
    if st.settings.is_empty() {
        println!("{} has no settings", escape(name));
    } else {
        print_settings(&st.settings, "");
        println!(
            "Change with: flintvm plugin set {} KEY=VALUE…",
            escape(name)
        );
    }
    Ok(0)
}

fn remove(ctx: &Ctx, a: RmArgs) -> Result<i32, CliError> {
    if a.purge && !a.yes {
        if ctx.json || !std::io::stdin().is_terminal() {
            return Err(CliError::new("--purge deletes the plugin's retained data")
                .code("consent_required")
                .hint("add --yes to confirm"));
        }
        let ui = CliUi::new(ctx);
        if !ui.ask(&format!(
            "Delete {}'s retained data as well?",
            escape(&a.name)
        )) {
            return Err(CliError::new("nothing was removed").code("consent_declined"));
        }
    }
    let mc = machine()?;
    let mut ui = CliUi::new(ctx);
    let s = match lifecycle::remove(&mc, &a.name, a.purge, &mut ui) {
        Ok(s) => s,
        // Already removed, but a remote revoke is pending: retry or abandon.
        Err(e) if e.code == flintvm_plugin::error::code::NOT_INSTALLED => {
            let out = lifecycle::remove_pending(&mc, &a.name, a.abandon_revoke)
                .map_err(|_| plugin_error(e))?;
            if ctx.json {
                return ctx.by_json(&out);
            }
            for o in &out {
                println!(
                    "{} {} ({}): remote identity {}",
                    if o.result.starts_with("pending") || o.result == "busy" {
                        ctx.ui.yellow("!")
                    } else {
                        ctx.ui.green("✓")
                    },
                    escape(&o.name),
                    o.installation,
                    escape(&o.result)
                );
            }
            return Ok(0);
        }
        Err(e) => return Err(plugin_error(e)),
    };
    if ctx.json {
        return ctx.by_json(&s);
    }
    println!(
        "{} Removed {} · stopped {} job{} · remote identity {} · {} Keychain item{} deleted",
        ctx.ui.green("✓"),
        escape(&s.name),
        s.stopped.len(),
        if s.stopped.len() == 1 { "" } else { "s" },
        escape(&s.remote),
        s.keychain_items_deleted,
        if s.keychain_items_deleted == 1 {
            ""
        } else {
            "s"
        },
    );
    if s.remote.starts_with("failed") {
        println!(
            "  {} the publisher may still list this Mac; remove it there",
            ctx.ui.yellow("note:")
        );
    }
    if s.remote.starts_with("pending") {
        println!(
            "  {} the publisher's hub was unreachable: everything local is gone except {} Keychain item{} the revoke needs; flintvm retries at login and every 15 minutes (now: flintvm plugin reconcile; give up: flintvm plugin rm {} --abandon-revoke)",
            ctx.ui.yellow("note:"),
            s.keychain_items_kept,
            if s.keychain_items_kept == 1 { "" } else { "s" },
            escape(&s.name)
        );
    }
    if !s.vms_left.is_empty() {
        println!(
            "  {} VMs it created stay, under your control: {} (`flintvm rm NAME` removes one)",
            s.vms_left.len(),
            s.vms_left
                .iter()
                .map(|v| escape(v))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for r in &s.retained {
        println!(
            "  kept {} (flintvm plugin rm {} --purge deletes it)",
            escape(r),
            escape(&s.name)
        );
    }
    Ok(0)
}

fn reconcile(ctx: &Ctx) -> Result<i32, CliError> {
    let mc = machine()?;
    let s = lifecycle::reconcile(&mc).map_err(plugin_error)?;
    if ctx.json {
        return ctx.by_json(&s);
    }
    if !ctx.quiet {
        println!(
            "started {} · rewrote {} · stopped {} · removed {} orphan job{}{}",
            s.started.len(),
            s.rewritten.len(),
            s.stopped.len(),
            s.removed_orphans.len(),
            if s.removed_orphans.len() == 1 {
                ""
            } else {
                "s"
            },
            if s.skipped.is_empty() {
                String::new()
            } else {
                format!(" · skipped {}", s.skipped.join(", "))
            }
        );
        for r in &s.revoked {
            println!("remote revoke completed: {}", escape(r));
        }
        for r in &s.revokes_pending {
            println!("remote revoke still pending: {}", escape(r));
        }
    }
    Ok(0)
}
