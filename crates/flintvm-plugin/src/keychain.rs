//! The credential broker's store. On macOS: generic-password items in the
//! user's login Keychain (not synchronized), service `org.flintvm.plugin.v2`,
//! account `<plugin>/<installation>/<credential>`. Values never touch the
//! plugin directory, argv, env or logs.
//!
//! **No Keychain dialogs in normal use.** Every read is non-interactive
//! (`SecKeychainSetUserInteractionAllowed(false)`): an item flintvm may not
//! read fails at once with `keychain_needs_approval` instead of a dialog a
//! background service would wait on forever. Items are trusted by the
//! creating binary's designated requirement, so for a Developer-ID-signed
//! flintvm every later release reads them with no prompt. Items written by
//! older (ad-hoc signed) releases under the `.v2`-less legacy services are
//! read as a fallback; when they need approval, `flintvm plugin approve`
//! reads each once in the foreground (one dialog) and stores a new copy
//! this flintvm owns. `presence` and `accounts` never read secret data.
//!
//! With the `test-hooks` feature, `FLINTVM_PLUGIN_TEST_KEYCHAIN=<dir>`
//! substitutes a directory-backed store so Linux CI can exercise the broker.
//! That store writes values to disk and must never ship. Tests also set
//! `FLINTVM_PLUGIN_TEST_NO_KEYCHAIN=1`, so nothing a test runs can reach the
//! real login Keychain (and its owner's signing keys) on a Mac: without a
//! test store it behaves as if there were no Keychain, as on Linux.

use crate::error::{Error, Result, code};

pub const SERVICE: &str = "org.flintvm.plugin.v2";
/// Plugin credentials written by flintvm 0.3.4 and earlier.
pub const LEGACY_SERVICE: &str = "org.flintvm.plugin";
/// Publisher and index signing keys (`flintvm plugin sign`, `index add`):
/// account = publisher ID, or `index`.
pub const SIGNING_SERVICE: &str = "org.flintvm.plugin-signing.v2";
/// Signing keys written by flintvm 0.3.4 and earlier.
pub const LEGACY_SIGNING_SERVICE: &str = "org.flintvm.plugin-signing";

/// The value a deleted item is left holding when only the build that
/// created it may remove it: no secret, read as missing. (A zero-length
/// update is silently ignored by the file-based Keychain, so one byte.)
pub const TOMBSTONE: &[u8] = b"\0";

/// Whether a stored value is a real one (not empty, not a tombstone).
pub fn is_value(v: &[u8]) -> bool {
    !v.is_empty() && v != TOMBSTONE
}

/// `TOMBSTONE` itself can't be stored: it would read as missing.
#[cfg_attr(
    not(any(target_os = "macos", feature = "test-hooks")),
    allow(dead_code)
)]
fn storable(value: &[u8]) -> Result<()> {
    if is_value(value) {
        Ok(())
    } else {
        Err(Error::new(
            code::KEYCHAIN_FAILED,
            "an empty value can't be stored in the Keychain",
        ))
    }
}

/// Whether an item is there (an emptied item is not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Missing,
    Stored,
    /// Stored by an older flintvm: `flintvm plugin approve` makes it
    /// readable (one Keychain dialog).
    NeedsApproval,
}

/// What `approve` did for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approved {
    /// Nothing stored under this name.
    Missing,
    /// Already readable without a prompt.
    AlreadyReadable,
    /// Read once (possibly after a dialog) and stored as a new item this
    /// flintvm reads without prompts.
    Migrated {
        /// The older copy could not be removed (it belongs to the older
        /// flintvm); it is no longer used.
        legacy_left: bool,
    },
}

