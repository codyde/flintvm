//! A deliberately narrow HTTPS URL: no userinfo, fragments, dot segments,
//! percent-encoded hosts or non-ASCII. What the plan shows is exactly what is
//! fetched.

use std::fmt;

use crate::error::{Error, Result, code};
use crate::text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsUrl {
    raw: String,
    host: String,
    port: u16,
}

impl HttpsUrl {
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        if s.len() > 2048 {
            return Err("is longer than 2048 bytes".into());
        }
        let rest = s
            .strip_prefix("https://")
            .ok_or("must start with https:// (plain HTTP and other schemes are refused)")?;
        if let Some(c) = s.chars().find(|c| !c.is_ascii_graphic()) {
            return Err(format!(
                "contains {} (use ASCII; percent-encode paths, punycode hosts)",
                if c == ' ' {
                    "a space".to_string()
                } else {
                    format!("U+{:04X}", c as u32)
                }
            ));
        }
        if s.contains('#') {
            return Err("must not contain a #fragment".into());
        }
        if let Some(c) = s.chars().find(|c| r#"\"<>`{}|^"#.contains(*c)) {
            return Err(format!("contains {c:?}"));
        }
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.contains('@') {
            return Err("must not contain user credentials (user@host)".into());
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port: u16 = p
                    .parse()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| format!("has a bad port {p:?}"))?;
                (h, port)
            }
            None => (authority, 443),
        };
        if !text::is_hostname(host) {
            return Err(format!(
                "has host {:?}; use a lowercase ASCII hostname (punycode for IDNs) or IPv4 address",
                text::escape(host)
            ));
        }
        let path_only = path.split('?').next().unwrap_or("");
        if path_only
            .split('/')
            .any(|seg| seg == "." || seg == ".." || seg.eq_ignore_ascii_case("%2e%2e"))
        {
            return Err("must not contain . or .. path segments".into());
        }
        Ok(Self {
            raw: s.to_string(),
            host: host.to_string(),
            port,
        })
    }

    /// Parse a manifest field, naming it in the error.
    pub fn field(field: &str, s: &str) -> Result<Self> {
        Self::parse(s).map_err(|e| Error::field(field, format!("URL {:?} {e}", text::escape(s))))
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// `host:port`, the form network destinations are declared in.
    pub fn destination(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// `https://host[:port]`, the origin of this URL.
    pub fn origin(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }

    /// The detached signature sits next to the signed file.
    pub fn signature(&self) -> Self {
        Self {
            raw: format!("{}.minisig", self.raw),
            host: self.host.clone(),
            port: self.port,
        }
    }
}

impl fmt::Display for HttpsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Parse a URL the user typed (not from a manifest).
pub fn user_url(s: &str) -> Result<HttpsUrl> {
    HttpsUrl::parse(s).map_err(|e| {
        Error::new(code::URL_INVALID, format!("{:?} {e}", text::escape(s))).hint(
            "plugins install from https:// URLs, e.g. https://example.com/flintvm/plugin.toml",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_https() {
        let u = HttpsUrl::parse("https://hatchway.run/releases/1.2.0/host?x=1").unwrap();
        assert_eq!(u.destination(), "hatchway.run:443");
        assert_eq!(u.origin(), "https://hatchway.run");
        let u = HttpsUrl::parse("https://127.0.0.1:8443/p.toml").unwrap();
        assert_eq!(u.destination(), "127.0.0.1:8443");
        assert_eq!(
            u.signature().as_str(),
            "https://127.0.0.1:8443/p.toml.minisig"
        );
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "http://hatchway.run/p.toml",
            "file:///etc/passwd",
            "https://user:pw@hatchway.run/p",
            "https://hatchway.run/p#frag",
            "https://hatchway.run/a/../b",
            "https://hatchway.run/a/%2e%2e/b",
            "https://Hatchway.run/p",
            "https://hätchway.run/p",
            "https://hatchway.run:0/p",
            "https://hatchway.run:99999/p",
            "https://hatchway.run/a b",
            "https://hatchway.run/a\\b",
            "https://hatchway.run\u{202e}/p",
            "https:///p",
        ] {
            assert!(HttpsUrl::parse(bad).is_err(), "{bad} should be rejected");
        }
    }
}
