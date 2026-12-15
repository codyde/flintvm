//! Local trust state under `~/.flintvm/plugins/`: one receipt per installed
//! plugin (pinned key, release counter and manifest digest) and the highest
//! index version accepted. Milestone 1 only reads it; installation (M2)
//! writes it. Downgrade and replay checks run against whatever is there.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, code};
use crate::manifest::Manifest;
use crate::text;
use crate::trust::PublicKey;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: u32,
    pub name: String,
    pub version: String,
    pub release: u64,
    pub publisher_id: String,
    pub publisher_key: String,
    pub manifest_url: String,
    pub manifest_sha256: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexState {
    pub version: u64,
}

pub struct Store {
    root: PathBuf,
}

const MAX_STATE_BYTES: u64 = 64 * 1024;

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::new(
                code::STATE_INVALID,
                format!("cannot read {}: {e}", path.display()),
            ));
        }
    };
    if !meta.is_file() || meta.len() > MAX_STATE_BYTES {
        return Err(Error::new(
            code::STATE_INVALID,
            format!("{} is not a regular file of at most 64 KiB", path.display()),
        )
        .hint("it may have been replaced; inspect it before continuing"));
    }
    let bytes = std::fs::read(path).map_err(|e| {
        Error::new(
            code::STATE_INVALID,
            format!("cannot read {}: {e}", path.display()),
        )
    })?;
    serde_json::from_slice(&bytes).map(Some).map_err(|e| {
        Error::new(
            code::STATE_INVALID,
            format!("{} is corrupt: {e}", path.display()),
        )
    })
}

impl Store {
    /// `data_dir` is flintvm's data directory (`~/.flintvm`).
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("plugins"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn plugin_dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn receipt(&self, name: &str) -> Result<Option<Receipt>> {
        read_json(&self.plugin_dir(name).join("receipt.json"))
    }

    pub fn index_state(&self) -> Result<Option<IndexState>> {
        read_json(&self.root.join("index-state.json"))
    }

    /// Every installed plugin's receipt, sorted by name. No network.
    pub fn list(&self) -> Result<Vec<Receipt>> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(Error::new(
                    code::STATE_INVALID,
                    format!("cannot read {}: {e}", self.root.display()),
                ));
            }
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !text::is_id(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Some(r) = self.receipt(&name)? {
                out.push(r);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

/// What the pinned state says about a newly verified manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Installed {
    NotInstalled,
    SameRelease {
        release: u64,
    },
    Upgrade {
        from_version: String,
        from_release: u64,
    },
}

/// Refuse a manifest that would roll back or replay an installed release, or
/// that is signed by a different key than the one pinned at install.
pub fn check_receipt(
    m: &Manifest,
    key: &PublicKey,
    manifest_sha256: &str,
    receipt: Option<&Receipt>,
) -> Result<Installed> {
    let Some(r) = receipt else {
        return Ok(Installed::NotInstalled);
    };
    if r.publisher_key != key.base64() {
        return Err(Error::new(
            code::KEY_CHANGED,
            format!(
                "{} is installed from a different publisher key than the one that signed this manifest",
                m.name
            ),
        )
        .hint("key rotation needs signatures from both keys and explicit approval; remove the plugin first if you trust the new key"));
    }
    if m.release < r.release {
        return Err(Error::new(
            code::DOWNGRADE_REFUSED,
            format!(
                "{} {} (release {}) is older than the installed {} (release {})",
                m.name, m.version, m.release, r.version, r.release
            ),
        )
        .hint("flintvm never rolls back to an older signed release; a stale or replayed manifest was served"));
    }
    if m.release == r.release {
        if r.manifest_sha256 != manifest_sha256 {
            return Err(Error::new(
                code::RELEASE_REPLAYED,
                format!(
                    "{} release {} is already installed with different contents (manifest sha256 {} vs {})",
                    m.name, m.release, r.manifest_sha256, manifest_sha256
                ),
            )
            .hint("a publisher must increase `release` for every change; do not install this manifest"));
        }
        return Ok(Installed::SameRelease { release: m.release });
    }
    Ok(Installed::Upgrade {
        from_version: r.version.clone(),
        from_release: r.release,
    })
}

/// Refuse a manifest older than the index's signed minimum release.
pub fn check_min_release(m: &Manifest, min_release: u64) -> Result<()> {
    if m.release < min_release {
        return Err(Error::new(
            code::RELEASE_REPLAYED,
            format!(
                "{} release {} is older than release {min_release}, the minimum the signed index allows",
                m.name, m.release
            ),
        )
        .hint("the server returned an old (replayed) manifest; try again later or tell the publisher"));
    }
    Ok(())
}
