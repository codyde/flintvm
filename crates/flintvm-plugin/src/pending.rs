//! Remote revocations that couldn't run when a plugin was removed (the
//! publisher's hub was unreachable). Removal never waits on the network:
//! it removes everything local and leaves exactly what the revoke needs,
//!
//! ```text
//! plugins/.revoke/<installation>/
//!   pending.json      who, what, attempts, last error
//!   manifest.toml     the verified manifest of the removed release
//!   program           its login/revoke program (re-hashed before each run)
//!   revoke.log        the program's output, redacted
//! ```
//!
//! plus the Keychain items the login program wrote (it reads them back to
//! prove its identity). `flintvm plugin reconcile` (at login, and every 15
//! minutes while anything is pending) retries; success deletes all of it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result, code};
use crate::fsx;
use crate::keychain;
use crate::lifecycle::Machine;
use crate::manifest::{self, Manifest};

/// A retry gives the revoke program at most this long.
pub const RETRY_TIMEOUT_SECS: u32 = 60;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub schema: u32,
    pub name: String,
    pub installation: String,
    pub publisher_id: String,
    pub version: String,
    pub release: u64,
    /// Public outputs of the login (label, pins), passed to the revoke.
    pub outputs: BTreeMap<String, Value>,
    /// Credential IDs kept in the Keychain for the revoke.
    pub credentials: Vec<String>,
    pub created_at: i64,
    pub attempts: u32,
    pub last_attempt_at: i64,
    pub last_error: String,
}

pub fn root(mc: &Machine) -> PathBuf {
    mc.store().root().join(".revoke")
}

fn dir(mc: &Machine, installation: &str) -> PathBuf {
    root(mc).join(installation)
}

/// Every pending revocation, oldest first.
pub fn list(mc: &Machine) -> Vec<Pending> {
    let mut out: Vec<Pending> = std::fs::read_dir(root(mc))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let bytes = std::fs::read(e.path().join("pending.json")).ok()?;
                    serde_json::from_slice(&bytes).ok()
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|p| p.created_at);
    out
}

/// Credentials the login program owns: kept for a pending revoke.
pub fn revoke_credentials(m: &Manifest) -> Vec<String> {
    m.credentials
        .iter()
        .filter(|c| c.writer == "auth" || c.readers.iter().any(|r| r == "auth"))
        .map(|c| c.id.clone())
        .collect()
}

/// Record a revoke to retry later. `program` and `manifest_bytes` come from
/// the release being removed (already verified).
#[allow(clippy::too_many_arguments)]
pub fn record(
    mc: &Machine,
    m: &Manifest,
    manifest_bytes: &[u8],
    program: &Path,
    installation: &str,
    release: u64,
    outputs: &BTreeMap<String, Value>,
    error: &str,
) -> Result<Pending> {
    let d = dir(mc, installation);
    fsx::private_dir(&root(mc))?;
    fsx::private_dir(&d)?;
    fsx::write_atomic(&d.join("manifest.toml"), manifest_bytes, 0o600)?;
    let bytes = std::fs::read(program).map_err(|e| {
        Error::new(
            code::STATE_INVALID,
            format!("cannot keep {} for a later revoke: {e}", program.display()),
        )
    })?;
    fsx::write_atomic(&d.join("program"), &bytes, 0o700)?;
    let now = fsx::now();
    let p = Pending {
        schema: 1,
        name: m.name.clone(),
        installation: installation.to_string(),
        publisher_id: m.publisher.id.clone(),
        version: m.version.clone(),
        release,
        outputs: outputs.clone(),
        credentials: revoke_credentials(m),
        created_at: now,
        attempts: 1,
        last_attempt_at: now,
        last_error: error.to_string(),
    };
    write(mc, &p)?;
    Ok(p)
}

fn write(mc: &Machine, p: &Pending) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(p).unwrap_or_default();
    fsx::write_atomic(
        &dir(mc, &p.installation).join("pending.json"),
        &bytes,
        0o600,
    )
}

