//! `flintvm workspace ...`: persistent agent workspaces (named VM + repo in
//! /work, warm stop/resume, secrets, forks, diff/pull).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use clap::{Args, Subcommand};
use flint_api::{
    PortMapping, VmState, WorkspaceCreateRequest, WorkspaceForkRequest, WorkspaceMount,
    WorkspacePullRequest, WorkspaceSecretsUpdate, format_age, format_mib, format_ms,
    parse_size_mib,
};

use crate::Ctx;
use crate::error::CliError;
use crate::ui::Table;

#[derive(Args, Debug)]
pub struct WorkspaceArgs {
    #[command(subcommand)]
    pub cmd: WorkspaceCmd,
}

#[derive(Subcommand, Debug)]
pub enum WorkspaceCmd {
    /// Create a workspace and boot it.
    Create(WorkspaceCreateArgs),
    /// List workspaces.
    #[command(visible_alias = "list")]
    Ls(WorkspaceLsArgs),
    /// Show one workspace in detail.
    Inspect(WorkspaceName),
    /// Open a shell in a workspace (starts it if needed).
    Shell(crate::ShellArgs),
    /// Run a command in a workspace (starts it if needed).
    Exec(crate::ExecArgs),
    /// Stop a workspace (warm snapshot by default; --cold keeps only the disk).
    Stop(WorkspaceStopArgs),
    /// Start/resume a workspace.
    Start(WorkspaceName),
    /// Remove a workspace.
    Rm(WorkspaceRmArgs),
    /// Fork N clones from the workspace's current state.
    Fork(WorkspaceForkArgs),
    /// Show the guest's git diff vs the workspace base commit.
    Diff(WorkspaceName),
    /// Pull the guest's changes back as a branch in the host repo.
    Pull(WorkspacePullArgs),
    /// Manage the workspace's secrets (names only in listings).
    Secrets(WorkspaceSecretsArgs),
    /// Delete orphan workspace-fork snapshots and report disk used.
    Gc,
}

#[derive(Args, Debug)]
pub struct WorkspaceLsArgs {
    /// Include allocated disk per workspace (VM dir, snapshots, secrets).
    #[arg(long)]
    pub size: bool,
}

#[derive(Args, Debug)]
pub struct WorkspaceSecretsArgs {
    #[command(subcommand)]
    pub cmd: WorkspaceSecretsCmd,
}

#[derive(Subcommand, Debug)]
pub enum WorkspaceSecretsCmd {
    /// Set secrets: NAME=VALUE, NAME=@FILE, NAME=env:VAR.
    Set {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(value_name = "NAME=SOURCE", required = true)]
        specs: Vec<String>,
    },
    /// Remove secrets by name.
    Unset {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(value_name = "SECRET", required = true)]
        keys: Vec<String>,
    },
    /// List secret names (values are never printed).
    Ls {
        #[arg(value_name = "NAME")]
        name: String,
    },
}

#[derive(Args, Debug)]
pub struct WorkspaceName {
    #[arg(value_name = "NAME")]
    pub name: String,
}

