//! flintvm — microVMs on Apple silicon that feel like `docker run`.

mod cmd_build;
mod cmd_exec;
mod cmd_net;
mod cmd_network;
mod cmd_plugin;
mod cmd_ports;
mod cmd_run;
mod cmd_snapshot;
mod cmd_system;
mod cmd_vm;
mod cmd_workspace;
mod daemon;
mod doctor;
mod error;
mod mcp;
mod migrate;
mod progress;
mod publish;
mod term;
mod ui;

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use flint_client::Client;

use crate::error::CliError;
use crate::ui::Ui;

pub const ABOUT: &str = "MicroVMs on Apple silicon, fast enough to feel local";

#[derive(Parser, Debug)]
#[command(
    name = "flintvm",
    version,
    about = ABOUT,
    long_about = "flintvm runs Linux microVMs on Apple silicon in well under a second.\n\n\
                  Get started with `flintvm run` — it boots the default image and drops you\n\
                  into a shell. Run a command instead with `flintvm run alpine -- uname -a`.",

    after_help = "Docs: https://flintvm.buildwithcode.io/\n\
                  Examples:\n  \
                  flintvm run\n  \
                  flintvm run alpine -- uname -a\n  \
                  flintvm run --name web -p 8080:80\n  \
                  flintvm ls\n  \
                  flintvm snapshot web --name clean\n  \
                  flintvm fork clean -n 3"
)]
pub struct Cli {
    /// Print machine-readable JSON (read commands).
    #[arg(long, global = true)]
    pub json: bool,
    /// Daemon socket path (default ~/.flintvm/flintvmd.sock).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Disable colour.
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Suppress progress output.
    #[arg(short, long, global = true)]
    pub quiet: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Create and start a VM, then run a command or open a shell.
    Run(RunArgs),
    /// List VMs.
    #[command(visible_alias = "ps", alias = "list")]
    Ls(LsArgs),
    /// Run a command in a running VM and stream its output.
    Exec(ExecArgs),
    /// Open an interactive shell in a VM.
    Shell(ShellArgs),
    /// Connect stdio to a raw guest vsock port (like nc).
    Connect(ConnectArgs),
    /// Copy a file between the host and a VM (NAME:/path).
    Cp(CpArgs),
    /// Add, remove or list a running VM's published ports.
    Port(PortArgs),
    /// Stop a VM (or every VM with --all).
    Stop(StopArgs),
    /// Start a stopped VM.
    Start(NamesArgs),
    /// Pause a running VM.
    #[command(hide = true)]
    Pause(NamesArgs),
    /// Resume a paused VM.
    #[command(hide = true)]
    Resume(NamesArgs),
    /// Remove a VM.
    #[command(visible_alias = "remove", alias = "delete")]
    Rm(RmArgs),
    /// Save a snapshot of a running VM.
    Snapshot(SnapshotArgs),
    /// List or remove snapshots.
    Snapshots(SnapshotsArgs),
    /// Boot N clones from a snapshot in milliseconds.
    Fork(ForkArgs),
    /// Build an image from a Flintfile in a throwaway microVM.
    Build(BuildArgs),
    /// Persistent agent workspaces: create, exec, warm stop, fork, pull.
    Workspace(cmd_workspace::WorkspaceArgs),
    /// Run a stdio MCP server exposing VM and workspace tools to host agents.
    Mcp,
    /// Pull an OCI image and build a bootable root disk.
    Pull(PullArgs),
    /// List, import or remove images.
    Images(ImagesArgs),
    /// Show a VM's console log.
    Logs(LogsArgs),
    /// Show full details of a VM.
    Inspect(NamesArgs),
    /// Show daemon, host and version information.
    Info,
    /// Check that this Mac can run flintvm; print fixes for anything missing.
    Doctor,
    /// Stream daemon events (state changes, snapshots).
    Events,
    /// Inspect or change a VM's network egress policy and audit log.
    Net(NetArgs),
    /// Manage named userspace networks (VM-to-VM by name).
    Network(NetworkArgs),
    /// Manage the flintvmd daemon.
    Daemon(DaemonArgs),
    /// Install, run and remove publisher plugins (signed, per-user LaunchAgents).
    Plugin(cmd_plugin::PluginArgs),
    /// Print shell completions.
    Completions(CompletionsArgs),
    /// Print version information.
    Version,
    /// Print bundled components, licenses and corresponding-source locations.
    Licenses,
    /// Move a pre-0.2 ~/.flint store to ~/.flintvm (runs automatically).
    #[command(hide = true)]
    Migrate,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Image to boot (default: the daemon's default image, alpine).
    #[arg(value_name = "IMAGE")]
    pub image: Option<String>,
    /// Command to run; without it you get a shell. With -d, these replace the
    /// image CMD (the image ENTRYPOINT is kept).
    #[arg(last = true, value_name = "CMD", num_args = 0.., allow_hyphen_values = true)]
    pub cmd: Vec<String>,
    /// Override the image ENTRYPOINT (one executable; pass "" to clear it).
    #[arg(long, value_name = "CMD", allow_hyphen_values = true)]
    pub entrypoint: Option<String>,
    /// Do not start the image command as the VM's main service (exec-driven).
    #[arg(long)]
    pub no_cmd: bool,
    /// Restart policy for the main service: no, on-failure or always.
    #[arg(long, value_name = "POLICY", default_value = "no", value_parser = parse_restart)]
    pub restart: flint_api::RestartPolicy,
    /// Name the VM (default: a friendly random name).
    #[arg(short = 'n', long)]
    pub name: Option<String>,
    /// vCPUs (default 2).
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Memory, e.g. 512m or 1g (default 512m).
    #[arg(short = 'm', long, value_name = "SIZE")]
    pub mem: Option<String>,
    /// Grow the VM's disk, e.g. 20g (default: the image's size). The
    /// filesystem grows with it at boot; never smaller than the image.
    #[arg(long, value_name = "SIZE", value_parser = flint_api::parse_disk_gib)]
    pub disk: Option<u64>,
    /// Environment variable for the VM (repeatable; KEY inherits from your shell).
    #[arg(short = 'e', long = "env", value_name = "KEY=VAL")]
    pub env: Vec<String>,
    /// Publish a port: [ADDR:]HOST:GUEST, e.g. 8080:80 or 0.0.0.0:8080:80
    /// (binds 127.0.0.1 by default; repeatable).
    #[arg(short = 'p', long = "publish", value_name = "[ADDR:]HOST:GUEST")]
    pub ports: Vec<String>,
    /// Label the VM, KEY=VAL (repeatable).
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
    /// Keep the VM after the command exits.
    #[arg(long)]
    pub keep: bool,
    /// Allocate a TTY for the command.
    #[arg(short = 't', long)]
    pub tty: bool,
    /// Egress policy: full,host:none (default), full, none, dev, llm, or
    /// allow:<domains|cidrs|port:N> — e.g. allow:github.com,pypi.org.
    /// Add host:PORT for a port on this Mac's localhost (10.0.2.2 in the VM).
    #[arg(long, value_name = "POLICY")]
    pub net: Option<String>,
    /// Attach to a named network: peers resolve each other by VM name.
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Additional DNS alias on the named network (repeatable).
    #[arg(long = "alias", value_name = "NAME")]
    pub aliases: Vec<String>,
    /// Share a host directory into the guest: HOST:GUEST[:ro] (repeatable).
    #[arg(short = 'v', long = "volume", value_name = "HOST:GUEST[:ro]")]
    pub volumes: Vec<String>,
    /// Auto-pause this VM after N idle seconds (0 disables; omit uses the
    /// daemon default, which is off).
    #[arg(long, value_name = "SECS", value_parser = parse_idle_secs)]
    pub idle: Option<u64>,
    /// Boot in the background and print the VM name.
    #[arg(short = 'd', long)]
    pub detach: bool,
    /// Print a phase breakdown (image, disk, boot, exec, cleanup).
    #[arg(long)]
    pub timings: bool,
}

fn parse_restart(value: &str) -> Result<flint_api::RestartPolicy, String> {
    value.parse()
}

#[derive(Args, Debug)]
pub struct NetworkArgs {
    #[command(subcommand)]
    pub cmd: NetworkCmd,
}

#[derive(Subcommand, Debug)]
pub enum NetworkCmd {
    /// Create a named network (private 10.89.N.0/24 overlay).
    Create {
        /// Network name.
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// List named networks.
    #[command(visible_alias = "list")]
    Ls,
    /// Remove a named network (must have no VMs or snapshots).
    Rm {
        /// Network name.
        #[arg(value_name = "NAME")]
        name: String,
    },
}

#[derive(Args, Debug)]
pub struct NetArgs {
    #[command(subcommand)]
    pub cmd: NetCmd,
}

#[derive(Subcommand, Debug)]
pub enum NetCmd {
    /// Show a VM's recent egress decisions (allowed and denied).
    Log(NetLogArgs),
    /// Show or change a VM's egress policy without restarting it.
    Policy(NetPolicyArgs),
}

#[derive(Args, Debug)]
pub struct NetLogArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Only entries newer than this sequence number.
    #[arg(long, value_name = "N")]
    pub since: Option<u64>,
    /// Maximum entries to show (newest kept).
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct NetPolicyArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// New policy: full, none, dev, llm, allow:<domains|cidrs|port:N>, or JSON.
    /// Omit to print the current policy.
    #[arg(value_name = "SPEC", allow_hyphen_values = true)]
    pub spec: Option<String>,
}

#[derive(Args, Debug)]
pub struct PortArgs {
    #[command(subcommand)]
    pub cmd: PortCmd,
}

#[derive(Subcommand, Debug)]
pub enum PortCmd {
    /// Publish a host port to a VM: [ADDR:]HOST:GUEST (default 127.0.0.1).
    Add {
        #[arg(value_name = "VM")]
        vm: String,
        #[arg(value_name = "[ADDR:]HOST:GUEST")]
        publish: String,
    },
    /// Remove a published host port from a VM.
    Rm {
        #[arg(value_name = "VM")]
        vm: String,
        #[arg(value_name = "HOST")]
        host: u16,
    },
    /// List a VM's published ports.
    #[command(visible_alias = "list")]
    Ls {
        #[arg(value_name = "VM")]
        vm: String,
    },
}

#[derive(Args, Debug, Default)]
pub struct LsArgs {
    /// Show only VMs in this state (running, paused, stopped, error).
    #[arg(long, value_name = "STATE")]
    pub filter: Option<String>,
    /// Show only running VMs.
    #[arg(long)]
    pub running: bool,
    /// Add a REASON column for VMs in an error state.
    #[arg(short = 'w', long)]
    pub wide: bool,
    /// Show forks nested under their source VM.
    #[arg(long)]
    pub tree: bool,
}

#[derive(Args, Debug)]
pub struct ExecArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Command and arguments (after `--`).
    #[arg(last = true, value_name = "CMD", num_args = 0.., allow_hyphen_values = true)]
    pub cmd: Vec<String>,
    /// Allocate a TTY (use for interactive programs).
    #[arg(short = 't', long)]
    pub tty: bool,
    /// Working directory inside the VM.
    #[arg(short = 'w', long, value_name = "DIR")]
    pub workdir: Option<String>,
    /// User to run as (name or uid); defaults to the image's USER.
    #[arg(short = 'u', long, value_name = "USER")]
    pub user: Option<String>,
    /// Start the command detached (setsid, stdio to the VM log) and print its PID.
    #[arg(short = 'd', long)]
    pub detach: bool,
}

