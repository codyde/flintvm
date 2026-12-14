use crate::error::{Error, Result};

/// A parsed OCI image reference.
///
/// Accepted forms (Docker-compatible):
///
/// * `alpine`                          -> docker.io/library/alpine:latest
/// * `alpine:3.21`                     -> docker.io/library/alpine:3.21
/// * `python:3.12-slim`                -> docker.io/library/python:3.12-slim
/// * `myorg/app:1.2`                   -> docker.io/myorg/app:1.2
/// * `ghcr.io/owner/app:tag`
/// * `registry.example.com:5000/a/b@sha256:<64 hex>`
///
/// Docker Hub is special: the API host is `registry-1.docker.io` while the
/// canonical name keeps the familiar `docker.io/...` prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    /// Canonical registry host, e.g. `docker.io` or `ghcr.io`.
    pub registry: String,
    /// Repository path, e.g. `library/alpine`.
    pub repository: String,
    /// Tag, if the reference carried one (defaults to `latest` when no digest).
    pub tag: Option<String>,
    /// Digest, if the reference was pinned.
    pub digest: Option<String>,
    /// The reference exactly as the user typed it.
    pub original: String,
}

impl Reference {
    pub fn parse(input: &str) -> Result<Self> {
        let original = input.trim().to_string();
        if original.is_empty() {
            return Err(Error::Reference {
                input: input.to_string(),
                reason: "empty reference".into(),
            });
        }
        if original.chars().any(|c| c.is_whitespace()) {
            return Err(Error::Reference {
                input: input.to_string(),
                reason: "contains whitespace".into(),
            });
        }

        let (name_part, digest) = match original.split_once('@') {
            Some((name, digest)) => {
                validate_digest(digest).map_err(|reason| Error::Reference {
                    input: input.to_string(),
                    reason,
                })?;
                (name.to_string(), Some(digest.to_string()))
            }
            None => (original.clone(), None),
        };

        // A colon after the last slash is a tag separator; before it (or with
        // no slash) it may be a registry port.
        let (name, tag) = split_tag(&name_part);
        if name.is_empty() {
            return Err(Error::Reference {
                input: input.to_string(),
                reason: "missing repository name".into(),
            });
        }

        let (registry, repository) = split_registry(&name);
        if repository.is_empty() {
            return Err(Error::Reference {
                input: input.to_string(),
                reason: "missing repository name".into(),
            });
        }
        if repository.contains("//") || repository.starts_with('/') || repository.ends_with('/') {
            return Err(Error::Reference {
                input: input.to_string(),
                reason: "malformed repository path".into(),
            });
        }
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };

        Ok(Reference {
            registry,
            repository,
            tag,
            digest,
            original,
        })
    }

    /// Host used for API requests. Docker Hub's registry API lives on a
    /// different host than the canonical name.
    pub fn api_host(&self) -> &str {
        match self.registry.as_str() {
            "docker.io" | "index.docker.io" => "registry-1.docker.io",
            other => other,
        }
    }

    /// `https://...` unless the registry is local (plain HTTP).
    pub fn base_url(&self) -> String {
        let host = self.api_host();
        let hostname = host.split(':').next().unwrap_or(host);
        let local = hostname == "localhost"
            || hostname == "127.0.0.1"
            || hostname == "::1"
            || hostname.ends_with(".local");
        let scheme = if local { "http" } else { "https" };
        format!("{scheme}://{host}")
    }

    /// What goes after `/v2/<repo>/manifests/`.
    pub fn manifest_ref(&self) -> &str {
        if let Some(d) = self.digest.as_deref() {
            d
        } else {
            self.tag.as_deref().unwrap_or("latest")
        }
    }

    /// Canonical `registry/repository[:tag|@digest]`.
    pub fn canonical(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(d), _) => format!("{}/{}@{}", self.registry, self.repository, d),
            (None, Some(t)) => format!("{}/{}:{}", self.registry, self.repository, t),
            (None, None) => format!("{}/{}:latest", self.registry, self.repository),
        }
    }

    /// Directory-safe key used inside the image store.
    pub fn cache_key(&self) -> String {
        let mut key = format!("{}/{}", self.registry, self.repository);
        if let Some(d) = self.digest.as_deref() {
            let short = d
                .strip_prefix("sha256:")
                .map(|h| &h[..h.len().min(12)])
                .unwrap_or(d);
            key.push_str(&format!("_sha256-{short}"));
        } else {
            key.push(':');
            key.push_str(self.tag.as_deref().unwrap_or("latest"));
        }
        key.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
}

