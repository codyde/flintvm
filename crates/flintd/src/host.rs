//! Host fingerprint for `GET /v1/info` and `flintvm doctor`.
//!
//! Read through `libc`/sysctl rather than spawning `sw_vers`/`sysctl`: these
//! values are needed at daemon startup, and a launched daemon must not depend on
//! the behaviour of subprocesses in its launchd environment.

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

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CString;

    fn sysctl_raw(name: &str) -> Option<Vec<u8>> {
        let cname = CString::new(name).ok()?;
        let mut size: libc::size_t = 0;
        // SAFETY: standard sysctlbyname size probe.
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: buf has exactly `size` bytes, as reported by the probe.
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        Some(buf)
    }

    pub fn sysctl_string(name: &str) -> Option<String> {
        let raw = sysctl_raw(name)?;
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        let text = String::from_utf8_lossy(&raw[..end]).trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    pub fn sysctl_u64(name: &str) -> Option<u64> {
        let raw = sysctl_raw(name)?;
        match raw.len() {
            8 => Some(u64::from_ne_bytes(raw[..8].try_into().ok()?)),
            4 => Some(u32::from_ne_bytes(raw[..4].try_into().ok()?) as u64),
            _ => None,
        }
    }

    /// `ProductVersion` from the system version plist (no subprocess, no plist crate).
    pub fn macos_version() -> String {
        let path = "/System/Library/CoreServices/SystemVersion.plist";
        let Ok(text) = std::fs::read_to_string(path) else {
            return String::new();
        };
        let Some(pos) = text.find("<key>ProductVersion</key>") else {
            return String::new();
        };
        let rest = &text[pos..];
        let Some(open) = rest.find("<string>") else {
            return String::new();
        };
        let rest = &rest[open + "<string>".len()..];
        let Some(close) = rest.find("</string>") else {
            return String::new();
        };
        rest[..close].trim().to_string()
    }
}

pub fn detect() -> HostInfo {
    let arch = std::env::consts::ARCH.to_string();
    #[cfg(target_os = "macos")]
    {
        let cpus = mac::sysctl_u64("hw.ncpu").unwrap_or(0) as u32;
        let mem_mib = mac::sysctl_u64("hw.memsize").unwrap_or(0) / (1024 * 1024);
        let chip = mac::sysctl_string("machdep.cpu.brand_string")
            .or_else(|| mac::sysctl_string("hw.model"))
            .unwrap_or_default();
        HostInfo {
            os: "macOS".into(),
            os_version: mac::macos_version(),
            chip,
            arch,
            cpus,
            mem_mib,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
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
        assert!(h.cpus >= 1, "cpus: {}", h.cpus);
        assert!(h.mem_mib > 0, "mem: {}", h.mem_mib);
        assert!(!h.arch.is_empty());
        #[cfg(target_os = "macos")]
        {
            assert!(
                h.os_version.starts_with("1") || h.os_version.starts_with("2"),
                "{}",
                h.os_version
            );
            assert!(!h.chip.is_empty(), "chip missing");
        }
    }
}
