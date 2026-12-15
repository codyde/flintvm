//! Local state under `~/.flintvm/plugins/`:
//!
//! ```text
//! index-state.json            highest signed index version accepted
//! <name>/
//!   .lock                     per-plugin install lock (flock)
//!   receipt.json              the active installation (the generation switch)
//!   journal.json              an install/upgrade in progress (crash recovery)
//!   releases/<release>/       verified programs + the signed manifest bytes
//!   config/                   generated config files (${config_dir})
//!   state/                    the plugin's own data (${state})
//!   logs/<service>.log        bounded, redacted service output
//!   health/<service>.json     launcher-written health and restart history
//!   r/                        sockets (${run})
//! ```
//!
//! `receipt.json` is replaced atomically; its `release` names the active
//! generation, so switching generations is one rename.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, code};
use crate::fsx;
use crate::manifest::Manifest;
use crate::text;
use crate::trust::PublicKey;

pub const RECEIPT_SCHEMA: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallState {
    /// Jobs are being started; not yet healthy.
    Starting,
    Active,
    /// A start or health check failed; jobs are stopped. `install` resumes.
    Failed,
    /// Logged out or the remote identity is gone; jobs are stopped.
    NeedsAuth,
}

impl InstallState {
    pub fn as_str(self) -> &'static str {
        match self {
            InstallState::Starting => "starting",
            InstallState::Active => "active",
            InstallState::Failed => "failed",
            InstallState::NeedsAuth => "needs-auth",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: u32,
    pub name: String,
    pub version: String,
    /// The active generation: `releases/<release>/`.
    pub release: u64,
    /// Stable random ID for this installation (reinstalling gets a new one).
    pub installation: String,
    pub publisher_id: String,
    pub publisher_key: String,
    pub manifest_url: String,
    pub manifest_sha256: String,
    /// `url` or `index`.
    pub source: String,
    /// Settings given with `--set` (what consent covered).
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Every setting's value as installed, including defaults such as the
    /// hostname-derived ones, so launches never re-derive them.
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    /// Public outputs of the login helper (label, pins). Never secrets.
    #[serde(default)]
    pub outputs: BTreeMap<String, serde_json::Value>,
    pub state: InstallState,
    pub consent_digest: String,
    pub installed_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub previous_release: Option<u64>,
    /// The last upgrade that failed and was rolled back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<Failure>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub version: String,
    pub release: u64,
    pub error: String,
    pub at: i64,
    /// Whether the previous generation came back healthy.
    pub restored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    Consented,
    Staged,
    Enrolled,
    Configured,
    Started,
}

impl Step {
    pub fn as_str(self) -> &'static str {
        match self {
            Step::Consented => "consented",
            Step::Staged => "staged",
            Step::Enrolled => "enrolled",
            Step::Configured => "configured",
            Step::Started => "started",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub schema: u32,
    /// `install` or `upgrade`.
    pub op: String,
    pub name: String,
    pub installation: String,
    pub release: u64,
    #[serde(default)]
    pub from_release: Option<u64>,
    pub manifest_sha256: String,
    pub consent_digest: String,
    pub step: Step,
    #[serde(default)]
    pub outputs: BTreeMap<String, serde_json::Value>,
    pub started_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexState {
    pub version: u64,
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

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(v).unwrap_or_default();
    fsx::write_atomic(path, &bytes, 0o600)
}

/// Paths of one plugin's directory.
#[derive(Debug, Clone)]
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    pub fn releases(&self) -> PathBuf {
        self.root.join("releases")
    }
    pub fn release(&self, release: u64) -> PathBuf {
        self.releases().join(release.to_string())
    }
    pub fn staging(&self, release: u64) -> PathBuf {
        self.releases().join(format!(".staging-{release}"))
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config")
    }
    pub fn state(&self) -> PathBuf {
        self.root.join("state")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn health(&self) -> PathBuf {
        self.root.join("health")
    }
    pub fn run(&self) -> PathBuf {
        self.root.join("r")
    }
    pub fn receipt(&self) -> PathBuf {
        self.root.join("receipt.json")
    }
    pub fn journal(&self) -> PathBuf {
        self.root.join("journal.json")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.root.join(".lock")
    }
    pub fn log(&self, service: &str) -> PathBuf {
        self.logs().join(format!("{service}.log"))
    }
    pub fn health_file(&self, service: &str) -> PathBuf {
        self.health().join(format!("{service}.json"))
    }
}

pub struct Store {
    root: PathBuf,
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

    pub fn layout(&self, name: &str) -> Layout {
        Layout {
            root: self.plugin_dir(name),
        }
    }

    pub fn receipt(&self, name: &str) -> Result<Option<Receipt>> {
        read_json(&self.layout(name).receipt())
    }

    pub fn write_receipt(&self, r: &Receipt) -> Result<()> {
        write_json(&self.layout(&r.name).receipt(), r)
    }

    pub fn journal(&self, name: &str) -> Result<Option<Journal>> {
        read_json(&self.layout(name).journal())
    }

    pub fn write_journal(&self, j: &Journal) -> Result<()> {
        write_json(&self.layout(&j.name).journal(), j)
    }

    pub fn clear_journal(&self, name: &str) -> Result<()> {
        fsx::remove_file(&self.layout(name).journal())
    }

    pub fn index_state(&self) -> Result<Option<IndexState>> {
        read_json(&self.root.join("index-state.json"))
    }

    /// Record an accepted index version; never lowers it.
    pub fn note_index_version(&self, version: u64) -> Result<()> {
        if self.index_state()?.is_some_and(|s| s.version >= version) {
            return Ok(());
        }
        fsx::private_dir(&self.root)?;
        write_json(&self.root.join("index-state.json"), &IndexState { version })
    }

    /// Plugin names with a directory (installed, partially installed or
    /// retained data), sorted.
    pub fn names(&self) -> Result<Vec<String>> {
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
        let mut out: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| text::is_id(n))
            .collect();
        out.sort();
        Ok(out)
    }

    /// Every installed plugin's receipt, sorted by name. No network.
    pub fn list(&self) -> Result<Vec<Receipt>> {
        let mut out = Vec::new();
        for name in self.names()? {
            if let Some(r) = self.receipt(&name)? {
                out.push(r);
            }
        }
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
/// Remove a failed release's files (it may be retried; staging redoes them).
pub fn discard_release(layout: &Layout, release: u64) {
    let _ = fsx::remove_tree(&layout.release(release));
}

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