pub trait SecretStore: Send + Sync {
    fn put(&self, account: &str, value: &[u8]) -> Result<()>;
    /// Never shows a dialog: an item flintvm may not read yet is
    /// `keychain_needs_approval`.
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>>;
    fn delete(&self, account: &str) -> Result<()>;
    /// Whether `account` is stored, without reading its secret data (no
    /// prompt, ever).
    fn presence(&self, account: &str) -> Result<Presence>;
    /// Foreground only: make `account` readable by this flintvm without
    /// prompts from now on. At most one Keychain dialog.
    fn approve(&self, account: &str) -> Result<Approved>;
    /// Accounts stored (current and legacy), without reading secrets.
    fn accounts(&self) -> Result<Vec<String>>;
    /// Short description for status output.
    fn describe(&self) -> &'static str;
}

/// The Keychain account for one credential of one installation.
pub fn account(plugin: &str, installation: &str, credential: &str) -> String {
    format!("{plugin}/{installation}/{credential}")
}

/// `keychain_needs_approval` for `account`, with the command that fixes it.
pub fn needs_approval(account: &str, approve: &str) -> Error {
    Error::new(
        code::KEYCHAIN_NEEDS_APPROVAL,
        format!(
            "flintvm is not yet allowed to read {account} from the login Keychain (it was stored by an older flintvm build), or the Keychain is locked"
        ),
    )
    .hint(format!(
        "run `{approve}` in Terminal once and allow each item (one dialog per item); flintvm never shows Keychain dialogs otherwise"
    ))
}

/// The approve command for an account of `service`.
#[cfg_attr(
    not(any(target_os = "macos", feature = "test-hooks")),
    allow(dead_code)
)]
fn approve_command(service: &str, account: &str) -> String {
    if service == SIGNING_SERVICE {
        "flintvm plugin approve --signing".into()
    } else {
        let plugin = account.split('/').next().unwrap_or(account);
        format!("flintvm plugin approve {plugin}")
    }
}

/// The store for this machine.
pub fn default_store() -> Result<Box<dyn SecretStore>> {
    #[cfg(feature = "test-hooks")]
    if let Some(dir) = std::env::var_os("FLINTVM_PLUGIN_TEST_KEYCHAIN").filter(|d| !d.is_empty()) {
        return Ok(Box::new(test_store::DirStore::new(dir.into(), SERVICE)));
    }
    if real_keychain_forbidden() {
        return Ok(Box::new(Unavailable));
    }
    platform()
}

