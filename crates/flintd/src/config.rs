//! Daemon configuration: paths, backend selection, image source and the memory
//! budget. Values come from flags, then environment, then `~/.flint/config.json`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_api::DEFAULT_IMAGE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Process,
    Fake,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Process => "process",
            BackendKind::Fake => "fake",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub socket: PathBuf,
    pub db_path: PathBuf,
    pub vms_dir: PathBuf,
    pub log_dir: PathBuf,
    pub backend: BackendKind,
    pub vmm_bin: Option<PathBuf>,
    pub image: String,
    pub kernel: Option<PathBuf>,
    pub rootfs: Option<PathBuf>,
    pub budget_mib: u64,
    pub host_mem_mib: u64,
    pub host: crate::host::HostInfo,
    pub boot_timeout: Duration,
    pub agent_port: u32,
    pub fake_boot_ms: u64,
}

/// Optional on-disk config, `~/.flint/config.json`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_budget_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmm_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

impl FileConfig {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("config.json");
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(data_dir.join("config.json"), json)
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name).ok().filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

/// 60% of host RAM, the default ceiling for VM memory.
pub fn default_budget_mib(host_mem_mib: u64) -> u64 {
    (host_mem_mib * flint_api::DEFAULT_BUDGET_PERCENT / 100).max(512)
}

impl Config {
    /// Build a config from the environment. `fake` and `data_dir` come from CLI
    /// flags; everything else can be set with env or the config file.
    pub fn resolve(fake: bool, data_dir: Option<PathBuf>) -> Self {
        let data_dir = data_dir
            .or_else(|| env_path("FLINT_DATA_DIR"))
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
                PathBuf::from(home).join(".flint")
            });
        let file = FileConfig::load(&data_dir);
        let host = crate::host::detect();
        let backend = if fake || std::env::var("FLINT_FAKE_VMM").is_ok_and(|v| v == "1") {
            BackendKind::Fake
        } else {
            BackendKind::Process
        };
        let socket = env_path("FLINT_SOCKET").unwrap_or_else(|| data_dir.join("flintd.sock"));
        let kernel = env_path("FLINT_KERNEL")
            .or_else(|| file.kernel.clone().map(PathBuf::from))
            .or_else(|| {
                let p = data_dir.join("assets/vmlinux");
                p.exists().then_some(p)
            });
        let rootfs = env_path("FLINT_ROOTFS")
            .or_else(|| file.rootfs.clone().map(PathBuf::from))
            .or_else(|| {
                let p = data_dir.join("assets/alpine.ext4");
                p.exists().then_some(p)
            });
        let budget_mib = env_u64("FLINT_VM_BUDGET_MIB")
            .or_else(|| env_u64("FLINT_VM_BUDGET"))
            .or(file.vm_budget_mib)
            .unwrap_or_else(|| default_budget_mib(host.mem_mib));
        let fake_boot_ms = env_u64("FLINT_FAKE_BOOT_MS").unwrap_or(30);
        Config {
            db_path: data_dir.join("state.db"),
            vms_dir: data_dir.join("vms"),
            log_dir: data_dir.join("logs"),
            socket,
            data_dir,
            backend,
            vmm_bin: env_path("FLINT_VMM").or_else(|| file.vmm_bin.clone().map(PathBuf::from)),
            image: env_path("FLINT_IMAGE")
                .map(|p| p.display().to_string())
                .or(file.image)
                .unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            kernel,
            rootfs,
            budget_mib,
            host_mem_mib: host.mem_mib,
            host,
            boot_timeout: Duration::from_millis(env_u64("FLINT_BOOT_TIMEOUT_MS").unwrap_or(15_000)),
            agent_port: env_u64("FLINT_AGENT_PORT").unwrap_or(flint_api::AGENT_PORT as u64) as u32,
            fake_boot_ms,
        }
    }

    pub fn vm_dir(&self, id: &str) -> PathBuf {
        self.vms_dir.join(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_60_percent() {
        assert_eq!(default_budget_mib(16 * 1024), 9_830);
        assert_eq!(default_budget_mib(1024), 614);
    }
}
