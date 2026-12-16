//! Publishing: `flintvm plugin sign` and `flintvm plugin index add`.
//!
//! There is no key-generation step. The first time a publisher ID (or the
//! index) signs, an Ed25519 minisign key is created and its secret stored
//! only in the login Keychain (service `org.flintvm.plugin-signing`,
//! account = publisher ID or `index`); later runs reuse it. CI and Linux
//! use `FLINTVM_SIGNING_KEY` (the base64 secret key) or `--key-file`
//! (mode 0600); flintvm never writes a secret key to disk on its own.
//!
//! Signing a manifest refreshes `[publisher].minisign_key` (with the key ID
//! as a comment on that line), signs the exact final bytes, checks them with
//! the same verification `install` uses, and only then writes the manifest
//! and `MANIFEST.minisig`, re-reading and re-verifying both.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Error, Result, code};
use crate::fetch::Fetch;
use crate::index::{self, Entry, Index};
use crate::keychain::{self, SecretStore};
use crate::manifest::{self, MAX_MANIFEST_BYTES};
use crate::trust::{MAX_SIGNATURE_BYTES, PublicKey};
use crate::url::HttpsUrl;

/// Base64 secret key used instead of the Keychain (CI, Linux).
pub const KEY_ENV: &str = "FLINTVM_SIGNING_KEY";
/// The Keychain account of the index key.
pub const INDEX_ACCOUNT: &str = "index";
/// How long a newly signed index stays valid by default.
pub const INDEX_DAYS: u64 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    KeyFile,
    Env,
    Keychain,
    /// Created in the Keychain by this run.
    Created,
}

pub struct Key {
    sk: minisign::SecretKey,
    pub public: PublicKey,
    pub source: Source,
    pub account: String,
}

/// Never prints the secret.
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Key({} {} {:?})",
            self.account,
            self.public.key_id(),
            self.source
        )
    }
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::new(code::SIGNING_KEY_INVALID, msg.into())
}

/// The base64 secret line of an unencrypted minisign secret key.
fn encode_secret(sk: &minisign::SecretKey) -> Result<String> {
    let boxed = sk
        .to_box(None)
        .map_err(|e| invalid(format!("cannot encode the key: {e}")))?
        .to_string();
    boxed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .map(str::to_string)
        .ok_or_else(|| invalid("cannot encode the key"))
}

/// Accept a minisign secret key file's contents or just its base64 line.
fn decode_secret(text: &str) -> Result<minisign::SecretKey> {
    let body = if text.contains("untrusted comment:") {
        text.to_string()
    } else {
        format!("untrusted comment: flintvm signing key\n{}\n", text.trim())
    };
    minisign::SecretKeyBox::from_string(&body)
        .and_then(|b| b.into_unencrypted_secret_key())
        .map_err(|e| {
            invalid(format!("not an unencrypted minisign secret key ({e})")).hint(
                "use the key flintvm exported (--export-secret-key) or an unencrypted minisign key; password-protected keys are not supported",
            )
        })
}

impl Key {
    fn from_secret(sk: minisign::SecretKey, source: Source, account: &str) -> Result<Self> {
        let pk = minisign::PublicKey::from_secret_key(&sk)
            .map_err(|e| invalid(format!("cannot derive the public key: {e}")))?;
        Ok(Self {
            public: PublicKey::parse(&pk.to_base64())?,
            sk,
            source,
            account: account.to_string(),
        })
    }

    /// A detached minisign signature over exactly `data`.
    pub fn sign(&self, data: &[u8], trusted_comment: &str) -> Result<String> {
        let sig = minisign::sign(None, &self.sk, data, Some(trusted_comment), None)
            .map_err(|e| Error::new(code::SIGN_FAILED, format!("signing failed: {e}")))?;
        Ok(sig.into_string())
    }

    /// A minisign `.pub` file for the public half.
    pub fn public_file(&self) -> String {
        format!(
            "untrusted comment: minisign public key {} ({})\n{}\n",
            self.public.key_id(),
            self.account,
            self.public.base64()
        )
    }