#[derive(Args, Debug)]
pub struct WorkspaceCreateArgs {
    /// Workspace name.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Host git repo path (copied into /work) or git URL (cloned in the guest).
    #[arg(long, value_name = "PATH|URL")]
    pub repo: Option<String>,
    /// Guest image (e.g. agent, ubuntu:24.04, alpine).
    #[arg(long, value_name = "IMAGE")]
    pub image: Option<String>,
    /// vCPUs (1-4; snapshots, forks and warm stop support at most 4).
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Memory, e.g. 512m or 2g.
    #[arg(short = 'm', long, value_name = "SIZE")]
    pub mem: Option<String>,
    /// Grow the workspace VM's disk, e.g. 40g (default: the image's size).
    #[arg(long, value_name = "SIZE", value_parser = flint_api::parse_disk_gib)]
    pub disk: Option<u64>,
    /// Mount a host directory HOST:GUEST[:ro] (virtio-fs; live edits).
    #[arg(long = "mount", value_name = "HOST:GUEST[:ro]")]
    pub mounts: Vec<String>,
    /// Publish a port: [ADDR:]HOST:GUEST (default 127.0.0.1; repeatable).
    /// Tied to the workspace lifecycle.
    #[arg(short = 'p', long = "publish", value_name = "[ADDR:]HOST:GUEST")]
    pub ports: Vec<String>,
    /// Egress policy: full,host:none (default), full, none, dev, llm, or
    /// allow:<domains|cidrs|port:N>. Add host:PORT for a port on this Mac's localhost.
    #[arg(long, value_name = "POLICY")]
    pub net: Option<String>,
    /// Attach the workspace VM to a named network.
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Additional DNS alias on the named network (repeatable).
    #[arg(long = "alias", value_name = "NAME")]
    pub aliases: Vec<String>,
    /// Env var for the workspace, KEY=VAL or KEY (repeatable).
    #[arg(short = 'e', long = "env", value_name = "KEY[=VAL]")]
    pub env: Vec<String>,
    /// Secret: NAME=@file, NAME=env:VAR, or NAME=value (repeatable, stored 0600 by flintvmd).
    #[arg(long = "secret", value_name = "NAME=SOURCE")]
    pub secrets: Vec<String>,
    /// Auto-pause after this many idle seconds (0 disables; omit uses the
    /// daemon default, which is off).
    #[arg(long, value_name = "SECS", value_parser = crate::parse_idle_secs)]
    pub idle: Option<u64>,
    /// Host repo to pull a --repo URL workspace into (default: current repo).
    #[arg(long, value_name = "PATH", hide = true)]
    pub host_repo: Option<String>,
}

#[derive(Args, Debug)]
pub struct WorkspaceStopArgs {
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Full stop: keep the disk but drop memory (no warm snapshot).
    #[arg(long)]
    pub cold: bool,
    /// Snapshot even if the guest agent cannot confirm managed secrets were
    /// cleared. The snapshot will contain secrets still held in guest memory.
    #[arg(long)]
    pub allow_secrets_in_snapshot: bool,
}

