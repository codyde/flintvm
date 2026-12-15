//! Minisign keys and detached signatures. Only Ed25519 keys with pre-hashed
//! signatures (the minisign default since 0.8) are accepted; legacy
//! non-pre-hashed signatures are refused.

use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result, code};
use crate::text;

/// Signature files are tiny; anything larger is not a minisign signature.
pub const MAX_SIGNATURE_BYTES: u64 = 16 * 1024;

const ED25519: &[u8; 2] = b"Ed";

#[derive(Clone)]
pub struct PublicKey {
    base64: String,
    key_id: [u8; 8],
    fingerprint: String,
    key: minisign_verify::PublicKey,
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicKey({} {})", self.key_id(), self.base64)
    }
}

impl PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.base64 == other.base64
    }
}

/// What a plan says about a key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyInfo {
    /// The minisign public key, base64 (`RW…`).
    pub key: String,
    /// The minisign key ID as `minisign` prints it.
    pub key_id: String,
    /// `SHA256:` + hex of the decoded public key.
    pub fingerprint: String,
}

impl PublicKey {
    /// Accept either the base64 key (`RW…`) or the contents of a minisign
    /// `.pub` file (an `untrusted comment:` line, then the key).
    pub fn parse(input: &str) -> Result<Self> {
        let line = input
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
            .unwrap_or("");
        let invalid = |why: &str| {
            Error::new(code::KEY_INVALID, format!("publisher key {why}")).hint(
                "pass the minisign public key (RW…, 56 characters) or the path to a minisign .pub file",
            )
        };
        let raw = base64::engine::general_purpose::STANDARD
            .decode(line)
            .map_err(|_| invalid("is not valid base64"))?;
        if raw.len() >= 2 && &raw[..2] != ED25519 {
            return Err(Error::new(
                code::KEY_UNSUPPORTED,
                format!(
                    "publisher key uses minisign algorithm {:?}; flintvm plugins use Ed25519 keys",
                    text::escape(&String::from_utf8_lossy(&raw[..2]))
                ),
            )
            .hint("generate an Ed25519 key: scripts/plugin-sign.sh keygen NAME"));
        }
        if raw.len() != 42 {
            return Err(invalid(&format!(
                "decodes to {} bytes; a minisign Ed25519 key is 42",
                raw.len()
            )));
        }
        let key = minisign_verify::PublicKey::from_base64(line)
            .map_err(|e| invalid(&format!("is not a minisign key ({e})")))?;
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&raw[2..10]);
        Ok(Self {
            base64: line.to_string(),
            key_id,
            fingerprint: format!("SHA256:{}", hex::encode(Sha256::digest(&raw))),
            key,
        })
    }

    /// Read `--publisher-key`: a key, or a path to a `.pub` file.
    pub fn from_arg(arg: &str) -> Result<Self> {
        let path = std::path::Path::new(arg);
        if !arg.starts_with("RW") && path.is_file() {
            let meta = std::fs::metadata(path)
                .map_err(|e| Error::new(code::KEY_INVALID, format!("cannot read {arg}: {e}")))?;
            if meta.len() > 4096 {
                return Err(Error::new(
                    code::KEY_INVALID,
                    format!("{arg} is too large to be a minisign public key"),
                ));
            }
            let text = std::fs::read_to_string(path)
                .map_err(|e| Error::new(code::KEY_INVALID, format!("cannot read {arg}: {e}")))?;
            return Self::parse(&text);
        }
        Self::parse(arg)
    }

    pub fn base64(&self) -> &str {
        &self.base64
    }

    /// The key ID as `minisign -V` prints it (uppercase hex, little-endian).
    pub fn key_id(&self) -> String {
        format!("{:016X}", u64::from_le_bytes(self.key_id))
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn info(&self) -> KeyInfo {
        KeyInfo {
            key: self.base64.clone(),
            key_id: self.key_id(),
            fingerprint: self.fingerprint.clone(),
        }
    }

    /// Verify a detached minisign signature over exactly `data`. `what` names
    /// the signed file in errors ("manifest", "index").
    pub fn verify(&self, data: &[u8], signature: &[u8], what: &str) -> Result<()> {
        let sig_text = std::str::from_utf8(signature).map_err(|_| {
            Error::new(
                code::SIGNATURE_INVALID,
                format!("the {what} signature is not a minisign signature (not UTF-8 text)"),
            )
        })?;
        let sig = minisign_verify::Signature::decode(sig_text).map_err(|e| {
            Error::new(
                code::SIGNATURE_INVALID,
                format!("the {what} signature is not a minisign signature ({e})"),
            )
        })?;
        if let Some(signer) = signature_key_id(sig_text)
            && signer != self.key_id
        {
            return Err(Error::new(
                code::SIGNATURE_WRONG_KEY,
                format!(
                    "the {what} is signed by key ID {:016X}, not the trusted key {}",
                    u64::from_le_bytes(signer),
                    self.key_id()
                ),
            )
            .hint("check that you have the publisher's current key from a source you trust"));
        }
        self.key.verify(data, &sig, false).map_err(|e| match e {
            minisign_verify::Error::UnexpectedKeyId => Error::new(
                code::SIGNATURE_WRONG_KEY,
                format!("the {what} is signed by a different key than {}", self.key_id()),
            ),
            minisign_verify::Error::UnsupportedLegacyMode
            | minisign_verify::Error::UnexpectedAlgorithm => Error::new(
                code::SIGNATURE_INVALID,
                format!("the {what} uses a legacy (not pre-hashed) minisign signature"),
            )
            .hint("re-sign with a current minisign (pre-hashed signatures are the default)"),
            _ => Error::new(
                code::SIGNATURE_INVALID,
                format!(
                    "the {what} signature does not match its contents; it was modified after signing or signed by someone else"
                ),
            )
            .hint("do not install it; tell the publisher if this persists"),
        })
    }
}

/// The key ID a signature claims (bytes 2..10 of the decoded signature line).
fn signature_key_id(sig_text: &str) -> Option<[u8; 8]> {
    let line = sig_text.lines().nth(1)?.trim();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(line)
        .ok()?;
    let mut id = [0u8; 8];
    id.copy_from_slice(raw.get(2..10)?);
    Some(id)
}

/// `sha256:<hex>` of some bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}
