//! The short-name index: a small signed TOML file mapping a plugin name to its
//! manifest URL and publisher key. It is a lookup, never an installer.
//!
//! ```toml
//! schema = 1
//! version = 7                          # increases with every publish
//! expires = 2027-06-30T00:00:00Z       # refuse stale copies after this
//!
//! [[plugins]]
//! name = "hatchway"
//! url = "https://hatchway.run/flintvm/plugin.toml"
//! publisher_key = "RW…"
//! min_release = 12                     # signed freshness: refuse older manifests
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, code};
use crate::text;
use crate::trust::PublicKey;
use crate::url::HttpsUrl;

pub const MAX_INDEX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub schema: i64,
    pub version: u64,
    pub expires: toml::value::Datetime,
    #[serde(default)]
    pub plugins: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    pub url: String,
    pub publisher_key: String,
    #[serde(default)]
    pub min_release: u64,
}

/// What a plan records about the index it resolved through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexInfo {
    /// How the plan names a built-in index ("the flintvm index (…)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub url: String,
    pub version: u64,
    pub expires: String,
    pub key_id: String,
    pub min_release: u64,
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::new(code::INDEX_INVALID, msg.into())
}

/// Parse and validate a verified index. `now` is Unix seconds; `seen_version`
/// is the highest index version this machine has accepted before, if any.
pub fn parse(bytes: &[u8], now: i64, seen_version: Option<u64>) -> Result<Index> {
    let src = std::str::from_utf8(bytes).map_err(|_| invalid("the plugin index is not UTF-8"))?;
    let index: Index = toml::from_str(src).map_err(|e| {
        let e = crate::manifest::toml_error(src, &e);
        invalid(format!("the plugin index is malformed: {}", e.message))
    })?;
    if index.schema != 1 {
        return Err(Error::new(
            code::SCHEMA_UNSUPPORTED,
            format!(
                "plugin index schema {} is not supported; this flintvm reads schema 1",
                index.schema
            ),
        )
        .hint("upgrade flintvm"));
    }
    let expires = datetime_to_unix(&index.expires).ok_or_else(|| {
        invalid(
            "index `expires` must be a full date-time with an offset, e.g. 2027-06-30T00:00:00Z",
        )
    })?;
    if expires <= now {
        return Err(Error::new(
            code::INDEX_EXPIRED,
            format!(
                "the plugin index expired at {} (version {}); a stale or replayed copy was served",
                index.expires, index.version
            ),
        )
        .hint("try again later, or install by URL with --publisher-key"));
    }
    if let Some(seen) = seen_version
        && index.version < seen
    {
        return Err(Error::new(
            code::INDEX_ROLLBACK,
            format!(
                "the plugin index is version {}, older than version {seen} already seen on this Mac",
                index.version
            ),
        )
        .hint("an old index copy was replayed; try again later"));
    }
    if index.plugins.len() > 4096 {
        return Err(invalid("the plugin index lists more than 4096 plugins"));
    }
    let mut names = std::collections::BTreeSet::new();
    for (i, e) in index.plugins.iter().enumerate() {
        if !text::is_id(&e.name) {
            return Err(invalid(format!(
                "plugins[{i}].name {:?} is not a valid plugin name",
                text::escape(&e.name)
            )));
        }
        if !names.insert(e.name.as_str()) {
            return Err(invalid(format!("plugin {:?} is listed twice", e.name)));
        }
        HttpsUrl::parse(&e.url).map_err(|why| invalid(format!("plugins[{i}].url {why}")))?;
        PublicKey::parse(&e.publisher_key)
            .map_err(|err| invalid(format!("plugins[{i}].publisher_key: {}", err.message)))?;
    }
    Ok(index)
}

impl Index {
    pub fn lookup(&self, name: &str) -> Result<&Entry> {
        self.plugins.iter().find(|e| e.name == name).ok_or_else(|| {
            let mut near: Vec<&str> = self
                .plugins
                .iter()
                .map(|e| e.name.as_str())
                .filter(|n| n.contains(name) || name.contains(n))
                .collect();
            near.truncate(3);
            let err = Error::new(
                code::PLUGIN_NOT_FOUND,
                format!(
                    "no plugin named {:?} in the plugin index",
                    text::escape(name)
                ),
            );
            if near.is_empty() {
                err.hint("check the name, or install by URL with --publisher-key")
            } else {
                err.hint(format!("did you mean {}?", near.join(", ")))
            }
        })
    }
}

/// Convert a TOML offset date-time to Unix seconds.
pub fn datetime_to_unix(dt: &toml::value::Datetime) -> Option<i64> {
    let date = dt.date?;
    let time = dt.time?;
    let offset_min = match dt.offset? {
        toml::value::Offset::Z => 0,
        toml::value::Offset::Custom { minutes } => minutes as i64,
    };
    let (y, m, d) = (date.year as i64, date.month as i64, date.day as i64);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = time.hour as i64 * 3600 + time.minute as i64 * 60 + time.second.unwrap_or(0) as i64;
    Some(days * 86400 + secs - offset_min * 60)
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_datetimes() {
        let dt: toml::value::Datetime = "1970-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(datetime_to_unix(&dt), Some(0));
        let dt: toml::value::Datetime = "2026-12-15T12:00:00Z".parse().unwrap();
        assert_eq!(datetime_to_unix(&dt), Some(1_797_336_000));
        let dt: toml::value::Datetime = "2026-12-15T13:00:00+01:00".parse().unwrap();
        assert_eq!(datetime_to_unix(&dt), Some(1_797_336_000));
        let local: toml::value::Datetime = "2026-12-15T12:00:00".parse().unwrap();
        assert_eq!(datetime_to_unix(&local), None);
    }
}
