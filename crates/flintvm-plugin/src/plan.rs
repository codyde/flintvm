//! Compile a verified manifest into an install plan: every file, job, argv,
//! env, network destination, VM limit, Keychain item and negative capability,
//! computed from the manifest's typed fields only. Publisher prose
//! (`description`) is carried along for display and never changes a grant.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Error, Result, code};
use crate::index::IndexInfo;
use crate::interp::{self, Piece, Ref};
use crate::manifest::{
    ArtifactKind, DefaultFrom, FileFormat, Health, Manifest, OutputKind, Restart, SettingType,
    Upgrade,
};
use crate::state::Installed;
use crate::text;
use crate::trust::{KeyInfo, PublicKey};

pub const PLAN_SCHEMA: u32 = 1;

/// Darwin `sockaddr_un.sun_path` is 104 bytes including the NUL.
pub const SUN_PATH_MAX: usize = 104;

/// Exactly what a consent digest binds: the signed manifest bytes, the key
/// that verified them and the explicit `--set` values. Every grant in a plan
/// is a pure function of these, and none of them depends on the machine, so
/// one reviewed digest installs the same release identically on every Mac.
/// Paths, the hostname-derived defaults, the launcher path and the URL the
/// bytes came from are deliberately left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Consent {
    pub schema: u32,
    pub name: String,
    pub manifest_sha256: String,
    pub publisher_key: String,
    pub settings: BTreeMap<String, String>,
}

