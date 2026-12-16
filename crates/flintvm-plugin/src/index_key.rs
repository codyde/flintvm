//! The built-in plugin index: where `flintvm plugin install NAME` looks a
//! name up, and the key that must have signed it. `FLINTVM_PLUGIN_INDEX` and
//! `FLINTVM_PLUGIN_INDEX_KEY` override them (tests and private indexes).

use crate::error::{Error, Result, code};
use crate::trust::PublicKey;

/// The flintvm index, with its detached signature at `<url>.minisig`.
pub const DEFAULT_INDEX_URL: &str = "https://flint.hatchway.run/plugins/index.toml";

/// How the plan names the built-in index.
pub const DEFAULT_INDEX_LABEL: &str = "the flintvm index (flint.hatchway.run)";

/// The index owner's minisign Ed25519 public key: the base64 `RW…` line of
/// the index's `.pub` file (`flintvm plugin index key` prints it).
///
/// The key lives in the owner's Keychain on their Mac (`flintvm plugin
/// index add` signs with it). A build with the placeholder instead fails
/// short-name resolution clearly, and release builds refuse it (test below).
pub const DEFAULT_INDEX_PUBKEY: &str = "RWRpIwIhpH0AHEgqC9x3AeuM5frvGk1JXJ0n9zTFlUzWxpy8l4Y/W0/T"; // key ID 1C007DA421022369

const PLACEHOLDER: &str = "REPLACE-WITH-THE-FLINTVM-INDEX-PUBLIC-KEY";

/// The compiled-in index key.
pub fn default_key() -> Result<PublicKey> {
    key_from(DEFAULT_INDEX_PUBKEY)
}

fn key_from(text: &str) -> Result<PublicKey> {
    if text == PLACEHOLDER {
        return Err(Error::new(
            code::INDEX_UNAVAILABLE,
            "no default index key configured in this build",
        )
        .hint(
            "install by URL with --publisher-key, or point at an index with \
             FLINTVM_PLUGIN_INDEX_KEY (and FLINTVM_PLUGIN_INDEX)",
        ));
    }
    PublicKey::parse(text).map_err(|e| {
        Error::new(
            code::INDEX_UNAVAILABLE,
            format!("this build's default index key is invalid: {}", e.message),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_placeholder_fails_clearly() {
        let e = key_from(PLACEHOLDER).unwrap_err();
        assert_eq!(e.code, code::INDEX_UNAVAILABLE);
        assert_eq!(e.message, "no default index key configured in this build");
        let e = key_from("RWnot-a-key").unwrap_err();
        assert!(e.message.contains("default index key is invalid"), "{e}");
    }

    /// Run by `scripts/release.sh` (`cargo test --release`): fails while the
    /// placeholder is in, so a release can't ship without the real key.
    #[test]
    #[cfg_attr(
        debug_assertions,
        ignore = "release builds: cargo test --release -p flintvm-plugin --lib index_key"
    )]
    fn this_build_has_a_real_index_key() {
        let key = default_key().expect("DEFAULT_INDEX_PUBKEY must be the real index key");
        assert!(DEFAULT_INDEX_URL.starts_with("https://flint.hatchway.run/"));
        assert!(!key.key_id().is_empty());
    }
}
