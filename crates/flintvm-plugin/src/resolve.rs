//! The resolution pipeline, in the order the design requires:
//!
//! 1. find the manifest URL and the key to trust (explicit, or a signed index);
//! 2. fetch the manifest and its detached `.minisig`, verify the signature
//!    over the exact bytes **before reading any field**;
//! 3. parse strictly and validate; match the embedded key, name and index;
//! 4. check compatibility, then downgrade/replay against local pins;
//! 5. compile the plan; download and verify every artifact into a private
//!    temporary directory, which is removed afterwards.
//!
//! Nothing here executes publisher code, writes outside the temporary staging
//! directory, starts jobs or authenticates.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Error, Result, code};
use crate::fetch::Fetch;
use crate::index::{self, Index, IndexInfo};
use crate::index_key;
use crate::manifest::{self, MAX_MANIFEST_BYTES};
use crate::plan::{self, Plan, SourceInfo};
use crate::stage::{self, Progress, Verified};
use crate::state::{self, Store};
use crate::text;
use crate::trust::{self, MAX_SIGNATURE_BYTES, PublicKey};
use crate::url::{self, HttpsUrl};

/// Where the short-name index comes from: an HTTPS URL or (for fixtures and
/// air-gapped mirrors) a local file, with `<location>.minisig` beside it.
#[derive(Debug, Clone)]
pub struct IndexSource {
    pub location: String,
    /// `None`: the built-in index in a build without its key; looking a name
    /// up fails with `index_key::default_key`'s error.
    pub key: Option<PublicKey>,
    /// Set for the built-in index (shown in plans and listings).
    pub label: Option<String>,
}

impl IndexSource {
    pub fn new(location: impl Into<String>, key: PublicKey) -> Self {
        Self {
            location: location.into(),
            key: Some(key),
            label: None,
        }
    }

    /// The built-in index: `index_key::DEFAULT_INDEX_URL`, signed by
    /// `key` or else the compiled-in key.
    pub fn builtin(key: Option<PublicKey>) -> Self {
        Self {
            location: index_key::DEFAULT_INDEX_URL.into(),
            key: key.or_else(|| index_key::default_key().ok()),
            label: Some(index_key::DEFAULT_INDEX_LABEL.into()),
        }
    }

    /// How to name this index in messages.
    pub fn describe(&self) -> String {
        self.label.clone().unwrap_or_else(|| self.location.clone())
    }

    /// `FLINTVM_PLUGIN_INDEX` + `FLINTVM_PLUGIN_INDEX_KEY` (a private index),
    /// else the built-in index (`FLINTVM_PLUGIN_INDEX_KEY` alone replaces its
    /// key, e.g. to try a new one).
    pub fn from_env() -> Result<Option<Self>> {
        let location = std::env::var("FLINTVM_PLUGIN_INDEX")
            .ok()
            .filter(|s| !s.is_empty());
        let key = std::env::var("FLINTVM_PLUGIN_INDEX_KEY")
            .ok()
            .filter(|s| !s.is_empty());
        match (location, key) {
            (Some(location), Some(key)) => {
                Ok(Some(Self::new(location, PublicKey::from_arg(&key)?)))
            }
            (Some(_), None) => Err(Error::new(
                code::INDEX_UNAVAILABLE,
                "FLINTVM_PLUGIN_INDEX is set but FLINTVM_PLUGIN_INDEX_KEY is not",
            )
            .hint("set FLINTVM_PLUGIN_INDEX_KEY to the index's minisign public key")),
            (None, key) => Ok(Some(Self::builtin(
                key.map(|k| PublicKey::from_arg(&k)).transpose()?,
            ))),
        }
    }
}