#[derive(Args, Debug)]
pub struct ConnectArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Guest vsock port (e.g. 5252 for flint-agent).
    #[arg(value_name = "PORT")]
    pub port: u16,
}

#[derive(Args, Debug)]
pub struct ShellArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Shell to run (default /bin/sh).
    #[arg(last = true, value_name = "SHELL", num_args = 0..)]
    pub cmd: Vec<String>,
}

#[derive(Args, Debug)]
pub struct CpArgs {
    /// SOURCE (NAME:/path or a local path).
    #[arg(value_name = "SRC")]
    pub src: String,
    /// DESTINATION (NAME:/path or a local path).
    #[arg(value_name = "DST")]
    pub dst: String,
}

#[derive(Args, Debug)]
pub struct NamesArgs {
    /// VM name(s) or id(s).
    #[arg(value_name = "NAME", required = true)]
    pub names: Vec<String>,
}

#[derive(Args, Debug)]
pub struct StopArgs {
    /// VM name(s) or id(s).
    #[arg(value_name = "NAME", required_unless_present = "all")]
    pub names: Vec<String>,
    /// Stop every running or paused VM.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
}

#[derive(Args, Debug)]
pub struct RmArgs {
    /// VM name(s) or id(s).
    #[arg(value_name = "NAME", required = true)]
    pub names: Vec<String>,
    /// Stop and remove even if running.
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct SnapshotArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Snapshot name (default: generated).
    #[arg(long = "name", value_name = "SNAPSHOT")]
    pub snapshot_name: Option<String>,
    /// Label the snapshot, KEY=VAL (repeatable).
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
    /// Pause the VM before snapshotting and leave it paused.
    #[arg(long, hide = true)]
    pub leave_paused: bool,
    /// Snapshot even if the guest agent cannot confirm managed secrets were
    /// cleared. The snapshot will contain secrets still held in guest memory.
    #[arg(long)]
    pub allow_secrets_in_snapshot: bool,
    /// Default post-restore hook for forks of this snapshot (runs in each clone
    /// after RNG reseed, before it reports ready).
    #[arg(long, value_name = "CMD")]
    pub on_fork: Option<String>,
    /// Default env override for forks, KEY=VAL (repeatable; written to /run/flint/env).
    #[arg(short = 'e', long = "env", value_name = "KEY=VAL")]
    pub env: Vec<String>,
}