#[derive(Args, Debug)]
pub struct WorkspaceRmArgs {
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Remove even if running or if forks reference the workspace.
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct WorkspaceForkArgs {
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Number of clones (1-32).
    #[arg(short = 'n', long, default_value = "1", value_parser = clap::value_parser!(u32).range(1..=32))]
    pub count: u32,
    /// Name for a single clone.
    #[arg(long)]
    pub clone_name: Option<String>,
    /// Prefix for generated clone names, e.g. task-.
    #[arg(long)]
    pub name_prefix: Option<String>,
    /// Also give each fork the workspace's secrets (default: clear them).
    #[arg(long)]
    pub keep_secrets: bool,
    /// Allow forks to share writable host mounts with the source workspace.
    #[arg(long)]
    pub allow_shared_writes: bool,
    /// Snapshot even if the guest agent cannot confirm managed secrets were
    /// cleared. The snapshot (and any fork from it) will contain them.
    #[arg(long)]
    pub allow_secrets_in_snapshot: bool,
    /// Override the idle auto-pause timeout inherited from the workspace
    /// (0 disables).
    #[arg(long, value_name = "SECS", value_parser = crate::parse_idle_secs)]
    pub idle: Option<u64>,
    /// Publish a port on every clone: [ADDR:]HOST:GUEST, or HOST+:GUEST to
    /// increment the host port per clone (repeatable).
    #[arg(short = 'p', long = "publish", value_name = "[ADDR:]HOST:GUEST")]
    pub ports: Vec<String>,
    /// Create without starting.
    #[arg(long)]
    pub no_start: bool,
    /// Post-restore hook to run in each clone after RNG reseed, before ready.
    #[arg(long, value_name = "CMD")]
    pub on_fork: Option<String>,
    /// Env override for clones, KEY=VAL (repeatable; written to /run/flint/env).
    #[arg(short = 'e', long = "env", value_name = "KEY=VAL")]
    pub env: Vec<String>,
    /// Join a named network (default: inherit the workspace's network).
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Additional DNS alias for a single fork (repeatable).
    #[arg(long = "alias", value_name = "NAME")]
    pub aliases: Vec<String>,
}

#[derive(Args, Debug)]
pub struct WorkspacePullArgs {
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Host branch to create (default flint/<name>).
    #[arg(long, value_name = "BRANCH")]
    pub branch: Option<String>,
}

fn parse_secrets(items: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    let mut out = BTreeMap::new();
    for item in items {
        let Some((name, spec)) = item.split_once('=') else {
            return Err(CliError::new(format!(
                "bad --secret {item:?}: expected NAME=VALUE, NAME=@FILE or NAME=env:VAR"
            )));
        };
        if name.is_empty() {
            return Err(CliError::new(format!("bad --secret {item:?}: empty name")));
        }
        let value = if let Some(path) = spec.strip_prefix('@') {
            let mut s = std::fs::read_to_string(path)
                .map_err(|e| CliError::new(format!("cannot read secret file {path}: {e}")))?;
            while s.ends_with('\n') || s.ends_with('\r') {
                s.pop();
            }
            s
        } else if let Some(var) = spec.strip_prefix("env:") {
            std::env::var(var).map_err(|_| {
                CliError::new(format!(
                    "secret {name}: environment variable {var} is not set"
                ))
            })?
        } else {
            spec.to_string()
        };
        out.insert(name.to_string(), value);
    }
    Ok(out)
}

fn parse_ports(items: &[String]) -> Result<Vec<PortMapping>, CliError> {
    crate::publish::parse_many(items)
}

fn parse_mounts(items: &[String]) -> Result<Vec<WorkspaceMount>, CliError> {
    let mut out = Vec::new();
    for m in items {
        let (rest, read_only) = match m.strip_suffix(":ro") {
            Some(r) => (r, true),
            None => (m.as_str(), false),
        };
        let Some((host, guest)) = rest.rsplit_once(':') else {
            return Err(CliError::new(format!("bad --mount {m:?}"))
                .hint("use HOST:GUEST[:ro], e.g. --mount ./src:/work/src"));
        };
        if host.is_empty() || !guest.starts_with('/') {
            return Err(CliError::new(format!("bad --mount {m:?}"))
                .hint("use HOST:GUEST[:ro] with an absolute guest path, e.g. ./src:/work/src"));
        }
        out.push(WorkspaceMount {
            host: local_path(host)?,
            guest: guest.to_string(),
            read_only,
        });
    }
    Ok(out)
}

fn looks_like_url(s: &str) -> bool {
    s.contains("://")
        || s.starts_with("git@")
        || (s.ends_with(".git") && !PathBuf::from(s).exists())
}

// The daemon may have started in a completely different directory.
fn local_path(path: &str) -> Result<String, CliError> {
    std::fs::canonicalize(path)
        .map(|p| p.display().to_string())
        .map_err(|e| CliError::new(format!("{path}: {e}")))
}

fn current_git_repo() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn create(ctx: &Ctx, args: WorkspaceCreateArgs) -> Result<i32, CliError> {
    let mem_mib = match &args.mem {
        Some(m) => {
            Some(parse_size_mib(m).map_err(|e| CliError::new(e).hint("examples: 512m, 2g"))?)
        }
        None => None,
    };
    let env = crate::parse_kv(&args.env)?;
    let secrets = parse_secrets(&args.secrets)?;
    let mounts = parse_mounts(&args.mounts)?;
    let ports = parse_ports(&args.ports)?;
    let host_repo = args
        .host_repo
        .as_deref()
        .map(local_path)
        .transpose()?
        .or_else(|| {
            args.repo
                .as_deref()
                .filter(|r| looks_like_url(r))
                .and_then(|_| current_git_repo())
        });
    let repo = match args.repo.as_deref() {
        Some(path) if !looks_like_url(path) => {
            let path = local_path(path)?;
            let head = std::process::Command::new("git")
                .args(["-C", &path, "rev-parse", "--verify", "HEAD"])
                .output()
                .map_err(|e| CliError::new(format!("cannot run host git: {e}")))?;
            if !head.status.success() {
                return Err(CliError::new(String::from_utf8_lossy(&head.stderr).trim())
                    .hint("use --repo with a Git checkout that has at least one commit, or omit --repo"));
            }
            Some(path)
        }
        _ => args.repo,
    };
    // `agent` is built from the bundled Flintfile on first use, with progress.
    if let Some(image) = args.image.as_deref() {
        crate::cmd_build::ensure_agent_for_run(ctx, image)?;
    }
    let req = WorkspaceCreateRequest {
        disk_gib: args.disk,
        name: args.name.clone(),
        image: args.image.clone(),
        repo,
        cpus: args.cpus,
        mem_mib,
        mounts,
        ports,
        net: args.net.clone(),
        network: args.network.clone(),
        aliases: args.aliases.clone(),
        env,
        secrets,
        host_repo,
        idle_secs: args.idle,
    };
    let ws = match ctx.client.create_workspace(&req) {
        Err(e)
            if e.status() == Some(404)
                && e.hint()
                    .is_some_and(|h| h.starts_with("run `flintvm pull ")) =>
        {
            crate::cmd_system::pull_missing(ctx, req.image.as_deref())?;
            ctx.client
                .create_workspace(&req)
                .map_err(CliError::from_client)?
        }
        result => result.map_err(CliError::from_client)?,
    };
    if ctx.json {
        return ctx.by_json(&ws);
    }
    if !ctx.quiet {
        let mut meta = format!(
            "{} · {} vCPU · {} · net {}",
            ws.image,
            ws.cpus,
            format_mib(ws.mem_mib),
            ws.net
        );
        if let Some(network) = &ws.network {
            meta.push_str(&format!(" · network {network}"));
        }
        if ws.repo_mode != "none" {
            let src = ws.repo_source.as_deref().unwrap_or("repo");
            meta.push_str(&format!(" · repo {src}"));
        }
        if !ws.secrets.is_empty() {
            meta.push_str(&format!(
                " · {} secret{}",
                ws.secrets.len(),
                if ws.secrets.len() == 1 { "" } else { "s" }
            ));
        }
        ctx.ui.say(&format!(
            "{} {}  {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&ws.name),
            ctx.ui.dim(&meta)
        ));
        ctx.ui.status(&ctx.ui.dim(&format!(
            "Open {}: flintvm workspace shell {}",
            ws.workdir, ws.name
        )));
    }
    Ok(0)
}

fn ls(ctx: &Ctx, args: WorkspaceLsArgs) -> Result<i32, CliError> {
    let list = ctx
        .client
        .list_workspaces_sized(args.size)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&list);
    }
    if list.is_empty() {
        println!(
            "{}",
            ctx.ui
                .dim("no workspaces — create one with `flintvm workspace create NAME`")
        );
        return Ok(0);
    }
    let mut headers = vec!["NAME", "STATE", "IMAGE", "CPUS", "MEM"];
    if args.size {
        headers.push("SIZE");
    }
    headers.extend(["REPO", "AGE"]);
    let right = if args.size { vec![3, 5] } else { vec![3] };
    let mut t = Table::new(&headers).right_align(&right);
    for w in &list {
        let repo = match &w.repo_source {
            Some(s) => short_repo(s),
            None => "-".into(),
        };
        let mut row = vec![
            ctx.ui.bold(&w.name),
            ctx.ui.vm_state(w.state, w.paused_reason.as_deref()),
            short_image(&w.image),
            w.cpus.to_string(),
            format_mib(w.mem_mib),
        ];
        if args.size {
            row.push(
                w.disk_bytes
                    .map(crate::cmd_exec::human_bytes)
                    .unwrap_or_else(|| "-".into()),
            );
        }
        row.push(repo);
        row.push(format_age(w.created_at_ms, flint_api::now_ms()));
        t.row(row);
    }
    print!("{}", t.render());
    Ok(0)
}