/// The signing-key store: the login Keychain on macOS, none elsewhere.
pub fn signing_store() -> Option<Box<dyn SecretStore>> {
    #[cfg(feature = "test-hooks")]
    if let Some(dir) = std::env::var_os("FLINTVM_PLUGIN_TEST_KEYCHAIN").filter(|d| !d.is_empty()) {
        return Some(Box::new(test_store::DirStore::new(
            std::path::PathBuf::from(dir).join("signing"),
            SIGNING_SERVICE,
        )));
    }
    if real_keychain_forbidden() {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some(Box::new(macos::LoginKeychain {
        service: SIGNING_SERVICE,
        legacy: LEGACY_SIGNING_SERVICE,
    }));
    #[cfg(not(target_os = "macos"))]
    None
}

/// The login-Keychain store for `service`, with `legacy` read as a fallback
/// (for tools and probes; flintvm itself uses `default_store`).
#[cfg(target_os = "macos")]
pub fn login_keychain(service: &'static str, legacy: &'static str) -> Box<dyn SecretStore> {
    Box::new(macos::LoginKeychain { service, legacy })
}

#[cfg(target_os = "macos")]
fn platform() -> Result<Box<dyn SecretStore>> {
    Ok(Box::new(macos::LoginKeychain {
        service: SERVICE,
        legacy: LEGACY_SERVICE,
    }))
}

#[cfg(not(target_os = "macos"))]
fn platform() -> Result<Box<dyn SecretStore>> {
    Ok(Box::new(Unavailable))
}

/// Tests forbid the real Keychain (`FLINTVM_PLUGIN_TEST_NO_KEYCHAIN=1`).
fn real_keychain_forbidden() -> bool {
    #[cfg(feature = "test-hooks")]
    return std::env::var("FLINTVM_PLUGIN_TEST_NO_KEYCHAIN").is_ok_and(|v| v == "1");
    #[cfg(not(feature = "test-hooks"))]
    false
}

/// Non-macOS hosts (and tests that forbid the real Keychain) have no
/// broker; plugins that declare credentials fail clearly instead of falling
/// back to plaintext.
struct Unavailable;

impl SecretStore for Unavailable {
    fn put(&self, _: &str, _: &[u8]) -> Result<()> {
        Err(unavailable())
    }
    fn get(&self, _: &str) -> Result<Option<Vec<u8>>> {
        Err(unavailable())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn presence(&self, _: &str) -> Result<Presence> {
        Ok(Presence::Missing)
    }
    fn approve(&self, _: &str) -> Result<Approved> {
        Err(unavailable())
    }
    fn accounts(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn describe(&self) -> &'static str {
        "unavailable (no login Keychain)"
    }
}

fn unavailable() -> Error {
    Error::new(
        code::KEYCHAIN_UNAVAILABLE,
        "plugin credentials need the macOS login Keychain; there is no plaintext fallback",
    )
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit, SearchResult};
    use security_framework::os::macos::keychain::SecKeychain;
    use security_framework::passwords;
    use std::sync::Mutex;

    type SfResult<T> = std::result::Result<T, security_framework::base::Error>;

    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;
    /// errSecAuthFailed (the ACL does not trust this binary) and
    /// errSecInteractionNotAllowed (a dialog or an unlock would be needed).
    const DENIED: [i32; 2] = [-25293, -25308];
    /// errSecInvalidOwnerEdit: another build created the item.
    const OWNER_EDIT: i32 = -25244;

    /// Keychain calls are serialized: user interaction is a process-wide
    /// switch, turned off for every call except `approve`'s one read.
    static LOCK: Mutex<()> = Mutex::new(());

    /// Generic-password items under `service`, with `legacy` (written by
    /// older flintvm builds) read as a fallback.
    pub struct LoginKeychain {
        pub service: &'static str,
        pub legacy: &'static str,
    }

    /// Run `f` with Keychain user interaction off: no dialog can appear.
    fn quiet<T>(f: impl FnOnce() -> SfResult<T>) -> SfResult<T> {
        let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _no_ui = SecKeychain::disable_user_interaction()?;
        f()
    }

    fn read(service: &str, account: &str) -> SfResult<Option<Vec<u8>>> {
        match passwords::get_generic_password(service, account) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The value, with an emptied item (a tombstone) as none.
    fn value(service: &str, account: &str) -> SfResult<Option<Vec<u8>>> {
        Ok(read(service, account)?.filter(|v| is_value(v)))
    }

    /// Delete an item. Only the exact build that created one may delete it
    /// (`errSecInvalidOwnerEdit`, whatever its access list says); any build
    /// flintvm trusts may change its value, so then overwrite it with
    /// `TOMBSTONE`: that reads as missing, the secret is gone, and a later
    /// write reuses it.
    fn remove(service: &str, account: &str) -> SfResult<()> {
        match passwords::delete_generic_password(service, account) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == NOT_FOUND => Ok(()),
            Err(e) if e.code() == OWNER_EDIT => {
                passwords::set_generic_password(service, account, TOMBSTONE)
            }
            Err(e) => Err(e),
        }
    }

    /// Attributes only (no `kSecReturnData`): never needs the ACL's consent.
    fn present(service: &str, account: &str) -> SfResult<bool> {
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(service)
            .account(account)
            .load_attributes(true)
            .limit(1)
            .search();
        match found {
            Ok(items) => Ok(!items.is_empty()),
            Err(e) if e.code() == NOT_FOUND => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn list(service: &str) -> SfResult<Vec<String>> {
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(service)
            .load_attributes(true)
            .limit(Limit::All)
            .search();
        match found {
            Ok(items) => Ok(items
                .iter()
                .filter_map(|r| match r {
                    SearchResult::Dict(_) => r.simplify_dict()?.get("acct").cloned(),
                    _ => None,
                })
                .collect()),
            Err(e) if e.code() == NOT_FOUND => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    impl LoginKeychain {
        fn fail(&self, what: &str, account: &str, e: security_framework::base::Error) -> Error {
            if DENIED.contains(&e.code()) {
                return needs_approval(account, &approve_command(self.service, account));
            }
            Error::new(
                code::KEYCHAIN_FAILED,
                format!("Keychain {what} failed: {e}"),
            )
        }
    }

    impl SecretStore for LoginKeychain {
        fn put(&self, account: &str, value: &[u8]) -> Result<()> {
            storable(value)?;
            // Updates (and so revives) an emptied item another build made.
            quiet(|| passwords::set_generic_password(self.service, account, value))
                .map_err(|e| self.fail("write", account, e))?;
            // An older build's copy would only confuse: remove or empty it.
            let _ = quiet(|| remove(self.legacy, account));
            Ok(())
        }
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
            if let Some(v) =
                quiet(|| value(self.service, account)).map_err(|e| self.fail("read", account, e))?
            {
                return Ok(Some(v));
            }
            match quiet(|| value(self.legacy, account))
                .map_err(|e| self.fail("read", account, e))?
            {
                Some(v) => {
                    // Readable without a prompt (this build is trusted):
                    // keep a copy this identity owns.
                    let _ = quiet(|| passwords::set_generic_password(self.service, account, &v));
                    Ok(Some(v))
                }
                None => Ok(None),
            }
        }
        fn delete(&self, account: &str) -> Result<()> {
            quiet(|| remove(self.service, account)).map_err(|e| self.fail("delete", account, e))?;
            // An older build's copy: removed, or at least emptied.
            let _ = quiet(|| remove(self.legacy, account));
            Ok(())
        }
        fn presence(&self, account: &str) -> Result<Presence> {
            // The attributes say whether an item exists; only a value read
            // (non-interactive: never a dialog) tells an emptied one apart.
            for service in [self.service, self.legacy] {
                if !quiet(|| present(service, account))
                    .map_err(|e| self.fail("lookup", account, e))?
                {
                    continue;
                }
                match quiet(|| value(service, account)) {
                    Ok(Some(_)) => return Ok(Presence::Stored),
                    Ok(None) => {}
                    Err(e) if DENIED.contains(&e.code()) => return Ok(Presence::NeedsApproval),
                    Err(e) => return Err(self.fail("lookup", account, e)),
                }
            }
            Ok(Presence::Missing)
        }
        fn approve(&self, account: &str) -> Result<Approved> {
            // A current item this build may not read (an ad-hoc build made
            // it): reading it once with "Always Allow" is the approval.
            match quiet(|| value(self.service, account)) {
                Ok(Some(_)) => return Ok(Approved::AlreadyReadable),
                Ok(None) => {}
                Err(e) if DENIED.contains(&e.code()) => {
                    return match interactive_read(self.service, account)? {
                        Some(_) => Ok(Approved::Migrated { legacy_left: false }),
                        None => Ok(Approved::Missing),
                    };
                }
                Err(e) => return Err(self.fail("read", account, e)),
            }
            let secret = match quiet(|| value(self.legacy, account)) {
                Ok(Some(v)) => v,
                Ok(None) => return Ok(Approved::Missing),
                Err(e) if DENIED.contains(&e.code()) => {
                    match interactive_read(self.legacy, account)? {
                        Some(v) => v,
                        None => return Ok(Approved::Missing),
                    }
                }
                Err(e) => return Err(self.fail("read", account, e)),
            };
            quiet(|| passwords::set_generic_password(self.service, account, &secret))
                .map_err(|e| self.fail("write", account, e))?;
            // No old secret is left readable: the older copy is removed, or
            // (it belongs to the older build) emptied.
            let legacy_left = quiet(|| remove(self.legacy, account)).is_err();
            Ok(Approved::Migrated { legacy_left })
        }
        fn accounts(&self) -> Result<Vec<String>> {
            let mut all = Vec::new();
            for service in [self.service, self.legacy] {
                all.extend(
                    quiet(|| list(service)).map_err(|e| self.fail("lookup", "accounts", e))?,
                );
            }
            all.sort();
            all.dedup();
            Ok(all)
        }
        fn describe(&self) -> &'static str {
            "login Keychain"
        }
    }

    /// The one interactive read (`approve`): the person at the Mac allows it.
    fn interactive_read(service: &str, account: &str) -> Result<Option<Vec<u8>>> {
        let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match read(service, account) {
            Ok(v) => Ok(v.filter(|v| is_value(v))),
            Err(e) => Err(Error::new(
                code::KEYCHAIN_NEEDS_APPROVAL,
                format!("reading {account} was not allowed ({e})"),
            )
            .hint("run it again and choose Always Allow (or Allow) in the dialog")),
        }
    }
}

/// A directory-backed stand-in. Files under `legacy/` play items an older
/// flintvm stored: reading them needs `approve`, like the real Keychain.
/// With `FLINTVM_PLUGIN_TEST_KEYCHAIN_FOREIGN=1` every item plays one another
/// build created: deleting it leaves a `TOMBSTONE` instead.
#[cfg(feature = "test-hooks")]
mod test_store {
    use super::*;
    use std::path::{Path, PathBuf};

    pub struct DirStore {
        dir: PathBuf,
        service: &'static str,
    }

    /// A stored value: an empty or `TOMBSTONE` file is a deleted one.
    fn value(path: &Path) -> Option<Vec<u8>> {
        std::fs::read(path).ok().filter(|v| is_value(v))
    }

    fn remove(path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        if std::env::var("FLINTVM_PLUGIN_TEST_KEYCHAIN_FOREIGN").is_ok_and(|v| v == "1") {
            return crate::fsx::write_atomic(path, TOMBSTONE, 0o600);
        }
        crate::fsx::remove_file(path)
    }

    impl DirStore {
        pub fn new(dir: PathBuf, service: &'static str) -> Self {
            Self { dir, service }
        }
        fn path(&self, account: &str) -> PathBuf {
            self.dir.join(hex::encode(account))
        }
        fn legacy(&self, account: &str) -> PathBuf {
            self.dir.join("legacy").join(hex::encode(account))
        }
        fn locked() -> Result<()> {
            if std::env::var("FLINTVM_PLUGIN_TEST_KEYCHAIN_LOCKED").is_ok_and(|v| v == "1") {
                return Err(Error::new(
                    code::KEYCHAIN_UNAVAILABLE,
                    "test keychain is locked",
                ));
            }
            Ok(())
        }
    }

    impl SecretStore for DirStore {
        fn put(&self, account: &str, value: &[u8]) -> Result<()> {
            Self::locked()?;
            storable(value)?;
            std::fs::create_dir_all(&self.dir).ok();
            crate::fsx::write_atomic(&self.path(account), value, 0o600)?;
            remove(&self.legacy(account))
        }
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
            if let Some(v) = value(&self.path(account)) {
                return Ok(Some(v));
            }
            if value(&self.legacy(account)).is_some() {
                return Err(needs_approval(
                    account,
                    &approve_command(self.service, account),
                ));
            }
            Ok(None)
        }
        fn delete(&self, account: &str) -> Result<()> {
            remove(&self.path(account))?;
            remove(&self.legacy(account))
        }
        fn presence(&self, account: &str) -> Result<Presence> {
            Ok(if value(&self.path(account)).is_some() {
                Presence::Stored
            } else if value(&self.legacy(account)).is_some() {
                Presence::NeedsApproval
            } else {
                Presence::Missing
            })
        }
        fn approve(&self, account: &str) -> Result<Approved> {
            if value(&self.path(account)).is_some() {
                return Ok(Approved::AlreadyReadable);
            }
            let Some(v) = value(&self.legacy(account)) else {
                return Ok(Approved::Missing);
            };
            if std::env::var("FLINTVM_PLUGIN_TEST_KEYCHAIN_DENY").is_ok_and(|v| v == "1") {
                return Err(Error::new(
                    code::KEYCHAIN_NEEDS_APPROVAL,
                    format!("reading {account} was not allowed (test)"),
                ));
            }
            // As in the Keychain: the older copy belongs to the older build,
            // so it is emptied, not removed.
            std::fs::create_dir_all(&self.dir).ok();
            crate::fsx::write_atomic(&self.path(account), &v, 0o600)?;
            crate::fsx::write_atomic(&self.legacy(account), TOMBSTONE, 0o600)?;
            Ok(Approved::Migrated { legacy_left: false })
        }
        fn accounts(&self) -> Result<Vec<String>> {
            let mut all = Vec::new();
            for dir in [self.dir.clone(), self.dir.join("legacy")] {
                for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                    if let Some(a) = hex::decode(e.file_name().to_string_lossy().as_bytes())
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                    {
                        all.push(a);
                    }
                }
            }
            all.sort();
            all.dedup();
            Ok(all)
        }
        fn describe(&self) -> &'static str {
            "test store (FLINTVM_PLUGIN_TEST_KEYCHAIN)"
        }
    }
}