#[derive(Args, Debug)]
pub struct SnapshotsArgs {
    #[command(subcommand)]
    pub cmd: Option<SnapshotsCmd>,
}

#[derive(Subcommand, Debug)]
pub enum SnapshotsCmd {
    /// List snapshots (default).
    Ls {
        /// Only snapshots of this VM.
        #[arg(long, value_name = "NAME")]
        vm: Option<String>,
        /// Only snapshots with this label (repeatable).
        #[arg(long = "label", value_name = "K=V")]
        label: Vec<String>,
    },
    /// Show one snapshot in detail.
    Inspect {
        /// Snapshot name, id, or VM/SNAPSHOT.
        #[arg(value_name = "SNAPSHOT")]
        key: String,
    },
    /// Remove a snapshot.
    Rm {
        /// Snapshot name, id, or VM/SNAPSHOT.
        #[arg(value_name = "SNAPSHOT")]
        key: String,
        /// Remove even if live forks use it (they keep running, cannot restart).
        #[arg(short, long)]
        force: bool,
    },
    /// Remove orphaned snapshots (missing files or no record).
    Prune {
        /// Show what would be removed without removing it.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args, Debug)]
pub struct ForkArgs {
    /// VM (its latest snapshot) or a snapshot name/id.
    #[arg(value_name = "SOURCE")]
    pub source: String,
    /// Number of clones (1-32).
    #[arg(short = 'n', long, default_value = "1", value_parser = clap::value_parser!(u32).range(1..=32))]
    pub count: u32,
    /// Name for a single clone.
    #[arg(long)]
    pub name: Option<String>,
    /// Prefix for generated clone names, e.g. `web-`.
    #[arg(long)]
    pub name_prefix: Option<String>,
    /// Label each clone, KEY=VAL (repeatable).
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
    /// Must match the snapshot's vCPUs.
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Must match the snapshot's memory.
    #[arg(short = 'm', long, value_name = "SIZE")]
    pub mem: Option<String>,
    /// Must match the snapshot's disk (clones keep it).
    #[arg(long, value_name = "SIZE", value_parser = flint_api::parse_disk_gib)]
    pub disk: Option<u64>,
    /// Auto-pause each clone after N idle seconds (0 disables; default:
    /// inherit the snapshot/source VM's setting; omit uses daemon default).
    #[arg(long, value_name = "SECS", value_parser = parse_idle_secs)]
    pub idle: Option<u64>,
    /// Create but do not boot the clones.
    #[arg(long)]
    pub no_start: bool,
    /// Print a per-clone phase breakdown.
    #[arg(long)]
    pub timings: bool,
    /// Allow forking a snapshot that has writable host shares (clones will
    /// write the same host directory).
    #[arg(long)]
    pub allow_shared_writes: bool,
    /// Post-restore hook to run in each clone after RNG reseed, before ready
    /// (overrides the snapshot's recorded default).
    #[arg(long, value_name = "CMD")]
    pub on_fork: Option<String>,
    /// Env override for clones, KEY=VAL (repeatable; written to /run/flint/env).
    #[arg(short = 'e', long = "env", value_name = "KEY=VAL")]
    pub env: Vec<String>,
    /// Join a named network (default: inherit the snapshot's network).
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Additional DNS alias for a single clone (repeatable).
    #[arg(long = "alias", value_name = "NAME")]
    pub aliases: Vec<String>,
    /// Publish a port on every clone: [ADDR:]HOST:GUEST, or HOST+:GUEST to
    /// increment the host port per clone (repeatable).
    #[arg(short = 'p', long = "publish", value_name = "[ADDR:]HOST:GUEST")]
    pub ports: Vec<String>,
}

#[derive(Args, Debug)]
pub struct PullArgs {
    /// Image reference, e.g. alpine.
    #[arg(value_name = "IMAGE")]
    pub image: String,
    /// Rebuild the image even if a cached build exists (e.g. to pick up a new agent).
    #[arg(long)]
    pub refresh: bool,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// VM name or id.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Follow the log as it grows.
    #[arg(short, long)]
    pub follow: bool,
    /// Show only the last N lines.
    #[arg(long, value_name = "N")]
    pub tail: Option<usize>,
    /// Show the VMM's diagnostics and machine-readable events instead of the guest console.
    #[arg(long)]
    pub vmm: bool,
}

#[derive(Args, Debug)]
pub struct BuildArgs {
    /// Flintfile to build.
    #[arg(
        short = 'f',
        long = "file",
        value_name = "PATH",
        default_value = "Flintfile"
    )]
    pub file: PathBuf,
    /// Name to register the image under.
    #[arg(short = 't', long = "tag", value_name = "NAME")]
    pub tag: String,
    /// Ignore a cached build of the same recipe.
    #[arg(long)]
    pub no_cache: bool,
    /// Build VM vCPUs (default 2).
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Build VM memory, e.g. 2g (default 2g).
    #[arg(short = 'm', long, value_name = "SIZE")]
    pub mem: Option<String>,
    /// Build disk size, e.g. 12G (default 8G; Flintfile DISK overrides).
    #[arg(long, value_name = "SIZE")]
    pub disk: Option<String>,
    /// Label the image, KEY=VAL (repeatable).
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ImagesArgs {
    #[command(subcommand)]
    pub cmd: Option<ImagesCmd>,
}

#[derive(Subcommand, Debug)]
pub enum ImagesCmd {
    /// List images (default).
    Ls,
    /// Register a prebuilt arm64 ext4 disk as an image.
    Import {
        /// Name to register (usable with `flintvm run NAME`).
        #[arg(value_name = "NAME")]
        name: String,
        /// Path to a prebuilt ext4 disk.
        #[arg(value_name = "DISK")]
        path: PathBuf,
        /// Label the image, KEY=VAL (repeatable).
        #[arg(long = "label", value_name = "K=V")]
        label: Vec<String>,
    },
    /// Remove an image.
    Rm {
        #[arg(value_name = "IMAGE")]
        reference: String,
    },
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub cmd: Option<DaemonCmd>,
    /// Write the daemon log here (default ~/.flintvm/logs/flintvmd.log).
    #[arg(long, global = true, value_name = "PATH")]
    pub log: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCmd {
    /// Show whether flintvmd is running.
    Status,
    /// Start flintvmd in the background.
    Start,
    /// Stop flintvmd.
    Stop,
    /// Restart flintvmd.
    Restart,
    /// Install a launchd agent so flintvmd starts at login.
    Install,
    /// Remove the launchd agent.
    Uninstall,
    /// Read or write daemon configuration.
    Config(ConfigArgs),
}

#[derive(Args, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: Option<ConfigCmd>,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Show all configuration.
    Ls,
    /// Read one key.
    Get { key: String },
    /// Set one key (vm_budget, kernel, rootfs, image, vmm_bin).
    Set { key: String, value: String },
}

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Shell: bash, zsh, fish, elvish or powershell.
    #[arg(value_name = "SHELL")]
    pub shell: clap_complete::Shell,
}

