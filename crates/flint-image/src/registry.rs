use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::manifest::{Descriptor, MANIFEST_ACCEPT};
use crate::reference::Reference;

const CHUNK: usize = 128 * 1024;
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;

/// Blocking HTTP client for the OCI distribution spec.
///
/// Token auth follows the standard `WWW-Authenticate: Bearer ...` challenge,
/// which covers Docker Hub (anonymous), GHCR and most other registries. Tokens
/// are cached per repository and refreshed on a 401.
pub struct RegistryClient {
    agent: ureq::Agent,
    tokens: Mutex<HashMap<String, String>>,
}

impl RegistryClient {
    pub fn new() -> Result<Self> {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_resolve(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .timeout_recv_body(Some(Duration::from_secs(120)))
            .user_agent(concat!("flint-image/", env!("CARGO_PKG_VERSION")))
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(config),
            tokens: Mutex::new(HashMap::new()),
        })
    }

    fn http_error(&self, url: &str, err: ureq::Error) -> Error {
        Error::Registry(format!("{url}: {err}"))
    }

    fn token_key(reference: &Reference) -> String {
        format!("{}|{}", reference.api_host(), reference.repository)
    }

    fn cached_token(&self, reference: &Reference) -> Option<String> {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&Self::token_key(reference))
            .cloned()
    }

    /// GET with bearer auth, obtaining a token from a 401 challenge when
    /// needed. `range_from` is used for resumable blob downloads.
    fn get_authed(
        &self,
        reference: &Reference,
        url: &str,
        accept: Option<&str>,
        range_from: Option<u64>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let mut tried_fresh_token = false;
        loop {
            let mut req = self.agent.get(url);
            if let Some(accept) = accept {
                req = req.header("Accept", accept);
            }
            if let Some(offset) = range_from {
                req = req.header("Range", format!("bytes={offset}-"));
            }
            if let Some(token) = self.cached_token(reference) {
                req = req.header("Authorization", format!("Bearer {token}"));
            }
            let resp = req.call().map_err(|e| self.http_error(url, e))?;
            let status = resp.status().as_u16();
            if status != 401 {
                return Ok(resp);
            }
            if tried_fresh_token {
                // A token we just obtained was rejected: surface the registry's
                // own message rather than looping.
                return Err(Error::Http {
                    status,
                    url: url.to_string(),
                });
            }
            tried_fresh_token = true;
            let challenge = resp
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            self.authorize(reference, &challenge)?;
        }
    }

    /// Anonymous token exchange from a Bearer challenge.
    fn authorize(&self, reference: &Reference, challenge: &str) -> Result<()> {
        let params = parse_bearer_challenge(challenge).ok_or_else(|| {
            Error::Registry(format!(
                "registry requires authentication but sent no usable Bearer challenge: {challenge:?}"
            ))
        })?;
        let realm = params
            .get("realm")
            .ok_or_else(|| Error::Registry("Bearer challenge has no realm".into()))?;
        let service = params.get("service").cloned();
        let scope = params
            .get("scope")
            .cloned()
            .unwrap_or_else(|| format!("repository:{}:pull", reference.repository));

        let mut url = format!("{}?", realm.trim_end_matches('?'));
        if let Some(service) = &service {
            url.push_str(&format!("service={}&", urlencode(service)));
        }
        url.push_str(&format!("scope={}", urlencode(&scope)));

        let resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| Error::Registry(format!("token request {realm} failed: {e}")))?;
        let status = resp.status().as_u16();
        let mut resp = resp;
        let body = resp
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_to_vec()
            .map_err(|e| Error::Registry(format!("reading token response: {e}")))?;
        if status != 200 {
            let text = String::from_utf8_lossy(&body);
            return Err(Error::Registry(format!(
                "token endpoint returned {status}: {}",
                text.trim().chars().take(300).collect::<String>()
            )));
        }
        let token: TokenResponse = serde_json::from_slice(&body)
            .map_err(|e| Error::Registry(format!("malformed token response: {e}")))?;
        let token = token.token.or(token.access_token).ok_or_else(|| {
            Error::Registry("token response had neither token nor access_token".into())
        })?;
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(Self::token_key(reference), token);
        Ok(())
    }

    /// Fetch a manifest (or index) by tag or digest.
    /// Returns `(bytes, media_type, digest)`.
    pub fn fetch_manifest(
        &self,
        reference: &Reference,
        tag_or_digest: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        let url = format!(
            "{}/v2/{}/manifests/{}",
            reference.base_url(),
            reference.repository,
            tag_or_digest
        );
        let mut last_status = 0u16;
        for attempt in 0..4 {
            let mut resp = self.get_authed(reference, &url, Some(MANIFEST_ACCEPT), None)?;
            let status = resp.status().as_u16();
            last_status = status;
            if status == 200 {
                let media_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                    .unwrap_or_default();
                let header_digest = resp
                    .headers()
                    .get("docker-content-digest")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_MANIFEST_BYTES)
                    .read_to_vec()
                    .map_err(|e| Error::Registry(format!("reading manifest: {e}")))?;
                let digest = sha256_prefixed(&body);
                if let Some(expected) = header_digest
                    && expected.starts_with("sha256:")
                    && expected != digest
                {
                    return Err(Error::Digest {
                        what: format!("manifest {}", reference.canonical()),
                        expected,
                        actual: digest,
                    });
                }
                // The header is the registry's own claim. A digest in the request (a pinned image,
                // or an entry of an index) is what the content must match.
                if tag_or_digest.contains(':') && tag_or_digest != digest {
                    return Err(Error::Digest {
                        what: format!("manifest {}", reference.canonical()),
                        expected: tag_or_digest.to_string(),
                        actual: digest,
                    });
                }
                return Ok((body, media_type, digest));
            }
            if status == 404 {
                return Err(Error::NotFound(format!(
                    "{} ({tag_or_digest})",
                    reference.canonical()
                )));
            }
            if is_transient(status) && attempt < 3 {
                std::thread::sleep(Duration::from_millis(400 * (1 << attempt)));
                continue;
            }
            let text = resp
                .body_mut()
                .with_config()
                .limit(64 * 1024)
                .read_to_string()
                .unwrap_or_default();
            return Err(Error::Registry(format!(
                "manifest {} returned {status}: {}",
                reference.canonical(),
                text.trim().chars().take(300).collect::<String>()
            )));
        }
        Err(Error::Http {
            status: last_status,
            url,
        })
    }

    /// Download a blob, resuming a `.part`-less partial file if present.
    ///
    /// `dest` is the final content-addressed path. Bytes are hashed while they
    /// stream to disk; a completed download is only left in place if the
    /// digest matches. `on_bytes` receives the cumulative byte count for this
    /// blob (including bytes already present when resuming).
    pub fn download_blob(
        &self,
        reference: &Reference,
        desc: &Descriptor,
        dest: &Path,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let expected = desc.digest.as_str();
        let url = format!(
            "{}/v2/{}/blobs/{}",
            reference.base_url(),
            reference.repository,
            expected
        );
        let part = part_path(dest);

        if dest.is_file() {
            let actual = sha256_file(dest)?;
            if actual == expected {
                on_bytes(dest_size(dest)?);
                return Ok(());
            }
            let _ = std::fs::remove_file(dest);
        }

        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let existing = part.metadata().map(|m| m.len()).unwrap_or(0);
            let mut hasher = Sha256::new();
            let mut start = 0u64;
            if existing > 0 {
                // Hash the prefix we are about to resume from.
                let mut f = File::open(&part)?;
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                start = existing;
            }

            let resp = self.get_authed(reference, &url, None, (start > 0).then_some(start));
            let resp = match resp {
                Ok(r) => r,
                Err(e) if attempt < 4 && is_transient_error(&e) => {
                    std::thread::sleep(Duration::from_millis(500 * attempt as u64));
                    let _ = e;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let status = resp.status().as_u16();
            if status == 404 {
                return Err(Error::NotFound(format!("blob {expected}")));
            }
            if status == 416 && start > 0 {
                // Stale partial: start over.
                let _ = std::fs::remove_file(&part);
                continue;
            }
            if status != 200 && status != 206 {
                if is_transient(status) && attempt < 4 {
                    std::thread::sleep(Duration::from_millis(500 * attempt as u64));
                    continue;
                }
                return Err(Error::Registry(format!(
                    "blob {expected} returned {status}"
                )));
            }

            let append = status == 206 && start > 0;
            let mut file = if append {
                OpenOptions::new().append(true).open(&part)?
            } else {
                // Server ignored Range (200): rewrite from zero.
                hasher = Sha256::new();
                start = 0;
                File::create(&part)?
            };

            let mut resp = resp;
            let mut reader = resp.body_mut().as_reader();
            let mut buf = vec![0u8; CHUNK];
            let mut written = start;
            let mut last_emit = std::time::Instant::now();
            on_bytes(written);
            let result = (|| -> std::io::Result<()> {
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    file.write_all(&buf[..n])?;
                    written += n as u64;
                    if last_emit.elapsed() >= Duration::from_millis(100) {
                        on_bytes(written);
                        last_emit = std::time::Instant::now();
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                // Keep the partial file for the next attempt.
                file.flush().ok();
                drop(file);
                if attempt < 4 && is_transient_io(&e) {
                    std::thread::sleep(Duration::from_millis(500 * attempt as u64));
                    continue;
                }
                return Err(Error::Io(e));
            }
            file.flush()?;
            file.sync_all().ok();
            drop(file);
            on_bytes(written);

            let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
            if actual == expected {
                // The digest is authoritative; some registries report stale
                // sizes in the manifest.
                std::fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")))?;
                std::fs::rename(&part, dest)?;
                return Ok(());
            }
            let _ = std::fs::remove_file(&part);
            if attempt >= 3 {
                return Err(Error::Digest {
                    what: format!("blob {expected}"),
                    expected: expected.to_string(),
                    actual,
                });
            }
            on_bytes(0);
            std::thread::sleep(Duration::from_millis(300 * attempt as u64));
        }
    }

    /// Fetch a small blob (image config) into memory, verifying its digest.
    pub fn fetch_blob_bytes(&self, reference: &Reference, desc: &Descriptor) -> Result<Vec<u8>> {
        let url = format!(
            "{}/v2/{}/blobs/{}",
            reference.base_url(),
            reference.repository,
            desc.digest
        );
        let mut last_status = 0u16;
        for attempt in 0..4 {
            let mut resp = self.get_authed(reference, &url, None, None)?;
            last_status = resp.status().as_u16();
            if last_status == 200 {
                let body = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_CONFIG_BYTES)
                    .read_to_vec()
                    .map_err(|e| Error::Registry(format!("reading config blob: {e}")))?;
                let actual = sha256_prefixed(&body);
                if actual != desc.digest {
                    return Err(Error::Digest {
                        what: format!("config blob {}", desc.digest),
                        expected: desc.digest.clone(),
                        actual,
                    });
                }
                return Ok(body);
            }
            if is_transient(last_status) && attempt < 3 {
                std::thread::sleep(Duration::from_millis(400 * (1 << attempt)));
                continue;
            }
            break;
        }
        Err(Error::Registry(format!(
            "config blob {} returned {last_status}",
            desc.digest
        )))
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

fn dest_size(path: &Path) -> Result<u64> {
    Ok(path.metadata()?.len())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

pub fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn is_transient(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn is_transient_io(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
    )
}

fn is_transient_error(err: &Error) -> bool {
    match err {
        Error::Registry(_) | Error::Io(_) => true,
        Error::Http { status, .. } => is_transient(*status),
        _ => false,
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    access_token: Option<String>,
}

fn parse_bearer_challenge(header: &str) -> Option<HashMap<String, String>> {
    let rest = header.trim();
    let lower = rest.to_ascii_lowercase();
    let rest = if lower.starts_with("bearer ") {
        &rest[7..]
    } else if lower == "bearer" {
        ""
    } else {
        return None;
    };
    let mut out = HashMap::new();
    for part in split_quoted(rest, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v)
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            out.insert(k.trim().to_ascii_lowercase(), v);
        }
    }
    Some(out)
}

fn split_quoted(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' if in_quotes => {
                cur.push(c);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            c if c == sep && !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_hub_challenge() {
        let h = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#;
        let p = parse_bearer_challenge(h).unwrap();
        assert_eq!(p["realm"], "https://auth.docker.io/token");
        assert_eq!(p["service"], "registry.docker.io");
        assert_eq!(p["scope"], "repository:library/alpine:pull");
    }

    #[test]
    fn parses_challenge_with_escaped_quotes() {
        let h = r#"Bearer realm="https://x/token",error="invalid_\"scope\"""#;
        let p = parse_bearer_challenge(h).unwrap();
        assert_eq!(p["realm"], "https://x/token");
        assert_eq!(p["error"], "invalid_\"scope\"");
    }

    #[test]
    fn rejects_basic_challenge() {
        assert!(parse_bearer_challenge(r#"Basic realm="x""#).is_none());
    }

    #[test]
    fn urlencodes_scope() {
        assert_eq!(
            urlencode("repository:library/alpine:pull"),
            "repository%3Alibrary%2Falpine%3Apull"
        );
    }

    #[test]
    fn sha256_of_bytes() {
        assert_eq!(
            sha256_prefixed(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn a_manifest_must_match_the_digest_that_was_asked_for() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                      Content-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        let client = RegistryClient::new().unwrap();
        let reference = Reference::parse(&format!("localhost:{port}/a/b:latest")).unwrap();
        let right = sha256_prefixed(b"{}");
        assert!(client.fetch_manifest(&reference, "latest").is_ok());
        assert!(client.fetch_manifest(&reference, &right).is_ok());
        let error = client
            .fetch_manifest(&reference, &sha256_prefixed(b"other"))
            .unwrap_err();
        assert!(matches!(error, Error::Digest { .. }), "{error}");
    }
}
