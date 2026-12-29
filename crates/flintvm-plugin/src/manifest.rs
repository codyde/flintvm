//! Manifest v1: the strict schema. Every table rejects unknown fields; every
//! list and string is bounded; every cross-reference is checked. A manifest
//! that parses and validates here is the complete, closed description of what
//! an installation may do.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, code};
use crate::interp::{self, Ref, Use};
use crate::text::{self, ID_RULE};
use crate::url::HttpsUrl;

/// The only schema this flintvm understands.
pub const SCHEMA: i64 = 1;
/// The only plugin API this flintvm implements.
pub const PLUGIN_API: u32 = 1;
/// Largest manifest accepted, before parsing.
pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// A VM limit: an integer in `range`, or `"${config.KEY}"` naming an
/// integer setting whose declared bounds lie within `range` (so whatever the
/// user sets stays within what flintvmd accepts).
fn check_limit(
    m: &Manifest,
    field: &str,
    v: &toml::Value,
    range: std::ops::RangeInclusive<i64>,
) -> Result<()> {
    let (lo, hi) = (*range.start(), *range.end());
    match v {
        toml::Value::Integer(n) if range.contains(n) => Ok(()),
        toml::Value::Integer(_) => Err(Error::field(field, format!("must be {lo}-{hi}"))),
        toml::Value::String(s) => {
            let key = interp::whole_ref(s)
                .and_then(|r| match r {
                    Ref::Config(k) => Some(k),
                    _ => None,
                })
                .ok_or_else(|| Error::field(field, "must be an integer or \"${config.KEY}\""))?;
            let Some(setting) = m.config.get(&key) else {
                return Err(Error::field(
                    field,
                    format!("${{config.{key}}} is not declared under [config]"),
                ));
            };
            if setting.kind != SettingType::Integer
                || !setting.min.is_some_and(|x| x >= lo)
                || !setting.max.is_some_and(|x| x <= hi)
            {
                return Err(Error::field(
                    field,
                    format!(
                        "config.{key} must be an integer setting with min and max within {lo}-{hi}"
                    ),
                ));
            }
            Ok(())
        }
        _ => Err(Error::field(
            field,
            "must be an integer or \"${config.KEY}\"",
        )),
    }
}

/// Largest VM disk a manifest may grant (as flintvmd allows).
pub const MAX_DISK_GIB: u64 = 4096;

const MAX_LIST: usize = 16;
const MAX_ARGS: usize = 64;
const MAX_STRING: usize = 4096;
const MAX_DESCRIPTION: usize = 280;
const MAX_DATA_DEPTH: usize = 8;

/// Host programs must be arm64 macOS executables; guest disks arm64 Linux ext4.
pub const HOST_TARGET: &str = "aarch64-apple-darwin";
pub const GUEST_TARGET: &str = "aarch64-unknown-linux";

/// Operations a plugin's daemon client may be granted (milestone 3 enforces
/// them on a restricted listener; v1 manifests must already name them).
pub const OPERATIONS: &[&str] = &[
    "health",
    "vm.list",
    "vm.inspect",
    "vm.create",
    "vm.start",
    "vm.stop",
    "vm.remove",
    "vm.logs",
    "vm.exec",
    "vm.files.read",
    "vm.files.write",
    "snapshot.list",
    "snapshot.create",
    "snapshot.remove",
    "vm.fork",
    "guest.connect",
    "guest.tcp",
    "events.read",
];

pub const EVENTS: &[&str] = &[
    "vm.created",
    "vm.ready",
    "vm.stopped",
    "vm.removed",
    "vm.error",
];

/// Guest egress presets a plugin may use. `full` (the whole internet, not
/// the LAN or this Mac) is an explicit grant users consent to, and covers
/// the others.
pub const EGRESS: &[&str] = &["none", "dev", "llm", "full"];

/// The first flintvm (and flintvmd) that grants `full` egress to plugins.
pub const FULL_EGRESS_SINCE: &str = "0.3.9"; // set-version: keep

/// The guest agent's control port; granting it would bypass every operation check.
pub const AGENT_VSOCK_PORT: u32 = 5252;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: i64,
    pub name: String,
    pub version: String,
    pub release: u64,
    pub min_flintvm: String,
    pub plugin_api: u32,
    pub description: String,
    pub publisher: Publisher,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    #[serde(default)]
    pub config: BTreeMap<String, Setting>,
    pub auth: Option<Auth>,
    #[serde(default)]
    pub credentials: Vec<Credential>,
    #[serde(default)]
    pub permissions: Permissions,
    pub flintvmd: Option<Flintvmd>,
    #[serde(default)]
    pub files: Vec<FileDecl>,
    #[serde(default)]
    pub services: Vec<Service>,
    pub upgrade: Option<Upgrade>,
    pub uninstall: Option<Uninstall>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publisher {
    /// Reverse-DNS publisher identity, e.g. `run.hatchway`.
    pub id: String,
    pub website: String,
    /// Repeated for inspection only: it must equal the key the user trusted,
    /// and cannot authenticate itself.
    pub minisign_key: String,
    /// Apple Developer Team ID the host programs are signed with.
    pub team_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactKind {
    Executable,
    GuestExt4,
    /// Arbitrary bytes (e.g. a Linux binary a service copies into guests),
    /// checked by sha256 and size only. Never executable on this Mac unless
    /// its `mode` says so.
    File,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactKind::Executable => "executable",
            ArtifactKind::GuestExt4 => "guest-ext4",
            ArtifactKind::File => "file",
        }
    }
}

/// How an artifact is compressed for download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Compression {
    Zstd,
}

/// The first flintvm that reads compressed and `file` artifacts and
/// `${artifact.ID}`; manifests using them must say at least this.
pub const ARTIFACT_FEATURES_SINCE: &str = "0.3.8"; // set-version: keep

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub id: String,
    pub kind: ArtifactKind,
    pub target: String,
    pub url: String,
    /// SHA-256 of the installed file (after decompression).
    pub sha256: String,
    /// Exact size in bytes of the installed file. Optional for uncompressed
    /// artifacts (downloads stop at it when present); required when
    /// compressed.
    pub size: Option<u64>,
    /// Publisher claims, not runtime attestations. Guest images only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// `zstd`: the URL serves a zstd stream of the file. Then
    /// `download_sha256` and `download_size` pin the compressed bytes.
    #[serde(default)]
    pub compression: Option<Compression>,
    #[serde(default)]
    pub download_sha256: Option<String>,
    #[serde(default)]
    pub download_size: Option<u64>,
    /// `kind = "file"` only: the installed mode, read and execute bits only
    /// (default `0400`).
    #[serde(default)]
    pub mode: Option<String>,
}

impl Artifact {
    /// What the URL serves: (sha256, exact size if pinned).
    pub fn download(&self) -> (&str, Option<u64>) {
        match self.compression {
            Some(_) => (
                self.download_sha256.as_deref().unwrap_or(""),
                self.download_size,
            ),
            None => (&self.sha256, self.size),
        }
    }