/// A fetched, verified and checked index (expiry; rollback against the
/// version this data dir has accepted), and what a plan records about it.
pub fn fetch_index(
    src: &IndexSource,
    fetcher: &dyn Fetch,
    data_dir: &Path,
    now: i64,
) -> Result<(Index, IndexInfo)> {
    let key = match &src.key {
        Some(k) => k.clone(),
        None => index_key::default_key()?,
    };
    let unreachable = |e: Error| {
        Error::new(
            code::INDEX_UNAVAILABLE,
            format!("cannot reach {}: {}", src.describe(), e.message),
        )
        .hint("check your connection and try again, or install by URL with --publisher-key")
    };
    let (bytes, sig, shown) = if looks_like_url(&src.location) {
        let u = url::user_url(&src.location)?;
        let bytes = fetcher
            .fetch_bytes(&u, index::MAX_INDEX_BYTES)
            .map_err(|e| match e.code {
                code::FETCH_FAILED => unreachable(e),
                _ => e,
            })?;
        let sig = fetcher
            .fetch_bytes(&u.signature(), MAX_SIGNATURE_BYTES)
            .map_err(|e| missing_sig(&u.signature().to_string(), &e))?;
        (bytes, sig, u.to_string())
    } else {
        let p = PathBuf::from(&src.location);
        let bytes = read_local(&p, index::MAX_INDEX_BYTES)?;
        let sig_path = PathBuf::from(format!("{}.minisig", src.location));
        let sig = read_local(&sig_path, MAX_SIGNATURE_BYTES)
            .map_err(|e| missing_sig(&sig_path.display().to_string(), &e))?;
        (bytes, sig, p.display().to_string())
    };
    key.verify(&bytes, &sig, "plugin index")?;
    let seen = Store::new(data_dir).index_state()?.map(|s| s.version);
    let idx = index::parse(&bytes, now, seen).map_err(|e| match e.code {
        code::INDEX_EXPIRED | code::INDEX_ROLLBACK => {
            let hint = e.hint.clone();
            let mut e = Error::new(e.code, format!("{}: {}", src.describe(), e.message));
            e.hint = hint;
            e
        }
        _ => e,
    })?;
    let info = IndexInfo {
        label: src.label.clone(),
        url: shown,
        version: idx.version,
        expires: idx.expires.to_string(),
        key_id: key.key_id(),
        min_release: 0,
    };
    Ok((idx, info))
}

pub struct Request<'a> {
    /// A plugin name (resolved through the index) or an `https://` manifest URL.
    pub source: &'a str,
    /// `--publisher-key`: a minisign key or a path to a `.pub` file.
    pub publisher_key: Option<&'a str>,
    pub sets: &'a [(String, String)],
    pub data_dir: &'a Path,
    pub launcher: &'a Path,
    pub local_hostname: Option<String>,
    pub flintvm_version: &'a str,
    /// Where LaunchAgent plists go (`~/Library/LaunchAgents`).
    pub launch_agents_dir: &'a Path,
    pub index: Option<IndexSource>,
    /// Unix seconds, for index expiry.
    pub now: i64,
    /// Download and verify artifacts (the plan is complete without them, but
    /// a plan is only trustworthy once the bytes match).
    pub stage: bool,
    /// Parent for the temporary staging directory (default: the system temp dir).
    pub staging_parent: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub plan: Plan,
    pub digest: String,
    /// Artifacts downloaded and verified into a temporary directory that has
    /// since been removed.
    pub verified: Vec<Verified>,
    /// Publisher-testing overrides that were active (TLS roots, resolution).
    pub overrides: Vec<String>,
}

fn looks_like_url(s: &str) -> bool {
    s.contains("://")
}

/// Read a local index file (fixtures and mirrors).
fn read_local(path: &Path, max: u64) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path).map_err(|e| {
        Error::new(
            code::INDEX_UNAVAILABLE,
            format!("cannot read {}: {e}", path.display()),
        )
    })?;
    if meta.len() > max {
        return Err(Error::new(
            code::INDEX_INVALID,
            format!("{} is larger than {max} bytes", path.display()),
        ));
    }
    std::fs::read(path).map_err(|e| {
        Error::new(
            code::INDEX_UNAVAILABLE,
            format!("cannot read {}: {e}", path.display()),
        )
    })
}

struct Target {
    url: HttpsUrl,
    key: PublicKey,
    index: Option<(IndexInfo, String)>,
}

