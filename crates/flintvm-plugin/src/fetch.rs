//! HTTPS downloads for manifests, signatures, indexes and artifacts: HTTPS
//! only, no redirects, no cookies or ambient credentials, bounded bodies and
//! raw bytes (no content decoding, so hashes cover exactly what was served).

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{Error, Result, code};
use crate::text;
use crate::url::HttpsUrl;

/// Something that can fetch an HTTPS URL into a writer. The production
/// implementation is [`HttpsFetcher`]; tests can supply their own.
pub trait Fetch {
    /// Stream the body of `url` into `out`, failing if it exceeds `max` bytes.
    /// Returns the number of bytes written.
    fn fetch(&self, url: &HttpsUrl, max: u64, out: &mut dyn Write) -> Result<u64>;

    /// Resume: stream the body of `url` from byte `from` on into `out` (at
    /// most `max` bytes). `Ok(None)`, having written nothing, when the server
    /// (or this fetcher) can't serve a range; the caller then fetches it all.
    fn fetch_from(
        &self,
        url: &HttpsUrl,
        from: u64,
        max: u64,
        out: &mut dyn Write,
    ) -> Result<Option<u64>> {
        let _ = (url, from, max, out);
        Ok(None)
    }

    /// Fetch a small body into memory.
    fn fetch_bytes(&self, url: &HttpsUrl, max: u64) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        self.fetch(url, max, &mut buf)?;
        Ok(buf)
    }
}

/// `host:port=ip:port`: connect to `ip:port` whenever a URL names
/// `host:port`. TLS still verifies the certificate for `host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveOverride {
    pub host: String,
    pub port: u16,
    pub addr: SocketAddr,
}

impl ResolveOverride {
    pub fn parse_list(spec: &str) -> std::result::Result<Vec<Self>, String> {
        spec.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|item| {
                let (from, to) = item
                    .split_once('=')
                    .ok_or_else(|| format!("{item:?} is not host:port=ip:port"))?;
                let (host, port) = from
                    .rsplit_once(':')
                    .ok_or_else(|| format!("{from:?} has no port"))?;
                let port = port
                    .parse()
                    .map_err(|_| format!("{from:?} has a bad port"))?;
                let addr = to
                    .parse()
                    .map_err(|_| format!("{to:?} is not an ip:port address"))?;
                Ok(Self {
                    host: host.to_string(),
                    port,
                    addr,
                })
            })
            .collect()
    }
}

impl std::fmt::Display for ResolveOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{} → {}", self.host, self.port, self.addr)
    }
}

#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    /// PEM certificates to trust *instead of* the public web PKI roots
    /// (testing against a local server).
    pub ca_pem: Option<Vec<u8>>,
    pub resolve: Vec<ResolveOverride>,
}

impl FetchOptions {
    /// Read the publisher testing knobs: `FLINTVM_PLUGIN_CA_FILE` and
    /// `FLINTVM_PLUGIN_RESOLVE`.
    pub fn from_env() -> Result<Self> {
        let mut opts = Self::default();
        if let Some(path) = std::env::var_os("FLINTVM_PLUGIN_CA_FILE").filter(|p| !p.is_empty()) {
            let pem = std::fs::read(&path).map_err(|e| {
                Error::new(
                    code::FETCH_FAILED,
                    format!(
                        "cannot read FLINTVM_PLUGIN_CA_FILE {}: {e}",
                        path.to_string_lossy()
                    ),
                )
            })?;
            opts.ca_pem = Some(pem);
        }
        if let Ok(spec) = std::env::var("FLINTVM_PLUGIN_RESOLVE") {
            opts.resolve = ResolveOverride::parse_list(&spec).map_err(|e| {
                Error::new(code::FETCH_FAILED, format!("FLINTVM_PLUGIN_RESOLVE: {e}"))
                    .hint("use host:port=ip:port[,host:port=ip:port…]")
            })?;
        }
        Ok(opts)
    }

    /// Human-readable descriptions of any active overrides, for the plan.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.ca_pem.is_some() {
            out.push("FLINTVM_PLUGIN_CA_FILE replaces the public TLS roots".to_string());
        }
        for r in &self.resolve {
            out.push(format!("FLINTVM_PLUGIN_RESOLVE {r}"));
        }
        out
    }
}

#[derive(Debug)]
struct OverrideResolver {
    map: Vec<ResolveOverride>,
    inner: ureq::unversioned::resolver::DefaultResolver,
}