    /// An unencrypted minisign secret key file (for the owner's backup).
    pub fn secret_file(&self) -> Result<String> {
        Ok(format!(
            "untrusted comment: flintvm signing key for {} (unencrypted; keep offline)\n{}\n",
            self.account,
            encode_secret(&self.sk)?
        ))
    }

    /// The one line to show about where the key came from, if any.
    pub fn notice(&self, what: &str) -> Option<String> {
        match self.source {
            Source::Created => Some(format!(
                "Created a signing key for {what} in your Keychain. Public key: {} (also written into the manifest).",
                self.public.base64()
            )),
            Source::Env => Some(format!(
                "note: signing with {KEY_ENV} (key ID {}), not the Keychain",
                self.public.key_id()
            )),
            Source::KeyFile | Source::Keychain => None,
        }
    }
}

/// The signing key for `account` (a publisher ID, or [`INDEX_ACCOUNT`]):
/// `key_file`, else `$FLINTVM_SIGNING_KEY`, else the Keychain, creating it
/// there when `create` and it doesn't exist yet.
pub fn load(account: &str, key_file: Option<&Path>, create: bool) -> Result<Key> {
    load_with(
        account,
        key_file,
        create,
        keychain::signing_store().as_deref(),
    )
}

pub fn load_with(
    account: &str,
    key_file: Option<&Path>,
    create: bool,
    store: Option<&dyn SecretStore>,
) -> Result<Key> {
    if account.is_empty() || account.len() > 128 || account.chars().any(char::is_control) {
        return Err(invalid(format!("{account:?} is not a usable key name")));
    }
    if let Some(path) = key_file {
        use std::os::unix::fs::PermissionsExt;
        let meta =
            std::fs::metadata(path).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(invalid(format!(
                "{} is readable by other users (mode {:o})",
                path.display(),
                meta.permissions().mode() & 0o777
            ))
            .hint(format!("chmod 600 {}", path.display())));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
        return Key::from_secret(decode_secret(&text)?, Source::KeyFile, account);
    }
    if let Some(text) = std::env::var(KEY_ENV).ok().filter(|v| !v.trim().is_empty()) {
        return Key::from_secret(decode_secret(&text)?, Source::Env, account);
    }
    let Some(store) = store else {
        return Err(Error::new(
            code::SIGNING_KEY_UNAVAILABLE,
            format!("no signing key for {account}: there is no Keychain on this system"),
        )
        .hint(format!(
            "set {KEY_ENV} to the base64 secret key, or pass --key-file KEY (mode 0600); flintvm never creates a key file on its own here"
        )));
    };
    if let Some(bytes) = store.get(account)? {
        let text = String::from_utf8(bytes)
            .map_err(|_| invalid(format!("the Keychain key for {account} is corrupt")))?;
        return Key::from_secret(decode_secret(&text)?, Source::Keychain, account);
    }
    if !create {
        return Err(Error::new(
            code::SIGNING_KEY_UNAVAILABLE,
            format!("there is no signing key for {account} in your Keychain yet"),
        )
        .hint("flintvm plugin sign MANIFEST creates one"));
    }
    let kp = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
        .map_err(|e| invalid(format!("cannot generate a key: {e}")))?;
    store.put(account, encode_secret(&kp.sk)?.as_bytes())?;
    // Read it back: what is in the Keychain is what signs.
    let stored = store
        .get(account)?
        .ok_or_else(|| invalid("the new key did not reach the Keychain"))?;
    let sk = decode_secret(&String::from_utf8_lossy(&stored))?;
    Key::from_secret(sk, Source::Created, account)
}

