//! Host fingerprint and versions for `GET /v1/info` and `flint doctor`.

#[derive(Debug, Clone, Default)]
pub struct HostInfo {
    pub os: String,
    pub os_version: String,
    pub chip: String,
    pub arch: String,
    pub cpus: u32,
    pub mem_mib: u64,
}

impl HostInfo {
    pub fn to_api(&self) -> flint_api::HostInfo {
        flint_api::HostInfo {
            os: self.os.clone(),
            os_version: self.os_version.clone(),
            chip: self.chip.clone(),
            arch: self.arch.clone(),
            cpus: self.cpus,
            mem_mib: self.mem_mib,
        }
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub fn detect() -> HostInfo {
    let arch = std::env::consts::ARCH.to_string();
    if cfg!(target_os = "macos") {
        let os_version = run("sw_vers", &["-productVersion"]).unwrap_or_default();
        let chip = run("sysctl", &["-n", "machdep.cpu.brand_string"])
            .or_else(|| run("sysctl", &["-n", "hw.model"]))
            .unwrap_or_default();
        let mem_bytes = run("sysctl", &["-n", "hw.memsize"])
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let cpus = run("sysctl", &["-n", "hw.ncpu"])
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        HostInfo {
            os: "macOS".into(),
            os_version,
            chip,
            arch,
            cpus,
            mem_mib: mem_bytes / (1024 * 1024),
        }
    } else {
        let os_version = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let mem_mib = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("MemTotal:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|kib| kib.parse::<u64>().ok())
            })
            .map(|kib| kib / 1024)
            .unwrap_or(0);
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(0);
        HostInfo {
            os: std::env::consts::OS.into(),
            os_version,
            chip: String::new(),
            arch,
            cpus,
            mem_mib,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn detect_has_plausible_values() {
        let h = super::detect();
        assert!(h.cpus >= 1);
        assert!(h.mem_mib > 0);
        assert!(!h.arch.is_empty());
    }
}
