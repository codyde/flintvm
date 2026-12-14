//! `flint doctor`: every prerequisite, with a fix for anything missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use flint_client::Client;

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
        Self { name, ok: true, soft: false, detail: detail.into(), fix: None }
    }
    fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { name, ok: false, soft: false, detail: detail.into(), fix: Some(fix.into()) }
    }
    fn soft(name: &'static str, ok: bool, detail: impl Into<String>, fix: Option<String>) -> Self {
        Self { name, ok, soft: true, detail: detail.into(), fix }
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

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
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
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("flint-vmm");
            if p.is_file() {
                return Some(p);
            }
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
            format!("not macOS ({} {})", std::env::consts::OS, std::env::consts::ARCH),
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
        let chip = if chip.is_empty() { "Apple silicon".to_string() } else { chip };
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
        let entitlements = out("codesign", &["-d", "--entitlements", "-", &path.display().to_string()]);
        let signed = entitlements
            .as_deref()
            .is_some_and(|text| text.contains("com.apple.security.hypervisor"));
        if signed {
            checks.push(Check::ok("hypervisor entitlement", "com.apple.security.hypervisor present"));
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

    // Guest assets --------------------------------------------------------
    let kernel = std::env::var("FLINT_KERNEL")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            let p = data_dir().join("assets/vmlinux");
            p.exists().then_some(p)
        })
        .or_else(|| {
            let p = home().join("flint/assets/vmlinux");
            p.exists().then_some(p)
        });
    match kernel.filter(|p| p.exists()) {
        Some(path) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            checks.push(Check::ok("kernel asset", format!("{} · {}", crate::cmd_vm::shorten(&path.display().to_string()), human(size))));
        }
        None => checks.push(Check::fail(
            "kernel asset",
            "no kernel at ~/.flint/assets/vmlinux",
            "put an uncompressed arm64 Linux Image there (see images/) or set FLINT_KERNEL",
        )),
    }

    let rootfs = std::env::var("FLINT_ROOTFS")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            let p = data_dir().join("assets/alpine.ext4");
            p.exists().then_some(p)
        })
        .or_else(|| {
            let p = home().join("flint/assets/alpine.ext4");
            p.exists().then_some(p)
        });
    match rootfs.filter(|p| p.exists()) {
        Some(path) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            checks.push(Check::ok("rootfs asset", format!("{} · {}", crate::cmd_vm::shorten(&path.display().to_string()), human(size))));
        }
        None => checks.push(Check::fail(
            "rootfs asset",
            "no rootfs at ~/.flint/assets/alpine.ext4",
            "build one from Alpine with mke2fs, or `flint pull alpine` once the image store lands",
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
                "free some space — VM disks are APFS clones, but snapshots and images live here",
            ));
        }
    }

    // mke2fs: needed to build images, not to run them.
    let mke2fs = ["mke2fs", "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs", "/usr/local/opt/e2fsprogs/sbin/mke2fs"]
        .iter()
        .find(|p| out("which", &[p]).is_some() || Path::new(p).is_file())
        .map(|p| p.to_string());
    checks.push(Check::soft(
        "mke2fs",
        mke2fs.is_some(),
        mke2fs.clone().unwrap_or_else(|| "not found".into()),
        mke2fs.is_none().then(|| "HOMEBREW_NO_AUTO_UPDATE=1 brew install e2fsprogs (needed to build rootfs images)".into()),
    ));

    // Daemon --------------------------------------------------------------
    match Client::new(socket).info() {
        Ok(info) => checks.push(Check::ok(
            "flintd",
            format!(
                "{} ({}) on {}",
                info.version,
                info.vmm.backend,
                crate::cmd_vm::shorten(&info.socket)
            ),
        )),
        Err(_) => checks.push(Check::soft(
            "flintd",
            false,
            format!("not running on {}", crate::cmd_vm::shorten(&socket.display().to_string())),
            Some("any flint command starts it, or run `flint daemon start`".into()),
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
            let (mark, name) = if c.ok {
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
            println!("\n{}", ui.green(&format!("all {} checks passed", checks.len())));
        } else if hard_failures == 0 {
            println!(
                "\n{}",
                ui.yellow(&format!(
                    "{} check{} needs attention (flint can run, optional features may not)",
                    soft_failures,
                    if soft_failures == 1 { "" } else { "s" }
                ))
            );
        } else {
            println!(
                "\n{}",
                ui.red(&format!(
                    "{hard_failures} check{} failed{}",
                    if hard_failures == 1 { "" } else { "s" },
                    if soft_failures > 0 { format!(", {soft_failures} optional warning") } else { String::new() }
                ))
            );
        }
    }
    let hard_failures = checks.iter().filter(|c| !c.ok && !c.soft).count();
    Ok(if hard_failures == 0 { 0 } else { 1 })
}