impl Consent {
    /// `sha256:<hex>` of the canonical JSON of this record.
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        format!("sha256:{}", crate::trust::sha256_hex(&bytes))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub plan_schema: u32,
    pub consent: Consent,
    pub plugin: PluginInfo,
    pub publisher: PublisherInfo,
    pub source: SourceInfo,
    pub installed: Installed,
    pub root: String,
    pub files: Vec<PlanFile>,
    pub agents: Vec<PlanAgent>,
    pub auth: Option<PlanAuth>,
    pub network: PlanNetwork,
    pub vms: Option<PlanVms>,
    pub keychain: Vec<PlanCredential>,
    pub remote: PlanRemote,
    pub settings: Vec<PlanSetting>,
    pub never: Vec<String>,
    pub upgrade: Option<Upgrade>,
    pub uninstall: PlanUninstall,
    pub artifacts: Vec<PlanArtifact>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub release: u64,
    /// Publisher prose. Display only; it grants nothing.
    pub description: String,
    pub min_flintvm: String,
    pub plugin_api: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublisherInfo {
    pub id: String,
    pub website: String,
    pub team_id: String,
    pub key: KeyInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    /// `url` (explicit URL + key) or `index` (short name).
    pub kind: &'static str,
    pub manifest_url: String,
    pub signature_url: String,
    pub manifest_sha256: String,
    pub index: Option<IndexInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanFile {
    pub path: String,
    /// `directory`, `executable`, `config`, `launch-agent` or `metadata`.
    pub kind: &'static str,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<&'static str>,
    /// Rendered contents for generated files. `${auth.*}` values are filled
    /// in at enrolment and listed in `pending`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanAgent {
    pub service: String,
    pub label: String,
    pub plist_path: String,
    /// What launchd runs: the flintvm core launcher.
    pub launcher_argv: Vec<String>,
    /// What the launcher executes after re-verifying the binary, in a clean
    /// environment containing only `env`.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub restart: &'static str,
    pub throttle_seconds: u32,
    pub after: Vec<String>,
    pub health: Option<Health>,
    pub reads_credentials: Vec<String>,
    pub writes_credentials: Vec<String>,
    pub flintvmd_client: bool,
    /// The generated LaunchAgent property list.
    pub plist: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanAuth {
    pub kind: &'static str,
    pub program: String,
    pub login_argv: Vec<String>,
    pub revoke_argv: Vec<String>,
    pub origin: String,
    pub scopes: Vec<String>,
    pub timeout_seconds: u32,
    pub outputs: BTreeMap<String, &'static str>,
    pub writes_credentials: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanNetwork {
    /// Destinations the plugin's own programs declare. Not an OS firewall.
    pub host_outbound: Vec<String>,
    /// Where flintvm itself downloads the signed artifacts from.
    pub downloads: Vec<String>,
    /// Loopback ports the plugin's programs declare they listen on.
    pub inbound: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanVms {
    pub client_service: String,
    pub scope: &'static str,
    pub operations: Vec<String>,
    pub events: Vec<String>,
    pub max_vms: i64,
    pub max_cpus_per_vm: u32,
    pub max_total_mem_mib: u32,
    pub images: Vec<PlanImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_setting: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<PlanImage>,
    pub egress: Vec<String>,
    pub default_image: Option<String>,
    pub default_egress: Option<String>,
    pub default_env: BTreeMap<String, String>,
    pub guest_vsock_ports: Vec<u32>,
    pub guest_tcp_ports: Vec<u16>,
    pub forward: Vec<String>,
    /// Largest disk per VM (GiB): `max_disk_gib`, else the default size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_disk_gib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_disk_gib: Option<u64>,
    /// Host-loopback TCP ports boxes may reach (`10.0.2.2:PORT`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_ports: Vec<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanImage {
    pub id: String,
    pub sha256: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    pub size: Option<u64>,
}

impl Plan {
    /// Use the exact same artifact selection for planning and installation.
    pub fn selected_artifacts(&self, m: &Manifest) -> Vec<crate::manifest::Artifact> {
        m.artifacts
            .iter()
            .filter(|a| self.artifacts.iter().any(|p| p.id == a.id))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanCredential {
    pub id: String,
    pub store: &'static str,
    pub writer: String,
    pub readers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanRemote {
    pub reports: Vec<String>,
    pub remote_config: Vec<String>,
    pub reload: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanSetting {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub value: serde_json::Value,
    /// `default`, `local-hostname` or `--set`.
    pub source: &'static str,
    pub allowed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanUninstall {
    pub revoke: bool,
    pub retain: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanArtifact {
    pub id: String,
    pub kind: &'static str,
    pub target: String,
    pub url: String,
    /// The installed file's sha256 and size.
    pub sha256: String,
    pub size: Option<u64>,
    /// `zstd` when the URL serves it compressed; then the download's own
    /// sha256 and size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_size: Option<u64>,
    /// The installed mode (e.g. `0500` for executables).
    pub mode: String,
}

/// How the `full` egress grant reads in grants, consent and upgrades.
pub const FULL_EGRESS_GRANT: &str =
    "boxes it creates can reach the whole internet (full egress; not your LAN or this Mac)";

/// Everything besides the manifest that shapes a plan.
pub struct Inputs<'a> {
    pub key: &'a PublicKey,
    pub source: SourceInfo,
    pub installed: Installed,
    /// flintvm's data directory (`~/.flintvm`).
    pub data_dir: &'a Path,
    /// The flintvm executable that launchd will run as the core launcher.
    pub launcher: &'a Path,
    pub local_hostname: Option<String>,
    /// `--set key=value`, in command-line order.
    pub sets: &'a [(String, String)],
    /// Where per-service LaunchAgent plists go (`~/Library/LaunchAgents`).
    pub launch_agents_dir: &'a Path,
    /// Public outputs of a completed login (label, pins). Empty before
    /// enrolment: `${auth.*}` then stays literal and is listed as pending.
    pub auth_outputs: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    Int(i64),
}

impl Value {
    fn as_string(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Int(i) => i.to_string(),
        }
    }

    fn json(&self) -> serde_json::Value {
        match self {
            Value::Str(s) => serde_json::Value::String(s.clone()),
            Value::Int(i) => serde_json::Value::from(*i),
        }
    }
}

/// Parse `key=value` arguments.
pub fn parse_sets(items: &[String]) -> Result<Vec<(String, String)>> {
    items
        .iter()
        .map(|item| {
            item.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .ok_or_else(|| {
                    Error::new(
                        code::SETTING_INVALID,
                        format!("--set {:?} is not key=value", text::escape(item)),
                    )
                    .hint("for example --set host_name=studio")
                })
        })
        .collect()
}

fn resolve_settings(
    m: &Manifest,
    hostname: Option<&str>,
    sets: &[(String, String)],
) -> Result<BTreeMap<String, (Value, &'static str)>> {
    for (k, _) in sets {
        if !m.config.contains_key(k) {
            let known: Vec<&str> = m.config.keys().map(String::as_str).collect();
            return Err(Error::new(
                code::SETTING_INVALID,
                format!("{} has no setting {:?}", m.name, text::escape(k)),
            )
            .hint(if known.is_empty() {
                format!("{} declares no settings", m.name)
            } else {
                format!("settings: {}", known.join(", "))
            }));
        }
    }
    let mut out = BTreeMap::new();
    for (key, s) in &m.config {
        let explicit = sets.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v);
        let bad = |v: &str, want: String| {
            Error::new(
                code::SETTING_INVALID,
                format!("--set {key}={:?} is not allowed: {want}", text::escape(v)),
            )
        };
        let resolved = match s.kind {
            SettingType::Slug => {
                let max = s.max_length.unwrap_or(32) as usize;
                match explicit {
                    Some(v) => {
                        if !text::is_slug(v) || v.len() > max {
                            return Err(bad(
                                v,
                                format!("use a slug (a-z, 0-9, '-') of at most {max} characters"),
                            ));
                        }
                        (Value::Str(v.clone()), "--set")
                    }
                    None => match (&s.default, s.default_from) {
                        (Some(toml::Value::String(d)), _) => (Value::Str(d.clone()), "default"),
                        (_, Some(DefaultFrom::LocalHostname)) => {
                            let slug = hostname
                                .map(|h| text::slugify(h, max))
                                .filter(|s| text::is_slug(s))
                                .unwrap_or_else(|| "mac".to_string());
                            (Value::Str(slug), "local-hostname")
                        }
                        _ => unreachable!("validated"),
                    },
                }
            }
            SettingType::Integer => {
                let (min, max) = (s.min.unwrap_or(0), s.max.unwrap_or(0));
                match explicit {
                    Some(v) => {
                        let n: i64 = v
                            .parse()
                            .ok()
                            .filter(|n| (min..=max).contains(n))
                            .ok_or_else(|| bad(v, format!("use an integer from {min} to {max}")))?;
                        (Value::Int(n), "--set")
                    }
                    None => match &s.default {
                        Some(toml::Value::Integer(d)) => (Value::Int(*d), "default"),
                        _ => unreachable!("validated"),
                    },
                }
            }
            SettingType::Enum => {
                let values = s.values.clone().unwrap_or_default();
                match explicit {
                    Some(v) => {
                        if !values.contains(v) {
                            return Err(bad(v, format!("use one of {}", values.join(", "))));
                        }
                        (Value::Str(v.clone()), "--set")
                    }
                    None => match &s.default {
                        Some(toml::Value::String(d)) => (Value::Str(d.clone()), "default"),
                        _ => unreachable!("validated"),
                    },
                }
            }
        };
        out.insert(key.clone(), resolved);
    }
    Ok(out)
}

struct Vars {
    run: String,
    state: String,
    config_dir: String,
    settings: BTreeMap<String, Value>,
    auth: BTreeMap<String, serde_json::Value>,
    /// Artifact ID → installed path.
    artifacts: BTreeMap<String, String>,
}

impl Vars {
    fn get(&self, r: &Ref) -> Option<Value> {
        match r {
            Ref::Run => Some(Value::Str(self.run.clone())),
            Ref::State => Some(Value::Str(self.state.clone())),
            Ref::ConfigDir => Some(Value::Str(self.config_dir.clone())),
            Ref::Config(k) => self.settings.get(k).cloned(),
            Ref::Artifact(id) => self.artifacts.get(id).cloned().map(Value::Str),
            Ref::Auth(_) => None,
        }
    }

    /// Resolve a string template; `${auth.*}` stays literal (filled at
    /// enrolment) and is reported in `pending`. Socket paths under `${run}`
    /// are checked against the Darwin limit.
    fn string(&self, field: &str, s: &str, pending: &mut Vec<String>) -> Result<String> {
        let pieces = interp::parse(s).map_err(|e| Error::field(field, e))?;
        let mut out = String::new();
        for (i, p) in pieces.iter().enumerate() {
            match p {
                Piece::Lit(l) => out.push_str(l),
                Piece::Ref(r @ Ref::Auth(_)) => {
                    let Ref::Auth(key) = r else { unreachable!() };
                    match self.auth.get(key).and_then(|v| v.as_str()) {
                        Some(v) => out.push_str(v),
                        None => {
                            pending.push(r.to_string());
                            out.push_str(&r.to_string());
                        }
                    }
                }
                Piece::Ref(r) => {
                    out.push_str(&self.get(r).map(|v| v.as_string()).unwrap_or_default());
                    if *r == Ref::Run {
                        let tail = match pieces.get(i + 1) {
                            Some(Piece::Lit(l)) => {
                                l.split([' ', ',', ';', '=']).next().unwrap_or_default()
                            }
                            _ => "",
                        };
                        let socket = format!("{}{tail}", self.run);
                        if socket.len() + 1 > SUN_PATH_MAX {
                            return Err(Error::new(
                                code::SOCKET_PATH_TOO_LONG,
                                format!(
                                    "{field}: socket path {socket} is {} bytes; macOS allows {} (including the terminating NUL)",
                                    socket.len() + 1,
                                    SUN_PATH_MAX
                                ),
                            )
                            .hint("use a shorter socket name, or a shorter home or FLINTVM_DATA_DIR path"));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resolve file data. A value that is exactly one reference keeps the
    /// referenced type; embedded references are string-only.
    fn data(&self, field: &str, v: &toml::Value, pending: &mut Vec<String>) -> Result<toml::Value> {
        Ok(match v {
            toml::Value::String(s) => match interp::whole_ref(s) {
                Some(r @ Ref::Auth(_)) => {
                    let Ref::Auth(key) = &r else { unreachable!() };
                    match self.auth.get(key).and_then(json_to_toml) {
                        Some(v) => v,
                        None => {
                            pending.push(r.to_string());
                            toml::Value::String(r.to_string())
                        }
                    }
                }
                Some(r @ Ref::Config(_)) => match self.get(&r) {
                    Some(Value::Int(i)) => toml::Value::Integer(i),
                    Some(Value::Str(s)) => toml::Value::String(s),
                    None => toml::Value::String(String::new()),
                },
                _ => toml::Value::String(self.string(field, s, pending)?),
            },
            toml::Value::Array(a) => toml::Value::Array(
                a.iter()
                    .enumerate()
                    .map(|(i, x)| self.data(&format!("{field}[{i}]"), x, pending))
                    .collect::<Result<_>>()?,
            ),
            toml::Value::Table(t) => toml::Value::Table(
                t.iter()
                    .map(|(k, x)| Ok((k.clone(), self.data(&format!("{field}.{k}"), x, pending)?)))
                    .collect::<Result<_>>()?,
            ),
            other => other.clone(),
        })
    }
}

fn json_to_toml(v: &serde_json::Value) -> Option<toml::Value> {
    match v {
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(a) => a
            .iter()
            .map(json_to_toml)
            .collect::<Option<Vec<_>>>()
            .map(toml::Value::Array),
        _ => None,
    }
}

/// Check a login helper's public outputs against `[auth].outputs`: only
/// declared names, each of its declared type. Returns them normalized.
pub fn validate_outputs(
    m: &Manifest,
    outputs: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>> {
    let declared = m.auth.as_ref().map(|a| &a.outputs);
    let bad = |msg: String| Error::new(code::AUTH_PROTOCOL, msg);
    let mut out = BTreeMap::new();
    for (k, v) in outputs {
        let Some(kind) = declared.and_then(|d| d.get(k)) else {
            return Err(bad(format!(
                "the login helper returned undeclared output {:?}",
                text::escape(k)
            )));
        };
        let ok = match kind {
            OutputKind::Slug => v
                .as_str()
                .is_some_and(|s| text::is_slug(s) && s.len() <= 63),
            OutputKind::Sha256List => v.as_array().is_some_and(|a| {
                !a.is_empty()
                    && a.len() <= 16
                    && a.iter().all(|p| {
                        p.as_str()
                            .and_then(|p| p.strip_prefix("sha256:"))
                            .is_some_and(|h| {
                                h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit())
                            })
                    })
            }),
        };
        if !ok {
            return Err(bad(format!(
                "the login helper's output {k:?} is not a valid {kind:?}"
            )));
        }
        out.insert(k.clone(), v.clone());
    }
    if let Some(d) = declared {
        for k in d.keys() {
            if !out.contains_key(k) {
                return Err(bad(format!("the login helper did not return output {k:?}")));
            }
        }
    }
    Ok(out)
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn restart_name(r: Restart) -> &'static str {
    match r {
        Restart::OnFailure => "on-failure",
        Restart::Always => "always",
    }
}

/// The LaunchAgent property list for one service, serialized by the plist
/// library (never by string concatenation).
fn launch_agent_plist(
    label: &str,
    launcher_argv: &[String],
    restart: Restart,
    throttle: u32,
    launcher_log: &str,
) -> Result<String> {
    use plist::{Dictionary, Value as P};
    let mut d = Dictionary::new();
    d.insert("Label".into(), P::String(label.into()));
    d.insert(
        "ProgramArguments".into(),
        P::Array(launcher_argv.iter().map(|a| P::String(a.clone())).collect()),
    );
    d.insert("RunAtLoad".into(), P::Boolean(true));
    let keep_alive = match restart {
        Restart::OnFailure => {
            let mut k = Dictionary::new();
            k.insert("SuccessfulExit".into(), P::Boolean(false));
            P::Dictionary(k)
        }
        Restart::Always => P::Boolean(true),
    };
    d.insert("KeepAlive".into(), keep_alive);
    d.insert("ThrottleInterval".into(), P::Integer(throttle.into()));
    d.insert("ProcessType".into(), P::String("Background".into()));
    // Only the launcher's own messages; service output goes to logs/<id>.log, redacted.
    d.insert("StandardOutPath".into(), P::String(launcher_log.into()));
    d.insert("StandardErrorPath".into(), P::String(launcher_log.into()));
    let mut buf = Vec::new();
    P::Dictionary(d).to_writer_xml(&mut buf).map_err(|e| {
        Error::new(
            code::MANIFEST_INVALID,
            format!("cannot generate LaunchAgent plist: {e}"),
        )
    })?;
    String::from_utf8(buf).map_err(|e| Error::new(code::MANIFEST_INVALID, e.to_string()))
}

/// Compile the plan. The manifest must already be verified and validated.
pub fn build(m: &Manifest, inp: Inputs<'_>) -> Result<Plan> {
    let root = inp.data_dir.join("plugins").join(&m.name);
    let release_dir = root.join("releases").join(m.release.to_string());
    let settings = resolve_settings(m, inp.local_hostname.as_deref(), inp.sets)?;
    let vars = Vars {
        run: path_str(&root.join("r")),
        state: path_str(&root.join("state")),
        config_dir: path_str(&root.join("config")),
        settings: settings
            .iter()
            .map(|(k, (v, _))| (k.clone(), v.clone()))
            .collect(),
        auth: inp.auth_outputs.clone(),
        artifacts: m
            .artifacts
            .iter()
            .map(|a| (a.id.clone(), path_str(&release_dir.join(&a.id))))
            .collect(),
    };
    let exe = |artifact: &str| path_str(&release_dir.join(artifact));

    let mut files = vec![PlanFile {
        path: path_str(&root),
        kind: "directory",
        mode: "0700".into(),
        artifact: None,
        sha256: None,
        format: None,
        content: None,
        pending: vec![],
    }];
    for a in m
        .artifacts
        .iter()
        .filter(|a| a.kind == ArtifactKind::Executable)
    {
        files.push(PlanFile {
            path: exe(&a.id),
            kind: "executable",
            mode: "0500".into(),
            artifact: Some(a.id.clone()),
            sha256: Some(a.sha256.clone()),
            format: None,
            content: None,
            pending: vec![],
        });
    }
    for a in m.artifacts.iter().filter(|a| a.kind == ArtifactKind::File) {
        files.push(PlanFile {
            path: exe(&a.id),
            kind: "file",
            mode: format!("{:04o}", a.file_mode()),
            artifact: Some(a.id.clone()),
            sha256: Some(a.sha256.clone()),
            format: None,
            content: None,
            pending: vec![],
        });
    }
    for (i, f) in m.files.iter().enumerate() {
        let field = format!("files[{i}].data");
        let mut pending = Vec::new();
        let data = vars.data(&field, &toml::Value::Table(f.data.clone()), &mut pending)?;
        let content = match f.format {
            FileFormat::Toml => toml::to_string(&data)
                .map_err(|e| Error::field(&field, format!("cannot be written as TOML: {e}")))?,
            FileFormat::Json => serde_json::to_string_pretty(&data)
                .map_err(|e| Error::field(&field, format!("cannot be written as JSON: {e}")))?,
        };
        if content.len() > 64 * 1024 {
            return Err(Error::field(&field, "renders to more than 64 KiB"));
        }
        pending.sort();
        pending.dedup();
        files.push(PlanFile {
            path: path_str(&root.join(&f.path)),
            kind: "config",
            mode: format!("{:04o}", Manifest::file_mode(f)),
            artifact: None,
            sha256: None,
            format: Some(match f.format {
                FileFormat::Toml => "toml",
                FileFormat::Json => "json",
            }),
            content: Some(content),
            pending,
        });
    }

    let launcher = path_str(inp.launcher);
    let mut agents = Vec::new();
    for s in m.start_order() {
        let label = format!("org.flintvm.plugin.{}.{}", m.name, s.id);
        let plist_path = path_str(&inp.launch_agents_dir.join(format!("{label}.plist")));
        let launcher_argv = vec![
            launcher.clone(),
            "plugin".into(),
            "launch".into(),
            "--plugin".into(),
            m.name.clone(),
            "--release".into(),
            m.release.to_string(),
            "--service".into(),
            s.id.clone(),
        ];
        let mut pending = Vec::new();
        let mut argv = vec![exe(&s.artifact)];
        for (i, a) in s.args.iter().enumerate() {
            argv.push(vars.string(&format!("services.{}.args[{i}]", s.id), a, &mut pending)?);
        }
        let env = s
            .env
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    vars.string(&format!("services.{}.env.{k}", s.id), v, &mut pending)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let throttle = s.throttle_seconds.unwrap_or(10);
        let launcher_log = path_str(&root.join("logs").join("launcher.log"));
        let plist = launch_agent_plist(&label, &launcher_argv, s.restart, throttle, &launcher_log)?;
        files.push(PlanFile {
            path: plist_path.clone(),
            kind: "launch-agent",
            mode: "0600".into(),
            artifact: None,
            sha256: None,
            format: Some("plist"),
            content: None,
            pending: vec![],
        });
        agents.push(PlanAgent {
            service: s.id.clone(),
            label,
            plist_path,
            launcher_argv,
            argv,
            env,
            restart: restart_name(s.restart),
            throttle_seconds: throttle,
            after: s.after.clone(),
            health: s.health.clone(),
            reads_credentials: m
                .credentials
                .iter()
                .filter(|c| c.readers.contains(&s.id))
                .map(|c| c.id.clone())
                .collect(),
            writes_credentials: m
                .credentials
                .iter()
                .filter(|c| c.writer == s.id)
                .map(|c| c.id.clone())
                .collect(),
            flintvmd_client: m.flintvmd.as_ref().is_some_and(|d| d.service == s.id),
            plist,
        });
    }
    for dir in ["state", "logs", "r"] {
        files.push(PlanFile {
            path: path_str(&root.join(dir)),
            kind: "directory",
            mode: "0700".into(),
            artifact: None,
            sha256: None,
            format: None,
            content: None,
            pending: vec![],
        });
    }
    files.push(PlanFile {
        path: path_str(&root.join("receipt.json")),
        kind: "metadata",
        mode: "0600".into(),
        artifact: None,
        sha256: None,
        format: Some("json"),
        content: None,
        pending: vec![],
    });

    let auth = match &m.auth {
        Some(a) => {
            let mut pending = Vec::new();
            let program = exe(&a.artifact);
            let mut login_argv = vec![program.clone()];
            for (i, x) in a.login_args.iter().enumerate() {
                login_argv.push(vars.string(&format!("auth.login_args[{i}]"), x, &mut pending)?);
            }
            let mut revoke_argv = Vec::new();
            if !a.revoke_args.is_empty() {
                revoke_argv.push(program.clone());
                for (i, x) in a.revoke_args.iter().enumerate() {
                    revoke_argv.push(vars.string(
                        &format!("auth.revoke_args[{i}]"),
                        x,
                        &mut pending,
                    )?);
                }
            }
            Some(PlanAuth {
                kind: "delegated-device-v1",
                program,
                login_argv,
                revoke_argv,
                origin: a.origin.clone(),
                scopes: a.scopes.clone(),
                timeout_seconds: a.timeout_seconds,
                outputs: a
                    .outputs
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            match v {
                                OutputKind::Slug => "slug",
                                OutputKind::Sha256List => "sha256-list",
                            },
                        )
                    })
                    .collect(),
                writes_credentials: m
                    .credentials
                    .iter()
                    .filter(|c| c.writer == "auth")
                    .map(|c| c.id.clone())
                    .collect(),
            })
        }
        None => None,
    };

    let mut alternatives = Vec::new();
    let mut selected = None;
    if let Some(d) = &m.flintvmd
        && let Some(key) = &d.image_setting
    {
        let Some((Value::Str(choice), _)) = settings.get(key) else {
            return Err(Error::field(
                "flintvmd.image_setting",
                "missing image choice",
            ));
        };
        selected = Some(choice.clone());
    }
    let image = |a: &crate::manifest::Artifact| PlanImage {
        id: a.id.clone(),
        sha256: a.sha256.clone(),
        capabilities: a.capabilities.clone(),
        size: a.size,
    };
    let mut artifacts = Vec::new();
    for a in &m.artifacts {
        if selected.as_ref().is_some_and(|s| s != &a.id)
            && m.flintvmd
                .as_ref()
                .is_some_and(|d| d.images.contains(&a.id))
        {
            alternatives.push(image(a));
        } else {
            artifacts.push(a);
        }
    }
    let mut downloads: Vec<String> = artifacts
        .iter()
        .filter_map(|a| {
            crate::url::HttpsUrl::parse(&a.url)
                .ok()
                .map(|u| u.destination())
        })
        .collect();
    downloads.sort();
    downloads.dedup();

    let vms = match &m.flintvmd {
        Some(d) => {
            // Validated: an integer, or a ${config.KEY} integer in range.
            let limit = |v: &toml::Value| -> i64 {
                match v {
                    toml::Value::Integer(n) => *n,
                    toml::Value::String(s) => {
                        match interp::whole_ref(s).and_then(|r| vars.get(&r)) {
                            Some(Value::Int(n)) => n,
                            _ => unreachable!("validated"),
                        }
                    }
                    _ => unreachable!("validated"),
                }
            };
            let max_vms = limit(&d.max_vms);
            let default_disk_gib = d.defaults.as_ref().and_then(|x| x.disk_gib);
            let max_disk_gib = d.max_disk_gib.as_ref().map(|v| limit(v) as u64);
            if let (Some(def), Some(max)) = (default_disk_gib, max_disk_gib)
                && def > max
            {
                return Err(Error::field(
                    "flintvmd.defaults.disk_gib",
                    format!("{def} GiB is more than flintvmd.max_disk_gib ({max} GiB)"),
                ));
            }
            let mut pending = Vec::new();
            let default_env = match &d.defaults {
                Some(def) => def
                    .env
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            k.clone(),
                            vars.string(&format!("flintvmd.defaults.env.{k}"), v, &mut pending)?,
                        ))
                    })
                    .collect::<Result<_>>()?,
                None => BTreeMap::new(),
            };
            Some(PlanVms {
                client_service: d.service.clone(),
                scope: "owned",
                operations: d.operations.clone(),
                events: d.events.clone(),
                max_vms,
                max_cpus_per_vm: limit(&d.max_cpus_per_vm) as u32,
                max_total_mem_mib: limit(&d.max_total_mem_mib) as u32,
                images: d
                    .images
                    .iter()
                    .filter_map(|id| m.artifact(id))
                    .filter(|a| selected.as_ref().is_none_or(|s| s == &a.id))
                    .map(image)
                    .collect(),
                image_setting: d.image_setting.clone(),
                alternatives,
                egress: d.egress.clone(),
                default_image: selected
                    .or_else(|| d.defaults.as_ref().and_then(|x| x.image.clone())),
                default_egress: d.defaults.as_ref().and_then(|x| x.egress.clone()),
                default_env,
                guest_vsock_ports: d.guest_vsock_ports.clone(),
                guest_tcp_ports: d.guest_tcp_ports.clone(),
                forward: d.forward.clone(),
                max_disk_gib: max_disk_gib.or(default_disk_gib),
                default_disk_gib,
                host_ports: d.host_ports.clone(),
            })
        }
        None => None,
    };

    let keychain = m
        .credentials
        .iter()
        .map(|c| PlanCredential {
            id: c.id.clone(),
            store: "login keychain (this Mac only, not synced)",
            writer: c.writer.clone(),
            readers: c.readers.clone(),
        })
        .collect::<Vec<_>>();

    let plan_settings = m
        .config
        .iter()
        .map(|(key, s)| {
            let (value, source) = &settings[key];
            PlanSetting {
                key: key.clone(),
                kind: crate::manifest::setting_type_name(s.kind),
                value: value.json(),
                source,
                allowed: match s.kind {
                    SettingType::Slug => format!(
                        "a-z, 0-9, '-'; at most {} characters",
                        s.max_length.unwrap_or(32)
                    ),
                    SettingType::Integer => {
                        format!("{}-{}", s.min.unwrap_or(0), s.max.unwrap_or(0))
                    }
                    SettingType::Enum => s.values.clone().unwrap_or_default().join(" | "),
                },
            }
        })
        .collect();

    let never = negative_capabilities(m, &path_str(&root));

    Ok(Plan {
        plan_schema: PLAN_SCHEMA,
        consent: Consent {
            schema: 1,
            name: m.name.clone(),
            manifest_sha256: inp.source.manifest_sha256.clone(),
            publisher_key: inp.key.base64().to_string(),
            settings: inp.sets.iter().cloned().collect(),
        },
        plugin: PluginInfo {
            name: m.name.clone(),
            version: m.version.clone(),
            release: m.release,
            description: m.description.clone(),
            min_flintvm: m.min_flintvm.clone(),
            plugin_api: m.plugin_api,
        },
        publisher: PublisherInfo {
            id: m.publisher.id.clone(),
            website: m.publisher.website.clone(),
            team_id: m.publisher.team_id.clone(),
            key: inp.key.info(),
        },
        source: inp.source,
        installed: inp.installed,
        root: path_str(&root),
        files,
        agents,
        auth,
        network: PlanNetwork {
            host_outbound: m.permissions.host_outbound.clone(),
            downloads,
            inbound: m.permissions.inbound.clone(),
        },
        vms,
        keychain,
        remote: PlanRemote {
            reports: m.permissions.reports.clone(),
            remote_config: m.permissions.remote_config.clone(),
            reload: m.permissions.reload.clone(),
        },
        settings: plan_settings,
        never,
        upgrade: m.upgrade.clone(),
        uninstall: PlanUninstall {
            revoke: m.uninstall.as_ref().is_some_and(|u| u.revoke),
            retain: m
                .uninstall
                .as_ref()
                .map(|u| u.retain.clone())
                .unwrap_or_default(),
        },
        artifacts: artifacts
            .into_iter()
            .map(|a| PlanArtifact {
                id: a.id.clone(),
                kind: a.kind.as_str(),
                target: a.target.clone(),
                url: a.url.clone(),
                sha256: a.sha256.clone(),
                size: a.size,
                compression: a.compression.map(|_| "zstd"),
                download_sha256: a.download_sha256.clone(),
                download_size: a.download_size,
                mode: format!("{:04o}", a.file_mode()),
            })
            .collect(),
    })
}

/// What the plugin will *not* be able to do through flintvm, computed from
/// what the manifest leaves out plus the v1 contract.
fn negative_capabilities(m: &Manifest, root: &str) -> Vec<String> {
    let mut never = vec![
        "No sudo, admin prompt or system LaunchDaemon; jobs run as you, only while you are logged in".to_string(),
        format!("No files outside {root}/ except one LaunchAgent plist per service (org.flintvm.plugin.{}.*)", m.name),
        "No install scripts, shell wrappers or post-install hooks; only the signed programs above run".to_string(),
        "No access granted to workspace secrets, your SSH keys or other plugins' data".to_string(),
    ];
    match &m.flintvmd {
        Some(_) => {
            never.push(
                "No access to the main flintvmd socket, its database, or VMs this plugin did not create".into(),
            );
            let full = m
                .flintvmd
                .as_ref()
                .is_some_and(|d| d.egress.iter().any(|e| e == "full"));
            never.push(if full {
                "No host mounts or non-loopback port forwards; boxes never reach your LAN or this Mac (beyond declared host ports), even with full egress".into()
            } else {
                "No \"full\" guest egress, host mounts or non-loopback port forwards".into()
            });
        }
        None => never.push("No access to flintvmd or any VM".into()),
    }
    if m.auth.is_none() {
        never.push("No browser login or account enrolment".into());
    }
    if m.credentials.is_empty() {
        never.push("No Keychain items".into());
    }
    if m.permissions.host_outbound.is_empty() {
        never.push("No host network destinations declared".into());
    }
    if m.permissions.inbound.is_empty() {
        never.push("No listening ports declared".into());
    }
    if m.permissions.remote_config.is_empty() {
        never.push("No remote configuration".into());
    }
    never
}

/// The consent digest for a plan (see [`Consent`]).
pub fn digest(plan: &Plan) -> String {
    plan.consent.digest()
}

/// The grants a plan asks for, as comparable strings. An upgrade whose new
/// set is a subset of the old one needs no new consent. Program hashes,
/// versions, env values and paths are not grants.
pub fn grants(p: &Plan) -> std::collections::BTreeSet<String> {
    let mut g = std::collections::BTreeSet::new();
    for d in &p.network.host_outbound {
        g.insert(format!("network destination {d}"));
    }
    for d in &p.network.inbound {
        g.insert(format!("listens on {d}"));
    }
    for d in &p.network.downloads {
        g.insert(format!("downloads from {d}"));
    }
    for a in &p.agents {
        g.insert(format!("background job {}", a.service));
        for c in &a.reads_credentials {
            g.insert(format!("{} reads Keychain item {c}", a.service));
        }
        for c in &a.writes_credentials {
            g.insert(format!("{} writes Keychain item {c}", a.service));
        }
        if a.flintvmd_client {
            g.insert(format!("{} is the flintvmd client", a.service));
        }
    }
    if let Some(a) = &p.auth {
        g.insert(format!("login origin {}", a.origin));
        for s in &a.scopes {
            g.insert(format!("login scope {s}"));
        }
        for c in &a.writes_credentials {
            g.insert(format!("login writes Keychain item {c}"));
        }
    }
    for k in &p.keychain {
        g.insert(format!("Keychain item {}", k.id));
    }
    for r in &p.remote.reports {
        g.insert(format!("reports {r}"));
    }
    for r in &p.remote.remote_config {
        g.insert(format!("remote config {r}"));
    }
    for r in &p.remote.reload {
        g.insert(format!("remote reload {r}"));
    }
    if let Some(v) = &p.vms {
        for o in &v.operations {
            g.insert(format!("flintvmd operation {o}"));
        }
        for e in &v.events {
            g.insert(format!("flintvmd event {e}"));
        }
        for e in &v.egress {
            g.insert(if e == "full" {
                FULL_EGRESS_GRANT.to_string()
            } else {
                format!("guest egress {e}")
            });
        }
        for port in &v.guest_vsock_ports {
            g.insert(format!("guest vsock port {port}"));
        }
        for port in &v.guest_tcp_ports {
            g.insert(format!("guest tcp port {port}"));
        }
        for f in &v.forward {
            g.insert(format!("forward {f}"));
        }
        for p in &v.host_ports {
            g.insert(format!("boxes can reach host port {p} on this Mac"));
        }
        for i in &v.images {
            g.insert(format!("guest image {}", i.id));
            for c in &i.capabilities {
                g.insert(format!("guest image {} capability {c}", i.id));
            }
        }
        g.insert(format!("up to {} VMs", v.max_vms));
        g.insert(format!("up to {} CPUs per VM", v.max_cpus_per_vm));
        g.insert(format!("up to {} MiB of VM memory", v.max_total_mem_mib));
        if let Some(d) = v.max_disk_gib {
            g.insert(format!("up to {d} GiB of disk per VM"));
        }
    }
    g
}

/// Grants in `new` that `old` did not have. VM limits count as new when
/// they rise.
pub fn new_grants(old: &Plan, new: &Plan) -> Vec<String> {
    let (og, ng) = (grants(old), grants(new));
    let mut out: Vec<String> = ng
        .difference(&og)
        .filter(|g| !g.starts_with("up to "))
        .cloned()
        .collect();
    if let Some(nv) = &new.vms {
        let (om, oc, omem) = old
            .vms
            .as_ref()
            .map(|v| (v.max_vms, v.max_cpus_per_vm, v.max_total_mem_mib))
            .unwrap_or((0, 0, 0));
        if nv.max_vms > om {
            out.push(format!("up to {} VMs (was {om})", nv.max_vms));
        }
        if nv.max_cpus_per_vm > oc {
            out.push(format!(
                "up to {} CPUs per VM (was {oc})",
                nv.max_cpus_per_vm
            ));
        }
        if nv.max_total_mem_mib > omem {
            out.push(format!(
                "up to {} MiB of VM memory (was {omem})",
                nv.max_total_mem_mib
            ));
        }
        let odisk = old.vms.as_ref().and_then(|v| v.max_disk_gib).unwrap_or(0);
        if let Some(d) = nv.max_disk_gib
            && d > odisk
        {
            out.push(if odisk == 0 {
                format!("disks up to {d} GiB each")
            } else {
                format!("disks up to {d} GiB each (was {odisk})")
            });
        }
    }
    out
}

/// The directory a plugin would occupy (for messages).
pub fn plugin_root(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("plugins").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_escapes_xml_and_round_trips() {
        let argv: Vec<String> = [
            "/Users/a&b/<odd> \"dir\"/]]>/flintvm",
            "plugin",
            "launch",
            "--plugin",
            "x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let xml = launch_agent_plist(
            "org.flintvm.plugin.x.web",
            &argv,
            Restart::OnFailure,
            10,
            "/l&og",
        )
        .unwrap();
        assert!(xml.contains("a&amp;b/&lt;odd&gt;"));
        assert!(!xml.contains("]]>/"));
        let back: plist::Value = plist::from_bytes(xml.as_bytes()).unwrap();
        let dict = back.as_dictionary().unwrap();
        let args: Vec<&str> = dict["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_string().unwrap())
            .collect();
        assert_eq!(args, argv.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(dict.len(), 8, "only the keys flintvm generates: {xml}");
    }

    #[test]
    fn file_data_cannot_inject_toml() {
        let vars = Vars {
            run: "/r".into(),
            state: "/s".into(),
            config_dir: "/c".into(),
            settings: BTreeMap::from([(
                "name".to_string(),
                Value::Str("a\"\n[evil]\nx = 1".into()),
            )]),
            auth: BTreeMap::new(),
            artifacts: BTreeMap::new(),
        };
        let mut pending = Vec::new();
        let data: toml::Value = toml::from_str::<toml::Table>(
            "name = \"${config.name}\"\nlabel = \"pre-${config.name}\"",
        )
        .map(toml::Value::Table)
        .unwrap();
        let out = vars.data("files[0].data", &data, &mut pending).unwrap();
        let text = toml::to_string(&out).unwrap();
        let back: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(back.len(), 2, "no injected tables: {text}");
        assert_eq!(back["name"].as_str(), Some("a\"\n[evil]\nx = 1"));
    }

    #[test]
    fn whole_references_keep_their_type() {
        let vars = Vars {
            run: "/r".into(),
            state: "/s".into(),
            config_dir: "/c".into(),
            settings: BTreeMap::from([("n".to_string(), Value::Int(4))]),
            auth: BTreeMap::new(),
            artifacts: BTreeMap::new(),
        };
        let mut pending = Vec::new();
        let data: toml::Value = toml::from_str::<toml::Table>(
            "n = \"${config.n}\"\ns = \"max ${config.n}\"\np = \"${auth.pins}\"",
        )
        .map(toml::Value::Table)
        .unwrap();
        let out = vars.data("d", &data, &mut pending).unwrap();
        assert_eq!(out["n"].as_integer(), Some(4));
        assert_eq!(out["s"].as_str(), Some("max 4"));
        assert_eq!(out["p"].as_str(), Some("${auth.pins}"));
        assert_eq!(pending, ["${auth.pins}"]);
    }

    #[test]
    fn long_socket_paths_fail_early() {
        let long = format!("/Users/{}/.flintvm/plugins/x/r", "u".repeat(80));
        let vars = Vars {
            run: long,
            state: "/s".into(),
            config_dir: "/c".into(),
            settings: BTreeMap::new(),
            auth: BTreeMap::new(),
            artifacts: BTreeMap::new(),
        };
        let err = vars
            .string("services.a.args[1]", "${run}/c.sock", &mut Vec::new())
            .unwrap_err();
        assert_eq!(err.code, code::SOCKET_PATH_TOO_LONG);
        assert!(err.message.contains("services.a.args[1]"));
    }
}