pub struct Ctx {
    pub client: Client,
    pub ui: Ui,
    pub json: bool,
    pub quiet: bool,
}

impl Ctx {
    fn by_json(&self, value: &impl serde::Serialize) -> Result<i32, CliError> {
        println!(
            "{}",
            serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
        );
        Ok(0)
    }
}

fn main() {
    // `flintvm ls | head -1`: when the reader of stdout goes away, std's print
    // macros panic with EPIPE. Exit quietly like other Unix tools (status 141,
    // as if killed by SIGPIPE) without restoring SIGPIPE itself, which would
    // also kill exec/connect on a closed socket instead of reporting it.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        // std's print macros say "failed printing to stdout: Broken pipe";
        // libraries that unwrap a write say `kind: BrokenPipe`. Socket errors
        // in exec/connect are returned as values, never panics.
        if msg.contains("Broken pipe") || msg.contains("BrokenPipe") {
            std::process::exit(141);
        }
        default_hook(info);
    }));
    if std::env::args_os().len() == 1 {
        println!(
            "Get started with flintvm

  flintvm doctor                       Check this Mac
  flintvm run                          Open a Linux shell (exit to leave)
  flintvm workspace create demo --image agent --repo .
                                     Copy the current Git repo into a workspace

For all commands: flintvm --help"
        );
        return;
    }
    let cli = Cli::parse();
    let json = cli.json;
    let code = match run(cli) {
        Ok(code) => code,
        Err(e) => {
            let ui = Ui::new(false, false);
            match &e.code {
                // Coded errors keep the API's {error, code, hint} shape under --json.
                Some(code) if json => eprintln!(
                    "{}",
                    serde_json::json!({"error": e.message, "code": code, "hint": e.hint})
                ),
                Some(code) => eprintln!("{} {}", ui.red(&format!("error[{code}]:")), e.message),
                None => eprintln!("{} {}", ui.red("error:"), e.message),
            }
            if let (Some(hint), false) = (&e.hint, json && e.code.is_some()) {
                eprintln!("  {} {hint}", ui.yellow("hint:"));
            }
            e.exit
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<i32, CliError> {
    let ui = Ui::new(cli.no_color, cli.quiet);
    let json = cli.json;
    let socket = cli.socket.clone().unwrap_or_else(daemon::default_socket);
    let quiet = cli.quiet;
    let ctx = |needs_daemon: bool| -> Result<Ctx, CliError> {
        let client = if needs_daemon {
            daemon::connect(&socket, &ui)?
        } else {
            Client::new(&socket)
        };
        Ok(Ctx {
            client,
            ui,
            json,
            quiet,
        })
    };

    // flint 0.1 kept its data in ~/.flint: move it before the first command
    // that touches the store. While old VMs still run, `stop` talks to the
    // old daemon so `flint stop --all` can unblock the move.
    // Plugin commands only read ~/.flintvm/plugins (or nothing at all in a
    // dry run) and must work while an old store is still in use.
    let migrates = !matches!(
        cli.cmd,
        Cmd::Completions(_) | Cmd::Version | Cmd::Licenses | Cmd::Migrate | Cmd::Plugin(_)
    );
    if migrates && migrate::uses_default_store(cli.socket.is_some()) {
        match migrate::ensure(&ui) {
            Ok(_) => {}
            Err(flint_api::legacy::MigrateError::VmsRunning { .. })
                if matches!(cli.cmd, Cmd::Stop(_)) =>
            {
                let Cmd::Stop(args) = cli.cmd else {
                    unreachable!()
                };
                let legacy = flint_api::legacy::Paths::default_for_user().legacy_socket();
                let code = cmd_vm::stop(
                    &Ctx {
                        client: Client::new(legacy),
                        ui,
                        json,
                        quiet,
                    },
                    args,
                )?;
                if let Err(e) = migrate::ensure(&ui) {
                    let e = migrate::cli_error(&e);
                    eprintln!("{} {}", ui.yellow("note:"), e.message);
                }
                return Ok(code);
            }
            // doctor reports a blocked migration as a check instead.
            Err(_) if matches!(cli.cmd, Cmd::Doctor) => {}
            Err(e) => return Err(migrate::cli_error(&e)),
        }
    }

    match cli.cmd {
        Cmd::Run(args) => cmd_run::run(&ctx(true)?, args),
        Cmd::Ls(args) => cmd_vm::ls(&ctx(true)?, args),
        Cmd::Exec(args) => cmd_exec::exec(&ctx(true)?, args),
        Cmd::Shell(args) => cmd_exec::shell(&ctx(true)?, args),
        Cmd::Connect(args) => cmd_exec::connect(&ctx(true)?, args),
        Cmd::Cp(args) => cmd_exec::cp(&ctx(true)?, args),
        Cmd::Port(args) => cmd_ports::run(&ctx(true)?, args),
        Cmd::Stop(args) => cmd_vm::stop(&ctx(true)?, args),
        Cmd::Start(args) => cmd_vm::start(&ctx(true)?, args),
        Cmd::Pause(args) => cmd_vm::pause(&ctx(true)?, args),
        Cmd::Resume(args) => cmd_vm::resume(&ctx(true)?, args),
        Cmd::Rm(args) => cmd_vm::remove(&ctx(true)?, args),
        Cmd::Inspect(args) => cmd_vm::inspect(&ctx(true)?, args),
        Cmd::Snapshot(args) => cmd_snapshot::snapshot(&ctx(true)?, args),
        Cmd::Snapshots(args) => cmd_snapshot::snapshots(&ctx(true)?, args),
        Cmd::Fork(args) => cmd_snapshot::fork(&ctx(true)?, args),
        Cmd::Build(args) => cmd_build::build(&ctx(true)?, args),
        Cmd::Workspace(args) => cmd_workspace::run(&ctx(true)?, args),
        Cmd::Mcp => mcp::run(&ctx(true)?),
        Cmd::Pull(args) => cmd_system::pull(&ctx(true)?, args),
        Cmd::Images(args) => cmd_system::images(&ctx(true)?, args),
        Cmd::Logs(args) => cmd_exec::logs(&ctx(true)?, args),
        Cmd::Info => cmd_system::info(&ctx(true)?),
        Cmd::Events => cmd_system::events(&ctx(true)?),
        Cmd::Net(args) => cmd_net::net(&ctx(true)?, args),
        Cmd::Network(args) => cmd_network::network(&ctx(true)?, args),
        Cmd::Licenses => cmd_system::licenses(&ctx(false)?),
        Cmd::Migrate => {
            if !migrate::uses_default_store(cli.socket.is_some()) {
                ui.say("custom data directory or socket set; nothing to migrate");
                return Ok(0);
            }
            match migrate::ensure(&ui).map_err(|e| migrate::cli_error(&e))? {
                Some(_) => {}
                None => ui.say("nothing to migrate"),
            }
            Ok(0)
        }
        Cmd::Doctor => doctor::run(&ctx(false)?, &socket),
        Cmd::Daemon(args) => cmd_system::daemon(&ctx(false)?, &socket, args),
        Cmd::Plugin(args) => cmd_plugin::run(&ctx(false)?, args),
        Cmd::Completions(args) => {
            use clap::CommandFactory as _;
            let mut cmd = Cli::command();
            clap_complete::generate(args.shell, &mut cmd, "flintvm", &mut std::io::stdout());
            Ok(0)
        }
        Cmd::Version => {
            println!(
                "flintvm {} (api {})",
                env!("CARGO_PKG_VERSION"),
                flint_api::API_VERSION
            );
            Ok(0)
        }
    }
}

/// Parse `--idle` seconds: `3`, `30s`, `30m`, `1h`, `0`/`off`.
pub(crate) fn parse_idle_secs(s: &str) -> Result<u64, String> {
    let v = s.trim();
    let lower = v.to_ascii_lowercase();
    if lower == "off" || lower == "none" || lower == "0" {
        return Ok(0);
    }
    let (num, mult) = if let Some(n) = lower.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = lower.strip_suffix('h') {
        (n, 3600)
    } else {
        (lower.as_str(), 1)
    };
    let n: u64 = num.trim().parse().map_err(|_| {
        format!("bad idle duration {s:?}: use seconds (e.g. 300), 30m, 1h, or 0/off")
    })?;
    Ok(n.saturating_mul(mult))
}

/// Parse `KEY=VAL` (or inherit `KEY` from the environment) arguments.
fn parse_kv(items: &[String]) -> Result<std::collections::BTreeMap<String, String>, CliError> {
    let mut out = std::collections::BTreeMap::new();
    for item in items {
        match item.split_once('=') {
            Some((k, v)) => {
                if k.is_empty() {
                    return Err(CliError::new(format!("bad KEY=VAL: {item:?}"))
                        .hint("for example -e FOO=bar"));
                }
                out.insert(k.to_string(), v.to_string());
            }
            None => {
                if let Ok(v) = std::env::var(item) {
                    out.insert(item.clone(), v);
                } else {
                    return Err(CliError::new(format!(
                        "-e {item} has no value and {item} is not set in your environment"
                    ))
                    .hint("use -e KEY=VAL, or export KEY first to inherit it"));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_run_forms() {
        let cli = Cli::try_parse_from(["flint", "run"]).unwrap();
        match cli.cmd {
            Cmd::Run(a) => {
                assert!(a.image.is_none());
                assert!(a.cmd.is_empty());
                assert!(!a.keep);
            }
            _ => panic!("expected run"),
        }
        let cli = Cli::try_parse_from(["flint", "run", "alpine", "--", "uname", "-a"]).unwrap();
        match cli.cmd {
            Cmd::Run(a) => {
                assert_eq!(a.image.as_deref(), Some("alpine"));
                assert_eq!(a.cmd, vec!["uname", "-a"]);
            }
            _ => panic!("expected run"),
        }
        let cli = Cli::try_parse_from(["flint", "run", "--", "echo", "hi"]).unwrap();
        match cli.cmd {
            Cmd::Run(a) => {
                assert!(a.image.is_none());
                assert_eq!(a.cmd, vec!["echo", "hi"]);
            }
            _ => panic!("expected run"),
        }
        let cli = Cli::try_parse_from([
            "flint", "run", "alpine", "-n", "web", "--mem", "1g", "-e", "A=B", "-p", "8080:80",
            "--", "true",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Run(a) => {
                assert_eq!(a.name.as_deref(), Some("web"));
                assert_eq!(a.mem.as_deref(), Some("1g"));
                assert_eq!(a.env, vec!["A=B"]);
            }
            _ => panic!("expected run"),
        }
        let cli = Cli::try_parse_from(["flint", "run", "alpine", "--idle", "30m"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Run(a) if a.idle == Some(1800)));
        let cli = Cli::try_parse_from(["flint", "fork", "base", "--idle", "0"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Fork(a) if a.idle == Some(0)));
        assert!(Cli::try_parse_from(["flint", "attach", "web"]).is_err());
        assert!(Cli::try_parse_from(["flint", "console", "web"]).is_err());
    }

    #[test]
    fn kv_parsing_and_inheritance() {
        unsafe { std::env::set_var("FLINT_TEST_KV", "inherited") };
        let kv = parse_kv(&["A=1".into(), "FLINT_TEST_KV".into()]).unwrap();
        assert_eq!(kv["A"], "1");
        assert_eq!(kv["FLINT_TEST_KV"], "inherited");
        assert!(parse_kv(&["MISSING_KEY_XYZ".into()]).is_err());
    }

    #[test]
    fn ls_aliases() {
        let cli = Cli::try_parse_from(["flint", "ps"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Ls(_)));
        let cli = Cli::try_parse_from(["flint", "rm", "--force", "a"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Rm(a) if a.force && a.names == ["a"]));
    }
}