fn inspect(ctx: &Ctx, args: WorkspaceName) -> Result<i32, CliError> {
    let w = ctx
        .client
        .get_workspace(&args.name)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&w);
    }
    let mut lines: Vec<(String, String)> = vec![
        ("name".into(), w.name.clone()),
        ("vm".into(), w.vm_id.clone()),
        (
            "state".into(),
            if w.state == VmState::Paused && w.paused_reason.as_deref() == Some("idle") {
                "paused (idle)".into()
            } else {
                w.state.to_string()
            },
        ),
        ("image".into(), w.image.clone()),
        ("cpus".into(), w.cpus.to_string()),
        ("memory".into(), format_mib(w.mem_mib)),
        ("workdir".into(), w.workdir.clone()),
        ("net".into(), w.net.clone()),
        ("repo mode".into(), w.repo_mode.clone()),
    ];
    if let Some(r) = &w.repo_source {
        lines.push(("repo".into(), r.clone()));
    }
    if let Some(r) = &w.host_repo {
        lines.push(("host repo".into(), r.clone()));
    }
    if let Some(b) = &w.base_commit {
        lines.push(("base commit".into(), b.clone()));
    }
    if !w.mounts.is_empty() {
        let m: Vec<String> = w
            .mounts
            .iter()
            .map(|m| {
                format!(
                    "{}:{}{}",
                    m.host,
                    m.guest,
                    if m.read_only { ":ro" } else { "" }
                )
            })
            .collect();
        lines.push(("mounts".into(), m.join(", ")));
    }
    if !w.ports.is_empty() {
        let p: Vec<String> = w.ports.iter().map(|p| p.to_string()).collect();
        lines.push(("ports".into(), p.join(", ")));
    }
    if let Some(bytes) = w.disk_bytes {
        lines.push(("disk".into(), crate::cmd_exec::human_bytes(bytes)));
    }
    if !w.secrets.is_empty() {
        lines.push(("secrets".into(), w.secrets.join(", ")));
    }
    if !w.env.is_empty() {
        let e: Vec<String> = w.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        lines.push(("env".into(), e.join(" ")));
    }
    if let Some(s) = &w.state_snapshot {
        lines.push(("warm snapshot".into(), s.clone()));
    }
    lines.push((
        "created".into(),
        format_age(w.created_at_ms, flint_api::now_ms()),
    ));
    lines.push((
        "last used".into(),
        format_age(w.last_used_at_ms, flint_api::now_ms()),
    ));
    for (k, v) in lines {
        println!("{:<14} {v}", format!("{k}:"));
    }
    Ok(0)
}

