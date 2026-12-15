//! `flintvm doctor`: every prerequisite, with a fix for anything missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use flint_client::Client;
use flint_image::assets::{KernelAsset, cached_kernel, default_kernel_dir};
use flint_image::{Store, ToolPaths};

use crate::Ctx;
use crate::error::CliError;

struct Check {
    name: String,
    ok: bool,
    /// True for things that degrade a feature rather than break flint.
    soft: bool,
    detail: String,
    fix: Option<String>,
}

impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            soft: false,
            detail: detail.into(),
            fix: None,
        }
    }
    fn fail(name: impl Into<String>, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: false,
            soft: false,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
    fn soft(
        name: impl Into<String>,
        ok: bool,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            ok,
            soft: true,
            detail: detail.into(),
            fix,
        }
    }
}

fn out(cmd: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(cmd).args(args).output().ok()?;
    let mut text = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if text.is_empty() {
        text = String::from_utf8_lossy(&o.stderr).trim().to_string();
    }
    Some(text)
}

fn data_dir() -> PathBuf {
    crate::daemon::data_dir()
}

fn find_vmm() -> Option<PathBuf> {
    if let Some(p) = flint_api::env::var("VMM") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    for dir in flint_api::exe_dirs() {
        let p = dir.join("flintvm-vmm");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("flintvm-vmm");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for rel in ["target/release/flintvm-vmm", "target/debug/flintvm-vmm"] {
        let p = std::env::current_dir().ok()?.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// A leftover or not-yet-moved `~/.flint` from flint 0.1, and its launchd job.
fn legacy_checks() -> Vec<Check> {
    use flint_api::legacy::{Paths, migrated, pending, tilde};
    let paths = Paths::default_for_user();
    let mut checks = Vec::new();
    let old = tilde(&paths.old);
    if pending(&paths) {
        checks.push(Check::soft(
            "old ~/.flint",
            false,
            format!(
                "{old} from flint 0.1 has not moved to {} yet",
                tilde(&paths.new)
            ),
            Some(
                "stop its VMs with `flint stop --all`; the next flintvm command moves the data"
                    .into(),
            ),
        ));
    } else if migrated(&paths) {
        checks.push(Check::soft(
            "old ~/.flint",
            false,
            format!(
                "{old} is left over from flint 0.1 (data moved to {})",
                tilde(&paths.new)
            ),
            Some(format!(
                "it only holds links to the new binaries; once no shell PATH or integration uses {old}/bin, remove it: rm -rf {old}"
            )),
        ));
    }
    let plist = flint_api::legacy::launch_agent_path();
    if plist.exists() {
        checks.push(Check::soft(
            "old launchd job",
            false,
            format!("{} still starts the old flintd", tilde(&plist)),
            Some(format!(
                "replace it: `flintvm daemon install` (then `rm {}` if it is still there)",
                tilde(&plist)
            )),
        ));
    }
    checks
}

fn human(bytes: u64) -> String {
    crate::cmd_exec::human_bytes(bytes)
}

fn arm64_kernel(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; 4096];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    // arm64 Linux Image: "ARM\x64" magic at offset 0x38.
    n >= 0x3c && &head[0x38..0x3c] == b"ARM\x64"
}

fn aarch64_static_elf(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 20];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    if &head[0..4] != b"\x7fELF" {
        return false;
    }
    let machine = u16::from_le_bytes([head[18], head[19]]);
    machine == 0xB7 // EM_AARCH64
}

fn find_agent() -> Option<PathBuf> {
    let explicit = flint_api::env::var("AGENT")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(p) = explicit {
        candidates.push(p);
    }
    candidates.push(data_dir().join("assets/flint-agent"));
    candidates.push(PathBuf::from("crates/flint-agent/dist/flint-agent-aarch64"));
    candidates.into_iter().find(|p| p.is_file())
}

/// Installed plugins: jobs, last reports, channel and daemon link, pending
/// remote revokes, and whether reconcile runs at login. Soft: a plugin
/// problem never makes flintvm itself unusable.
fn plugin_checks() -> Vec<Check> {
    use flintvm_plugin::text::escape;
    let mut checks = Vec::new();
    let Ok(mc) = crate::cmd_plugin::machine() else {
        return checks;
    };
    let names: Vec<String> = flintvm_plugin::state::Store::new(&flint_api::data_dir())
        .list()
        .map(|l| l.into_iter().map(|r| r.name).collect())
        .unwrap_or_default();
    for name in &names {
        let label = format!("plugin {name}");
        match flintvm_plugin::lifecycle::status(&mc, name) {
            Ok(st) => {
                let ready = st
                    .services
                    .iter()
                    .filter(|s| {
                        s.loaded
                            && s.health.as_ref().is_some_and(|h| {
                                s.expect
                                    .as_deref()
                                    .is_none_or(|e| h.state == e || h.state == "heartbeat")
                            })
                    })
                    .count();
                let mut detail = format!(
                    "{} {} · {} · {ready}/{} services ready",
                    escape(&st.version),
                    escape(&st.publisher_id),
                    st.state.as_str(),
                    st.services.len()
                );
                if let Some(d) = &st.daemon
                    && d.running
                {
                    detail.push_str(&format!(
                        " · {} flintvmd session{}",
                        d.sessions.len(),
                        if d.sessions.len() == 1 { "" } else { "s" }
                    ));
                }
                if let Some(p) = st.problems.first() {
                    detail.push_str(&format!(" · {}", escape(p)));
                }
                checks.push(Check::soft(label, st.problems.is_empty(), detail, st.next));
            }
            Err(e) => checks.push(Check::soft(
                label,
                false,
                e.message,
                Some(format!("flintvm plugin status {name}")),
            )),
        }
    }
    let pending = flintvm_plugin::pending::list(&mc);
    if !pending.is_empty() {
        checks.push(Check::soft(
            "plugin revokes",
            false,
            pending
                .iter()
                .map(|p| {
                    format!(
                        "{} (removed): remote revoke pending after {} attempt{} · {}",
                        escape(&p.name),
                        p.attempts,
                        if p.attempts == 1 { "" } else { "s" },
                        escape(&p.last_error)
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
            Some("retried at login and every 15 minutes; now: flintvm plugin reconcile".into()),
        ));
    }
    if !names.is_empty() {
        let plist = flintvm_plugin::launchd::agents_dir().join(format!(
            "{}.plist",
            flintvm_plugin::launchd::RECONCILE_LABEL
        ));
        checks.push(Check::soft(
            "plugins at login",
            plist.exists(),
            if plist.exists() {
                "reconciled at login".to_string()
            } else {
                "the reconcile LaunchAgent is missing".to_string()
            },
            (!plist.exists()).then(|| "flintvm plugin reconcile".to_string()),
        ));
    }
    checks
}

pub fn run(ctx: &Ctx, socket: &Path) -> Result<i32, CliError> {
    let mut checks = Vec::new();

    // OS + chip -----------------------------------------------------------
    let os_version = out("sw_vers", &["-productVersion"]).unwrap_or_default();
    let mac_ok = os_version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 15);
    if mac_ok {
        checks.push(Check::ok("macOS", format!("{os_version} (needs 15+)")));
    } else if os_version.is_empty() {
        checks.push(Check::fail(
            "macOS",
            format!(
                "not macOS ({} {})",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            "flintvm runs Linux microVMs on Apple silicon Macs with macOS 15 or newer",
        ));
    } else {
        checks.push(Check::fail(
            "macOS",
            format!("{os_version} (needs 15+)"),
            "update macOS — the in-kernel GIC API needs 15 or newer",
        ));
    }

    let arch = out("uname", &["-m"]).unwrap_or_else(|| std::env::consts::ARCH.into());
    let chip = out("sysctl", &["-n", "machdep.cpu.brand_string"]).unwrap_or_default();
    if arch == "arm64" {
        let chip = if chip.is_empty() {
            "Apple silicon".to_string()
        } else {
            chip
        };
        checks.push(Check::ok("Apple silicon", chip));
    } else {
        checks.push(Check::fail(
            "Apple silicon",
            format!("{arch} host"),
            "flintvm needs an Apple silicon Mac (M1 or newer); there is no x86 backend",
        ));
    }

    // VMM binary + entitlement -------------------------------------------
    let vmm = find_vmm();
    match &vmm {
        Some(path) => checks.push(Check::ok(
            "flintvm-vmm",
            crate::cmd_vm::shorten(&path.display().to_string()),
        )),
        None => checks.push(Check::fail(
            "flintvm-vmm",
            "not found",
            "cargo build --release -p flint-vmm-bin && codesign -s - -f --entitlements flint.entitlements target/release/flintvm-vmm",
        )),
    }
    if let Some(path) = &vmm {
        let entitlements = out(
            "codesign",
            &["-d", "--entitlements", "-", &path.display().to_string()],
        );
        let signed = entitlements
            .as_deref()
            .is_some_and(|text| text.contains("com.apple.security.hypervisor"));
        if signed {
            checks.push(Check::ok(
                "hypervisor entitlement",
                "com.apple.security.hypervisor present",
            ));
        } else {
            checks.push(Check::fail(
                "hypervisor entitlement",
                format!("{} is not signed for Hypervisor.framework", path.display()),
                format!(
                    "codesign -s - -f --entitlements flint.entitlements {}",
                    path.display()
                ),
            ));
        }
    }

    // Daemon (also tells us its effective kernel/agent after env changes).
    let daemon = Client::new(socket).info().ok();

    // Guest kernel --------------------------------------------------------
    let explicit_kernel = flint_api::env::var("KERNEL")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let asset = KernelAsset::from_env();
    let cached = cached_kernel(&default_kernel_dir(), &asset)
        .ok()
        .flatten()
        .or_else(|| {
            let p = default_kernel_dir().join(&asset.file_name);
            p.is_file().then_some(p)
        });
    let legacy = data_dir().join("assets/vmlinux");
    let kernel = explicit_kernel
        .clone()
        .filter(|p| p.is_file())
        .or_else(|| {
            daemon
                .as_ref()
                .map(|d| PathBuf::from(&d.kernel))
                .filter(|p| p.is_file())
        })
        .or(cached.clone())
        .or_else(|| flint_api::find_asset("vmlinux"))
        .or_else(|| legacy.is_file().then_some(legacy.clone()));
    match kernel {
        Some(path) if arm64_kernel(&path) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            checks.push(Check::ok(
                "kernel",
                format!(
                    "{} · {}",
                    crate::cmd_vm::shorten(&path.display().to_string()),
                    human(size)
                ),
            ));
        }
        Some(path) => checks.push(Check::fail(
            "kernel",
            format!("{} is not an arm64 Linux Image", path.display()),
            "set FLINTVM_KERNEL to an uncompressed arm64 Image (magic ARM\\x64 at 0x38)",
        )),
        None => checks.push(Check::fail(
            "kernel",
            "flintvm kernel not installed",
            format!(
                "`flintvm pull alpine` fetches {} {}, or set FLINTVM_KERNEL to an arm64 Image",
                asset.file_name, asset.version
            ),
        )),
    }

    // Guest agent ---------------------------------------------------------
    let agent = daemon
        .as_ref()
        .map(|d| PathBuf::from(&d.agent))
        .filter(|p| p.is_file())
        .or_else(find_agent)
        .or_else(|| flint_api::find_asset("flint-agent"));
    match agent {
        Some(path) if aarch64_static_elf(&path) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            checks.push(Check::ok(
                "flint-agent",
                format!("{} · {}", crate::cmd_vm::shorten(&path.display().to_string()), human(size)),
            ));
        }
        Some(path) => checks.push(Check::fail(
            "flint-agent",
            format!("{} is not an aarch64 ELF", path.display()),
            "rebuild with crates/flint-agent/scripts/build-agent.sh",
        )),
        None => checks.push(Check::fail(
            "flint-agent",
            "not found (needed to build images)",
            "crates/flint-agent/scripts/build-agent.sh, then set FLINTVM_AGENT or install it at <prefix>/share/flintvm/flint-agent (or ~/.flintvm/assets/flint-agent)",
        )),
    }

    // Images --------------------------------------------------------------
    let image_store = flint_api::env::var("IMAGE_STORE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(flint_image::default_store_dir);
    match Store::open(&image_store) {
        Ok(store) => match store.list() {
            Ok(images) => {
                let total: u64 = images.iter().map(|i| i.meta.disk_bytes).sum();
                let detail = if images.is_empty() {
                    "empty cache · first run downloads the image".to_string()
                } else {
                    format!(
                        "{} image{} · {} logical · {}",
                        images.len(),
                        if images.len() == 1 { "" } else { "s" },
                        human(total),
                        crate::cmd_vm::shorten(&image_store.display().to_string())
                    )
                };
                checks.push(Check::soft("images", true, detail, None));
            }
            Err(e) => checks.push(Check::soft(
                "images",
                false,
                format!("cannot list {}: {e}", image_store.display()),
                None,
            )),
        },
        Err(e) => checks.push(Check::fail(
            "images",
            format!("cannot open {}: {e}", image_store.display()),
            "check permissions on ~/.flintvm/images",
        )),
    }

    // e2fsprogs -----------------------------------------------------------
    match ToolPaths::discover() {
        Ok(tools) => checks.push(Check::ok(
            "e2fsprogs",
            format!(
                "mke2fs · {}",
                crate::cmd_vm::shorten(&tools.mke2fs.display().to_string())
            ),
        )),
        Err(e) => checks.push(Check::fail(
            "e2fsprogs",
            format!("{e}"),
            "reinstall flintvm for bundled tools; source builds need e2fsprogs",
        )),
    }

    // Disk ---------------------------------------------------------------
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Some(df) = out("df", &["-k", &dir.display().to_string()]) {
        let avail_kib = df
            .lines()
            .nth(1)
            .and_then(|line| line.split_whitespace().nth(3))
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        let gib = avail_kib / (1024 * 1024);
        if avail_kib >= 5 * 1024 * 1024 {
            checks.push(Check::ok("disk space", format!("{gib} GiB free")));
        } else {
            checks.push(Check::fail(
                "disk space",
                format!("{gib} GiB free (want 5 GiB+)"),
                "free some space — VM disks are APFS clones, but images and snapshots live here",
            ));
        }
    }

    // Pre-0.2 ~/.flint ------------------------------------------------------
    checks.extend(legacy_checks());

    // Daemon --------------------------------------------------------------
    match &daemon {
        Some(info) => checks.push(Check::ok(
            "flintvmd",
            format!(
                "{} ({}) on {}",
                info.version,
                info.vmm.backend,
                crate::cmd_vm::shorten(&info.socket)
            ),
        )),
        None if socket.exists() => checks.push(Check::soft(
            "flintvmd",
            false,
            format!("not responding on {}", socket.display()),
            Some("check `flintvm daemon status`".into()),
        )),
        None => checks.push(Check::soft(
            "flintvmd",
            true,
            "idle · starts automatically when needed",
            None,
        )),
    }

    // Plugins -------------------------------------------------------------
    checks.extend(plugin_checks());

    // Output --------------------------------------------------------------
    if ctx.json {
        let items: Vec<serde_json::Value> = checks
            .iter()
            .map(|c| {
                serde_json::json!({
                    "check": c.name,
                    "ok": c.ok,
                    "soft": c.soft,
                    "detail": c.detail,
                    "fix": c.fix,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items).unwrap());
    } else {
        let ui = &ctx.ui;
        println!("{}", ui.bold("flintvm doctor"));
        let name_width = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for c in &checks {
            let (mark, name) = if c.ok && c.soft {
                (ui.dim("·"), ui.bold(&c.name))
            } else if c.ok {
                (ui.green("✓"), ui.bold(&c.name))
            } else if c.soft {
                (ui.yellow("!"), ui.bold(&c.name))
            } else {
                (ui.red("✗"), ui.bold(&c.name))
            };
            let pad = " ".repeat(name_width.saturating_sub(c.name.len()));
            println!("{mark} {name}{pad}  {}", c.detail);
            if let Some(fix) = &c.fix {
                for line in fix.lines() {
                    println!("    {} {line}", ui.yellow("fix:"));
                }
            }
        }
        let hard_failures = checks.iter().filter(|c| !c.ok && !c.soft).count();
        let soft_failures = checks.iter().filter(|c| !c.ok && c.soft).count();
        if hard_failures == 0 && soft_failures == 0 {
            println!(
                "\n{}",
                ui.green(&format!("all {} checks passed", checks.len()))
            );
        } else if hard_failures == 0 {
            println!(
                "\n{}",
                ui.yellow(&format!(
                    "{} check{} {} attention (flintvm can run, optional features may not)",
                    soft_failures,
                    if soft_failures == 1 { "" } else { "s" },
                    if soft_failures == 1 { "needs" } else { "need" }
                ))
            );
        } else {
            println!(
                "\n{}",
                ui.red(&format!(
                    "{hard_failures} check{} failed{}",
                    if hard_failures == 1 { "" } else { "s" },
                    if soft_failures > 0 {
                        format!(
                            ", {soft_failures} optional warning{}",
                            if soft_failures == 1 { "" } else { "s" }
                        )
                    } else {
                        String::new()
                    }
                ))
            );
        }
        if hard_failures == 0 {
            println!("Next: flintvm run alpine -- uname -a");
        } else {
            println!("After the fixes: flintvm doctor");
        }
    }
    let hard_failures = checks.iter().filter(|c| !c.ok && !c.soft).count();
    Ok(if hard_failures == 0 { 0 } else { 1 })
}