impl ureq::unversioned::resolver::Resolver for OverrideResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or_default();
        let port = uri.port_u16().unwrap_or(443);
        if let Some(o) = self.map.iter().find(|o| o.host == host && o.port == port) {
            let mut addrs = self.empty();
            addrs.push(o.addr);
            return Ok(addrs);
        }
        self.inner.resolve(uri, config, timeout)
    }
}

pub struct HttpsFetcher {
    agent: ureq::Agent,
}

/// An HTTPS-only, redirect-free agent honouring the testing overrides.
pub fn build_agent(opts: &FetchOptions) -> Result<ureq::Agent> {
    let mut tls = ureq::tls::TlsConfig::builder();
    if let Some(pem) = &opts.ca_pem {
        let certs: Vec<ureq::tls::Certificate<'static>> = ureq::tls::parse_pem(pem)
            .filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(c)) => Some(c),
                _ => None,
            })
            .collect();
        if certs.is_empty() {
            return Err(Error::new(
                code::FETCH_FAILED,
                "FLINTVM_PLUGIN_CA_FILE contains no PEM certificates",
            ));
        }
        tls = tls.root_certs(ureq::tls::RootCerts::Specific(Arc::new(certs)));
    }
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(format!("flintvm-plugin/{}", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(30 * 60)))
        .tls_config(tls.build())
        .build();
    let resolver = OverrideResolver {
        map: opts.resolve.clone(),
        inner: Default::default(),
    };
    Ok(ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        resolver,
    ))
}

impl HttpsFetcher {
    pub fn new(opts: &FetchOptions) -> Result<Self> {
        Ok(Self {
            agent: build_agent(opts)?,
        })
    }
}

impl Fetch for HttpsFetcher {
    fn fetch(&self, url: &HttpsUrl, max: u64, out: &mut dyn Write) -> Result<u64> {
        let resp = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|e| failed(url, text::escape(&e.to_string())))?;
        stream(url, resp, 200, max, out)
    }

    fn fetch_from(
        &self,
        url: &HttpsUrl,
        from: u64,
        max: u64,
        out: &mut dyn Write,
    ) -> Result<Option<u64>> {
        let resp = self
            .agent
            .get(url.as_str())
            .header("range", format!("bytes={from}-"))
            .call()
            .map_err(|e| failed(url, text::escape(&e.to_string())))?;
        // 206 for exactly the range asked; anything else (a 200 with the
        // whole body, say): start over.
        let resumes = resp.status().as_u16() == 206
            && resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|r| r.starts_with(&format!("bytes {from}-")));
        if !resumes {
            return Ok(None);
        }
        stream(url, resp, 206, max, out).map(Some)
    }
}

fn failed(url: &HttpsUrl, why: String) -> Error {
    Error::new(code::FETCH_FAILED, format!("cannot fetch {url}: {why}"))
        .hint("check the URL and your network; nothing was installed")
}

/// Check the response and stream its body (at most `max` bytes) into `out`.
fn stream(
    url: &HttpsUrl,
    resp: ureq::http::Response<ureq::Body>,
    want: u16,
    max: u64,
    out: &mut dyn Write,
) -> Result<u64> {
    let failed = |why: String| failed(url, why);
    {
        let status = resp.status();
        if status.is_redirection() {
            let to = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("?");
            return Err(Error::new(
                code::REDIRECT_REFUSED,
                format!("{url} redirects to {} (HTTP {})", text::escape(to), status.as_u16()),
            )
            .hint("plugin manifests and artifacts must be served at their exact URL; ask the publisher to pin the final URL"));
        }
        if status.as_u16() != want {
            return Err(failed(format!("HTTP {}", status.as_u16())));
        }
        if let Some(len) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            && len > max
        {
            return Err(too_large(url, max));
        }
        let mut reader = resp.into_body().into_reader().take(max + 1);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| failed(text::escape(&e.to_string())))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > max {
                return Err(too_large(url, max));
            }
            out.write_all(&buf[..n]).map_err(|e| {
                Error::new(code::STAGING_FAILED, format!("cannot write download: {e}"))
            })?;
        }
        Ok(total)
    }
}

fn too_large(url: &HttpsUrl, max: u64) -> Error {
    Error::new(
        code::FETCH_TOO_LARGE,
        format!("{url} is larger than the {max}-byte limit"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resolve_overrides() {
        let r = ResolveOverride::parse_list("a.example:443=127.0.0.1:8443, b.example:443=[::1]:9")
            .unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].host, "a.example");
        assert_eq!(r[0].addr, "127.0.0.1:8443".parse().unwrap());
        assert!(ResolveOverride::parse_list("a.example=127.0.0.1:1").is_err());
        assert!(ResolveOverride::parse_list("a.example:443=localhost:1").is_err());
    }
}