fn start(ctx: &Ctx, args: WorkspaceName) -> Result<i32, CliError> {
    let t0 = Instant::now();
    let w = ctx
        .client
        .start_workspace(&args.name)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&w);
    }
    if !ctx.quiet {
        ctx.ui.say(&format!(
            "{} {}  {} · started in {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&w.name),
            ctx.ui.state(w.state),
            format_ms(t0.elapsed().as_millis() as u64)
        ));
    }
    Ok(0)
}

fn stop(ctx: &Ctx, args: WorkspaceStopArgs) -> Result<i32, CliError> {
    let w = ctx
        .client
        .stop_workspace_with_options(&args.name, args.cold, args.allow_secrets_in_snapshot)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&w);
    }
    if !ctx.quiet {
        let how = if args.cold {
            "cold (disk kept, memory dropped)".to_string()
        } else if let Some(s) = &w.state_snapshot {
            format!("warm (snapshot {s})")
        } else {
            "stopped".into()
        };
        ctx.ui.say(&format!(
            "{} {}  {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&w.name),
            ctx.ui.dim(&how)
        ));
    }
    Ok(0)
}

fn rm(ctx: &Ctx, args: WorkspaceRmArgs) -> Result<i32, CliError> {
    let snapshots = ctx
        .client
        .get_vm(&args.name)
        .ok()
        .and_then(|vm| ctx.client.list_snapshots(Some(&vm.id)).ok())
        .unwrap_or_default();
    ctx.client
        .delete_workspace(&args.name, args.force)
        .map_err(CliError::from_client)?;
    if !ctx.quiet {
        ctx.ui.say(&format!(
            "{} {}  removed",
            ctx.ui.green("✓"),
            ctx.ui.bold(&args.name)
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
    Ok(0)
}

fn fork(ctx: &Ctx, args: WorkspaceForkArgs) -> Result<i32, CliError> {
    let t0 = Instant::now();
    let env = crate::parse_kv(&args.env)?;
    let ports = crate::publish::parse_for_fork(&args.ports, args.count)?;
    let req = WorkspaceForkRequest {
        count: Some(args.count),
        name: args.clone_name.clone(),
        name_prefix: args.name_prefix.clone(),
        keep_secrets: args.keep_secrets,
        allow_shared_writes: args.allow_shared_writes,
        allow_secrets_in_snapshot: args.allow_secrets_in_snapshot,
        idle_secs: args.idle,
        ports,
        start: Some(!args.no_start),
        on_fork: args.on_fork.clone(),
        env,
        network: args.network.clone(),
        aliases: args.aliases.clone(),
    };
    let resp = ctx
        .client
        .fork_workspace(&args.name, &req)
        .map_err(CliError::from_client)?;
    let elapsed = t0.elapsed().as_millis() as u64;
    if let Some(vm) = resp
        .vms
        .iter()
        .find(|v| v.rng_reseed.as_deref() == Some("vmgenid-only"))
    {
        ctx.ui.warn(&format!(
            "clone RNG reseeded by kernel VMGenID only; rebuild the image (flintvm pull {} --refresh) for host-entropy reseed",
            vm.image
        ));
    }
    if ctx.json {
        return ctx.by_json(&resp.vms);
    }
    let mut t = Table::new(&["NAME", "STATE", "PORTS", "BOOT"]).right_align(&[3]);
    for vm in &resp.vms {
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
            "forked {} VM{} from workspace {} in {}{}",
            resp.vms.len(),
            if resp.vms.len() == 1 { "" } else { "s" },
            args.name,
            format_ms(elapsed),
            if args.keep_secrets {
                " · secrets kept"
            } else {
                " · secrets cleared"
            }
        )));
    }
    Ok(0)
}

