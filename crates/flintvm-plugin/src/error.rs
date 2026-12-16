//! One error type for every resolution step: a stable `code`, a message that
//! names the offending field or value, and a hint saying what to do next.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Error {
    pub code: &'static str,
    #[serde(rename = "error")]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// A manifest field failed validation. `field` is a TOML path such as
    /// `services[1].args[2]`.
    pub fn field(field: &str, message: impl std::fmt::Display) -> Self {
        Self::new(code::MANIFEST_INVALID, format!("{field}: {message}"))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

/// Stable error codes. Scripts may match on these; never reuse or rename one.
pub mod code {
    pub const MANIFEST_INVALID: &str = "manifest_invalid";
    pub const MANIFEST_TOO_LARGE: &str = "manifest_too_large";
    pub const SCHEMA_UNSUPPORTED: &str = "schema_unsupported";
    pub const PLUGIN_API_UNSUPPORTED: &str = "plugin_api_unsupported";
    pub const FLINTVM_TOO_OLD: &str = "flintvm_too_old";
    pub const PLATFORM_UNSUPPORTED: &str = "platform_unsupported";
    pub const PATH_UNSAFE: &str = "path_unsafe";
    pub const SOCKET_PATH_TOO_LONG: &str = "socket_path_too_long";
    pub const SETTING_INVALID: &str = "setting_invalid";

    pub const KEY_REQUIRED: &str = "publisher_key_required";
    pub const KEY_INVALID: &str = "key_invalid";
    pub const KEY_UNSUPPORTED: &str = "key_unsupported";
    pub const KEY_MISMATCH: &str = "key_mismatch";
    pub const KEY_CHANGED: &str = "key_changed";
    pub const SIGNATURE_MISSING: &str = "signature_missing";
    pub const SIGNATURE_INVALID: &str = "signature_invalid";
    pub const SIGNATURE_WRONG_KEY: &str = "signature_wrong_key";

    pub const URL_INVALID: &str = "url_invalid";
    pub const FETCH_FAILED: &str = "fetch_failed";
    pub const FETCH_TOO_LARGE: &str = "fetch_too_large";
    pub const REDIRECT_REFUSED: &str = "redirect_refused";

    pub const ARTIFACT_HASH_MISMATCH: &str = "artifact_hash_mismatch";
    pub const ARTIFACT_SIZE_MISMATCH: &str = "artifact_size_mismatch";
    pub const ARTIFACT_ARCH_MISMATCH: &str = "artifact_arch_mismatch";
    pub const STAGING_FAILED: &str = "staging_failed";

    pub const DOWNGRADE_REFUSED: &str = "downgrade_refused";
    pub const RELEASE_REPLAYED: &str = "release_replayed";

    pub const INDEX_UNAVAILABLE: &str = "index_unavailable";
    pub const INDEX_INVALID: &str = "index_invalid";
    pub const INDEX_EXPIRED: &str = "index_expired";
    pub const INDEX_ROLLBACK: &str = "index_rollback";
    pub const INDEX_MISMATCH: &str = "index_mismatch";
    pub const PLUGIN_NOT_FOUND: &str = "plugin_not_found";

    pub const STATE_INVALID: &str = "state_invalid";

    // Milestone 2: local lifecycle.
    pub const PLUGIN_BUSY: &str = "plugin_busy";
    pub const NOT_INSTALLED: &str = "not_installed";
    pub const CONSENT_REQUIRED: &str = "consent_required";
    pub const CONSENT_DECLINED: &str = "consent_declined";
    pub const DIGEST_MISMATCH: &str = "digest_mismatch";
    pub const USE_UPGRADE: &str = "use_upgrade";
    pub const AUTH_FAILED: &str = "auth_failed";
    pub const AUTH_PROTOCOL: &str = "auth_protocol";
    pub const NEEDS_AUTH: &str = "needs_auth";
    pub const KEYCHAIN_UNAVAILABLE: &str = "keychain_unavailable";
    pub const KEYCHAIN_FAILED: &str = "keychain_failed";
    pub const KEYCHAIN_NEEDS_APPROVAL: &str = "keychain_needs_approval";
    pub const LAUNCHD_FAILED: &str = "launchd_failed";
    pub const SERVICE_UNREADY: &str = "service_unready";
    pub const UPGRADE_FAILED: &str = "upgrade_failed";
    pub const SET_FAILED: &str = "set_failed";
    pub const ARTIFACT_CHANGED: &str = "artifact_changed";
    pub const SERVICE_UNKNOWN: &str = "service_unknown";

    // Milestone 3: the scoped daemon.
    pub const DAEMON_UNAVAILABLE: &str = "daemon_unavailable";
    pub const DAEMON_FAILED: &str = "daemon_failed";

    // Milestone 5: publishing.
    pub const SIGNING_KEY_UNAVAILABLE: &str = "signing_key_unavailable";
    pub const SIGNING_KEY_INVALID: &str = "signing_key_invalid";
    pub const SIGN_FAILED: &str = "sign_failed";
}