fn validate_digest(digest: &str) -> std::result::Result<(), String> {
    let Some(hexpart) = digest.strip_prefix("sha256:") else {
        return Err(format!(
            "unsupported digest algorithm {digest:?} (only sha256 is supported)"
        ));
    };
    if hexpart.len() != 64 || !hexpart.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("malformed sha256 digest {digest:?}"));
    }
    Ok(())
}

fn split_tag(name: &str) -> (String, Option<String>) {
    if let Some(idx) = name.rfind('/') {
        match name[idx + 1..].rfind(':') {
            Some(colon) => (
                name[..idx + 1 + colon].to_string(),
                Some(name[idx + 1 + colon + 1..].to_string()),
            ),
            None => (name.to_string(), None),
        }
    } else {
        match name.rfind(':') {
            Some(colon) => (
                name[..colon].to_string(),
                Some(name[colon + 1..].to_string()),
            ),
            None => (name.to_string(), None),
        }
    }
}

fn split_registry(name: &str) -> (String, String) {
    match name.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            (first.to_ascii_lowercase(), rest.to_string())
        }
        _ => ("docker.io".to_string(), name.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_hub_shorthand() {
        let r = Reference::parse("alpine").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag, None);
        assert_eq!(r.manifest_ref(), "latest");
        assert_eq!(r.canonical(), "docker.io/library/alpine:latest");
        assert_eq!(r.api_host(), "registry-1.docker.io");
    }

    #[test]
    fn parses_tagged_repository() {
        let r = Reference::parse("python:3.12-slim").unwrap();
        assert_eq!(r.repository, "library/python");
        assert_eq!(r.tag.as_deref(), Some("3.12-slim"));
        assert_eq!(r.manifest_ref(), "3.12-slim");
        assert_eq!(r.cache_key(), "docker.io_library_python_3.12-slim");
    }

    #[test]
    fn parses_org_repo() {
        let r = Reference::parse("myorg/app:1.2").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "myorg/app");
    }

    #[test]
    fn parses_registry_with_port() {
        let r = Reference::parse("127.0.0.1:5000/foo/bar:v1").unwrap();
        assert_eq!(r.registry, "127.0.0.1:5000");
        assert_eq!(r.repository, "foo/bar");
        assert_eq!(r.tag.as_deref(), Some("v1"));
        assert_eq!(r.base_url(), "http://127.0.0.1:5000");
    }

    #[test]
    fn parses_digest_reference() {
        let d = format!("sha256:{}", "a".repeat(64));
        let r = Reference::parse(&format!("ghcr.io/owner/app@{d}")).unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "owner/app");
        assert_eq!(r.digest.as_deref(), Some(d.as_str()));
        assert_eq!(r.manifest_ref(), d);
        assert!(
            r.cache_key()
                .starts_with("ghcr.io_owner_app_sha256-aaaaaaaaaaaa")
        );
    }

    #[test]
    fn rejects_bad_digest() {
        assert!(Reference::parse("alpine@sha256:xyz").is_err());
        assert!(Reference::parse("alpine@md5:abc").is_err());
    }

    #[test]
    fn rejects_empty() {
        assert!(Reference::parse("").is_err());
        assert!(Reference::parse("  ").is_err());
    }
}