fn diff(ctx: &Ctx, args: WorkspaceName) -> Result<i32, CliError> {
    let resp = ctx
        .client
        .workspace_diff(&args.name)
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&resp);
    }
    print!("{}", resp.diff);
    if resp.diff.is_empty() && !ctx.quiet {
        eprintln!(
            "no changes vs {}",
            resp.base_commit.as_deref().unwrap_or("base")
        );
    }
    Ok(0)
}

fn pull(ctx: &Ctx, args: WorkspacePullArgs) -> Result<i32, CliError> {
    let resp = ctx
        .client
        .workspace_pull(
            &args.name,
            &WorkspacePullRequest {
                branch: args.branch.clone(),
            },
        )
        .map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&resp);
    }
    if !ctx.quiet {
        ctx.ui.say(&format!(
            "{} pulled {} → branch {} ({}) in {}",
            ctx.ui.green("✓"),
            ctx.ui.bold(&args.name),
            ctx.ui.bold(&resp.branch),
            &resp.commit[..resp.commit.len().min(12)],
            resp.host_repo
        ));
    }
    Ok(0)
}

fn gc(ctx: &Ctx) -> Result<i32, CliError> {
    let resp = ctx.client.gc_workspaces().map_err(CliError::from_client)?;
    if ctx.json {
        return ctx.by_json(&resp);
    }
    if !ctx.quiet {
        if resp.pruned.is_empty() {
            ctx.ui.status(&ctx.ui.dim("nothing to prune"));
        } else {
            ctx.ui.say(&format!(
                "{} pruned {} ({} freed)",
                ctx.ui.green("✓"),
                resp.pruned.join(", "),
                crate::cmd_exec::human_bytes(resp.freed_bytes)
            ));
        }
    }
    if !resp.workspaces.is_empty() {
        let mut t = Table::new(&["NAME", "SIZE", "SNAPSHOTS"]).right_align(&[1, 2]);
        for w in &resp.workspaces {
            t.row(vec![
                ctx.ui.bold(&w.name),
                crate::cmd_exec::human_bytes(w.disk_bytes),
                w.snapshots.to_string(),
            ]);
        }
        print!("{}", t.render());
    }
    Ok(0)
}