#[cfg(all(test, feature = "test-hooks"))]
mod tests {
    use super::test_store::DirStore;
    use super::*;

    #[test]
    fn deleting_another_builds_item_leaves_an_empty_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let kc = DirStore::new(dir.path().to_path_buf(), SERVICE);
        kc.put("p/i/token", b"secret").unwrap();
        assert_eq!(kc.presence("p/i/token").unwrap(), Presence::Stored);
        // SAFETY: only this test reads the variable.
        unsafe { std::env::set_var("FLINTVM_PLUGIN_TEST_KEYCHAIN_FOREIGN", "1") };
        kc.delete("p/i/token").unwrap();
        unsafe { std::env::remove_var("FLINTVM_PLUGIN_TEST_KEYCHAIN_FOREIGN") };
        let file = dir.path().join(hex::encode("p/i/token"));
        assert_eq!(
            std::fs::read(&file).unwrap(),
            TOMBSTONE,
            "emptied, not removed"
        );
        assert_eq!(
            kc.get("p/i/token").unwrap(),
            None,
            "an empty value is missing"
        );
        assert_eq!(kc.presence("p/i/token").unwrap(), Presence::Missing);
        assert_eq!(kc.approve("p/i/token").unwrap(), Approved::Missing);
        // A later write reuses the item.
        kc.put("p/i/token", b"again").unwrap();
        assert_eq!(kc.get("p/i/token").unwrap().as_deref(), Some(&b"again"[..]));
        // A real delete (same build) removes it.
        kc.delete("p/i/token").unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn approve_migrates_and_empties_the_older_copy() {
        let dir = tempfile::tempdir().unwrap();
        let kc = DirStore::new(dir.path().to_path_buf(), SERVICE);
        let legacy = dir.path().join("legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(hex::encode("p/i/id")), b"old-secret").unwrap();
        assert_eq!(kc.presence("p/i/id").unwrap(), Presence::NeedsApproval);
        let e = kc.get("p/i/id").unwrap_err();
        assert_eq!(e.code, code::KEYCHAIN_NEEDS_APPROVAL);
        assert!(e.hint.unwrap().contains("flintvm plugin approve p"));
        assert_eq!(
            kc.approve("p/i/id").unwrap(),
            Approved::Migrated { legacy_left: false }
        );
        assert_eq!(
            std::fs::read(legacy.join(hex::encode("p/i/id"))).unwrap(),
            TOMBSTONE
        );
        assert!(
            kc.put("p/i/x", TOMBSTONE).is_err(),
            "never stored as a value"
        );
        assert!(kc.put("p/i/x", b"").is_err());
        assert_eq!(
            kc.get("p/i/id").unwrap().as_deref(),
            Some(&b"old-secret"[..])
        );
        assert_eq!(kc.presence("p/i/id").unwrap(), Presence::Stored);
        assert_eq!(kc.approve("p/i/id").unwrap(), Approved::AlreadyReadable);
    }
}
