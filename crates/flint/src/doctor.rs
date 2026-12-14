//! `flint doctor`: every prerequisite, with a fix for anything missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use flint_client::Client;
use flint_image::assets::{KernelAsset, cached_kernel, default_kernel_dir};
use flint_image::{Store, ToolPaths};

use crate::Ctx;
use crate::error::CliError;

struct Check {
    name: &'static str,
    ok: bool,
    /// True for things that degrade a feature rather than break flint.
    soft: bool,
    detail: String,
    fix: Option<String>,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: true,
            soft: false,
            detail: detail.into(),
            fix: None,
        }
    }
    fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            soft: false,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }
    fn soft(name: &'static str, ok: bool, detail: impl Into<String>, fix: Option<String>) -> Self {
        Self {
            name,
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
    if let Ok(p) = std::env::var("FLINT_VMM") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("flint-vmm");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("flint-vmm");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for rel in ["target/release/flint-vmm", "target/debug/flint-vmm"] {
        let p = std::env::current_dir().ok()?.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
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
    let explicit = std::env::var("FLINT_AGENT")
        .ok()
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
            "flint runs Linux microVMs on Apple silicon Macs with macOS 15 or newer",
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
            "flint needs an Apple silicon Mac (M1 or newer); there is no x86 backend",
        ));
    }

    // VMM binary + entitlement -------------------------------------------
    let vmm = find_vmm();
    match &vmm {
        Some(path) => checks.push(Check::ok(
            "flint-vmm",
            crate::cmd_vm::shorten(&path.display().to_string()),
        )),
        None => checks.push(Check::fail(
            "flint-vmm",
            "not found",
            "cargo build --release -p flint-vmm-bin && codesign -s - -f --entitlements flint.entitlements target/release/flint-vmm",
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
    let explicit_kernel = std::env::var("FLINT_KERNEL")
        .ok()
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
            "set FLINT_KERNEL to an uncompressed arm64 Image (magic ARM\\x64 at 0x38)",
        )),
        None => checks.push(Check::fail(
            "kernel",
            "flint kernel not installed",
            format!(
                "`flint pull alpine` fetches {} {}, or set FLINT_KERNEL to an arm64 Image",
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
            "crates/flint-agent/scripts/build-agent.sh, then set FLINT_AGENT or install it at <prefix>/share/flint/flint-agent (or ~/.flint/assets/flint-agent)",
        )),
    }

    // Images --------------------------------------------------------------
    let image_store = std::env::var("FLINT_IMAGE_STORE")
        .ok()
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
            "check permissions on ~/.flint/images",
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
            "reinstall flint for bundled tools; source builds need e2fsprogs",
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

    // Daemon --------------------------------------------------------------
    match &daemon {
        Some(info) => checks.push(Check::ok(
            "flintd",
            format!(
                "{} ({}) on {}",
                info.version,
                info.vmm.backend,
                crate::cmd_vm::shorten(&info.socket)
            ),
        )),
        None if socket.exists() => checks.push(Check::soft(
            "flintd",
            false,
            format!("not responding on {}", socket.display()),
            Some("check `flint daemon status`".into()),
        )),
        None => checks.push(Check::soft(
            "flintd",
            true,
            "idle · starts automatically when needed",
            None,
        )),
    }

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
        println!("{}", ui.bold("flint doctor"));
        let name_width = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for c in &checks {
            let (mark, name) = if c.ok && c.soft {
                (ui.dim("·"), ui.bold(c.name))
            } else if c.ok {
                (ui.green("✓"), ui.bold(c.name))
            } else if c.soft {
                (ui.yellow("!"), ui.bold(c.name))
            } else {
                (ui.red("✗"), ui.bold(c.name))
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
                    "{} check{} {} attention (flint can run, optional features may not)",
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
            println!("Next: flint run alpine -- uname -a");
        } else {
            println!("After the fixes: flint doctor");
        }
    }
    let hard_failures = checks.iter().filter(|c| !c.ok && !c.soft).count();
    Ok(if hard_failures == 0 { 0 } else { 1 })
}