fn secrets(ctx: &Ctx, args: WorkspaceSecretsArgs) -> Result<i32, CliError> {
    match args.cmd {
        WorkspaceSecretsCmd::Set { name, specs } => {
            let set = parse_secrets(&specs)?;
            let resp = ctx
                .client
                .workspace_update_secrets(
                    &name,
                    &WorkspaceSecretsUpdate {
                        set,
                        unset: Vec::new(),
                    },
                )
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&resp);
            }
            if !ctx.quiet {
                ctx.ui.say(&format!(
                    "{} {} secrets: {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&name),
                    resp.names.join(" ")
                ));
            }
            Ok(0)
        }
        WorkspaceSecretsCmd::Unset { name, keys } => {
            let resp = ctx
                .client
                .workspace_update_secrets(
                    &name,
                    &WorkspaceSecretsUpdate {
                        set: BTreeMap::new(),
                        unset: keys,
                    },
                )
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&resp);
            }
            if !ctx.quiet {
                let names = if resp.names.is_empty() {
                    "(none)".to_string()
                } else {
                    resp.names.join(" ")
                };
                ctx.ui.say(&format!(
                    "{} {} secrets: {}",
                    ctx.ui.green("✓"),
                    ctx.ui.bold(&name),
                    names
                ));
            }
            Ok(0)
        }
        WorkspaceSecretsCmd::Ls { name } => {
            let resp = ctx
                .client
                .workspace_secret_names(&name)
                .map_err(CliError::from_client)?;
            if ctx.json {
                return ctx.by_json(&resp);
            }
            if resp.names.is_empty() {
                println!("{}", ctx.ui.dim("no secrets"));
            } else {
                for n in &resp.names {
                    println!("{n}");
                }
            }
            Ok(0)
        }
    }
}

pub fn run(ctx: &Ctx, args: WorkspaceArgs) -> Result<i32, CliError> {
    match args.cmd {
        WorkspaceCmd::Create(a) => create(ctx, a),
        WorkspaceCmd::Ls(a) => ls(ctx, a),
        WorkspaceCmd::Inspect(a) => inspect(ctx, a),
        WorkspaceCmd::Shell(a) => {
            wake_target(ctx, &a.name)?;
            crate::cmd_exec::shell(ctx, a)
        }
        WorkspaceCmd::Exec(a) => {
            wake_target(ctx, &a.name)?;
            crate::cmd_exec::exec(ctx, a)
        }
        WorkspaceCmd::Stop(a) => stop(ctx, a),
        WorkspaceCmd::Start(a) => start(ctx, a),
        WorkspaceCmd::Rm(a) => rm(ctx, a),
        WorkspaceCmd::Fork(a) => fork(ctx, a),
        WorkspaceCmd::Diff(a) => diff(ctx, a),
        WorkspaceCmd::Pull(a) => pull(ctx, a),
        WorkspaceCmd::Secrets(a) => secrets(ctx, a),
        WorkspaceCmd::Gc => gc(ctx),
    }
}

/// Start/resume a workspace, or (for a fork / plain VM) resume/start the VM
/// so `workspace exec` works on `workspace fork` clones too.
fn wake_target(ctx: &Ctx, name: &str) -> Result<(), CliError> {
    match ctx.client.start_workspace(name) {
        Ok(_) => Ok(()),
        Err(e) if e.status() == Some(404) => {
            let vm = ctx.client.get_vm(name).map_err(CliError::from_client)?;
            match vm.state {
                VmState::Running => Ok(()),
                VmState::Paused => {
                    ctx.client.resume_vm(name).map_err(CliError::from_client)?;
                    Ok(())
                }
                VmState::Stopped => {
                    ctx.client.start_vm(name).map_err(CliError::from_client)?;
                    Ok(())
                }
                _ => Err(CliError::from_client(e)),
            }
        }
        Err(e) => Err(CliError::from_client(e)),
    }
}

fn short_repo(s: &str) -> String {
    if looks_like_url(s) {
        return s.trim_end_matches(".git").to_string();
    }
    std::path::Path::new(s)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| s.to_string())
}

fn short_image(s: &str) -> String {
    let mut x = s.strip_prefix("docker.io/").unwrap_or(s);
    if let Some(rest) = x.strip_prefix("library/") {
        x = rest;
    }
    x.to_string()
}
