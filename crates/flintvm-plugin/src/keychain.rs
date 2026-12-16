//! The credential broker's store. On macOS: generic-password items in the
//! user's login Keychain (not synchronized), service `org.flintvm.plugin`,
//! account `<plugin>/<installation>/<credential>`. Values never touch the
//! plugin directory, argv, env or logs.
//!
//! With the `test-hooks` feature, `FLINTVM_PLUGIN_TEST_KEYCHAIN=<dir>`
//! substitutes a directory-backed store so Linux CI can exercise the broker.
//! That store writes values to disk and must never ship. Tests also set
//! `FLINTVM_PLUGIN_TEST_NO_KEYCHAIN=1`, so nothing a test runs can reach the
//! real login Keychain (and its owner's signing keys) on a Mac: without a
//! test store it behaves as if there were no Keychain, as on Linux.

use crate::error::{Error, Result, code};

pub const SERVICE: &str = "org.flintvm.plugin";
/// Publisher and index signing keys (`flintvm plugin sign`, `index add`):
/// account = publisher ID, or `index`.
pub const SIGNING_SERVICE: &str = "org.flintvm.plugin-signing";

pub trait SecretStore: Send + Sync {
    fn put(&self, account: &str, value: &[u8]) -> Result<()>;
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>>;
    fn delete(&self, account: &str) -> Result<()>;
    /// Short description for status output.
    fn describe(&self) -> &'static str;
}

/// The Keychain account for one credential of one installation.
pub fn account(plugin: &str, installation: &str, credential: &str) -> String {
    format!("{plugin}/{installation}/{credential}")
}

/// Tests forbid the real Keychain (`FLINTVM_PLUGIN_TEST_NO_KEYCHAIN=1`).
fn real_keychain_forbidden() -> bool {
    #[cfg(feature = "test-hooks")]
    return std::env::var("FLINTVM_PLUGIN_TEST_NO_KEYCHAIN").is_ok_and(|v| v == "1");
    #[cfg(not(feature = "test-hooks"))]
    false
}

/// The store for this machine.
pub fn default_store() -> Result<Box<dyn SecretStore>> {
    #[cfg(feature = "test-hooks")]
    if let Some(dir) = std::env::var_os("FLINTVM_PLUGIN_TEST_KEYCHAIN").filter(|d| !d.is_empty()) {
        return Ok(Box::new(test_store::DirStore(dir.into())));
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
        return Some(Box::new(test_store::DirStore(
            std::path::PathBuf::from(dir).join("signing"),
        )));
    }
    if real_keychain_forbidden() {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some(Box::new(macos::LoginKeychain(SIGNING_SERVICE)));
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(target_os = "macos")]
fn platform() -> Result<Box<dyn SecretStore>> {
    Ok(Box::new(macos::LoginKeychain(SERVICE)))
}

#[cfg(not(target_os = "macos"))]
fn platform() -> Result<Box<dyn SecretStore>> {
    Ok(Box::new(Unavailable))
}

/// Non-macOS hosts (and tests that forbid the real Keychain) have no
/// broker; plugins that declare credentials fail clearly instead of falling
/// back to plaintext.
#[cfg_attr(
    all(target_os = "macos", not(feature = "test-hooks")),
    allow(dead_code)
)]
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
    use security_framework::passwords;

    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;
    /// errSecInteractionNotAllowed, errSecAuthFailed: locked or denied.
    const LOCKED: [i32; 2] = [-25308, -25293];

    /// Generic-password items under one service. Items a binary adds trust
    /// that binary; other apps are asked first.
    pub struct LoginKeychain(pub &'static str);

    fn fail(what: &str, e: security_framework::base::Error) -> Error {
        if LOCKED.contains(&e.code()) {
            return Error::new(
                code::KEYCHAIN_UNAVAILABLE,
                format!("the login Keychain is locked or access was denied ({what})"),
            )
            .hint("unlock your login Keychain (log in to the Mac's desktop), then retry");
        }
        Error::new(
            code::KEYCHAIN_FAILED,
            format!("Keychain {what} failed: {e}"),
        )
    }

    impl SecretStore for LoginKeychain {
        fn put(&self, account: &str, value: &[u8]) -> Result<()> {
            passwords::set_generic_password(self.0, account, value).map_err(|e| fail("write", e))
        }
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
            match passwords::get_generic_password(self.0, account) {
                Ok(v) => Ok(Some(v)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(fail("read", e)),
            }
        }
        fn delete(&self, account: &str) -> Result<()> {
            match passwords::delete_generic_password(self.0, account) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(fail("delete", e)),
            }
        }
        fn describe(&self) -> &'static str {
            "login Keychain"
        }
    }
}

#[cfg(feature = "test-hooks")]
mod test_store {
    use super::*;
    use std::path::PathBuf;

    pub struct DirStore(pub PathBuf);

    impl DirStore {
        fn path(&self, account: &str) -> PathBuf {
            self.0.join(hex::encode(account))
        }
    }

    impl SecretStore for DirStore {
        fn put(&self, account: &str, value: &[u8]) -> Result<()> {
            if std::env::var("FLINTVM_PLUGIN_TEST_KEYCHAIN_LOCKED").is_ok_and(|v| v == "1") {
                return Err(Error::new(
                    code::KEYCHAIN_UNAVAILABLE,
                    "test keychain is locked",
                ));
            }
            std::fs::create_dir_all(&self.0).ok();
            crate::fsx::write_atomic(&self.path(account), value, 0o600)
        }
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>> {
            Ok(std::fs::read(self.path(account)).ok())
        }
        fn delete(&self, account: &str) -> Result<()> {
            crate::fsx::remove_file(&self.path(account))
        }
        fn describe(&self) -> &'static str {
            "test store (FLINTVM_PLUGIN_TEST_KEYCHAIN)"
        }
    }
}