fn resolve_target(
    req: &Request<'_>,
    fetcher: &dyn Fetch,
    say: &mut dyn FnMut(&str),
) -> Result<Target> {
    let explicit_key = req.publisher_key.map(PublicKey::from_arg).transpose()?;
    if looks_like_url(req.source) {
        let url = url::user_url(req.source)?;
        let key = explicit_key.ok_or_else(|| {
            Error::new(
                code::KEY_REQUIRED,
                format!("installing from a URL needs the publisher's key: {url}"),
            )
            .hint("get the publisher's minisign public key from a source you trust, then add --publisher-key RW…")
        })?;
        return Ok(Target {
            url,
            key,
            index: None,
        });
    }
    if !text::is_id(req.source) {
        return Err(Error::new(
            code::PLUGIN_NOT_FOUND,
            format!("{:?} is not a plugin name or an https:// URL", text::escape(req.source)),
        )
        .hint("use a plugin name like hello-agent, or the publisher's https:// manifest URL with --publisher-key"));
    }
    let Some(src) = &req.index else {
        return Err(Error::new(
            code::INDEX_UNAVAILABLE,
            format!("no plugin index is available to look up {:?}", req.source),
        )
        .hint("install by URL: flintvm plugin install https://…/plugin.toml --publisher-key RW…"));
    };
    say(&format!("Resolving {} in {}", req.source, src.describe()));
    let (idx, mut info) = fetch_index(src, fetcher, req.data_dir, req.now)?;
    let entry = idx.lookup(req.source)?;
    let url = HttpsUrl::parse(&entry.url).map_err(|e| Error::new(code::INDEX_INVALID, e))?;
    let key = PublicKey::parse(&entry.publisher_key)?;
    if let Some(k) = explicit_key
        && k != key
    {
        return Err(Error::new(
            code::INDEX_MISMATCH,
            format!(
                "the plugin index lists key {} for {}, not the --publisher-key {}",
                key.key_id(),
                req.source,
                k.key_id()
            ),
        )
        .hint("drop --publisher-key to trust the index, or install by URL to trust your key"));
    }
    info.min_release = entry.min_release;
    Ok(Target {
        url,
        key,
        index: Some((info, entry.name.clone())),
    })
}

fn missing_sig(url: &str, e: &Error) -> Error {
    Error::new(
        code::SIGNATURE_MISSING,
        format!(
            "no detached signature at {} ({})",
            text::escape(url),
            e.message
        ),
    )
    .hint("publishers sign the exact bytes with minisign and serve FILE.minisig next to FILE")
}

/// Resolve, verify and plan. `say` receives one-line progress messages.
/// A manifest that has been fetched, verified, parsed, validated and checked
/// for compatibility and index freshness. Nothing has been written.
pub struct Resolved {
    pub manifest: manifest::Manifest,
    /// The exact signed bytes and their detached signature.
    pub bytes: Vec<u8>,
    pub signature: Vec<u8>,
    pub manifest_sha256: String,
    pub key: PublicKey,
    pub url: HttpsUrl,
    pub index: Option<IndexInfo>,
}

impl Resolved {
    pub fn source(&self) -> SourceInfo {
        SourceInfo {
            kind: if self.index.is_some() { "index" } else { "url" },
            manifest_url: self.url.to_string(),
            signature_url: self.url.signature().to_string(),
            manifest_sha256: self.manifest_sha256.clone(),
            index: self.index.clone(),
        }
    }
}

/// Verify a manifest's detached signature with `key`, then parse and
/// validate it and check that it names the same key. What `install` does
/// with fetched bytes, and what `plugin sign` checks before writing.
pub fn verify_signed(key: &PublicKey, bytes: &[u8], sig: &[u8]) -> Result<manifest::Manifest> {
    key.verify(bytes, sig, "manifest")?;
    let m = manifest::parse(bytes)?;
    manifest::validate(&m)?;
    let embedded = PublicKey::parse(&m.publisher.minisign_key)
        .map_err(|e| Error::field("publisher.minisign_key", e.message))?;
    if &embedded != key {
        return Err(Error::new(
            code::KEY_MISMATCH,
            format!(
                "the manifest names publisher key {}, but it was verified with key {}",
                embedded.key_id(),
                key.key_id()
            ),
        )
        .hint(
            "the manifest and the key you trusted belong to different publishers; check the key",
        ));
    }
    Ok(m)
}