/// Delete what a pending revoke kept: its Keychain items and directory.
fn forget(mc: &Machine, p: &Pending) -> Result<()> {
    for c in &p.credentials {
        mc.keychain
            .delete(&keychain::account(&p.name, &p.installation, c))?;
    }
    fsx::remove_tree(&dir(mc, &p.installation))
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub name: String,
    pub installation: String,
    /// `revoked`, `already-gone`, `pending: …` or `busy`.
    pub result: String,
}

/// Try one pending revoke now.
pub fn retry(mc: &Machine, p: &Pending) -> Outcome {
    let d = dir(mc, &p.installation);
    let out = |result: String| Outcome {
        name: p.name.clone(),
        installation: p.installation.clone(),
        result,
    };
    // Another reconcile may be running this revoke: wait for it (one
    // attempt is bounded by RETRY_TIMEOUT_SECS), then see what it left.
    let until =
        std::time::Instant::now() + std::time::Duration::from_secs(RETRY_TIMEOUT_SECS as u64 + 10);
    let _lock = loop {
        match fsx::lock(&d.join(".lock"), &p.name) {
            Ok(l) => break l,
            Err(_) if std::time::Instant::now() < until && d.is_dir() => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(_) if !d.is_dir() => return out("revoked".into()),
            Err(_) => return out("busy".into()),
        }
    };
    // Gone while we waited for the lock (another reconcile finished it).
    let Some(mut p) = std::fs::read(d.join("pending.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Pending>(&b).ok())
    else {
        return out("revoked".into());
    };
    let attempt = (|| -> Result<bool> {
        let bytes = std::fs::read(d.join("manifest.toml"))
            .map_err(|e| Error::new(code::STATE_INVALID, e.to_string()))?;
        let mut m = manifest::parse(&bytes)?;
        let auth = m
            .auth
            .as_mut()
            .ok_or_else(|| Error::new(code::STATE_INVALID, "the kept manifest has no login"))?;
        auth.timeout_seconds = auth.timeout_seconds.min(RETRY_TIMEOUT_SECS);
        let artifact = auth.artifact.clone();
        let want = m
            .artifact(&artifact)
            .map(|a| a.sha256.clone())
            .unwrap_or_default();
        let program = d.join("program");
        let got = fsx::sha256_file(&program).unwrap_or_default();
        if got != want {
            return Err(Error::new(
                code::STATE_INVALID,
                format!(
                    "the kept revoke program changed (sha256 {got}, signed {want}); not running it"
                ),
            ));
        }
        let log = d.join("revoke.log");
        let mut on_verify = |_: &str, _: &str, _: u64| {};
        let mut session = crate::auth::Session {
            manifest: &m,
            program: &program,
            installation: &p.installation,
            keychain: mc.keychain.as_ref(),
            log: &log,
            on_verify: &mut on_verify,
        };
        crate::auth::revoke(&mut session, &p.outputs)
    })();
    match attempt {
        Ok(already) => match forget(mc, &p) {
            Ok(()) => out(if already { "already-gone" } else { "revoked" }.into()),
            Err(e) => out(format!(
                "pending: revoked, but cleanup failed: {}",
                e.message
            )),
        },
        Err(e) => {
            p.attempts += 1;
            p.last_attempt_at = fsx::now();
            p.last_error = e.message.clone();
            let _ = write(mc, &p);
            out(format!("pending: {}", e.message))
        }
    }
}

/// Give up on a pending revoke: delete what it kept. The publisher may still
/// list this Mac; that is now for the user to clean up there.
pub fn abandon(mc: &Machine, name: &str) -> Result<Vec<Pending>> {
    let mine: Vec<Pending> = list(mc).into_iter().filter(|p| p.name == name).collect();
    for p in &mine {
        let _lock = fsx::lock(&dir(mc, &p.installation).join(".lock"), name)?;
        forget(mc, p)?;
    }
    Ok(mine)
}