/// Set `[publisher].minisign_key` (with the key ID as a comment), keeping
/// every other byte of the manifest as it was.
pub fn set_publisher_key(text: &str, key: &PublicKey) -> Result<String> {
    let line_for = |indent: &str, nl: &str| {
        format!(
            "{indent}minisign_key = \"{}\"  # key ID {}{nl}",
            key.base64(),
            key.key_id()
        )
    };
    let mut out = String::with_capacity(text.len() + 96);
    let mut table = String::new();
    let mut header_at: Option<usize> = None;
    let mut done = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if t.starts_with('[') {
            table = t
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if t.starts_with("[[") {
                table.insert(0, '@');
            }
            out.push_str(line);
            if table == "publisher" && header_at.is_none() {
                header_at = Some(out.len());
            }
            continue;
        }
        if !done && table == "publisher" {
            let key_part = t.split('=').next().unwrap_or("").trim();
            if t.contains('=') && key_part == "minisign_key" {
                let indent = &line[..line.len() - line.trim_start().len()];
                let nl = if line.ends_with('\n') { "\n" } else { "" };
                out.push_str(&line_for(indent, nl));
                done = true;
                continue;
            }
        }
        if table.is_empty() && t.starts_with("publisher") && t.contains('{') {
            return Err(Error::field(
                "publisher",
                "write it as a [publisher] table so flintvm can set minisign_key",
            ));
        }
        out.push_str(line);
    }
    if !done {
        let at = header_at
            .ok_or_else(|| Error::field("publisher", "the manifest has no [publisher] table"))?;
        out.insert_str(at, &line_for("", "\n"));
    }
    Ok(out)
}

/// What `plugin sign` did.
#[derive(Debug, Clone, Serialize)]
pub struct Signed {
    pub manifest: String,
    pub signature: String,
    pub publisher: String,
    pub public_key: String,
    pub key_id: String,
    pub source: Source,
    /// The manifest's key line changed.
    pub key_updated: bool,
    pub name: String,
    pub version: String,
    pub release: u64,
}

fn read_limited(path: &Path, max: u64, what: &str) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .map_err(|e| Error::new(code::SIGN_FAILED, format!("{}: {e}", path.display())))?;
    if meta.len() > max {
        return Err(Error::new(
            code::SIGN_FAILED,
            format!(
                "{} is larger than a {what} may be ({max} bytes)",
                path.display()
            ),
        ));
    }
    std::fs::read(path)
        .map_err(|e| Error::new(code::SIGN_FAILED, format!("{}: {e}", path.display())))
}

fn sig_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".minisig");
    PathBuf::from(s)
}

fn write_keeping_mode(path: &Path, bytes: &[u8], default: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(default);
    crate::fsx::write_atomic(path, bytes, mode)
}

/// The publisher ID a manifest declares (before strict validation, so a
/// manifest with problems still gets a useful error later).
pub fn manifest_publisher(text: &str) -> Result<String> {
    let v: toml::Table = toml::from_str(text).map_err(|e| {
        Error::new(
            code::MANIFEST_INVALID,
            format!("the manifest is not valid TOML: {}", e.message()),
        )
    })?;
    v.get("publisher")
        .and_then(|p| p.get("id"))
        .and_then(|i| i.as_str())
        .map(str::to_string)
        .ok_or_else(|| Error::field("publisher.id", "missing; or pass --publisher ID"))
}

