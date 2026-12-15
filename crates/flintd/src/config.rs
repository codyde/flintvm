//! Daemon configuration: paths, backend selection, images and the memory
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
    /// Short directory for per-VM unix sockets (AF_UNIX paths are limited to
    /// 104 bytes; never derive them from a possibly long data dir).
    pub run_dir: PathBuf,
    pub image_store: PathBuf,
    pub backend: BackendKind,
    pub vmm_bin: Option<PathBuf>,
    pub image: String,
    pub kernel: Option<PathBuf>,
    /// Release/install asset directory (`$FLINT_ASSETS` or configured).
    pub assets_dir: Option<PathBuf>,
    /// Local dev rootfs (only used by the fake backend / dev image store).
    pub rootfs: Option<PathBuf>,
    pub agent: Option<PathBuf>,
    /// Guest init command in the kernel cmdline.
    pub init: String,
    pub net: String,
    /// Daemon-wide default: auto-pause idle VMs (plain VMs, forks, workspaces)
    /// after this many seconds (0 = off; per-VM `idle_secs` overrides).
    pub idle_pause_secs: u64,
    /// Require confirmed host-entropy reseed (RNDRESEEDCRNG) on restore/fork.
    /// Off by default: old agents fall back to VMGenID-only with a warning.
    pub strict_reseed: bool,
    pub budget_mib: u64,
    pub host_mem_mib: u64,
    pub host: crate::host::HostInfo,
    pub boot_timeout: Duration,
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
    pub assets_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    /// Auto-pause idle VMs after this many seconds; 0/absent = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_pause_secs: Option<u64>,
    /// Reject forks/restores when the agent cannot confirm RNG reseed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_reseed: Option<bool>,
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
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

/// 60% of host RAM, the default ceiling for VM memory.
pub fn default_budget_mib(host_mem_mib: u64) -> u64 {
    (host_mem_mib * flint_api::DEFAULT_BUDGET_PERCENT / 100).max(512)
}

/// flint-vmm requires absolute paths (its sandbox resolves against them).
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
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
        let data_dir = absolute(data_dir);
        let file = FileConfig::load(&data_dir);
        let host = crate::host::detect();
        let fake = fake || std::env::var("FLINT_FAKE_VMM").is_ok_and(|v| v == "1");
        let backend = if fake {
            BackendKind::Fake
        } else {
            BackendKind::Process
        };
        let socket =
            absolute(env_path("FLINT_SOCKET").unwrap_or_else(|| data_dir.join("flintd.sock")));
        let assets_dir = env_path("FLINT_ASSETS")
            .or_else(|| file.assets_dir.clone().map(PathBuf::from))
            .map(absolute);
        let asset = |name: &str| {
            assets_dir
                .as_ref()
                .map(|d| d.join(name))
                .filter(|p| p.is_file())
                .or_else(|| flint_api::find_asset(name))
        };
        // Kernel: explicit override, then the pinned flint kernel if installed
        // (no network at startup), then release/install assets, then legacy.
        let kernel = env_path("FLINT_KERNEL")
            .or_else(|| file.kernel.clone().map(PathBuf::from))
            .or_else(|| {
                let kernel_asset = flint_image::assets::KernelAsset::from_env();
                flint_image::assets::cached_kernel(
                    &flint_image::assets::default_kernel_dir(),
                    &kernel_asset,
                )
                .ok()
                .flatten()
            })
            .or_else(|| {
                // A locally installed kernel with the pinned name is usable even
                // if its digest differs (e.g. a testbed build before a release).
                let asset = flint_image::assets::KernelAsset::from_env();
                let p = flint_image::assets::default_kernel_dir().join(&asset.file_name);
                p.is_file().then_some(p)
            })
            .or_else(|| asset("vmlinux"))
            .or_else(|| {
                let p = data_dir.join("assets/vmlinux");
                p.exists().then_some(p)
            })
            .map(absolute);
        let rootfs = env_path("FLINT_ROOTFS")
            .or_else(|| file.rootfs.clone().map(PathBuf::from))
            .or_else(|| {
                let p = data_dir.join("assets/alpine.ext4");
                p.exists().then_some(p)
            })
            .map(absolute);
        let agent = env_path("FLINT_AGENT")
            .or_else(|| file.agent.clone().map(PathBuf::from))
            .or_else(|| asset("flint-agent"))
            .or_else(|| {
                let p = data_dir.join("assets/flint-agent");
                p.exists().then_some(p)
            })
            .map(absolute);
        let init = std::env::var("FLINT_INIT")
            .ok()
            .filter(|s| !s.is_empty())
            .or(file.init)
            .unwrap_or_else(|| "/sbin/flint-agent".to_string());
        let budget_mib = env_u64("FLINT_VM_BUDGET_MIB")
            .or_else(|| env_u64("FLINT_VM_BUDGET"))
            .or(file.vm_budget_mib)
            .unwrap_or_else(|| default_budget_mib(host.mem_mib));
        let fake_boot_ms = env_u64("FLINT_FAKE_BOOT_MS").unwrap_or(30);
        let net = std::env::var("FLINT_NET")
            .ok()
            .filter(|s| !s.is_empty())
            .or(file.net.clone())
            .unwrap_or_else(|| "user".to_string());
        let idle_pause_secs = env_u64("FLINT_IDLE_PAUSE_SECS")
            .or(file.idle_pause_secs)
            .unwrap_or(0);
        let strict_reseed = std::env::var("FLINT_STRICT_RESEED")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .or(file.strict_reseed)
            .unwrap_or(false);
        let image_store = env_path("FLINT_IMAGE_STORE")
            .or_else(|| file.image_store.clone().map(PathBuf::from))
            .unwrap_or_else(flint_image::default_store_dir);
        let run_dir = env_path("FLINT_RUN_DIR").unwrap_or_else(|| {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/flint-{uid}"))
        });
        Config {
            db_path: data_dir.join("state.db"),
            vms_dir: data_dir.join("vms"),
            log_dir: data_dir.join("logs"),
            run_dir: absolute(run_dir),
            image_store: absolute(image_store),
            socket,
            data_dir,
            backend,
            vmm_bin: env_path("FLINT_VMM")
                .or_else(|| file.vmm_bin.clone().map(PathBuf::from))
                .map(absolute),
            image: env_path("FLINT_IMAGE")
                .map(|p| p.display().to_string())
                .or(file.image)
                .unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            kernel,
            assets_dir,
            rootfs,
            agent,
            init,
            net,
            idle_pause_secs,
            strict_reseed,
            budget_mib,
            host_mem_mib: host.mem_mib,
            host,
            boot_timeout: Duration::from_millis(env_u64("FLINT_BOOT_TIMEOUT_MS").unwrap_or(30_000)),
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

    #[test]
    fn strict_reseed_file_config_parses() {
        let cfg: FileConfig = serde_json::from_str(r#"{"strict_reseed":true}"#).unwrap();
        assert_eq!(cfg.strict_reseed, Some(true));
        let off: FileConfig = serde_json::from_str(r#"{"strict_reseed":false}"#).unwrap();
        assert_eq!(off.strict_reseed, Some(false));
    }

    #[test]
    fn paths_are_absolute() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_current_dir(dir.path()).ok();
        let cfg = Config::resolve(true, Some(PathBuf::from("relative-data")));
        assert!(cfg.data_dir.is_absolute());
        assert!(cfg.socket.is_absolute());
    }
}
