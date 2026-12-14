use std::path::PathBuf;

/// Errors returned by flint-image.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid image reference {input:?}: {reason}")]
    Reference { input: String, reason: String },

    #[error("registry error: {0}")]
    Registry(String),

    #[error("http {status} for {url}")]
    Http { status: u16, url: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("digest mismatch for {what}: expected {expected}, got {actual}")]
    Digest {
        what: String,
        expected: String,
        actual: String,
    },

    #[error("no linux/arm64 (v8) image in {0}")]
    NoArm64(String),

    #[error("image {reference} has no linux/arm64 variant; available: {available}")]
    NoArm64Variant {
        reference: String,
        available: String,
    },

    #[error("image not found: {0}")]
    NotFound(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("{tool} failed ({}): {stderr}", tool.display())]
    Tool { tool: PathBuf, stderr: String },

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn other(msg: impl Into<String>) -> Self {
        Error::Other(msg.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_arm64_error_is_actionable() {
        let e = Error::NoArm64Variant {
            reference: "docker.io/library/amd64alpine:3.21".into(),
            available: "amd64, arm/v7".into(),
        };
        assert_eq!(
            e.to_string(),
            "image docker.io/library/amd64alpine:3.21 has no linux/arm64 variant; available: amd64, arm/v7"
        );
    }
}