/// `flintvm plugin sign MANIFEST`: refresh the key, sign, verify, write.
pub fn sign_manifest(path: &Path, publisher: Option<&str>, key: &Key) -> Result<Signed> {
    let original = read_limited(path, MAX_MANIFEST_BYTES, "manifest")?;
    let text = String::from_utf8(original.clone())
        .map_err(|_| Error::new(code::MANIFEST_INVALID, "the manifest is not UTF-8"))?;
    let publisher = match publisher {
        Some(p) => p.to_string(),
        None => manifest_publisher(&text)?,
    };
    let updated = set_publisher_key(&text, &key.public)?;
    let bytes = updated.as_bytes();
    let m = manifest::parse(bytes)?;
    if m.publisher.id != publisher {
        return Err(Error::field(
            "publisher.id",
            format!("is {:?}, but the key is {publisher:?}'s", m.publisher.id),
        ));
    }
    let comment = format!(
        "{} {} {} release {}",
        m.publisher.id, m.name, m.version, m.release
    );
    let sig = key.sign(bytes, &comment)?;
    // Exactly what install will check, before anything is written.
    crate::resolve::verify_signed(&key.public, bytes, sig.as_bytes())?;
    let sig_file = sig_path(path);
    if bytes != original.as_slice() {
        write_keeping_mode(path, bytes, 0o644)?;
    }
    write_keeping_mode(&sig_file, sig.as_bytes(), 0o644)?;
    // And once more from disk.
    let back = read_limited(path, MAX_MANIFEST_BYTES, "manifest")?;
    let back_sig = read_limited(&sig_file, MAX_SIGNATURE_BYTES, "signature")?;
    let m = crate::resolve::verify_signed(&key.public, &back, &back_sig)?;
    Ok(Signed {
        manifest: path.display().to_string(),
        signature: sig_file.display().to_string(),
        publisher,
        public_key: key.public.base64().to_string(),
        key_id: key.public.key_id(),
        source: key.source,
        key_updated: bytes != original.as_slice(),
        name: m.name,
        version: m.version,
        release: m.release,
    })
}

/// Write `key`'s secret as an unencrypted minisign key file (mode 0600,
/// never overwriting). For the owner's offline backup only.
pub fn export_secret(key: &Key, to: &Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|e| {
            Error::new(
                code::SIGN_FAILED,
                format!("{}: {e} (never overwritten)", to.display()),
            )
        })?;
    f.write_all(key.secret_file()?.as_bytes())
        .map_err(|e| Error::new(code::SIGN_FAILED, format!("{}: {e}", to.display())))
}

// ---------------------------------------------------------------------------
// The index
// ---------------------------------------------------------------------------

/// What `plugin index add` did.
#[derive(Debug, Clone, Serialize)]
pub struct IndexUpdate {
    pub index: String,
    pub signature: String,
    pub version: u64,
    pub expires: String,
    pub entry: Entry,
    pub publisher_key_id: String,
    pub added: bool,
    pub index_key: String,
    pub index_key_id: String,
    pub source: Source,
}

/// `YYYY-MM-DDTHH:MM:SSZ` for Unix seconds.
pub fn rfc3339(unix: i64) -> String {
    let days = unix.div_euclid(86400);
    let secs = unix.rem_euclid(86400);
    // Civil from days (Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn q(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// The index as TOML: entries sorted by name.
pub fn render_index(version: u64, expires: &str, plugins: &[Entry]) -> String {
    let mut out = String::from(
        "# flintvm plugin index. Signed by `flintvm plugin index add`; edits\n\
         # by hand invalidate the signature.\n",
    );
    out.push_str(&format!(
        "schema = 1\nversion = {version}\nexpires = {expires}\n"
    ));
    let mut sorted: Vec<&Entry> = plugins.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for e in sorted {
        out.push_str(&format!(
            "\n[[plugins]]\nname = {}\nurl = {}\npublisher_key = {}\nmin_release = {}\n",
            q(&e.name),
            q(&e.url),
            q(&e.publisher_key),
            e.min_release
        ));
    }
    out
}

/// Read an index file without judging its expiry (for show and update).
pub fn read_index(path: &Path) -> Result<Index> {
    let bytes = read_limited(path, index::MAX_INDEX_BYTES, "plugin index")?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Error::new(code::INDEX_INVALID, "the plugin index is not UTF-8"))?;
    let idx: Index = toml::from_str(text).map_err(|e| {
        Error::new(
            code::INDEX_INVALID,
            format!("{}: {}", path.display(), e.message()),
        )
    })?;
    if idx.schema != 1 {
        return Err(Error::new(
            code::INDEX_INVALID,
            format!("{} is index schema {}, not 1", path.display(), idx.schema),
        ));
    }
    Ok(idx)
}