/// Steps 1-4: find, fetch, verify, parse and check a manifest.
pub fn verify_manifest(
    req: &Request<'_>,
    fetcher: &dyn Fetch,
    say: &mut dyn FnMut(&str),
) -> Result<Resolved> {
    let target = resolve_target(req, fetcher, say)?;

    say(&format!("Fetching {}", target.url));
    let bytes = fetcher
        .fetch_bytes(&target.url, MAX_MANIFEST_BYTES)
        .map_err(|e| {
            if e.code == code::FETCH_TOO_LARGE {
                Error::new(code::MANIFEST_TOO_LARGE, e.message)
            } else {
                e
            }
        })?;
    let sig_url = target.url.signature();
    let sig = fetcher
        .fetch_bytes(&sig_url, MAX_SIGNATURE_BYTES)
        .map_err(|e| missing_sig(sig_url.as_str(), &e))?;
    // A signed manifest that needs a newer flintvm says so before the strict
    // parse (which would only list fields this flintvm doesn't know).
    target.key.verify(&bytes, &sig, "manifest")?;
    manifest::require_flintvm(&bytes, req.flintvm_version)?;
    let m = verify_signed(&target.key, &bytes, &sig)?;
    let manifest_sha256 = trust::sha256_hex(&bytes);
    say(&format!(
        "Verified signature by key {} over manifest sha256:{}",
        target.key.key_id(),
        manifest_sha256
    ));
    if let Some((info, name)) = &target.index {
        if &m.name != name {
            return Err(Error::new(
                code::INDEX_MISMATCH,
                format!(
                    "the plugin index maps {name:?} to a manifest named {:?}",
                    text::escape(&m.name)
                ),
            )
            .hint("the index and manifest disagree; do not install"));
        }
        state::check_min_release(&m, info.min_release)?;
    }
    manifest::check_compat(&m, req.flintvm_version)?;
    Ok(Resolved {
        manifest: m,
        bytes,
        signature: sig,
        manifest_sha256,
        key: target.key,
        url: target.url,
        index: target.index.map(|(i, _)| i),
    })
}

/// The dry run: verify, plan, and verify every artifact in a temporary
/// directory that is removed afterwards.
pub fn resolve(
    req: &Request<'_>,
    fetcher: &dyn Fetch,
    say: &mut dyn FnMut(&str),
) -> Result<Outcome> {
    let r = verify_manifest(req, fetcher, say)?;
    let m = &r.manifest;
    let store = Store::new(req.data_dir);
    let receipt = store.receipt(&m.name)?;
    let installed = state::check_receipt(m, &r.key, &r.manifest_sha256, receipt.as_ref())?;
    let no_outputs = Default::default();
    let plan = plan::build(
        m,
        plan::Inputs {
            key: &r.key,
            source: r.source(),
            installed,
            data_dir: req.data_dir,
            launcher: req.launcher,
            local_hostname: req.local_hostname.clone(),
            sets: req.sets,
            launch_agents_dir: req.launch_agents_dir,
            auth_outputs: receipt.as_ref().map(|r| &r.outputs).unwrap_or(&no_outputs),
        },
    )?;
    let digest = plan::digest(&plan);

    let mut verified = Vec::new();
    if req.stage && !m.artifacts.is_empty() {
        let mut builder = tempfile::Builder::new();
        builder.prefix("flintvm-plugin-");
        let dir = match &req.staging_parent {
            Some(p) => builder.tempdir_in(p),
            None => builder.tempdir(),
        }
        .map_err(|e| {
            Error::new(
                code::STAGING_FAILED,
                format!("cannot create a staging directory: {e}"),
            )
        })?;
        // Nothing is written to the data dir (no download cache); the
        // plugin's installed releases are only read (identical artifacts are
        // taken from there instead of downloaded).
        let releases = req.data_dir.join("plugins").join(&m.name).join("releases");
        let sources = stage::Sources {
            cache: None,
            releases: Some(&releases),
        };
        verified = stage::stage_all(
            &plan.selected_artifacts(m),
            fetcher,
            dir.path(),
            &sources,
            &mut |p| match p {
                Progress::Downloading {
                    artifact,
                    index,
                    total,
                } => {
                    say(&format!(
                        "Downloading {} ({index}/{total}) from {}",
                        artifact.id,
                        text::escape(&artifact.url)
                    ));
                }
                Progress::Bytes { .. } => {}
                Progress::Verified(v) => {
                    say(&crate::lifecycle::verified_line(v));
                }
            },
        )?;
        dir.close().map_err(|e| {
            Error::new(
                code::STAGING_FAILED,
                format!("cannot remove the staging directory: {e}"),
            )
        })?;
    }

    Ok(Outcome {
        plan,
        digest,
        verified,
        overrides: Vec::new(),
    })
}
