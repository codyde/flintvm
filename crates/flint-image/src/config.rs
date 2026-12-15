use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The parts of an OCI image config that matter when running a container.
///
/// These are stored alongside the ext4 disk so `flintvm run python:3.12` can
/// execute the image's default command, environment and working directory
/// without re-contacting the registry.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImageConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposed_ports: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
}

impl ImageConfig {
    /// Entrypoint + Cmd concatenated, as the runtime should execute it.
    pub fn command(&self) -> Vec<String> {
        let mut out = self.entrypoint.clone().unwrap_or_default();
        out.extend(self.cmd.clone().unwrap_or_default());
        out
    }

    pub fn env_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for item in &self.env {
            if let Some((k, v)) = item.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
        map
    }
}

/// Raw OCI image config JSON (`application/vnd.oci.image.config.v1+json`).
#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct OciImageConfig {
    #[serde(default)]
    pub architecture: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub config: Option<OciContainerConfig>,
    #[serde(default)]
    pub rootfs: Option<OciRootfs>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[allow(dead_code)]
pub(crate) struct OciRootfs {
    #[serde(default, rename = "type")]
    pub fs_type: Option<String>,
    #[serde(default)]
    pub diff_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct OciContainerConfig {
    #[serde(default, rename = "Entrypoint")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, rename = "Cmd")]
    pub cmd: Option<Vec<String>>,
    #[serde(default, rename = "Env")]
    pub env: Option<Vec<String>>,
    #[serde(default, rename = "WorkingDir")]
    pub working_dir: Option<String>,
    #[serde(default, rename = "User")]
    pub user: Option<String>,
    #[serde(default, rename = "Labels")]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default, rename = "ExposedPorts")]
    pub exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default, rename = "Volumes")]
    pub volumes: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default, rename = "StopSignal")]
    pub stop_signal: Option<String>,
}

impl OciImageConfig {
    pub(crate) fn into_image_config(self) -> ImageConfig {
        let c = self.config.unwrap_or_default();
        ImageConfig {
            entrypoint: c.entrypoint,
            cmd: c.cmd,
            env: c.env.unwrap_or_default(),
            working_dir: c.working_dir.filter(|s| !s.is_empty()),
            user: c.user.filter(|s| !s.is_empty()),
            labels: c.labels.unwrap_or_default(),
            exposed_ports: c
                .exposed_ports
                .map(|m| m.into_keys().collect())
                .unwrap_or_default(),
            volumes: c
                .volumes
                .map(|m| m.into_keys().collect())
                .unwrap_or_default(),
            stop_signal: c.stop_signal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_python_config() {
        let raw = serde_json::json!({
            "architecture": "arm64",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/local/bin:/usr/bin", "LANG=C.UTF-8"],
                "Entrypoint": ["python3"],
                "Cmd": [],
                "WorkingDir": "/",
                "Labels": {"org.opencontainers.image.title": "python"},
                "ExposedPorts": {"8000/tcp": {}}
            }
        });
        let cfg: OciImageConfig = serde_json::from_value(raw).unwrap();
        let cfg = cfg.into_image_config();
        assert_eq!(cfg.command(), vec!["python3"]);
        assert_eq!(cfg.working_dir.as_deref(), Some("/"));
        assert_eq!(cfg.env_map().get("LANG").unwrap(), "C.UTF-8");
        assert_eq!(cfg.exposed_ports, vec!["8000/tcp"]);
    }

    #[test]
    fn empty_config_is_fine() {
        let cfg: OciImageConfig = serde_json::from_str("{}").unwrap();
        assert!(cfg.into_image_config().command().is_empty());
    }
}