/// `flintvm plugin index add NAME URL`: verify the manifest at URL, add or
/// update its entry, bump version and expiry, sign with the index key.
#[allow(clippy::too_many_arguments)]
pub fn index_add(
    path: &Path,
    name: &str,
    url: &str,
    pinned: Option<&PublicKey>,
    fetcher: &dyn Fetch,
    key: &Key,
    now: i64,
    days: u64,
) -> Result<IndexUpdate> {
    if !crate::text::is_id(name) {
        return Err(Error::new(
            code::INDEX_INVALID,
            format!("{name:?} is not a valid plugin name"),
        ));
    }
    let url = HttpsUrl::parse(url)
        .map_err(|why| Error::new(code::INDEX_INVALID, format!("url {why}")))?;
    let existing = if path.exists() {
        Some(read_index(path)?)
    } else {
        None
    };
    let bytes = fetcher.fetch_bytes(&url, MAX_MANIFEST_BYTES)?;
    let sig = fetcher.fetch_bytes(&url.signature(), MAX_SIGNATURE_BYTES)?;
    let m = manifest::parse(&bytes)?;
    let embedded = PublicKey::parse(&m.publisher.minisign_key)
        .map_err(|e| Error::field("publisher.minisign_key", e.message))?;
    let old = existing
        .as_ref()
        .and_then(|i| i.plugins.iter().find(|e| e.name == name));
    // The key to trust: what the entry already pins, else what was given,
    // else the manifest's own (shown for review).
    let trusted = match (old, pinned) {
        (Some(e), _) => PublicKey::parse(&e.publisher_key)?,
        (None, Some(k)) => k.clone(),
        (None, None) => embedded.clone(),
    };
    if let Some(k) = pinned
        && k != &trusted
    {
        return Err(Error::new(
            code::KEY_CHANGED,
            format!(
                "the index pins {name} to key {}, not {}",
                trusted.key_id(),
                k.key_id()
            ),
        )
        .hint("key rotation is not supported yet; remove the entry deliberately first"));
    }
    if embedded != trusted {
        return Err(Error::new(
            code::KEY_CHANGED,
            format!(
                "{name} is pinned to publisher key {}, but {url} is signed for {}",
                trusted.key_id(),
                embedded.key_id()
            ),
        )
        .hint(
            "key rotation is not supported yet; check with the publisher before changing the entry",
        ));
    }
    let m = crate::resolve::verify_signed(&trusted, &bytes, &sig)?;
    if m.name != name {
        return Err(Error::new(
            code::INDEX_MISMATCH,
            format!("the manifest at {url} is named {:?}, not {name:?}", m.name),
        ));
    }
    let entry = Entry {
        name: name.to_string(),
        url: url.as_str().to_string(),
        publisher_key: trusted.base64().to_string(),
        min_release: m.release,
    };
    let mut plugins = existing
        .as_ref()
        .map(|i| i.plugins.clone())
        .unwrap_or_default();
    let added = !plugins.iter().any(|e| e.name == name);
    plugins.retain(|e| e.name != name);
    plugins.push(entry.clone());
    let version = existing.as_ref().map(|i| i.version).unwrap_or(0) + 1;
    let expires = rfc3339(now + (days as i64) * 86400);
    let text = render_index(version, &expires, &plugins);
    let sig = key.sign(
        text.as_bytes(),
        &format!("flintvm plugin index version {version}"),
    )?;
    // The checks a client makes, before anything is written.
    key.public
        .verify(text.as_bytes(), sig.as_bytes(), "index")?;
    index::parse(text.as_bytes(), now, None)?;
    let sig_file = sig_path(path);
    write_keeping_mode(path, text.as_bytes(), 0o644)?;
    write_keeping_mode(&sig_file, sig.as_bytes(), 0o644)?;
    let back = read_limited(path, index::MAX_INDEX_BYTES, "plugin index")?;
    let back_sig = read_limited(&sig_file, MAX_SIGNATURE_BYTES, "signature")?;
    key.public.verify(&back, &back_sig, "index")?;
    index::parse(&back, now, None)?;
    Ok(IndexUpdate {
        index: path.display().to_string(),
        signature: sig_file.display().to_string(),
        version,
        expires,
        publisher_key_id: trusted.key_id(),
        entry,
        added,
        index_key: key.public.base64().to_string(),
        index_key_id: key.public.key_id(),
        source: key.source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        let kp = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .unwrap();
        Key::from_secret(kp.sk, Source::Env, "test.example").unwrap()
    }

    #[test]
    fn the_publisher_key_line_is_set_and_nothing_else_moves() {
        let k = key();
        let text = "schema = 1\n# keep me\n[publisher]\nid = \"test.example\"\n  minisign_key = \"RWold\" # old\nteam_id = \"X\"\n\n[[artifacts]]\nminisign_key = \"not this one\"\n";
        let out = set_publisher_key(text, &k.public).unwrap();
        assert!(out.contains(&format!(
            "  minisign_key = \"{}\"  # key ID {}\n",
            k.public.base64(),
            k.public.key_id()
        )));
        assert!(out.contains("minisign_key = \"not this one\""));
        assert!(out.contains("# keep me\n") && out.contains("team_id = \"X\"\n"));
        assert_eq!(out.lines().count(), text.lines().count());
        // Idempotent.
        assert_eq!(set_publisher_key(&out, &k.public).unwrap(), out);
        // Inserted when missing.
        let out = set_publisher_key("[publisher]\nid = \"a\"\n", &k.public).unwrap();
        assert!(out.starts_with("[publisher]\nminisign_key = "), "{out}");
        assert!(set_publisher_key("name = \"x\"\n", &k.public).is_err());
    }

    #[test]
    fn secrets_round_trip_and_keys_are_created_once() {
        let k = key();
        let line = encode_secret(&k.sk).unwrap();
        let again = Key::from_secret(decode_secret(&line).unwrap(), Source::Env, "a").unwrap();
        assert_eq!(again.public, k.public);
        let file = k.secret_file().unwrap();
        assert_eq!(
            Key::from_secret(decode_secret(&file).unwrap(), Source::KeyFile, "a")
                .unwrap()
                .public,
            k.public
        );
        assert!(decode_secret("RWnot-a-key").is_err());

        struct Mem(std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>);
        impl SecretStore for Mem {
            fn put(&self, a: &str, v: &[u8]) -> Result<()> {
                self.0.lock().unwrap().insert(a.into(), v.to_vec());
                Ok(())
            }
            fn get(&self, a: &str) -> Result<Option<Vec<u8>>> {
                Ok(self.0.lock().unwrap().get(a).cloned())
            }
            fn delete(&self, a: &str) -> Result<()> {
                self.0.lock().unwrap().remove(a);
                Ok(())
            }
            fn presence(&self, a: &str) -> Result<crate::keychain::Presence> {
                Ok(if self.0.lock().unwrap().contains_key(a) {
                    crate::keychain::Presence::Stored
                } else {
                    crate::keychain::Presence::Missing
                })
            }
            fn approve(&self, a: &str) -> Result<crate::keychain::Approved> {
                Ok(if self.0.lock().unwrap().contains_key(a) {
                    crate::keychain::Approved::AlreadyReadable
                } else {
                    crate::keychain::Approved::Missing
                })
            }
            fn accounts(&self) -> Result<Vec<String>> {
                Ok(self.0.lock().unwrap().keys().cloned().collect())
            }
            fn describe(&self) -> &'static str {
                "memory"
            }
        }
        // SAFETY: tests in this module don't read the variable concurrently.
        unsafe { std::env::remove_var(KEY_ENV) };
        let m = Mem(Default::default());
        assert!(load_with("p.example", None, false, Some(&m)).is_err());
        let first = load_with("p.example", None, true, Some(&m)).unwrap();
        assert_eq!(first.source, Source::Created);
        let second = load_with("p.example", None, true, Some(&m)).unwrap();
        assert_eq!(
            (second.source, &second.public),
            (Source::Keychain, &first.public)
        );
        let other = load_with(INDEX_ACCOUNT, None, true, Some(&m)).unwrap();
        assert_ne!(other.public, first.public, "one key per account");
        let none = load_with("p.example", None, true, None).unwrap_err();
        assert_eq!(none.code, code::SIGNING_KEY_UNAVAILABLE);
    }

    #[test]
    fn key_files_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let k = key();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k.key");
        std::fs::write(&p, k.secret_file().unwrap()).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = load_with("a", Some(&p), true, None).unwrap_err();
        assert!(e.hint.unwrap().contains("chmod 600"));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let got = load_with("a", Some(&p), true, None).unwrap();
        assert_eq!((got.source, &got.public), (Source::KeyFile, &k.public));
        // Export refuses to overwrite and writes 0600.
        let out = dir.path().join("backup.key");
        export_secret(&k, &out).unwrap();
        assert_eq!(
            std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(export_secret(&k, &out).is_err());
    }

    /// `plugin sign` checks compressed artifacts like install will: a
    /// manifest missing the compressed file's hash or size, or still at
    /// min_flintvm 0.3.7, is not signed (and nothing is written). // set-version: keep
    #[test]
    fn signing_validates_compressed_artifacts() {
        let fixture = include_str!("../../../tests/fixtures/plugins/hatchway/plugin.toml");
        let k = Key::from_secret(
            minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                .unwrap()
                .sk,
            Source::Env,
            "example.hatchway",
        )
        .unwrap();
        let h = "2".repeat(64);
        const BELOW_FLOOR: &str = "min_flintvm = \"0.3.7\""; // set-version: keep
        let floor = crate::manifest::ARTIFACT_FEATURES_SINCE;
        let ok = fixture
            .lines()
            .map(|l| {
                if l.starts_with("min_flintvm = ") {
                    format!("min_flintvm = \"{floor}\"")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(
            "sha256 = \"9b9ab04cdbc7ff9ea6cb97c94aca6202c8dd4881513eb0a5b720cca900ad18ff\"\nsize = 2048",
            &format!(
                "sha256 = \"9b9ab04cdbc7ff9ea6cb97c94aca6202c8dd4881513eb0a5b720cca900ad18ff\"\nsize = 2048\ncompression = \"zstd\"\ndownload_sha256 = \"{h}\"\ndownload_size = 512"
            ),
        );
        assert_ne!(ok, fixture, "the image block was edited");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.toml");
        for (text, want) in [
            (
                ok.replace("download_size = 512", ""),
                Some("needs download_sha256 and download_size"),
            ),
            (
                ok.replace(&format!("min_flintvm = \"{floor}\""), BELOW_FLOOR),
                Some("must be at least \"0.3.8\""), // set-version: keep
            ),
            (ok.clone(), None),
        ] {
            std::fs::write(&path, &text).unwrap();
            let _ = std::fs::remove_file(sig_path(&path));
            match (sign_manifest(&path, None, &k), want) {
                (Err(e), Some(w)) => {
                    assert!(e.message.contains(w), "{e}");
                    assert!(!sig_path(&path).exists(), "nothing signed");
                }
                (Ok(_), None) => assert!(sig_path(&path).exists()),
                (r, w) => panic!("{w:?}: {:?}", r.map(|s| s.manifest)),
            }
        }
    }

    #[test]
    fn dates_render_as_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_797_336_000), "2026-12-15T12:00:00Z");
        let t: toml::value::Datetime = rfc3339(1_800_000_123).parse().unwrap();
        assert_eq!(index::datetime_to_unix(&t), Some(1_800_000_123));
    }
}