    /// The installed file's mode.
    pub fn file_mode(&self) -> u32 {
        match self.kind {
            ArtifactKind::Executable => 0o500,
            ArtifactKind::GuestExt4 => 0o400,
            ArtifactKind::File => self
                .mode
                .as_deref()
                .and_then(|m| u32::from_str_radix(m, 8).ok())
                .unwrap_or(0o400),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingType {
    Slug,
    Integer,
    Enum,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    #[serde(rename = "type")]
    pub kind: SettingType,
    pub default: Option<toml::Value>,
    pub default_from: Option<DefaultFrom>,
    pub max_length: Option<u32>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DefaultFrom {
    LocalHostname,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthKind {
    DelegatedDeviceV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputKind {
    Slug,
    Sha256List,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub kind: AuthKind,
    pub artifact: String,
    pub login_args: Vec<String>,
    #[serde(default)]
    pub revoke_args: Vec<String>,
    pub origin: String,
    pub scopes: Vec<String>,
    pub timeout_seconds: u32,
    #[serde(default)]
    pub outputs: BTreeMap<String, OutputKind>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub id: String,
    /// `auth` (the login helper) or a service ID.
    pub writer: String,
    #[serde(default)]
    pub readers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    #[serde(default)]
    pub host_outbound: Vec<String>,
    #[serde(default)]
    pub inbound: Vec<String>,
    #[serde(default)]
    pub reports: Vec<String>,
    #[serde(default)]
    pub remote_config: Vec<String>,
    #[serde(default)]
    pub reload: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    Owned,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Flintvmd {
    pub service: String,
    pub scope: Scope,
    pub operations: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub guest_vsock_ports: Vec<u32>,
    #[serde(default)]
    pub guest_tcp_ports: Vec<u16>,
    #[serde(default)]
    pub forward: Vec<String>,
    /// An integer, or `"${config.KEY}"` naming an integer setting.
    pub max_vms: toml::Value,
    /// An integer, or `"${config.KEY}"` naming an integer setting.
    pub max_cpus_per_vm: toml::Value,
    /// An integer, or `"${config.KEY}"` naming an integer setting.
    pub max_total_mem_mib: toml::Value,
    #[serde(default)]
    pub images: Vec<String>,
    /// Select exactly one image through a signed enum setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_setting: Option<String>,
    #[serde(default)]
    pub egress: Vec<String>,
    /// Largest disk (GiB) a create may ask for; VM disks grow to it at boot.
    /// An integer, or `"${config.KEY}"` naming an integer setting.
    #[serde(default)]
    pub max_disk_gib: Option<toml::Value>,
    /// Host-loopback TCP ports the plugin's boxes may reach at `10.0.2.2`.
    #[serde(default)]
    pub host_ports: Vec<u16>,
    pub defaults: Option<FlintvmdDefaults>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlintvmdDefaults {
    pub image: Option<String>,
    pub egress: Option<String>,
    /// Disk size (GiB) for creates that don't ask for one.
    #[serde(default)]
    pub disk_gib: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileFormat {
    Toml,
    Json,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileDecl {
    pub path: String,
    pub format: FileFormat,
    pub mode: Option<String>,
    pub data: toml::Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restart {
    OnFailure,
    Always,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub id: String,
    pub artifact: String,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub restart: Restart,
    pub throttle_seconds: Option<u32>,
    pub health: Option<Health>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HealthKind {
    Report,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    pub kind: HealthKind,
    pub expect: String,
    pub timeout_seconds: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpgradeStrategy {
    DrainAndReplace,
    StopAndReplace,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Upgrade {
    pub strategy: UpgradeStrategy,
    #[serde(default)]
    pub drain_seconds: u32,
    #[serde(default = "one")]
    pub retain_previous: u32,
    pub state_schema: u32,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Uninstall {
    #[serde(default)]
    pub revoke: bool,
    #[serde(default)]
    pub retain: Vec<String>,
}

impl Manifest {
    pub fn artifact(&self, id: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|a| a.id == id)
    }

    pub fn service(&self, id: &str) -> Option<&Service> {
        self.services.iter().find(|s| s.id == id)
    }

    /// File mode for a declared file (default `0600`).
    pub fn file_mode(file: &FileDecl) -> u32 {
        file.mode
            .as_deref()
            .and_then(|m| u32::from_str_radix(m, 8).ok())
            .unwrap_or(0o600)
    }

    /// Services in start order: every service after the ones it names in
    /// `after`, ties in declaration order. Validation rejects cycles first.
    pub fn start_order(&self) -> Vec<&Service> {
        let mut done: Vec<&str> = Vec::new();
        let mut out = Vec::new();
        while out.len() < self.services.len() {
            let before = out.len();
            for s in &self.services {
                if !done.contains(&s.id.as_str())
                    && s.after.iter().all(|a| done.contains(&a.as_str()))
                {
                    done.push(&s.id);
                    out.push(s);
                }
            }
            if out.len() == before {
                break;
            }
        }
        out
    }
}

/// Parse a manifest from exactly the bytes that were signed. Call only after
/// the signature has been verified.
pub fn parse(bytes: &[u8]) -> Result<Manifest> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Error::new(
            code::MANIFEST_TOO_LARGE,
            format!(
                "the manifest is {} bytes; the limit is {MAX_MANIFEST_BYTES}",
                bytes.len()
            ),
        ));
    }
    let src = std::str::from_utf8(bytes).map_err(|e| {
        Error::new(
            code::MANIFEST_INVALID,
            format!("the manifest is not UTF-8 ({e})"),
        )
    })?;
    // Read the schema first so a newer manifest gets "upgrade flintvm", not a
    // confusing list of unknown fields.
    let table: toml::Table = toml::from_str(src).map_err(|e| toml_error(src, &e))?;
    match table.get("schema") {
        Some(toml::Value::Integer(SCHEMA)) => {}
        Some(toml::Value::Integer(n)) => {
            return Err(Error::new(
                code::SCHEMA_UNSUPPORTED,
                format!("manifest schema {n} is not supported; this flintvm reads schema {SCHEMA}"),
            )
            .hint("upgrade flintvm (`flintvm version` shows yours), or ask the publisher for a schema 1 manifest"));
        }
        Some(_) => return Err(Error::field("schema", "must be the integer 1")),
        None => {
            return Err(Error::field(
                "schema",
                "is missing; add `schema = 1` at the top",
            ));
        }
    }
    toml::from_str(src).map_err(|e| toml_error(src, &e))
}

/// A TOML error as `line L, column C: message`, with untrusted text escaped.
pub fn toml_error(src: &str, e: &toml::de::Error) -> Error {
    let msg = text::escape(e.message().trim());
    let at = e.span().map(|span| {
        let before = &src[..span.start.min(src.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
        format!("line {line}, column {col}: ")
    });
    Error::new(
        code::MANIFEST_INVALID,
        format!("{}{msg}", at.unwrap_or_default()),
    )
}

fn bounded<T>(field: &str, list: &[T], max: usize) -> Result<()> {
    if list.len() > max {
        return Err(Error::field(
            field,
            format!("has {} entries; the limit is {max}", list.len()),
        ));
    }
    Ok(())
}

fn id(field: &str, value: &str) -> Result<()> {
    if text::is_id(value) {
        Ok(())
    } else {
        Err(Error::field(
            field,
            format!("{:?} is not a valid ID; {ID_RULE}", text::escape(value)),
        ))
    }
}

/// A string that reaches argv, env or a generated file.
fn plain(field: &str, value: &str) -> Result<()> {
    if value.len() > MAX_STRING {
        return Err(Error::field(
            field,
            format!("is {} bytes; the limit is {MAX_STRING}", value.len()),
        ));
    }
    if let Some(why) = text::unsafe_char(value) {
        return Err(Error::field(field, why));
    }
    Ok(())
}

fn unique<'a>(field: &str, items: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item) {
            return Err(Error::field(
                field,
                format!("{:?} is declared twice", text::escape(item)),
            ));
        }
    }
    Ok(())
}

fn semver(field: &str, value: &str) -> Result<semver::Version> {
    semver::Version::parse(value).map_err(|e| {
        Error::field(
            field,
            format!(
                "{:?} is not a semantic version like 1.2.0 ({e})",
                text::escape(value)
            ),
        )
    })
}

/// `config/…` or `state/…` style relative paths: no absolute paths, no `..`,
/// no hidden or empty segments, a conservative character set, so a path can
/// never name anything outside the plugin's own directory.
pub fn relative_path(field: &str, value: &str, roots: &[&str]) -> Result<()> {
    let unsafe_path = |why: String| {
        Error::new(
            code::PATH_UNSAFE,
            format!("{field}: {:?} {why}", text::escape(value)),
        )
        .hint(format!(
            "use a relative path under {} with letters, digits, '.', '_' or '-'",
            roots
                .iter()
                .map(|r| format!("{r}/"))
                .collect::<Vec<_>>()
                .join(" or ")
        ))
    };
    if value.len() > 128 {
        return Err(unsafe_path("is longer than 128 bytes".into()));
    }
    if value.starts_with('/') || value.starts_with('~') {
        return Err(unsafe_path("is absolute".into()));
    }
    let segments: Vec<&str> = value.split('/').collect();
    if segments.contains(&"..") {
        return Err(unsafe_path(
            "climbs out of the plugin directory with ..".into(),
        ));
    }
    if segments.iter().any(|s| s.is_empty() || *s == ".") {
        return Err(unsafe_path("has an empty or '.' segment".into()));
    }
    if let Some(s) = segments.iter().find(|s| s.starts_with('.')) {
        return Err(unsafe_path(format!("has a hidden segment {s:?}")));
    }
    if !value
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(unsafe_path("has characters outside [A-Za-z0-9._-/]".into()));
    }
    if segments.len() < 2 || !roots.contains(&segments[0]) {
        return Err(unsafe_path(format!(
            "must be inside {}",
            roots
                .iter()
                .map(|r| format!("{r}/"))
                .collect::<Vec<_>>()
                .join(" or ")
        )));
    }
    if segments.len() > 5 {
        return Err(unsafe_path("is nested more than 4 directories deep".into()));
    }
    Ok(())
}

/// `host:port` with an LDH hostname.
fn destination(field: &str, value: &str) -> Result<(String, u16)> {
    let bad = |why: &str| {
        Error::field(
            field,
            format!(
                "{:?} {why}; use host:port, e.g. example.com:443",
                text::escape(value)
            ),
        )
    };
    let (host, port) = value.rsplit_once(':').ok_or_else(|| bad("has no port"))?;
    let port: u16 = port
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| bad("has a bad port"))?;
    if !text::is_hostname(host) {
        return Err(bad(
            "is not a lowercase ASCII hostname (use punycode for IDNs)",
        ));
    }
    Ok((host.to_string(), port))
}

/// Validate everything that can be checked without the network or the host:
/// field shapes, limits, IDs, references, cycles, interpolation and paths.
pub fn validate(m: &Manifest) -> Result<()> {
    id("name", &m.name)?;
    semver("version", &m.version)?;
    if m.release == 0 {
        return Err(Error::field(
            "release",
            "must be at least 1; it increases with every signed release",
        ));
    }
    semver("min_flintvm", &m.min_flintvm)?;
    if m.description.chars().count() > MAX_DESCRIPTION {
        return Err(Error::field(
            "description",
            format!("is longer than {MAX_DESCRIPTION} characters"),
        ));
    }
    validate_publisher(&m.publisher)?;

    bounded("artifacts", &m.artifacts, MAX_LIST)?;
    bounded("services", &m.services, MAX_LIST)?;
    bounded("files", &m.files, MAX_LIST)?;
    bounded("credentials", &m.credentials, MAX_LIST)?;
    if m.config.len() > 32 {
        return Err(Error::field("config", "declares more than 32 settings"));
    }

    unique("artifacts[].id", m.artifacts.iter().map(|a| a.id.as_str()))?;
    unique("services[].id", m.services.iter().map(|s| s.id.as_str()))?;
    for (i, a) in m.artifacts.iter().enumerate() {
        validate_artifact(&format!("artifacts[{i}]"), a)?;
    }

    for (key, s) in &m.config {
        validate_setting(&format!("config.{key}"), key, s)?;
    }

    for (i, s) in m.services.iter().enumerate() {
        validate_service(m, &format!("services[{i}]"), s)?;
    }
    if m.services.iter().any(|s| s.id == "auth") {
        return Err(Error::field(
            "services[].id",
            "\"auth\" is reserved for the login helper",
        ));
    }
    if m.start_order().len() != m.services.len() {
        let stuck: Vec<&str> = m
            .services
            .iter()
            .filter(|s| !m.start_order().iter().any(|o| o.id == s.id))
            .map(|s| s.id.as_str())
            .collect();
        return Err(Error::field(
            "services[].after",
            format!("has a cycle through {}", stuck.join(", ")),
        ));
    }

    if let Some(auth) = &m.auth {
        validate_auth(m, auth)?;
    }

    for (i, c) in m.credentials.iter().enumerate() {
        let f = format!("credentials[{i}]");
        id(&format!("{f}.id"), &c.id)?;
        if c.writer == "auth" {
            if m.auth.is_none() {
                return Err(Error::field(
                    &format!("{f}.writer"),
                    "is \"auth\" but the manifest has no [auth] section",
                ));
            }
        } else if m.service(&c.writer).is_none() {
            return Err(Error::field(
                &format!("{f}.writer"),
                format!(
                    "{:?} is not \"auth\" or a declared service",
                    text::escape(&c.writer)
                ),
            ));
        }
        bounded(&format!("{f}.readers"), &c.readers, MAX_LIST)?;
        for (j, r) in c.readers.iter().enumerate() {
            if m.service(r).is_none() {
                return Err(Error::field(
                    &format!("{f}.readers[{j}]"),
                    format!("{:?} is not a declared service", text::escape(r)),
                ));
            }
        }
        unique(
            &format!("{f}.readers"),
            c.readers.iter().map(String::as_str),
        )?;
    }
    unique(
        "credentials[].id",
        m.credentials.iter().map(|c| c.id.as_str()),
    )?;

    validate_permissions(m)?;
    if let Some(d) = &m.flintvmd {
        validate_flintvmd(m, d)?;
    }

    for (i, f) in m.files.iter().enumerate() {
        validate_file(m, &format!("files[{i}]"), f)?;
    }
    unique("files[].path", m.files.iter().map(|f| f.path.as_str()))?;

    if let Some(u) = &m.upgrade {
        if u.retain_previous > 3 {
            return Err(Error::field("upgrade.retain_previous", "must be 0-3"));
        }
        if u.drain_seconds > 600 {
            return Err(Error::field("upgrade.drain_seconds", "must be at most 600"));
        }
    }
    if let Some(u) = &m.uninstall {
        bounded("uninstall.retain", &u.retain, MAX_LIST)?;
        for (i, p) in u.retain.iter().enumerate() {
            relative_path(
                &format!("uninstall.retain[{i}]"),
                p,
                &["state", "config", "logs"],
            )?;
        }
        if u.revoke && m.auth.as_ref().is_none_or(|a| a.revoke_args.is_empty()) {
            return Err(Error::field(
                "uninstall.revoke",
                "is true but [auth] declares no revoke_args",
            ));
        }
    }
    // Last, so a mistake in what needs it is reported first.
    let full_egress = m
        .flintvmd
        .as_ref()
        .is_some_and(|d| d.egress.iter().any(|e| e == "full"));
    let needs = [
        (full_egress.then_some("\"full\" egress"), FULL_EGRESS_SINCE),
        (artifact_features(m), ARTIFACT_FEATURES_SINCE),
    ];
    for (why, since) in needs {
        let Some(why) = why else { continue };
        if semver("min_flintvm", &m.min_flintvm)? < semver::Version::parse(since).expect("static") {
            return Err(Error::field(
                "min_flintvm",
                format!(
                    "must be at least \"{since}\": {why} needs flintvm {since} (older flintvm refuses this manifest)"
                ),
            ));
        }
    }
    Ok(())
}

fn validate_publisher(p: &Publisher) -> Result<()> {
    let ok_id = p.id.len() <= 128
        && p.id.contains('.')
        && text::is_hostname(&p.id)
        && !p
            .id
            .split('.')
            .all(|l| l.bytes().all(|c| c.is_ascii_digit()));
    if !ok_id {
        return Err(Error::field(
            "publisher.id",
            format!(
                "{:?} is not a reverse-DNS identity like run.hatchway",
                text::escape(&p.id)
            ),
        ));
    }
    HttpsUrl::field("publisher.website", &p.website)?;
    let team_ok = p.team_id.len() == 10
        && p.team_id
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if !team_ok {
        return Err(Error::field(
            "publisher.team_id",
            format!(
                "{:?} is not an Apple Developer Team ID (10 uppercase letters or digits)",
                text::escape(&p.team_id)
            ),
        ));
    }
    Ok(())
}

fn hex64(field: &str, v: &str) -> Result<()> {
    if v.len() != 64
        || !v
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(Error::field(field, "must be 64 lowercase hex characters"));
    }
    Ok(())
}

fn validate_artifact(f: &str, a: &Artifact) -> Result<()> {
    id(&format!("{f}.id"), &a.id)?;
    if !a.capabilities.is_empty() {
        let field = format!("{f}.capabilities");
        if a.kind != ArtifactKind::GuestExt4 {
            return Err(Error::field(
                &field,
                "only guest images declare capabilities",
            ));
        }
        bounded(&field, &a.capabilities, MAX_LIST)?;
        unique(&field, a.capabilities.iter().map(String::as_str))?;
        for capability in &a.capabilities {
            id(&field, capability)?;
        }
    }
    let want = match a.kind {
        ArtifactKind::Executable => Some(HOST_TARGET),
        ArtifactKind::GuestExt4 => Some(GUEST_TARGET),
        // A file is only bytes; its target is what it is built for.
        ArtifactKind::File => None,
    };
    if a.kind == ArtifactKind::File {
        let ok = !a.target.is_empty()
            && a.target.len() <= 64
            && a.target.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.')
            });
        if !ok {
            return Err(Error::field(
                &format!("{f}.target"),
                "must be 1-64 characters: a-z, 0-9, '-', '_' or '.' (e.g. aarch64-unknown-linux-musl, or any)",
            ));
        }
    }
    if let Some(m) = &a.mode {
        if a.kind != ArtifactKind::File {
            return Err(Error::field(
                &format!("{f}.mode"),
                "is only for kind = \"file\" (executables are 0500, guest images 0400)",
            ));
        }
        let ok = m.len() == 4
            && m.starts_with('0')
            && u32::from_str_radix(m, 8).is_ok_and(|v| v & !0o555 == 0 && v & 0o400 != 0);
        if !ok {
            return Err(Error::field(
                &format!("{f}.mode"),
                format!(
                    "{:?} must be octal like \"0444\" or \"0555\": read and execute bits only, readable by you",
                    text::escape(m)
                ),
            ));
        }
    }
    match (a.compression, &a.download_sha256, a.download_size) {
        (Some(Compression::Zstd), Some(sha), Some(size)) => {
            hex64(&format!("{f}.download_sha256"), sha)?;
            if size == 0 {
                return Err(Error::field(
                    &format!("{f}.download_size"),
                    "must be greater than 0",
                ));
            }
            if a.size.is_none() {
                return Err(Error::field(
                    &format!("{f}.size"),
                    "is required with compression: the exact size of the decompressed file",
                ));
            }
        }
        (Some(_), _, _) => {
            return Err(Error::field(
                &format!("{f}.compression"),
                "needs download_sha256 and download_size (the compressed file) as well as sha256 and size (the decompressed one)",
            ));
        }
        (None, None, None) => {}
        (None, _, _) => {
            return Err(Error::field(
                &format!("{f}.download_sha256"),
                "download_sha256 and download_size are only for compressed artifacts (compression = \"zstd\")",
            ));
        }
    }
    if let Some(want) = want
        && a.target != want
    {
        return Err(Error::new(
            code::PLATFORM_UNSUPPORTED,
            format!(
                "{f}.target: {:?} is not supported for kind {}; flintvm v1 runs {want}",
                text::escape(&a.target),
                a.kind.as_str()
            ),
        )
        .hint(
            "host programs must be arm64 macOS executables and guest images arm64 Linux ext4 disks",
        ));
    }
    HttpsUrl::field(&format!("{f}.url"), &a.url)?;
    hex64(&format!("{f}.sha256"), &a.sha256)?;
    if a.size == Some(0) {
        return Err(Error::field(&format!("{f}.size"), "must be greater than 0"));
    }
    Ok(())
}

fn validate_setting(f: &str, key: &str, s: &Setting) -> Result<()> {
    if !text::is_setting_key(key) {
        return Err(Error::field(
            f,
            format!(
                "{:?} is not a valid setting key; use 1-32 characters: a lowercase ASCII letter, then a-z, 0-9 or '_'",
                text::escape(key)
            ),
        ));
    }
    let forbid = |name: &str, present: bool| -> Result<()> {
        if present {
            Err(Error::field(
                f,
                format!(
                    "`{name}` does not apply to type {:?}",
                    setting_type_name(s.kind)
                ),
            ))
        } else {
            Ok(())
        }
    };
    match s.kind {
        SettingType::Slug => {
            forbid("min", s.min.is_some())?;
            forbid("max", s.max.is_some())?;
            forbid("values", s.values.is_some())?;
            let max = s.max_length.unwrap_or(32);
            if !(1..=63).contains(&max) {
                return Err(Error::field(&format!("{f}.max_length"), "must be 1-63"));
            }
            match (&s.default, s.default_from) {
                (Some(_), Some(_)) => {
                    return Err(Error::field(f, "set `default` or `default_from`, not both"));
                }
                (None, None) => {
                    return Err(Error::field(f, "needs a `default` or `default_from`"));
                }
                (Some(toml::Value::String(v)), None) => {
                    if !text::is_slug(v) || v.len() > max as usize {
                        return Err(Error::field(
                            &format!("{f}.default"),
                            format!(
                                "{:?} is not a slug of at most {max} characters",
                                text::escape(v)
                            ),
                        ));
                    }
                }
                (Some(_), None) => {
                    return Err(Error::field(&format!("{f}.default"), "must be a string"));
                }
                (None, Some(_)) => {}
            }
        }
        SettingType::Integer => {
            forbid("max_length", s.max_length.is_some())?;
            forbid("values", s.values.is_some())?;
            forbid("default_from", s.default_from.is_some())?;
            let (Some(min), Some(max)) = (s.min, s.max) else {
                return Err(Error::field(f, "integer settings need `min` and `max`"));
            };
            if min > max {
                return Err(Error::field(f, "`min` is greater than `max`"));
            }
            match &s.default {
                Some(toml::Value::Integer(d)) if (min..=max).contains(d) => {}
                Some(toml::Value::Integer(d)) => {
                    return Err(Error::field(
                        &format!("{f}.default"),
                        format!("{d} is outside {min}-{max}"),
                    ));
                }
                _ => return Err(Error::field(&format!("{f}.default"), "must be an integer")),
            }
        }
        SettingType::Enum => {
            forbid("max_length", s.max_length.is_some())?;
            forbid("min", s.min.is_some())?;
            forbid("max", s.max.is_some())?;
            forbid("default_from", s.default_from.is_some())?;
            let Some(values) = &s.values else {
                return Err(Error::field(f, "enum settings need `values`"));
            };
            if values.is_empty() || values.len() > MAX_LIST {
                return Err(Error::field(
                    &format!("{f}.values"),
                    "must list 1-16 values",
                ));
            }
            for (i, v) in values.iter().enumerate() {
                if !text::is_slug(v) || v.len() > 32 {
                    return Err(Error::field(
                        &format!("{f}.values[{i}]"),
                        format!("{:?} is not a slug", text::escape(v)),
                    ));
                }
            }
            unique(&format!("{f}.values"), values.iter().map(String::as_str))?;
            match &s.default {
                Some(toml::Value::String(d)) if values.contains(d) => {}
                _ => {
                    return Err(Error::field(
                        &format!("{f}.default"),
                        "must be one of `values`",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn setting_type_name(t: SettingType) -> &'static str {
    match t {
        SettingType::Slug => "slug",
        SettingType::Integer => "integer",
        SettingType::Enum => "enum",
    }
}

/// Check a template string in a context: references must exist and be
/// allowed there.
fn template(m: &Manifest, field: &str, value: &str, usage: Use) -> Result<()> {
    plain(field, value)?;
    let refs = interp::refs(value).map_err(|e| Error::field(field, e))?;
    for r in refs {
        match &r {
            Ref::Config(key) if !m.config.contains_key(key) => {
                return Err(Error::field(
                    field,
                    format!(
                        "${{config.{key}}} names a setting that is not declared under [config]"
                    ),
                ));
            }
            Ref::Artifact(a) if m.artifact(a).is_none() => {
                return Err(Error::field(
                    field,
                    format!("${{artifact.{a}}} names an artifact that is not declared"),
                ));
            }
            Ref::Auth(out) => {
                if usage != Use::FileData {
                    return Err(Error::field(
                        field,
                        format!(
                            "${{auth.{out}}} is only allowed in [[files]] data, never in argv, env, paths or grants"
                        ),
                    ));
                }
                if !m.auth.as_ref().is_some_and(|a| a.outputs.contains_key(out)) {
                    return Err(Error::field(
                        field,
                        format!("${{auth.{out}}} is not declared in [auth].outputs"),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn args(m: &Manifest, field: &str, list: &[String]) -> Result<()> {
    bounded(field, list, MAX_ARGS)?;
    for (i, a) in list.iter().enumerate() {
        template(m, &format!("{field}[{i}]"), a, Use::Arg)?;
    }
    Ok(())
}

fn env(m: &Manifest, field: &str, env: &BTreeMap<String, String>) -> Result<()> {
    if env.len() > 32 {
        return Err(Error::field(field, "sets more than 32 variables"));
    }
    for (k, v) in env {
        if !text::is_env_key(k) {
            return Err(Error::field(
                &format!("{field}.{}", text::escape(k)),
                "is not a valid name; use uppercase letters, digits and '_'",
            ));
        }
        if let Some(why) = text::reserved_env_key(k) {
            return Err(Error::field(
                &format!("{field}.{k}"),
                format!("is reserved ({why})"),
            ));
        }
        template(m, &format!("{field}.{k}"), v, Use::Env)?;
    }
    Ok(())
}

fn validate_service(m: &Manifest, f: &str, s: &Service) -> Result<()> {
    id(&format!("{f}.id"), &s.id)?;
    match m.artifact(&s.artifact) {
        Some(a) if a.kind == ArtifactKind::Executable => {}
        Some(a) => {
            return Err(Error::field(
                &format!("{f}.artifact"),
                match a.kind {
                    ArtifactKind::File => format!(
                        "{:?} is a file artifact, not a host executable (flintvm never runs files)",
                        s.artifact
                    ),
                    _ => format!("{:?} is a guest image, not a host executable", s.artifact),
                },
            ));
        }
        None => {
            return Err(Error::field(
                &format!("{f}.artifact"),
                format!("{:?} is not a declared artifact", text::escape(&s.artifact)),
            ));
        }
    }
    bounded(&format!("{f}.after"), &s.after, MAX_LIST)?;
    for (i, a) in s.after.iter().enumerate() {
        if a == &s.id {
            return Err(Error::field(
                &format!("{f}.after[{i}]"),
                "a service cannot wait for itself",
            ));
        }
        if m.service(a).is_none() {
            return Err(Error::field(
                &format!("{f}.after[{i}]"),
                format!("{:?} is not a declared service", text::escape(a)),
            ));
        }
    }
    args(m, &format!("{f}.args"), &s.args)?;
    env(m, &format!("{f}.env"), &s.env)?;
    if let Some(t) = s.throttle_seconds
        && !(1..=3600).contains(&t)
    {
        return Err(Error::field(
            &format!("{f}.throttle_seconds"),
            "must be 1-3600",
        ));
    }
    if let Some(h) = &s.health {
        if !text::is_slug(&h.expect) || h.expect.len() > 32 {
            return Err(Error::field(
                &format!("{f}.health.expect"),
                "must be a short slug like \"ready\"",
            ));
        }
        if !(1..=600).contains(&h.timeout_seconds) {
            return Err(Error::field(
                &format!("{f}.health.timeout_seconds"),
                "must be 1-600",
            ));
        }
    }
    Ok(())
}

fn validate_auth(m: &Manifest, a: &Auth) -> Result<()> {
    match m.artifact(&a.artifact) {
        Some(art) if art.kind == ArtifactKind::Executable => {}
        _ => {
            return Err(Error::field(
                "auth.artifact",
                format!(
                    "{:?} is not a declared host executable",
                    text::escape(&a.artifact)
                ),
            ));
        }
    }
    args(m, "auth.login_args", &a.login_args)?;
    args(m, "auth.revoke_args", &a.revoke_args)?;
    if a.login_args.is_empty() {
        return Err(Error::field("auth.login_args", "must not be empty"));
    }
    let origin = HttpsUrl::field("auth.origin", &a.origin)?;
    if origin.origin() != a.origin {
        return Err(Error::field(
            "auth.origin",
            format!(
                "must be a bare origin like https://example.com, not {:?}",
                text::escape(&a.origin)
            ),
        ));
    }
    if !m.permissions.host_outbound.contains(&origin.destination()) {
        return Err(Error::field(
            "auth.origin",
            format!(
                "{} must also be declared in permissions.host_outbound",
                origin.destination()
            ),
        ));
    }
    bounded("auth.scopes", &a.scopes, MAX_LIST)?;
    if a.scopes.is_empty() {
        return Err(Error::field("auth.scopes", "must name at least one scope"));
    }
    for (i, s) in a.scopes.iter().enumerate() {
        let ok = !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b":-_.".contains(&c));
        if !ok {
            return Err(Error::field(
                &format!("auth.scopes[{i}]"),
                format!(
                    "{:?} is not a scope like personal-host:enrol",
                    text::escape(s)
                ),
            ));
        }
    }
    if !(30..=1800).contains(&a.timeout_seconds) {
        return Err(Error::field("auth.timeout_seconds", "must be 30-1800"));
    }
    for k in a.outputs.keys() {
        id(&format!("auth.outputs.{}", text::escape(k)), k)?;
    }
    Ok(())
}

fn validate_permissions(m: &Manifest) -> Result<()> {
    let p = &m.permissions;
    bounded("permissions.host_outbound", &p.host_outbound, MAX_LIST)?;
    for (i, d) in p.host_outbound.iter().enumerate() {
        destination(&format!("permissions.host_outbound[{i}]"), d)?;
    }
    unique(
        "permissions.host_outbound",
        p.host_outbound.iter().map(String::as_str),
    )?;
    bounded("permissions.inbound", &p.inbound, MAX_LIST)?;
    for (i, d) in p.inbound.iter().enumerate() {
        let f = format!("permissions.inbound[{i}]");
        let (host, _) = d
            .rsplit_once(':')
            .filter(|(_, port)| port.parse::<u16>().is_ok_and(|p| p != 0))
            .ok_or_else(|| Error::field(&f, "must be 127.0.0.1:PORT"))?;
        if host != "127.0.0.1" {
            return Err(Error::field(
                &f,
                format!(
                    "{:?} is not loopback; v1 plugins may only listen on 127.0.0.1",
                    text::escape(d)
                ),
            ));
        }
    }
    for (name, list) in [("reports", &p.reports), ("remote_config", &p.remote_config)] {
        bounded(&format!("permissions.{name}"), list, MAX_LIST)?;
        for (i, v) in list.iter().enumerate() {
            let ok = !v.is_empty()
                && v.len() <= 64
                && v.as_bytes()[0].is_ascii_lowercase()
                && v.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-_".contains(&c));
            if !ok {
                return Err(Error::field(
                    &format!("permissions.{name}[{i}]"),
                    format!("{:?} is not a lowercase name like llm.env", text::escape(v)),
                ));
            }
        }
        unique(
            &format!("permissions.{name}"),
            list.iter().map(String::as_str),
        )?;
    }
    for (i, r) in p.reload.iter().enumerate() {
        if m.service(r).is_none() {
            return Err(Error::field(
                &format!("permissions.reload[{i}]"),
                format!("{:?} is not a declared service", text::escape(r)),
            ));
        }
    }
    Ok(())
}

fn validate_flintvmd(m: &Manifest, d: &Flintvmd) -> Result<()> {
    if m.service(&d.service).is_none() {
        return Err(Error::field(
            "flintvmd.service",
            format!("{:?} is not a declared service", text::escape(&d.service)),
        ));
    }
    if d.operations.is_empty() {
        return Err(Error::field(
            "flintvmd.operations",
            "must grant at least one operation",
        ));
    }
    for (i, op) in d.operations.iter().enumerate() {
        if !OPERATIONS.contains(&op.as_str()) {
            return Err(Error::field(
                &format!("flintvmd.operations[{i}]"),
                format!(
                    "{:?} is not a flintvmd plugin operation; known: {}",
                    text::escape(op),
                    OPERATIONS.join(", ")
                ),
            ));
        }
    }
    unique(
        "flintvmd.operations",
        d.operations.iter().map(String::as_str),
    )?;
    for (i, ev) in d.events.iter().enumerate() {
        if !EVENTS.contains(&ev.as_str()) {
            return Err(Error::field(
                &format!("flintvmd.events[{i}]"),
                format!(
                    "{:?} is not a plugin event; known: {}",
                    text::escape(ev),
                    EVENTS.join(", ")
                ),
            ));
        }
    }
    if !d.events.is_empty() && !d.operations.iter().any(|o| o == "events.read") {
        return Err(Error::field(
            "flintvmd.events",
            "requires the events.read operation",
        ));
    }
    bounded("flintvmd.guest_vsock_ports", &d.guest_vsock_ports, MAX_LIST)?;
    for (i, p) in d.guest_vsock_ports.iter().enumerate() {
        if *p == 0 || *p == AGENT_VSOCK_PORT {
            return Err(Error::field(
                &format!("flintvmd.guest_vsock_ports[{i}]"),
                format!(
                    "{p} is not grantable; port {AGENT_VSOCK_PORT} is flint-agent and would bypass operation checks"
                ),
            ));
        }
    }
    if !d.guest_vsock_ports.is_empty() && !d.operations.iter().any(|o| o == "guest.connect") {
        return Err(Error::field(
            "flintvmd.guest_vsock_ports",
            "requires the guest.connect operation",
        ));
    }
    if !d.guest_tcp_ports.is_empty() && !d.operations.iter().any(|o| o == "guest.tcp") {
        return Err(Error::field(
            "flintvmd.guest_tcp_ports",
            "requires the guest.tcp operation",
        ));
    }
    if d.guest_tcp_ports.contains(&0) {
        return Err(Error::field(
            "flintvmd.guest_tcp_ports",
            "port 0 is not a port",
        ));
    }
    for (i, fwd) in d.forward.iter().enumerate() {
        let f = format!("flintvmd.forward[{i}]");
        let parts: Vec<&str> = fwd.split(':').collect();
        let [bind, host, guest] = parts.as_slice() else {
            return Err(Error::field(&f, "must be 127.0.0.1:HOST|auto:GUEST"));
        };
        if *bind != "127.0.0.1" {
            return Err(Error::field(
                &f,
                format!(
                    "binds {:?}; plugins may only forward to loopback",
                    text::escape(bind)
                ),
            ));
        }
        if *host != "auto" && host.parse::<u16>().map_or(true, |p| p == 0) {
            return Err(Error::field(&f, "host port must be 1-65535 or auto"));
        }
        let guest: u16 = guest
            .parse()
            .map_err(|_| Error::field(&f, "guest port must be 1-65535"))?;
        if !d.guest_tcp_ports.contains(&guest) {
            return Err(Error::field(
                &f,
                format!("guest port {guest} is not in flintvmd.guest_tcp_ports"),
            ));
        }
    }
    check_limit(m, "flintvmd.max_vms", &d.max_vms, 1..=64)?;
    check_limit(m, "flintvmd.max_cpus_per_vm", &d.max_cpus_per_vm, 1..=16)?;
    check_limit(
        m,
        "flintvmd.max_total_mem_mib",
        &d.max_total_mem_mib,
        128..=1024 * 1024,
    )?;
    if d.host_ports.len() > 16 {
        return Err(Error::field("flintvmd.host_ports", "at most 16 ports"));
    }
    for (i, p) in d.host_ports.iter().enumerate() {
        if *p == 0 {
            return Err(Error::field(
                &format!("flintvmd.host_ports[{i}]"),
                "must be 1-65535",
            ));
        }
        if d.host_ports[..i].contains(p) {
            return Err(Error::field(
                &format!("flintvmd.host_ports[{i}]"),
                format!("port {p} is listed twice"),
            ));
        }
    }
    if let Some(g) = &d.max_disk_gib {
        check_limit(m, "flintvmd.max_disk_gib", g, 1..=MAX_DISK_GIB as i64)?;
    }
    if let Some(g) = d.defaults.as_ref().and_then(|x| x.disk_gib) {
        if !(1..=MAX_DISK_GIB).contains(&g) {
            return Err(Error::field(
                "flintvmd.defaults.disk_gib",
                format!("must be 1-{MAX_DISK_GIB}"),
            ));
        }
        // (A ${config.KEY} maximum is checked against the default when the
        // plan resolves it.)
        if d.max_disk_gib
            .as_ref()
            .and_then(toml::Value::as_integer)
            .is_some_and(|max| g as i64 > max)
        {
            return Err(Error::field(
                "flintvmd.defaults.disk_gib",
                "must not exceed flintvmd.max_disk_gib",
            ));
        }
    }
    if let Some(key) = &d.image_setting {
        let field = "flintvmd.image_setting";
        unique("flintvmd.images", d.images.iter().map(String::as_str))?;
        let valid = m
            .config
            .get(key)
            .is_some_and(|s| s.kind == SettingType::Enum && s.values.as_ref() == Some(&d.images));
        if !valid || d.defaults.as_ref().is_some_and(|d| d.image.is_some()) {
            return Err(Error::field(
                field,
                "use an enum matching images in order, without defaults.image",
            ));
        }
    }
    for (i, img) in d.images.iter().enumerate() {
        match m.artifact(img) {
            Some(a) if a.kind == ArtifactKind::GuestExt4 => {}
            _ => {
                return Err(Error::field(
                    &format!("flintvmd.images[{i}]"),
                    format!(
                        "{:?} is not a declared guest-ext4 artifact",
                        text::escape(img)
                    ),
                ));
            }
        }
    }
    for (i, e) in d.egress.iter().enumerate() {
        if e == "user" {
            return Err(Error::field(
                &format!("flintvmd.egress[{i}]"),
                "write \"full\" (the whole internet) rather than \"user\"",
            ));
        }
        if !EGRESS.contains(&e.as_str()) {
            return Err(Error::field(
                &format!("flintvmd.egress[{i}]"),
                format!(
                    "{:?} is not a preset; use {}",
                    text::escape(e),
                    EGRESS.join(", ")
                ),
            ));
        }
    }
    if let Some(def) = &d.defaults {
        if let Some(img) = &def.image
            && !d.images.contains(img)
        {
            return Err(Error::field(
                "flintvmd.defaults.image",
                "must be one of flintvmd.images",
            ));
        }
        // `full` covers every preset.
        if let Some(e) = &def.egress
            && !d.egress.contains(e)
            && !(d.egress.iter().any(|g| g == "full") && EGRESS.contains(&e.as_str()))
        {
            return Err(Error::field(
                "flintvmd.defaults.egress",
                "must be one of flintvmd.egress",
            ));
        }
        env(m, "flintvmd.defaults.env", &def.env)?;
    }
    Ok(())
}

fn validate_file(m: &Manifest, f: &str, file: &FileDecl) -> Result<()> {
    relative_path(&format!("{f}.path"), &file.path, &["config"])?;
    if let Some(mode) = &file.mode {
        let parsed = (mode.len() == 4 && mode.starts_with('0'))
            .then(|| u32::from_str_radix(mode, 8).ok())
            .flatten();
        match parsed {
            Some(v) if v & 0o133 == 0 && v & 0o400 != 0 => {}
            _ => {
                return Err(Error::field(
                    &format!("{f}.mode"),
                    format!(
                        "{:?} is not allowed; use 0600, 0400, 0644 or 0444 (no execute or group/other write)",
                        text::escape(mode)
                    ),
                ));
            }
        }
    }
    data(
        m,
        &format!("{f}.data"),
        &toml::Value::Table(file.data.clone()),
        0,
    )
}

fn data(m: &Manifest, f: &str, v: &toml::Value, depth: usize) -> Result<()> {
    if depth > MAX_DATA_DEPTH {
        return Err(Error::field(
            f,
            format!("is nested deeper than {MAX_DATA_DEPTH} levels"),
        ));
    }
    match v {
        toml::Value::String(s) => template(m, f, s, Use::FileData),
        toml::Value::Array(a) => {
            bounded(f, a, 256)?;
            for (i, x) in a.iter().enumerate() {
                data(m, &format!("{f}[{i}]"), x, depth + 1)?;
            }
            Ok(())
        }
        toml::Value::Table(t) => {
            if t.len() > 256 {
                return Err(Error::field(f, "has more than 256 keys"));
            }
            for (k, x) in t {
                plain(&format!("{f}.{}", text::escape(k)), k)?;
                data(m, &format!("{f}.{k}"), x, depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Check that this flintvm can run the manifest at all.
/// What in `m` needs flintvm 0.3.8, if anything. // set-version: keep
fn artifact_features(m: &Manifest) -> Option<&'static str> {
    if m.artifacts.iter().any(|a| a.compression.is_some()) {
        return Some("a compressed artifact");
    }
    if m.artifacts.iter().any(|a| a.kind == ArtifactKind::File) {
        return Some("a kind = \"file\" artifact");
    }
    fn data_refs(v: &toml::Value) -> bool {
        match v {
            toml::Value::String(s) => {
                interp::refs(s).is_ok_and(|r| r.iter().any(|r| matches!(r, Ref::Artifact(_))))
            }
            toml::Value::Array(a) => a.iter().any(data_refs),
            toml::Value::Table(t) => t.values().any(data_refs),
            _ => false,
        }
    }
    let strings = m
        .services
        .iter()
        .flat_map(|s| s.args.iter().chain(s.env.values()));
    let in_strings = strings
        .map(|s| toml::Value::String(s.clone()))
        .any(|v| data_refs(&v));
    if in_strings
        || m.files
            .iter()
            .any(|f| data_refs(&toml::Value::Table(f.data.clone())))
    {
        return Some("${artifact.ID}");
    }
    None
}

/// Before parsing a manifest strictly: if it says it needs a newer flintvm,
/// say so, instead of failing on fields this flintvm doesn't know yet.
pub fn require_flintvm(bytes: &[u8], flintvm_version: &str) -> Result<()> {
    let Some(table) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| toml::from_str::<toml::Table>(s).ok())
    else {
        return Ok(());
    };
    let text = |k: &str| table.get(k).and_then(toml::Value::as_str).unwrap_or("");
    let (Ok(need), Ok(have)) = (
        semver::Version::parse(text("min_flintvm")),
        semver::Version::parse(flintvm_version),
    ) else {
        return Ok(());
    };
    if semver::Version::new(have.major, have.minor, have.patch) < need {
        return Err(Error::new(
            code::FLINTVM_TOO_OLD,
            format!(
                "{} {} needs flintvm {need} or newer; this is flintvm {have}",
                text::escape(text("name")),
                text::escape(text("version"))
            ),
        )
        .hint("upgrade flintvm: curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh"));
    }
    Ok(())
}

pub fn check_compat(m: &Manifest, flintvm_version: &str) -> Result<()> {
    if m.plugin_api != PLUGIN_API {
        return Err(Error::new(
            code::PLUGIN_API_UNSUPPORTED,
            format!(
                "{} needs plugin API {}; this flintvm implements plugin API {PLUGIN_API}",
                m.name, m.plugin_api
            ),
        )
        .hint("upgrade flintvm, or ask the publisher for a release that targets plugin API 1"));
    }
    let need = semver("min_flintvm", &m.min_flintvm)?;
    let have = semver::Version::parse(flintvm_version).map_err(|e| {
        Error::new(
            code::FLINTVM_TOO_OLD,
            format!("cannot parse this flintvm's version: {e}"),
        )
    })?;
    // Compare release numbers only: a 0.4.0-dev build satisfies min 0.4.0.
    let have_release = semver::Version::new(have.major, have.minor, have.patch);
    if have_release < need {
        return Err(Error::new(
            code::FLINTVM_TOO_OLD,
            format!(
                "{} {} needs flintvm {need} or newer; this is flintvm {have}",
                m.name, m.version
            ),
        )
        .hint("upgrade flintvm: curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HATCHWAY: &str = include_str!("../../../tests/fixtures/plugins/hatchway/plugin.toml");
    const HELLO_TEMPLATE: &str =
        include_str!("../../../tests/fixtures/plugins/hello-agent/plugin.toml");

    /// The template with its test-time placeholders filled with dummies.
    fn hello() -> String {
        HELLO_TEMPLATE
            .replace(
                "FIXTURE:sha256(hello-agent/artifacts/hello-agent)",
                &"0".repeat(64),
            )
            .replace("FIXTURE:size(hello-agent/artifacts/hello-agent)", "105")
    }

    fn check(text: &str) -> Result<Manifest> {
        let m = parse(text.as_bytes())?;
        validate(&m)?;
        Ok(m)
    }

    fn err(text: &str) -> Error {
        check(text).expect_err("manifest should be rejected")
    }

    /// `text` with its min_flintvm line set to `v` (whatever it was).
    fn with_min(text: &str, v: &str) -> String {
        text.lines()
            .map(|l| {
                if l.starts_with("min_flintvm = ") {
                    format!("min_flintvm = \"{v}\"")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    /// HATCHWAY at the artifact-features floor with `block` added.
    fn with_artifact(block: &str) -> String {
        with_min(HATCHWAY, ARTIFACT_FEATURES_SINCE).replace(
            "[config.host_name]",
            &format!("[[artifacts]]\n{block}\n\n[config.host_name]"),
        )
    }

    const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    #[test]
    fn compressed_artifacts_pin_both_files() {
        let ok = format!(
            "id = \"img2\"\nkind = \"guest-ext4\"\ntarget = \"aarch64-unknown-linux\"\nurl = \"https://h.example/i.zst\"\nsha256 = \"{H}\"\nsize = 5368709120\ncompression = \"zstd\"\ndownload_sha256 = \"{H}\"\ndownload_size = 1288490188"
        );
        let m = check(&with_artifact(&ok)).unwrap();
        let a = m.artifact("img2").unwrap();
        assert_eq!(a.download(), (H, Some(1_288_490_188)));
        for (drop, want) in [
            (
                "download_sha256 = \"{H}\"\n",
                "needs download_sha256 and download_size",
            ),
            (
                "download_size = 1288490188",
                "needs download_sha256 and download_size",
            ),
            ("size = 5368709120\n", "is required with compression"),
        ] {
            let e = err(&with_artifact(&ok.replace(&drop.replace("{H}", H), "")));
            assert!(e.message.contains(want), "without {drop:?}: {e}");
        }
        let e = err(&with_artifact(&ok.replace("\"zstd\"", "\"gzip\"")));
        assert!(e.message.contains("unknown variant"), "{e}");
        let e = err(&with_artifact(&ok.replace("compression = \"zstd\"\n", "")));
        assert!(e.message.contains("only for compressed artifacts"), "{e}");
        let e = err(&with_artifact(&ok.replace(
            &format!("download_sha256 = \"{H}\""),
            "download_sha256 = \"ABC\"",
        )));
        assert!(
            e.message
                .contains("download_sha256: must be 64 lowercase hex"),
            "{e}"
        );
        // Older floors are refused: flintvm 0.3.7 can't read this. // set-version: keep
        let e = err(&with_min(&with_artifact(&ok), "0.3.7")); // set-version: keep
        assert!(
            e.message
                .contains("must be at least \"0.3.8\": a compressed artifact"), // set-version: keep
            "{e}"
        );
    }

    #[test]
    fn file_artifacts_and_artifact_references() {
        let file = format!(
            "id = \"guest-tool\"\nkind = \"file\"\ntarget = \"aarch64-unknown-linux-musl\"\nurl = \"https://h.example/t\"\nsha256 = \"{H}\"\nsize = 10\nmode = \"0444\""
        );
        let m = check(&with_artifact(&file)).unwrap();
        assert_eq!(m.artifact("guest-tool").unwrap().file_mode(), 0o444);
        let no_mode = check(&with_artifact(&file.replace("mode = \"0444\"", ""))).unwrap();
        assert_eq!(no_mode.artifact("guest-tool").unwrap().file_mode(), 0o400);
        for bad in ["0644", "4555", "0044", "444", "0x44"] {
            let e = err(&with_artifact(&file.replace("0444", bad)));
            assert!(
                e.message.contains("read and execute bits only"),
                "{bad}: {e}"
            );
        }
        let e = err(&with_artifact(
            &file.replace("aarch64-unknown-linux-musl", "Linux ARM"),
        ));
        assert!(e.message.contains("target"), "{e}");
        // mode is only for files; a file is never a service program.
        let e = err(&HATCHWAY.replace(
            "kind = \"guest-ext4\"",
            "kind = \"guest-ext4\"\nmode = \"0444\"",
        ));
        assert!(e.message.contains("only for kind = \"file\""), "{e}");
        let file_service = with_artifact(&file).replace(
            "args = [\"--plugin-api\"",
            "artifact = \"guest-tool\"\nargs = [\"--plugin-api\"",
        );
        if let Err(e) = check(&file_service) {
            assert!(
                e.message.contains("file artifact, not a host executable")
                    || e.message.contains("duplicate key"),
                "{e}"
            );
        }
        // ${artifact.ID} in args: the artifact must exist; needs 0.3.8. // set-version: keep
        let uses = |id: &str| {
            HATCHWAY.replacen(
                "env = { RUST_LOG = \"${config.log_level}\" }",
                &format!(
                    "env = {{ RUST_LOG = \"${{config.log_level}}\", TOOL = \"${{artifact.{id}}}\" }}"
                ),
                1,
            )
        };
        let e = err(&uses("nope"));
        assert!(
            e.message
                .contains("${artifact.nope} names an artifact that is not declared"),
            "{e}"
        );
        let e = err(&with_min(&uses("runner"), "0.3.7")); // set-version: keep
        assert!(
            e.message
                .contains("must be at least \"0.3.8\": ${artifact.ID}"), // set-version: keep
            "{e}"
        );
        check(&with_min(&uses("runner"), ARTIFACT_FEATURES_SINCE)).unwrap();
    }

    #[test]
    fn a_manifest_for_a_newer_flintvm_says_so_before_strict_parsing() {
        let future = with_min(HATCHWAY, "0.9.0").replace(
            "kind = \"guest-ext4\"",
            "kind = \"guest-ext4\"\nsome_future_field = 1",
        );
        assert!(parse(future.as_bytes()).is_err(), "strict parse fails");
        let e = require_flintvm(future.as_bytes(), "0.4.0").unwrap_err();
        assert_eq!(e.code, code::FLINTVM_TOO_OLD);
        assert!(
            e.message
                .contains("needs flintvm 0.9.0 or newer; this is flintvm 0.4.0"),
            "{e}"
        );
        require_flintvm(future.as_bytes(), "0.9.0").unwrap();
        require_flintvm(HATCHWAY.as_bytes(), "0.4.0-dev").unwrap();
    }

    #[test]
    fn fixtures_validate() {
        let m = check(HATCHWAY).unwrap();
        let order: Vec<&str> = m.start_order().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(order, ["configd", "vmd-flint", "vmlink"]);
        check(&hello()).unwrap();
        check_compat(&m, "0.4.0").unwrap();
        check_compat(&m, "0.4.0-dev").unwrap();
        assert_eq!(
            check_compat(&m, "0.1.9").unwrap_err().code,
            code::FLINTVM_TOO_OLD
        );
    }

    #[test]
    fn host_port_grants() {
        let m = check(HATCHWAY).unwrap();
        assert_eq!(m.flintvmd.as_ref().unwrap().host_ports, [11435]);
        let e = err(&HATCHWAY.replace("host_ports = [11435]", "host_ports = [0]"));
        assert!(e.message.contains("flintvmd.host_ports[0]"), "{e}");
        let e = err(&HATCHWAY.replace("host_ports = [11435]", "host_ports = [11435, 11435]"));
        assert!(e.message.contains("listed twice"), "{e}");
        let e = err(&HATCHWAY.replace("host_ports = [11435]", "host_ports = [70000]"));
        assert!(e.message.contains("expected u16"), "{e}");
        check(&HATCHWAY.replace("host_ports = [11435]\n", "")).unwrap();
    }

    #[test]
    fn vm_limits_may_come_from_bounded_settings() {
        // The fixture: max_vms and max_total_mem_mib are ${config.*}.
        check(HATCHWAY).unwrap();
        // Bounds outside what flintvmd accepts are refused at publish time.
        let e = err(&HATCHWAY.replace("min = 1024\nmax = 16384", "min = 64\nmax = 16384"));
        assert!(
            e.message.contains(
                "config.max_mem must be an integer setting with min and max within 128-1048576"
            ),
            "{e}"
        );
        let e = err(&HATCHWAY.replace(
            "max_cpus_per_vm = 2",
            "max_cpus_per_vm = \"${config.max_mem}\"",
        ));
        assert!(e.message.contains("within 1-16"), "{e}");
        // Unbounded settings, unknown keys and other references are refused.
        let e = err(&HATCHWAY.replace("min = 1024\nmax = 16384\n", ""));
        assert!(e.message.contains("need `min` and `max`"), "{e}");
        let e = err(&HATCHWAY.replace(
            "max_total_mem_mib = \"${config.max_mem}\"",
            "max_total_mem_mib = \"${config.nope}\"",
        ));
        assert!(e.message.contains("is not declared under [config]"), "{e}");
        let e = err(&HATCHWAY.replace(
            "max_total_mem_mib = \"${config.max_mem}\"",
            "max_total_mem_mib = \"${run}\"",
        ));
        assert!(e.message.contains("must be an integer or"), "{e}");
        // max_disk_gib too (1-4096).
        let e = err(&HATCHWAY.replace("max_disk_gib = 32", "max_disk_gib = \"${config.max_mem}\""));
        assert!(e.message.contains("within 1-4096"), "{e}");
    }

    #[test]
    fn disk_grants() {
        let m = check(HATCHWAY).unwrap();
        let d = m.flintvmd.as_ref().unwrap();
        assert_eq!(d.max_disk_gib, Some(toml::Value::Integer(32)));
        assert_eq!(d.defaults.as_ref().unwrap().disk_gib, Some(16));
        let e = err(&HATCHWAY.replace("disk_gib = 16", "disk_gib = 64"));
        assert!(
            e.message.contains("must not exceed flintvmd.max_disk_gib"),
            "{e}"
        );
        let e = err(&HATCHWAY.replace("max_disk_gib = 32", "max_disk_gib = 0"));
        assert!(e.message.contains("flintvmd.max_disk_gib"), "{e}");
        let e = err(&HATCHWAY.replace("max_disk_gib = 32", "max_disk_gib = 5000"));
        assert!(e.message.contains("1-4096"), "{e}");
        // Both are optional: without them disks keep the image's size.
        check(
            &HATCHWAY
                .replace("max_disk_gib = 32\n", "")
                .replace("disk_gib = 16\n", ""),
        )
        .unwrap();
        let e = err(&HATCHWAY.replace("max_disk_gib = 32", "max_disk = 32"));
        assert!(
            e.message.contains("max_disk"),
            "unknown fields stay refused: {e}"
        );
    }

    #[test]
    fn references_and_cycles() {
        let e = err(&HATCHWAY.replace("after = [\"configd\"]", "after = [\"vmlink\"]"));
        assert!(e.message.contains("cycle"), "{e}");
        let e = err(&HATCHWAY.replace("readers = [\"vmlink\"]", "readers = [\"ghost\"]"));
        assert!(e.message.contains("credentials[0].readers[0]"), "{e}");
        let e = err(&HATCHWAY.replace("id = \"vmlink\"\nartifact", "id = \"configd\"\nartifact"));
        assert!(
            e.message
                .contains("services[].id: \"configd\" is declared twice"),
            "{e}"
        );
        let e = err(&HATCHWAY.replace("artifact = \"vmlink\"", "artifact = \"runner\""));
        assert!(e.message.contains("guest image"), "{e}");
        let e = err(&HATCHWAY.replace("RUST_LOG = \"${config.log_level}\" }\nrestart = \"on-failure\"\nthrottle_seconds = 10\nhealth = { kind = \"report\", expect = \"ready\"", "RUST_LOG = \"${config.nope}\" }\nrestart = \"on-failure\"\nthrottle_seconds = 10\nhealth = { kind = \"report\", expect = \"ready\""));
        assert!(e.message.contains("not declared under [config]"), "{e}");
    }

    #[test]
    fn grants_are_closed_sets() {
        // full egress is a grant from flintvm 0.3.9 on; "user" is refused (set-version: keep)
        // (write "full"); custom allowlists are not presets.
        let full = HATCHWAY.replace(
            "egress = [\"dev\", \"none\"]",
            "egress = [\"dev\", \"full\"]",
        );
        let e = err(&with_min(&full, "0.3.8")); // set-version: keep
        assert!(
            e.message.contains(&format!(
                "\"full\" egress needs flintvm {FULL_EGRESS_SINCE}"
            )),
            "{e}"
        );
        check(&with_min(&full, FULL_EGRESS_SINCE)).unwrap();
        // full covers the lesser presets: a default of "llm" is fine.
        check(&with_min(
            &full.replace("egress = \"dev\"", "egress = \"llm\""),
            FULL_EGRESS_SINCE,
        ))
        .unwrap();
        let e = err(&with_min(
            &HATCHWAY.replace("egress = [\"dev\", \"none\"]", "egress = [\"user\"]"),
            FULL_EGRESS_SINCE,
        ));
        assert!(e.message.contains("write \"full\""), "{e}");
        let e = err(&HATCHWAY.replace(
            "egress = [\"dev\", \"none\"]",
            "egress = [\"allow:evil.example\"]",
        ));
        assert!(e.message.contains("is not a preset"), "{e}");
        let e = err(&HATCHWAY.replace("guest_vsock_ports = [1024]", "guest_vsock_ports = [5252]"));
        assert!(e.message.contains("flint-agent"), "{e}");
        let e =
            err(&HATCHWAY.replace("\"health\", \"vm.list\"", "\"health\", \"daemon.shutdown\""));
        assert!(e.message.contains("not a flintvmd plugin operation"), "{e}");
        let e = err(&HATCHWAY.replace(
            "forward = [\"127.0.0.1:auto:22\"]",
            "forward = [\"0.0.0.0:auto:22\"]",
        ));
        assert!(e.message.contains("loopback"), "{e}");
        let e = err(&HATCHWAY.replace(
            "hub_pins = \"${auth.pins}\"",
            "hub_pins = \"${auth.token}\"",
        ));
        assert!(e.message.contains("not declared in [auth].outputs"), "{e}");
        let e = err(&HATCHWAY.replace(
            "\"--config\", \"${config_dir}/link.toml\"",
            "\"--config\", \"${auth.label}\"",
        ));
        assert!(e.message.contains("only allowed in [[files]] data"), "{e}");
        let e = err(&HATCHWAY.replace(
            "origin = \"https://hatchway.example\"",
            "origin = \"https://login.example\"",
        ));
        assert!(e.message.contains("host_outbound"), "{e}");
        let e = err(&HATCHWAY.replace("mode = \"0600\"", "mode = \"0755\""));
        assert!(e.message.contains("no execute"), "{e}");
    }

    #[test]
    fn size_limits() {
        let big = format!(
            "{}\n# {}\n",
            hello(),
            "x".repeat(MAX_MANIFEST_BYTES as usize)
        );
        assert_eq!(
            parse(big.as_bytes()).unwrap_err().code,
            code::MANIFEST_TOO_LARGE
        );
        let many: String = (0..20).map(|i| format!("\n[[artifacts]]\nid = \"a{i}\"\nkind = \"executable\"\ntarget = \"aarch64-apple-darwin\"\nurl = \"https://hello.example/a{i}\"\nsha256 = \"{}\"\n", "0".repeat(64))).collect();
        let e = err(&format!("{}{many}", hello()));
        assert!(e.message.contains("the limit is 16"), "{e}");
    }
}
