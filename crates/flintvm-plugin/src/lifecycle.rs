//! The local lifecycle: install (with resume), upgrade (with rollback),
//! removal, login/logout, status and login-time reconciliation.
//!
//! Install is a journaled transaction under a per-plugin lock:
//!
//! ```text
//! consented → staged → enrolled → configured → [receipt: starting] → started → [receipt: active]
//! ```
//!
//! Each step is recorded in `journal.json` before moving on, and every step
//! is idempotent, so a killed installer resumes where it stopped. The
//! installation ID is chosen once and kept across resumes, so the publisher
//! sees one installation (one remote record) however often it is retried; the
//! login helper's outputs are journaled the moment it reports them, so a
//! resume after enrolment never asks for another browser approval.
//!
//! The receipt is the generation switch: it names the active release and is
//! replaced atomically. A failed health check stops the new jobs and leaves a
//! resumable `failed` receipt (install) or restores the previous generation
//! (upgrade).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Result, code};
use crate::fetch::Fetch;
use crate::hooks::crash_at;
use crate::keychain::{self, SecretStore};
use crate::launchd::{self, JobState, Launchd};
use crate::launcher;
use crate::manifest::{self, Manifest};
use crate::plan::{self, Plan};
use crate::resolve::{self, Request, Resolved};
use crate::state::{self, InstallState, Installed, Journal, Layout, Receipt, Step, Store};
use crate::text;
use crate::trust::PublicKey;
use crate::{fsx, stage};

/// Everything about this Mac the lifecycle needs.
pub struct Machine {
    pub data_dir: PathBuf,
    /// The flintvm executable LaunchAgents run (`flintvm plugin launch`).
    pub launcher: PathBuf,
    pub launch_agents_dir: PathBuf,
    pub local_hostname: Option<String>,
    pub flintvm_version: String,
    pub keychain: Box<dyn SecretStore>,
    pub launchd: Box<dyn Launchd>,
    /// The main flintvmd socket (image registration, session revocation).
    pub daemon_socket: PathBuf,
    /// Starts the main flintvmd unless it is running; returns a line to show
    /// when it did. The CLI sets it; `None` only reports it isn't running.
    pub start_daemon: Option<StartDaemon>,
}

pub type StartDaemon = Box<dyn Fn(&Path) -> Result<Option<String>>>;

impl Machine {
    pub fn new(
        data_dir: PathBuf,
        launcher: PathBuf,
        local_hostname: Option<String>,
        flintvm_version: &str,
    ) -> Result<Self> {
        Ok(Self {
            data_dir,
            launcher,
            launch_agents_dir: launchd::agents_dir(),
            local_hostname,
            flintvm_version: flintvm_version.to_string(),
            keychain: keychain::default_store()?,
            launchd: launchd::default_launchd(),
            daemon_socket: crate::daemon::main_socket(),
            start_daemon: None,
        })
    }

    pub(crate) fn store(&self) -> Store {
        Store::new(&self.data_dir)
    }
}

/// How the lifecycle talks to the person running it.
/// A step of an install or upgrade. [`Event::line`] is its plain text (logs,
/// pipes, CI); a terminal may draw it live instead.
pub enum Event<'a> {
    /// Finding, fetching and verifying the signed manifest.
    Checking(&'a str),
    Staging(stage::Progress<'a>),
    LoggingIn {
        origin: &'a str,
        installation: &'a str,
    },
    LoggedIn,
    RegisteringImage(&'a str),
    StartingServices,
    ServiceStarting(&'a str),
    ServiceReady(&'a str),
}

impl Event<'_> {
    pub fn line(&self) -> Option<String> {
        use stage::Progress;
        match self {
            Event::Checking(s) => Some(s.to_string()),
            Event::Staging(Progress::Downloading {
                artifact,
                index,
                total,
            }) => Some(format!("Getting {} ({index}/{total})", artifact.id)),
            Event::Staging(Progress::Verified(v)) => Some(verified_line(v)),
            Event::LoggingIn {
                origin,
                installation,
            } => Some(format!(
                "Logging in to {origin} (installation {installation})"
            )),
            Event::RegisteringImage(id) => Some(format!("Registering verified guest image {id}")),
            Event::StartingServices => Some("Starting services".into()),
            Event::Staging(Progress::Bytes { .. })
            | Event::LoggedIn
            | Event::ServiceStarting(_)
            | Event::ServiceReady(_) => None,
        }
    }
}

pub trait Ui {
    /// Progress. The default says the event's plain line.
    fn event(&mut self, e: Event<'_>) {
        if let Some(l) = e.line() {
            self.say(&l);
        }
    }
    /// A profile choice is not consent. Rebuild the complete plan before asking.
    fn choose_image(&mut self, _vms: &plan::PlanVms) -> Result<Option<String>> {
        Ok(None)
    }
    fn say(&mut self, msg: &str);
    /// Show the plan (and, for upgrades, what is new) and ask. Return
    /// `Err(consent_required)` when nobody can be asked.
    fn consent(&mut self, plan: &Plan, digest: &str, new_grants: Option<&[String]>)
    -> Result<bool>;
    /// Show a login verification URL and code (and open a browser if possible).
    fn verify(&mut self, uri: &str, code: &str, expires_in: u64);
}

/// An installed generation, re-verified from disk.
pub struct InstalledRelease {
    pub manifest: Manifest,
    pub key: PublicKey,
    pub plan: Plan,
}

fn settings_pairs(map: &BTreeMap<String, String>) -> Vec<(String, String)> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

#[allow(clippy::too_many_arguments)]
fn plan_for(
    mc: &Machine,
    m: &Manifest,
    key: &PublicKey,
    source: plan::SourceInfo,
    installed: Installed,
    values: &[(String, String)],
    explicit: &BTreeMap<String, String>,
    outputs: &BTreeMap<String, Value>,
) -> Result<Plan> {
    let mut p = plan::build(
        m,
        plan::Inputs {
            key,
            source,
            installed,
            data_dir: &mc.data_dir,
            launcher: &mc.launcher,
            local_hostname: mc.local_hostname.clone(),
            sets: values,
            launch_agents_dir: &mc.launch_agents_dir,
            auth_outputs: outputs,
        },
    )?;
    // Consent covers the explicit --set values only (see plan::Consent).
    p.consent.settings = explicit.clone();
    Ok(p)
}

/// Re-read an installed release: the stored manifest must still hash to the
/// receipt's digest and verify against the pinned key.
pub fn load_installed(mc: &Machine, r: &Receipt) -> Result<InstalledRelease> {
    let layout = mc.store().layout(&r.name);
    let dir = layout.release(r.release);
    let bytes = std::fs::read(dir.join("manifest.toml")).map_err(|e| {
        Error::new(
            code::ARTIFACT_CHANGED,
            format!(
                "release {} of {} is missing its manifest: {e}",
                r.release, r.name
            ),
        )
        .hint(format!("reinstall: flintvm plugin install {}", r.name))
    })?;
    let sig = std::fs::read(dir.join("manifest.toml.minisig")).unwrap_or_default();
    if crate::trust::sha256_hex(&bytes) != r.manifest_sha256 {
        return Err(Error::new(
            code::ARTIFACT_CHANGED,
            format!(
                "the stored manifest of {} release {} was modified",
                r.name, r.release
            ),
        ));
    }
    let key = PublicKey::parse(&r.publisher_key)?;
    key.verify(&bytes, &sig, "stored manifest")?;
    let m = manifest::parse(&bytes)?;
    manifest::validate(&m)?;
    let source = plan::SourceInfo {
        kind: if r.source == "index" { "index" } else { "url" },
        manifest_url: r.manifest_url.clone(),
        signature_url: format!("{}.minisig", r.manifest_url),
        manifest_sha256: r.manifest_sha256.clone(),
        index: None,
    };
    let values: Vec<(String, String)> = r
        .values
        .iter()
        .filter(|(k, _)| m.config.contains_key(*k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let plan = plan_for(
        mc,
        &m,
        &key,
        source,
        Installed::SameRelease { release: r.release },
        &values,
        &r.settings,
        &r.outputs,
    )?;
    Ok(InstalledRelease {
        manifest: m,
        key,
        plan,
    })
}

fn values_of(p: &Plan) -> BTreeMap<String, String> {
    p.settings
        .iter()
        .map(|s| {
            let v = match &s.value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (s.key.clone(), v)
        })
        .collect()
}

/// Download, verify and atomically place `releases/<release>/`.
fn stage_release(
    layout: &Layout,
    r: &Resolved,
    plan: &Plan,
    fetcher: &dyn Fetch,
    ui: &mut dyn Ui,
) -> Result<()> {
    let m = &r.manifest;
    let artifacts = plan.selected_artifacts(m);
    let dir = layout.release(m.release);
    if dir.is_dir() {
        let ok = std::fs::read(dir.join("manifest.toml"))
            .map(|b| crate::trust::sha256_hex(&b) == r.manifest_sha256)
            .unwrap_or(false)
            && artifacts
                .iter()
                .all(|a| fsx::sha256_file(&dir.join(&a.id)).is_ok_and(|h| h == a.sha256));
        if ok {
            ui.say(&format!(
                "Release {} already staged and verified",
                m.release
            ));
            return Ok(());
        }
        fsx::remove_tree(&dir)?;
    }
    fsx::private_dir(&layout.releases())?;
    let staging = layout.staging(m.release);
    fsx::remove_tree(&staging)?;
    fsx::private_dir(&staging)?;
    let cache = download_cache(layout);
    let releases = layout.releases();
    let sources = stage::Sources {
        cache: Some(&cache),
        releases: Some(&releases),
    };
    stage::stage_all(&artifacts, fetcher, &staging, &sources, &mut |p| {
        ui.event(Event::Staging(p))
    })?;
    use std::os::unix::fs::PermissionsExt;
    for a in &artifacts {
        std::fs::set_permissions(
            staging.join(&a.id),
            std::fs::Permissions::from_mode(a.file_mode()),
        )
        .map_err(|e| Error::new(code::STAGING_FAILED, e.to_string()))?;
    }
    fsx::write_atomic(&staging.join("manifest.toml"), &r.bytes, 0o400)?;
    fsx::write_atomic(&staging.join("manifest.toml.minisig"), &r.signature, 0o400)?;
    std::fs::rename(&staging, &dir).map_err(|e| {
        Error::new(
            code::STAGING_FAILED,
            format!("cannot place {}: {e}", dir.display()),
        )
    })?;
    if let Ok(d) = std::fs::File::open(layout.releases()) {
        let _ = d.sync_all();
    }
    stage::forget_downloads(&cache, &artifacts);
    Ok(())
}

/// `~/.flintvm/plugins/.downloads`: verified and partial downloads, by
/// sha256, shared by `install --plan` and installs (see `stage`).
pub fn download_cache(layout: &Layout) -> PathBuf {
    layout
        .root
        .parent()
        .unwrap_or(&layout.root)
        .join(".downloads")
}

/// `Verified hatchway-image: 5.0 GiB, sha256 match, ext4 disk image (download, 1.2 GiB)`.
pub fn verified_line(v: &stage::Verified) -> String {
    let from = match v.source.as_str() {
        "download" | "resumed download" => {
            format!("{}, {}", v.source, crate::render::size(v.downloaded))
        }
        "download cache" => "from the download cache, nothing downloaded".into(),
        s => format!("from {s}, nothing downloaded"),
    };
    format!(
        "Verified {}: {}, sha256 match, {} ({from})",
        v.id,
        crate::render::size(v.bytes),
        v.detected
    )
}

fn daemon(mc: &Machine) -> flint_client::Client {
    flint_client::Client::new(&mc.daemon_socket)
}

fn daemon_needed(p: &Plan) -> Error {
    Error::new(
        code::DAEMON_UNAVAILABLE,
        format!(
            "{} manages VMs and needs flintvmd, which is not running",
            p.plugin.name
        ),
    )
    .hint("start it with `flintvm daemon start` (or `flintvm daemon install` to start it at login), then retry")
}

/// A plugin that manages VMs can't start without flintvmd. Bring it up (or
/// fail) before anything is downloaded, and before the running generation is
/// stopped: a rollback needs flintvmd as well.
fn need_daemon(mc: &Machine, p: &Plan) -> Result<Option<String>> {
    if p.vms.is_none() {
        return Ok(None);
    }
    match &mc.start_daemon {
        Some(start) => start(&mc.daemon_socket),
        None if daemon(mc).info().is_ok() => Ok(None),
        None => Err(daemon_needed(p)),
    }
}

fn need_daemon_ui(mc: &Machine, p: &Plan, ui: &mut dyn Ui) -> Result<()> {
    if let Some(line) = need_daemon(mc, p)? {
        ui.say(&line);
    }
    Ok(())
}

/// Register the plan's guest images with flintvmd by digest, for this
/// installation. Only the manager does this; plugins can't import images.
fn register_images(
    mc: &Machine,
    layout: &Layout,
    p: &Plan,
    installation: &str,
    ui: &mut dyn Ui,
) -> Result<()> {
    let Some(v) = &p.vms else { return Ok(()) };
    for img in &v.images {
        ui.event(Event::RegisteringImage(&img.id));
        let path = layout.release(p.plugin.release).join(&img.id);
        daemon(mc)
            .plugin_image(&flint_api::PluginImageRequest {
                installation: installation.to_string(),
                alias: img.id.clone(),
                path: path.to_string_lossy().into_owned(),
                sha256: img.sha256.clone(),
            })
            .map_err(|e| match e.status() {
                Some(_) => Error::new(
                    code::DAEMON_FAILED,
                    format!("flintvmd refused image {}: {e}", img.id),
                ),
                None => daemon_needed(p),
            })?;
    }
    Ok(())
}

/// End every daemon session of an installation (its connections and
/// streams close). Best effort: a stopped daemon has none.
fn revoke_daemon(mc: &Machine, p: &Plan, installation: &str) {
    if p.vms.is_some() {
        let _ = daemon(mc).plugin_revoke(installation);
    }
}

/// Plist files flintvm owns for one plugin in the LaunchAgents directory.
fn owned_plists(mc: &Machine, name: &str) -> Vec<(String, PathBuf)> {
    let prefix = format!("{}{name}.", launchd::PLUGIN_LABEL_PREFIX);
    std::fs::read_dir(&mc.launch_agents_dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let file = e.file_name().to_string_lossy().into_owned();
                    let label = file.strip_suffix(".plist")?.to_string();
                    let svc = label.strip_prefix(&prefix)?;
                    text::is_id(svc).then(|| (label.clone(), e.path()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Write config files and LaunchAgent plists for a plan; remove plists of
/// services the plan no longer has.
fn configure(mc: &Machine, layout: &Layout, p: &Plan) -> Result<()> {
    for d in [
        layout.config(),
        layout.state(),
        layout.logs(),
        layout.run(),
        layout.health(),
    ] {
        fsx::private_dir(&d)?;
    }
    for f in p.files.iter().filter(|f| f.kind == "config") {
        if !f.pending.is_empty() {
            return Err(Error::new(
                code::NEEDS_AUTH,
                format!("{} needs login outputs ({})", f.path, f.pending.join(", ")),
            ));
        }
        let path = Path::new(&f.path);
        if let Some(parent) = path.parent() {
            fsx::private_dir(parent)?;
        }
        let mode = u32::from_str_radix(&f.mode, 8).unwrap_or(0o600);
        fsx::write_atomic(path, f.content.as_deref().unwrap_or("").as_bytes(), mode)?;
    }
    std::fs::create_dir_all(&mc.launch_agents_dir).map_err(|e| {
        Error::new(
            code::LAUNCHD_FAILED,
            format!("cannot create {}: {e}", mc.launch_agents_dir.display()),
        )
    })?;
    for a in &p.agents {
        fsx::write_atomic(Path::new(&a.plist_path), a.plist.as_bytes(), 0o644)?;
    }
    for (label, path) in owned_plists(mc, &p.plugin.name) {
        if !p.agents.iter().any(|a| a.label == label) {
            mc.launchd.bootout(&label)?;
            fsx::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Stop every job of a plan, in reverse start order.
fn stop_all(mc: &Machine, p: &Plan) -> Result<()> {
    for a in p.agents.iter().rev() {
        mc.launchd.bootout(&a.label)?;
    }
    Ok(())
}

/// How long the launcher may take to verify before the program starts.
const LAUNCH_BUDGET: Duration = Duration::from_secs(60);

/// Wait for a freshly bootstrapped job: first for the launcher to verify and
/// start the program (its own budget), then for the program to report its
/// `health.expect` within `timeout_seconds` of starting.
fn wait_ready(layout: &Layout, a: &plan::PlanAgent, since_ms: u64) -> Result<()> {
    let (expect, timeout) = match &a.health {
        Some(h) => (Some(h.expect.as_str()), h.timeout_seconds as u64),
        None => (None, 10),
    };
    let mut deadline = Instant::now() + LAUNCH_BUDGET;
    let mut started = false;
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(h) = launcher::read_health(layout, &a.service)
            && h.since_ms >= since_ms
        {
            match (h.state.as_str(), expect) {
                ("launching", _) => {}
                (s, Some(e)) if s == e => return Ok(()),
                ("starting", None) if h.pid.is_some() => return Ok(()),
                (
                    "refused" | "crash-loop" | "needs-auth" | "needs-approval" | "error" | "exited",
                    _,
                ) => {
                    return Err(unready(a, &h.state, h.detail.as_deref()));
                }
                _ if !started => {
                    // The program is running: its own timeout starts now.
                    started = true;
                    deadline = Instant::now() + Duration::from_secs(timeout);
                }
                _ => {}
            }
            last = Some(h);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let state = last
        .as_ref()
        .map(|h| h.state.clone())
        .unwrap_or_else(|| "no report".into());
    let budget = if started {
        timeout
    } else {
        LAUNCH_BUDGET.as_secs()
    };
    Err(unready(a, &format!("{state} after {budget}s"), None))
}

fn unready(a: &plan::PlanAgent, state: &str, detail: Option<&str>) -> Error {
    let want = a
        .health
        .as_ref()
        .map(|h| h.expect.as_str())
        .unwrap_or("running");
    Error::new(
        code::SERVICE_UNREADY,
        format!(
            "{} did not report {want:?} ({state}{})",
            a.service,
            detail
                .map(|d| format!(": {}", text::escape(d)))
                .unwrap_or_default()
        ),
    )
}

/// Start jobs in order, each after the previous one is healthy.
fn activate(mc: &Machine, layout: &Layout, p: &Plan, ui: &mut dyn Ui) -> Result<()> {
    for (i, a) in p.agents.iter().enumerate() {
        ui.event(Event::ServiceStarting(&a.service));
        mc.launchd.bootout(&a.label)?;
        let since = launcher::now_ms();
        mc.launchd.bootstrap(&a.label, Path::new(&a.plist_path))?;
        if i == 0 {
            crash_at("started");
        }
        wait_ready(layout, a, since)?;
        ui.event(Event::ServiceReady(&a.service));
    }
    Ok(())
}

fn reconcile_plist(mc: &Machine) -> PathBuf {
    mc.launch_agents_dir
        .join(format!("{}.plist", launchd::RECONCILE_LABEL))
}

/// The login-time backstop: `flintvm plugin reconcile` at login.
/// Retry pending revokes this often while any exist.
const REVOKE_RETRY_SECS: i64 = 900;

/// The reconcile LaunchAgent's plist (runs at login; every 15 minutes too
/// while a remote revoke is pending). Returns whether it changed.
fn ensure_reconcile_agent(mc: &Machine) -> Result<bool> {
    use plist::{Dictionary, Value as P};
    let mut d = Dictionary::new();
    d.insert("Label".into(), P::String(launchd::RECONCILE_LABEL.into()));
    d.insert(
        "ProgramArguments".into(),
        P::Array(
            [
                mc.launcher.to_string_lossy().as_ref(),
                "plugin",
                "reconcile",
                "--quiet",
            ]
            .iter()
            .map(|s| P::String(s.to_string()))
            .collect(),
        ),
    );
    d.insert("RunAtLoad".into(), P::Boolean(true));
    if !crate::pending::list(mc).is_empty() {
        d.insert("StartInterval".into(), P::Integer(REVOKE_RETRY_SECS.into()));
    }
    d.insert("ProcessType".into(), P::String("Background".into()));
    let mut buf = Vec::new();
    P::Dictionary(d)
        .to_writer_xml(&mut buf)
        .map_err(|e| Error::new(code::LAUNCHD_FAILED, e.to_string()))?;
    let path = reconcile_plist(mc);
    if std::fs::read(&path).is_ok_and(|b| b == buf) {
        return Ok(false);
    }
    fsx::write_atomic(&path, &buf, 0o644)?;
    Ok(true)
}

/// Keep the reconcile agent while plugins are installed or revokes are
/// pending; drop it otherwise. With `load`, a pending revoke also loads it
/// now (so retries don't wait for the next login). Reconcile itself never
/// reloads its own job.
fn sync_reconcile_agent(mc: &Machine, load: bool) -> Result<()> {
    let store = mc.store();
    let pending = !crate::pending::list(mc).is_empty();
    if store.list()?.is_empty() && !pending {
        fsx::remove_file(&reconcile_plist(mc))?;
        // Leave no empty plugins/ behind. remove_dir fails (and we keep it)
        // if anything remains, such as the index high-water mark, which must
        // outlive installs to keep refusing rolled-back indexes.
        let _ = std::fs::remove_dir(crate::pending::root(mc));
        let _ = std::fs::remove_dir(store.root());
        // Last: when reconcile itself is the job, this ends it.
        mc.launchd.bootout(launchd::RECONCILE_LABEL)?;
        return Ok(());
    }
    let changed = ensure_reconcile_agent(mc)?;
    if pending && load {
        let loaded = mc.launchd.state(launchd::RECONCILE_LABEL)? != JobState::NotLoaded;
        if changed || !loaded {
            mc.launchd
                .bootstrap(launchd::RECONCILE_LABEL, &reconcile_plist(mc))?;
        }
    }
    Ok(())
}

fn login_config(p: &Plan) -> serde_json::Map<String, Value> {
    p.settings
        .iter()
        .map(|s| (s.key.clone(), s.value.clone()))
        .collect()
}

fn run_login(
    mc: &Machine,
    layout: &Layout,
    m: &Manifest,
    installation: &str,
    p: &Plan,
    ui: &mut dyn Ui,
) -> Result<BTreeMap<String, Value>> {
    let a = m.auth.as_ref().expect("checked");
    let program = layout.release(m.release).join(&a.artifact);
    fsx::private_dir(&layout.logs())?;
    let log = layout.log("auth");
    let mut on_verify = |uri: &str, code: &str, exp: u64| ui.verify(uri, code, exp);
    let mut session = crate::auth::Session {
        manifest: m,
        program: &program,
        installation,
        keychain: mc.keychain.as_ref(),
        log: &log,
        on_verify: &mut on_verify,
    };
    let outputs = crate::auth::login(&mut session, login_config(p))?;
    ui.event(Event::LoggedIn);
    Ok(outputs)
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallSummary {
    pub name: String,
    pub version: String,
    pub release: u64,
    pub installation: String,
    pub digest: String,
    /// `installed`, `resumed`, `repaired` (already installed).
    pub outcome: &'static str,
    pub outputs: BTreeMap<String, Value>,
    pub services: Vec<String>,
}

/// Install (or resume, or repair) a plugin.
pub fn install(
    mc: &Machine,
    req: &Request<'_>,
    accept_digest: Option<&str>,
    fetcher: &dyn Fetch,
    ui: &mut dyn Ui,
) -> Result<InstallSummary> {
    let r = resolve::verify_manifest(req, fetcher, &mut |s| ui.event(Event::Checking(s)))?;
    let m = &r.manifest;
    let store = mc.store();
    let layout = store.layout(&m.name);
    // Nothing is written until consent; a fresh directory created only for
    // the lock is removed again if we stop before the journal exists.
    let fresh = !layout.root.exists();
    fsx::private_dir(store.root())?;
    fsx::private_dir(&layout.root)?;
    let lock = fsx::lock(&layout.lock_file(), &m.name)?;
    let res = install_locked(mc, req, accept_digest, fetcher, ui, &r, &store, &layout);
    if res.is_err() && fresh && !layout.journal().exists() && !layout.receipt().exists() {
        drop(lock);
        let _ = fsx::remove_tree(&layout.root);
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn install_locked(
    mc: &Machine,
    req: &Request<'_>,
    accept_digest: Option<&str>,
    fetcher: &dyn Fetch,
    ui: &mut dyn Ui,
    r: &Resolved,
    store: &Store,
    layout: &Layout,
) -> Result<InstallSummary> {
    let m = &r.manifest;
    let receipt = store.receipt(&m.name)?;
    let journal = store.journal(&m.name)?;
    let installed = state::check_receipt(m, &r.key, &r.manifest_sha256, receipt.as_ref())?;
    let mut explicit: BTreeMap<String, String> = req.sets.iter().cloned().collect();

    if let Some(rc) = &receipt
        && let Some(key) = m.flintvmd.as_ref().and_then(|d| d.image_setting.as_ref())
        && explicit
            .get(key)
            .is_some_and(|v| rc.values.get(key) != Some(v))
        && matches!(installed, Installed::SameRelease { .. })
    {
        return Err(Error::field(
            "flintvmd.image_setting",
            "cannot switch the guest image during repair; uninstall before choosing a different profile",
        ));
    }
    // Where to start, and with which identity.
    let (installation, mut outputs, mut step, outcome) = match (&installed, &receipt, &journal) {
        (Installed::Upgrade { from_version, .. }, Some(_), _) => {
            return Err(Error::new(
                code::USE_UPGRADE,
                format!(
                    "{} {from_version} is installed; {} is a new release",
                    m.name, m.version
                ),
            )
            .hint(format!("flintvm plugin upgrade {}", m.name)));
        }
        (Installed::SameRelease { .. }, Some(rc), _) if rc.state == InstallState::Active => {
            // Repair keeps the settings; changing them is `plugin set`.
            let differ: Vec<String> = req
                .sets
                .iter()
                .filter(|(k, v)| rc.values.get(k) != Some(v))
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            if !differ.is_empty() {
                return Err(Error::new(
                    code::SETTING_INVALID,
                    format!(
                        "{} is installed; --set does not change its settings",
                        m.name
                    ),
                )
                .hint(format!(
                    "flintvm plugin set {} {}",
                    m.name,
                    differ.join(" ")
                )));
            }
            if journal.is_some() {
                store.clear_journal(&m.name)?;
            }
            let summary = repair(mc, rc, ui)?;
            return Ok(summary);
        }
        (Installed::SameRelease { .. }, Some(rc), _) => {
            ui.say(&format!(
                "Resuming {} (installation {}, {})",
                m.name,
                rc.installation,
                rc.state.as_str()
            ));
            let step = if m.auth.is_some() && rc.outputs.is_empty() {
                Step::Staged
            } else {
                Step::Enrolled
            };
            (
                rc.installation.clone(),
                rc.outputs.clone(),
                Some(step),
                "resumed",
            )
        }
        (_, None, Some(j)) => {
            ui.say(&format!(
                "Resuming an interrupted install of {} (installation {}, last step {})",
                m.name,
                j.installation,
                j.step.as_str()
            ));
            let step = (j.manifest_sha256 == r.manifest_sha256).then_some(j.step);
            (j.installation.clone(), j.outputs.clone(), step, "resumed")
        }
        _ => (
            format!("i_{}", fsx::random_hex(8)),
            BTreeMap::new(),
            None,
            "installed",
        ),
    };

    let mut values: Vec<(String, String)> = match &receipt {
        Some(rc) => settings_pairs(&rc.values)
            .into_iter()
            .filter(|(k, _)| !explicit.contains_key(k))
            .chain(req.sets.iter().cloned())
            .collect(),
        None => req.sets.to_vec(),
    };
    let mut p = plan_for(
        mc,
        m,
        &r.key,
        r.source(),
        installed.clone(),
        &values,
        &explicit,
        &outputs,
    )?;
    if accept_digest.is_none()
        && receipt.is_none()
        && journal.is_none()
        && let Some(vms) = &p.vms
        && let Some(key) = &vms.image_setting
        && !explicit.contains_key(key)
        && !vms.alternatives.is_empty()
        && let Some(choice) = ui.choose_image(vms)?
    {
        explicit.insert(key.clone(), choice.clone());
        values.push((key.clone(), choice));
        p = plan_for(
            mc,
            m,
            &r.key,
            r.source(),
            installed.clone(),
            &values,
            &explicit,
            &outputs,
        )?;
    }
    let digest = p.consent.digest();

    // Consent, unless this resume already has it for exactly this digest.
    let consented = journal
        .as_ref()
        .is_some_and(|j| j.consent_digest == digest && j.manifest_sha256 == r.manifest_sha256)
        || receipt
            .as_ref()
            .is_some_and(|rc| rc.consent_digest == digest);
    if !consented {
        match accept_digest {
            Some(d) if d == digest => ui.say(&format!("Plan digest {digest} accepted")),
            Some(d) => {
                return Err(Error::new(
                    code::DIGEST_MISMATCH,
                    format!(
                        "--accept-plan-digest {} does not match this plan's digest {digest}",
                        text::escape(d)
                    ),
                )
                .hint(format!(
                    "review it: flintvm plugin install {} --plan",
                    req.source
                )));
            }
            None => {
                if !ui.consent(&p, &digest, None)? {
                    return Err(Error::new(code::CONSENT_DECLINED, "nothing was installed"));
                }
            }
        }
        step = step
            .filter(|s| *s >= Step::Staged)
            .or(Some(Step::Consented));
    }
    need_daemon_ui(mc, &p, ui)?;
    let now = fsx::now();
    let mut j = Journal {
        schema: 1,
        op: "install".into(),
        name: m.name.clone(),
        installation: installation.clone(),
        release: m.release,
        from_release: None,
        manifest_sha256: r.manifest_sha256.clone(),
        consent_digest: digest.clone(),
        step: step.unwrap_or(Step::Consented),
        outputs: outputs.clone(),
        started_at: journal.as_ref().map(|j| j.started_at).unwrap_or(now),
        updated_at: now,
    };
    let advance = |j: &mut Journal, s: Step| -> Result<()> {
        j.step = j.step.max(s);
        j.updated_at = fsx::now();
        store.write_journal(j)
    };
    advance(&mut j, Step::Consented)?;
    crash_at("consented");

    stage_release(layout, r, &p, fetcher, ui)?;
    advance(&mut j, Step::Staged)?;
    crash_at("staged");

    if let Some(a) = &m.auth
        && outputs.is_empty()
    {
        ui.event(Event::LoggingIn {
            origin: &a.origin,
            installation: &installation,
        });
        outputs = run_login(mc, layout, m, &installation, &p, ui)?;
        j.outputs = outputs.clone();
        p = plan_for(
            mc,
            m,
            &r.key,
            r.source(),
            installed.clone(),
            &values,
            &explicit,
            &outputs,
        )?;
    }
    advance(&mut j, Step::Enrolled)?;
    crash_at("enrolled");

    configure(mc, layout, &p)?;
    register_images(mc, layout, &p, &installation, ui)?;
    advance(&mut j, Step::Configured)?;
    crash_at("configured");

    let mut rc = Receipt {
        schema: state::RECEIPT_SCHEMA,
        name: m.name.clone(),
        version: m.version.clone(),
        release: m.release,
        installation: installation.clone(),
        publisher_id: m.publisher.id.clone(),
        publisher_key: r.key.base64().to_string(),
        manifest_url: r.url.to_string(),
        manifest_sha256: r.manifest_sha256.clone(),
        source: p.source.kind.to_string(),
        settings: explicit.clone(),
        values: values_of(&p),
        outputs: outputs.clone(),
        state: InstallState::Starting,
        consent_digest: digest.clone(),
        installed_at: receipt.as_ref().map(|r| r.installed_at).unwrap_or(now),
        updated_at: now,
        previous_release: None,
        last_failure: None,
    };
    store.write_receipt(&rc)?;
    advance(&mut j, Step::Started)?;
    if let Some(info) = &r.index {
        store.note_index_version(info.version)?;
    }
    ui.event(Event::StartingServices);
    if let Err(e) = activate(mc, layout, &p, ui) {
        let _ = stop_all(mc, &p);
        revoke_daemon(mc, &p, &installation);
        rc.state = InstallState::Failed;
        rc.updated_at = fsx::now();
        store.write_receipt(&rc)?;
        store.clear_journal(&m.name)?;
        let mut e = e;
        e.message
            .push_str("; stopped its jobs. Enrolment retained; nothing remote was started");
        e.hint = Some(format!(
            "flintvm plugin logs {} --service {}   then   flintvm plugin install {}   # resumes with the same identity",
            m.name,
            e.message.split_whitespace().next().unwrap_or(""),
            req.source
        ));
        return Err(e);
    }
    rc.state = InstallState::Active;
    rc.updated_at = fsx::now();
    store.write_receipt(&rc)?;
    crash_at("active");
    store.clear_journal(&m.name)?;
    ensure_reconcile_agent(mc)?;
    Ok(InstallSummary {
        name: m.name.clone(),
        version: m.version.clone(),
        release: m.release,
        installation,
        digest,
        outcome,
        outputs,
        services: p.agents.iter().map(|a| a.service.clone()).collect(),
    })
}

/// Same release already active: verify and repair (plists, loaded jobs).
fn repair(mc: &Machine, rc: &Receipt, ui: &mut dyn Ui) -> Result<InstallSummary> {
    let inst = load_installed(mc, rc)?;
    let layout = mc.store().layout(&rc.name);
    need_daemon_ui(mc, &inst.plan, ui)?;
    register_images(mc, &layout, &inst.plan, &rc.installation, ui)?;
    configure(mc, &layout, &inst.plan)?;
    let mut started = Vec::new();
    for a in &inst.plan.agents {
        if mc.launchd.state(&a.label)? == JobState::NotLoaded {
            let since = launcher::now_ms();
            mc.launchd.bootstrap(&a.label, Path::new(&a.plist_path))?;
            wait_ready(&layout, a, since)?;
            started.push(a.service.clone());
        }
    }
    ensure_reconcile_agent(mc)?;
    ui.say(&if started.is_empty() {
        format!(
            "{} {} is already installed and running; verified, nothing to do",
            rc.name, rc.version
        )
    } else {
        format!(
            "{} {} was installed; restarted {}",
            rc.name,
            rc.version,
            started.join(", ")
        )
    });
    Ok(InstallSummary {
        name: rc.name.clone(),
        version: rc.version.clone(),
        release: rc.release,
        installation: rc.installation.clone(),
        digest: rc.consent_digest.clone(),
        outcome: "repaired",
        outputs: rc.outputs.clone(),
        services: inst.plan.agents.iter().map(|a| a.service.clone()).collect(),
    })
}

fn require_receipt(store: &Store, name: &str) -> Result<Receipt> {
    if !text::is_id(name) {
        return Err(Error::new(
            code::NOT_INSTALLED,
            format!("{:?} is not a plugin name", text::escape(name)),
        ));
    }
    store.receipt(name)?.ok_or_else(|| {
        Error::new(code::NOT_INSTALLED, format!("{name} is not installed"))
            .hint("flintvm plugin ls lists installed plugins")
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct UpgradeSummary {
    pub name: String,
    pub from_version: String,
    pub from_release: u64,
    pub to_version: String,
    pub to_release: u64,
    pub new_grants: Vec<String>,
    pub digest: String,
    /// `up-to-date`, `planned`, `upgraded`.
    pub outcome: &'static str,
    #[serde(skip)]
    pub plan: Option<Plan>,
}

/// Stored values with `sets` applied on top (later wins), limited to the
/// settings `m` declares, and the explicit ones (consented to) likewise.
fn overlay(
    m: &Manifest,
    rc: &Receipt,
    sets: &[(String, String)],
) -> (Vec<(String, String)>, BTreeMap<String, String>) {
    let mut values = rc.values.clone();
    let mut explicit = rc.settings.clone();
    for (k, v) in sets {
        values.insert(k.clone(), v.clone());
        explicit.insert(k.clone(), v.clone());
    }
    // Unknown --set keys stay in: the plan refuses them by name.
    let declared = |k: &String| m.config.contains_key(k) || sets.iter().any(|(s, _)| s == k);
    values.retain(|k, _| declared(k));
    explicit.retain(|k, _| declared(k));
    (settings_pairs(&values), explicit)
}

/// Upgrade to the publisher's current release at the pinned URL and key,
/// with `sets` applied on top of the stored settings. When the release is
/// already installed and `sets` change something, this is [`set`].
pub fn upgrade(
    mc: &Machine,
    name: &str,
    sets: &[(String, String)],
    plan_only: bool,
    accept_digest: Option<&str>,
    fetcher: &dyn Fetch,
    ui: &mut dyn Ui,
) -> Result<UpgradeSummary> {
    let store = mc.store();
    let layout = store.layout(name);
    let old_receipt = require_receipt(&store, name)?;
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    // Recover an interrupted upgrade: before the switch the old generation
    // is still active; after it, the new one is and just needs starting.
    if let Some(j) = store.journal(name)?
        && j.op == "upgrade"
    {
        ui.say(&format!(
            "Recovering an interrupted upgrade to release {}",
            j.release
        ));
        store.clear_journal(name)?;
    }
    let old = load_installed(mc, &old_receipt)?;
    let req = Request {
        source: &old_receipt.manifest_url,
        publisher_key: Some(&old_receipt.publisher_key),
        sets: &[],
        data_dir: &mc.data_dir,
        launcher: &mc.launcher,
        local_hostname: mc.local_hostname.clone(),
        flintvm_version: &mc.flintvm_version,
        launch_agents_dir: &mc.launch_agents_dir,
        index: None,
        now: fsx::now(),
        stage: false,
        staging_parent: None,
    };
    let r = resolve::verify_manifest(&req, fetcher, &mut |s| ui.event(Event::Checking(s)))?;
    let m = &r.manifest;
    if m.name != name {
        return Err(Error::new(
            code::INDEX_MISMATCH,
            format!(
                "the manifest at the pinned URL is now {:?}",
                text::escape(&m.name)
            ),
        ));
    }
    let installed = state::check_receipt(m, &r.key, &r.manifest_sha256, Some(&old_receipt))?;
    if !sets.is_empty() && matches!(installed, Installed::SameRelease { .. }) {
        let s = set_locked(mc, &old_receipt, old, sets, plan_only, accept_digest, ui)?;
        return Ok(UpgradeSummary {
            name: s.name,
            from_version: s.version.clone(),
            from_release: s.release,
            to_version: s.version,
            to_release: s.release,
            new_grants: s.new_grants,
            digest: s.digest,
            outcome: match s.outcome {
                "unchanged" => "up-to-date",
                "applied" => "upgraded",
                o => o,
            },
            plan: s.plan,
        });
    }
    let (values, explicit) = overlay(m, &old_receipt, sets);
    let mut p = plan_for(
        mc,
        m,
        &r.key,
        r.source(),
        installed.clone(),
        &values,
        &explicit,
        &old_receipt.outputs,
    )?;
    let digest = p.consent.digest();
    let new_grants = plan::new_grants(&old.plan, &p);
    let mut summary = UpgradeSummary {
        name: name.to_string(),
        from_version: old_receipt.version.clone(),
        from_release: old_receipt.release,
        to_version: m.version.clone(),
        to_release: m.release,
        new_grants: new_grants.clone(),
        digest: digest.clone(),
        outcome: "planned",
        plan: Some(p.clone()),
    };
    if matches!(installed, Installed::SameRelease { .. }) {
        summary.outcome = "up-to-date";
        return Ok(summary);
    }
    if plan_only {
        return Ok(summary);
    }
    if !new_grants.is_empty() {
        match accept_digest {
            Some(d) if d == digest => {}
            Some(d) => {
                return Err(Error::new(
                    code::DIGEST_MISMATCH,
                    format!(
                        "--accept-plan-digest {} does not match {digest}",
                        text::escape(d)
                    ),
                ));
            }
            None => {
                if !ui.consent(&p, &digest, Some(&new_grants))? {
                    return Err(Error::new(
                        code::CONSENT_DECLINED,
                        format!("kept {} {} running", name, old_receipt.version),
                    ));
                }
            }
        }
    } else {
        ui.say(&format!(
            "{name} {} → {} · same signer · grants unchanged",
            old_receipt.version, m.version
        ));
    }
    need_daemon_ui(mc, &p, ui)?;
    let now = fsx::now();
    let mut j = Journal {
        schema: 1,
        op: "upgrade".into(),
        name: name.to_string(),
        installation: old_receipt.installation.clone(),
        release: m.release,
        from_release: Some(old_receipt.release),
        manifest_sha256: r.manifest_sha256.clone(),
        consent_digest: digest.clone(),
        step: Step::Consented,
        outputs: old_receipt.outputs.clone(),
        started_at: now,
        updated_at: now,
    };
    store.write_journal(&j)?;
    stage_release(&layout, &r, &p, fetcher, ui)?;
    j.step = Step::Staged;
    store.write_journal(&j)?;

    let mut outputs = old_receipt.outputs.clone();
    let auth_changed = new_grants.iter().any(|g| g.starts_with("login "));
    if m.auth.is_some() && (outputs.is_empty() || auth_changed) {
        ui.say("The login scope changed; logging in again");
        outputs = run_login(mc, &layout, m, &old_receipt.installation, &p, ui)?;
        p = plan_for(
            mc,
            m,
            &r.key,
            r.source(),
            installed.clone(),
            &values,
            &explicit,
            &outputs,
        )?;
    }
    ui.say(&format!("Stopping {} {}", name, old_receipt.version));
    let inst = old_receipt.installation.clone();
    // Everything from here to a healthy new generation is one apply: any
    // failure rolls back to the previous generation, which was approved
    // already, so it never asks again.
    let applied = (|| -> Result<Receipt> {
        stop_all(mc, &old.plan)?;
        revoke_daemon(mc, &old.plan, &inst);
        crate::hooks::fail_at("upgrade-configure")?;
        configure(mc, &layout, &p)?;
        crate::hooks::fail_at("upgrade-images")?;
        register_images(mc, &layout, &p, &inst, ui)?;
        let mut rc = old_receipt.clone();
        rc.version = m.version.clone();
        rc.release = m.release;
        rc.manifest_sha256 = r.manifest_sha256.clone();
        rc.consent_digest = digest.clone();
        rc.values = values_of(&p);
        rc.settings = explicit.clone();
        rc.outputs = outputs.clone();
        rc.state = InstallState::Starting;
        rc.previous_release = Some(old_receipt.release);
        rc.last_failure = None;
        rc.updated_at = fsx::now();
        store.write_receipt(&rc)?;
        crash_at("upgrade-switched");
        activate(mc, &layout, &p, ui)?;
        Ok(rc)
    })();
    let mut rc = match applied {
        Ok(rc) => rc,
        Err(e) => {
            ui.say(&format!(
                "{} {} failed ({}); rolling back to {}",
                name, m.version, e.message, old_receipt.version
            ));
            let _ = stop_all(mc, &p);
            revoke_daemon(mc, &p, &inst);
            let mut back = old_receipt.clone();
            let restored = (|| -> Result<()> {
                configure(mc, &layout, &old.plan)?;
                register_images(mc, &layout, &old.plan, &inst, ui)?;
                store.write_receipt(&back)?;
                activate(mc, &layout, &old.plan, ui)
            })();
            back.last_failure = Some(crate::state::Failure {
                version: m.version.clone(),
                release: m.release,
                error: e.message.clone(),
                at: fsx::now(),
                restored: restored.is_ok(),
            });
            back.updated_at = fsx::now();
            if restored.is_err() {
                back.state = InstallState::Failed;
            }
            store.write_receipt(&back)?;
            store.clear_journal(name)?;
            if back.release != m.release {
                crate::state::discard_release(&layout, m.release);
            }
            return Err(Error::new(
                code::UPGRADE_FAILED,
                format!(
                    "{} {} failed ({}); {}",
                    name,
                    m.version,
                    e.message,
                    match restored {
                        Ok(()) => format!("rolled back: {} is running again", old_receipt.version),
                        Err(e2) => format!(
                            "and restoring {} failed too: {}",
                            old_receipt.version, e2.message
                        ),
                    }
                ),
            )
            .hint(format!(
                "flintvm plugin logs {name}; flintvm plugin status {name}"
            )));
        }
    };
    rc.state = InstallState::Active;
    store.write_receipt(&rc)?;
    store.clear_journal(name)?;
    prune_releases(&layout, m, rc.release, old_receipt.release)?;
    summary.outcome = "upgraded";
    Ok(summary)
}

#[derive(Debug, Clone, Serialize)]
pub struct SetSummary {
    pub name: String,
    pub version: String,
    pub release: u64,
    /// Settings whose value changes: key → (from, to).
    pub changed: BTreeMap<String, (String, String)>,
    /// Grants the new values add (consent needed) and remove.
    pub new_grants: Vec<String>,
    pub removed_grants: Vec<String>,
    pub digest: String,
    /// Services restarted (or, planned, that would be).
    pub restart: Vec<String>,
    /// `unchanged`, `planned`, `applied`.
    pub outcome: &'static str,
    #[serde(skip)]
    pub plan: Option<Plan>,
}

/// Change settings of the installed release: validate `sets` against the
/// manifest's bounds, re-render the plan, ask for any grants they add (or
/// take `accept_digest`), then apply like an upgrade to the same release:
/// rewrite config files and jobs, restart the services affected, record
/// the values in the receipt. Any failure restores the previous settings.
/// No network.
pub fn set(
    mc: &Machine,
    name: &str,
    sets: &[(String, String)],
    plan_only: bool,
    accept_digest: Option<&str>,
    ui: &mut dyn Ui,
) -> Result<SetSummary> {
    if sets.is_empty() {
        return Err(Error::new(code::SETTING_INVALID, "no settings given")
            .hint(format!("flintvm plugin set {name} KEY=VALUE…")));
    }
    let store = mc.store();
    let layout = store.layout(name);
    let rc = require_receipt(&store, name)?;
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    if let Some(j) = store.journal(name)? {
        return Err(Error::new(
            code::PLUGIN_BUSY,
            format!("an interrupted {} of {name} is pending", j.op),
        )
        .hint(format!(
            "flintvm plugin install {name} finishes or rolls it back"
        )));
    }
    let old = load_installed(mc, &rc)?;
    set_locked(mc, &rc, old, sets, plan_only, accept_digest, ui)
}

/// Services to restart for a settings change: all of them when a config
/// file or the network policy changed (any service may read them), else
/// those whose job changed, plus flintvmd clients when VM grants changed.
fn affected(old: &Plan, new: &Plan) -> Vec<String> {
    let files = |p: &Plan| {
        p.files
            .iter()
            .map(|f| (f.path.clone(), f.content.clone()))
            .collect::<Vec<_>>()
    };
    let everything = files(old) != files(new) || json_differs(&old.network, &new.network);
    let vms = json_differs(&old.vms, &new.vms);
    new.agents
        .iter()
        .filter(|a| {
            everything
                || (vms && a.flintvmd_client)
                || old
                    .agents
                    .iter()
                    .find(|o| o.label == a.label)
                    .is_none_or(|o| json_differs(o, *a))
        })
        .map(|a| a.service.clone())
        .collect()
}

fn set_locked(
    mc: &Machine,
    rc: &Receipt,
    old: InstalledRelease,
    sets: &[(String, String)],
    plan_only: bool,
    accept_digest: Option<&str>,
    ui: &mut dyn Ui,
) -> Result<SetSummary> {
    let store = mc.store();
    let name = rc.name.as_str();
    let layout = store.layout(name);
    let m = &old.manifest;
    let (values, explicit) = overlay(m, rc, sets);
    let p = plan_for(
        mc,
        m,
        &old.key,
        old.plan.source.clone(),
        old.plan.installed.clone(),
        &values,
        &explicit,
        &rc.outputs,
    )?;
    let new_values = values_of(&p);
    // Only the installed profile was staged. Reject a change before revoking
    // grants or stopping services, rather than trying to use a missing disk.
    if let Some(key) = m.flintvmd.as_ref().and_then(|d| d.image_setting.as_ref())
        && values_of(&old.plan).get(key) != new_values.get(key)
    {
        return Err(Error::field(
            "flintvmd.image_setting",
            "uninstall and reinstall to select another guest image profile",
        ));
    }
    let changed: BTreeMap<String, (String, String)> = new_values
        .iter()
        .filter_map(|(k, v)| {
            let was = rc.values.get(k).cloned().unwrap_or_default();
            (was != *v).then(|| (k.clone(), (was, v.clone())))
        })
        .collect();
    let digest = p.consent.digest();
    let new_grants = plan::new_grants(&old.plan, &p);
    let (before, after) = (plan::grants(&old.plan), plan::grants(&p));
    let removed_grants: Vec<String> = before.difference(&after).cloned().collect();
    let restart = affected(&old.plan, &p);
    let mut summary = SetSummary {
        name: name.to_string(),
        version: rc.version.clone(),
        release: rc.release,
        changed: changed.clone(),
        new_grants: new_grants.clone(),
        removed_grants,
        digest: digest.clone(),
        restart: restart.clone(),
        outcome: "planned",
        plan: Some(p.clone()),
    };
    if changed.is_empty() {
        summary.outcome = "unchanged";
        summary.restart.clear();
        return Ok(summary);
    }
    if plan_only {
        return Ok(summary);
    }
    if !new_grants.is_empty() {
        match accept_digest {
            Some(d) if d == digest => {}
            Some(d) => {
                return Err(Error::new(
                    code::DIGEST_MISMATCH,
                    format!(
                        "--accept-plan-digest {} does not match {digest}",
                        text::escape(d)
                    ),
                ));
            }
            None => {
                if !ui.consent(&p, &digest, Some(&new_grants))? {
                    return Err(Error::new(
                        code::CONSENT_DECLINED,
                        format!("kept {name}'s settings"),
                    ));
                }
            }
        }
    }
    need_daemon_ui(mc, &p, ui)?;
    let inst = rc.installation.clone();
    let by_service = |p: &Plan| -> Vec<plan::PlanAgent> {
        p.agents
            .iter()
            .filter(|a| restart.contains(&a.service))
            .cloned()
            .collect()
    };
    let apply = |from: &Plan, to: &Plan, receipt: &Receipt, ui: &mut dyn Ui| -> Result<()> {
        let (stop, start) = (by_service(from), by_service(to));
        for a in stop.iter().rev() {
            mc.launchd.bootout(&a.label)?;
        }
        if json_differs(&from.vms, &to.vms) {
            revoke_daemon(mc, from, &inst);
        }
        configure(mc, &layout, to)?;
        register_images(mc, &layout, to, &inst, ui)?;
        store.write_receipt(receipt)?;
        for a in &start {
            restart_job(mc, &layout, a)?;
        }
        Ok(())
    };
    let mut next = rc.clone();
    next.values = new_values;
    next.settings = explicit;
    next.consent_digest = digest;
    next.last_failure = None;
    next.updated_at = fsx::now();
    ui.say(&format!(
        "Applying {} setting{} to {name}{}",
        changed.len(),
        if changed.len() == 1 { "" } else { "s" },
        if restart.is_empty() {
            String::new()
        } else {
            format!("; restarting {}", restart.join(", "))
        }
    ));
    if let Err(e) = (|| {
        crate::hooks::fail_at("set-apply")?;
        apply(&old.plan, &p, &next, ui)
    })() {
        ui.say(&format!(
            "Applying failed ({}); restoring the previous settings",
            e.message
        ));
        let restored = apply(&p, &old.plan, rc, ui);
        let mut back = rc.clone();
        if restored.is_err() {
            back.state = InstallState::Failed;
        }
        back.updated_at = fsx::now();
        store.write_receipt(&back)?;
        return Err(Error::new(
            code::SET_FAILED,
            format!(
                "applying {name}'s settings failed ({}); {}",
                e.message,
                match restored {
                    Ok(()) => "the previous settings are back".to_string(),
                    Err(e2) => format!("and restoring them failed too: {}", e2.message),
                }
            ),
        )
        .hint(format!(
            "flintvm plugin logs {name}; flintvm plugin status {name}"
        )));
    }
    summary.outcome = "applied";
    Ok(summary)
}

fn json_differs<T: Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_string(a).ok() != serde_json::to_string(b).ok()
}

/// Keep the active release and up to `retain_previous` older ones.
fn prune_releases(layout: &Layout, m: &Manifest, active: u64, previous: u64) -> Result<()> {
    let keep = m.upgrade.as_ref().map(|u| u.retain_previous).unwrap_or(1);
    let mut older: Vec<u64> = std::fs::read_dir(layout.releases())
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_string_lossy().parse::<u64>().ok())
                .filter(|r| *r != active)
                .collect()
        })
        .unwrap_or_default();
    older.sort_unstable_by(|a, b| b.cmp(a));
    let _ = previous;
    for r in older.iter().skip(keep as usize) {
        fsx::remove_tree(&layout.release(*r))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoveSummary {
    pub name: String,
    pub stopped: Vec<String>,
    /// `revoked`, `already-gone`, `not-needed`, or `failed: …`.
    pub remote: String,
    pub keychain_items_deleted: usize,
    /// Keychain items kept until a pending revoke completes.
    pub keychain_items_kept: usize,
    pub retained: Vec<String>,
    /// VMs the plugin created, left running or stopped under local control.
    pub vms_left: Vec<String>,
    /// Guest images registered for it, deleted from flintvmd.
    pub images_removed: Vec<String>,
}

/// Remove a plugin: stop and unload its jobs, revoke its remote identity if
/// it says to, delete its Keychain items, plists, programs and config. Keep
/// `[uninstall].retain` paths unless `purge`.
pub fn remove(mc: &Machine, name: &str, purge: bool, ui: &mut dyn Ui) -> Result<RemoveSummary> {
    let store = mc.store();
    let layout = store.layout(name);
    if !text::is_id(name) || !layout.root.is_dir() {
        return Err(Error::new(
            code::NOT_INSTALLED,
            format!("{} is not installed", text::escape(name)),
        ));
    }
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    let receipt = store.receipt(name)?;
    let journal = store.journal(name)?;
    let installed = receipt.as_ref().and_then(|r| load_installed(mc, r).ok());
    // A partial install has no receipt; its manifest is in the release dir.
    let manifest = installed.as_ref().map(|i| i.manifest.clone()).or_else(|| {
        let j = journal.as_ref()?;
        let bytes = std::fs::read(layout.release(j.release).join("manifest.toml")).ok()?;
        manifest::parse(&bytes).ok()
    });
    let installation = receipt
        .as_ref()
        .map(|r| r.installation.clone())
        .or_else(|| journal.as_ref().map(|j| j.installation.clone()));
    let outputs = receipt
        .as_ref()
        .map(|r| r.outputs.clone())
        .filter(|o| !o.is_empty())
        .or_else(|| journal.as_ref().map(|j| j.outputs.clone()))
        .unwrap_or_default();

    let mut stopped = Vec::new();
    let mut labels: Vec<String> = owned_plists(mc, name).into_iter().map(|(l, _)| l).collect();
    if let Some(i) = &installed {
        for a in i.plan.agents.iter().rev() {
            if !labels.contains(&a.label) {
                labels.push(a.label.clone());
            }
        }
    }
    for l in &labels {
        if mc.launchd.state(l)? != JobState::NotLoaded {
            stopped.push(l.clone());
        }
        mc.launchd.bootout(l)?;
    }
    crash_at("rm-booted-out");
    let uses_daemon = manifest.as_ref().is_some_and(|m| m.flintvmd.is_some());
    if uses_daemon && let Some(inst) = &installation {
        let _ = daemon(mc).plugin_revoke(inst);
    }
    // VMs the plugin created stay, under your control (never reclaimed by a
    // reinstall, which gets a new installation ID).
    let vms_left: Vec<String> = installation
        .as_ref()
        .filter(|_| uses_daemon)
        .and_then(|inst| {
            let labels = std::collections::BTreeMap::from([(
                flint_api::OWNER_LABEL.to_string(),
                inst.clone(),
            )]);
            daemon(mc).list_vms_with_labels(&labels).ok()
        })
        .unwrap_or_default()
        .into_iter()
        .map(|v| v.name)
        .collect();
    // Its registered guest images go; one a remaining VM still uses stays.
    let images_removed: Vec<String> = installation
        .as_ref()
        .filter(|_| uses_daemon)
        .map(|inst| {
            daemon(mc)
                .list_images()
                .unwrap_or_default()
                .into_iter()
                .filter(|i| {
                    i.labels.get(flint_api::OWNER_LABEL) == Some(inst)
                        && i.labels.contains_key("flint.plugin_image")
                })
                .filter(|i| daemon(mc).delete_image(&i.reference).is_ok())
                .map(|i| i.reference)
                .collect()
        })
        .unwrap_or_default();

    let mut remote = "not-needed".to_string();
    // Kept for a pending revoke (the login program's own credentials).
    let mut keep: Vec<String> = Vec::new();
    if let (Some(m), Some(inst)) = (&manifest, &installation)
        && m.auth.as_ref().is_some_and(|a| !a.revoke_args.is_empty())
        && m.uninstall.as_ref().is_some_and(|u| u.revoke)
        && !outputs.is_empty()
    {
        ui.say("Revoking the remote identity");
        let release = receipt
            .as_ref()
            .map(|r| r.release)
            .or(journal.as_ref().map(|j| j.release))
            .unwrap_or(m.release);
        let program = layout
            .release(release)
            .join(&m.auth.as_ref().unwrap().artifact);
        let log = layout.log("auth");
        let mut on_verify = |_: &str, _: &str, _: u64| {};
        let mut session = crate::auth::Session {
            manifest: m,
            program: &program,
            installation: inst,
            keychain: mc.keychain.as_ref(),
            log: &log,
            on_verify: &mut on_verify,
        };
        remote = match crate::auth::revoke(&mut session, &outputs) {
            Ok(false) => "revoked".into(),
            Ok(true) => "already-gone".into(),
            // The hub is unreachable (or refused): remove everything local
            // now and keep only what the revoke needs to retry later.
            Err(e) => {
                let bytes = std::fs::read(layout.release(release).join("manifest.toml"))
                    .unwrap_or_default();
                match crate::pending::record(
                    mc, m, &bytes, &program, inst, release, &outputs, &e.message,
                ) {
                    Ok(p) => {
                        keep = p.credentials;
                        format!("pending: {}", e.message)
                    }
                    Err(e2) => format!(
                        "failed: {} (and it can't be retried: {})",
                        e.message, e2.message
                    ),
                }
            }
        };
    }

    let mut deleted = 0;
    if let (Some(m), Some(inst)) = (&manifest, &installation) {
        for c in m.credentials.iter().filter(|c| !keep.contains(&c.id)) {
            let account = keychain::account(name, inst, &c.id);
            if mc
                .keychain
                .presence(&account)
                .is_ok_and(|p| p != keychain::Presence::Missing)
            {
                deleted += 1;
            }
            mc.keychain.delete(&account)?;
        }
    }
    for (_, path) in owned_plists(mc, name) {
        fsx::remove_file(&path)?;
    }

    let retain: Vec<String> = if purge {
        Vec::new()
    } else {
        manifest
            .as_ref()
            .and_then(|m| m.uninstall.as_ref())
            .map(|u| u.retain.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|p| layout.root.join(p).exists())
            .collect()
    };
    for d in [
        layout.releases(),
        layout.config(),
        layout.health(),
        layout.run(),
        layout.logs(),
    ] {
        if !retain.iter().any(|r| layout.root.join(r).starts_with(&d)) {
            fsx::remove_tree(&d)?;
        }
    }
    // state/: keep only retained paths.
    if let Ok(rd) = std::fs::read_dir(layout.state()) {
        for e in rd.flatten() {
            let rel = format!("state/{}", e.file_name().to_string_lossy());
            if !retain
                .iter()
                .any(|r| r == &rel || r.starts_with(&format!("{rel}/")))
            {
                fsx::remove_tree(&e.path())?;
            }
        }
    }
    fsx::remove_file(&layout.receipt())?;
    fsx::remove_file(&layout.journal())?;
    if retain.is_empty() {
        fsx::remove_tree(&layout.root)?;
    } else {
        fsx::remove_file(&layout.lock_file())?;
    }
    sync_reconcile_agent(mc, true)?;
    Ok(RemoveSummary {
        name: name.to_string(),
        stopped,
        remote,
        keychain_items_deleted: deleted,
        keychain_items_kept: keep.len(),
        retained: retain
            .iter()
            .map(|r| layout.root.join(r).to_string_lossy().into_owned())
            .collect(),
        vms_left,
        images_removed,
    })
}

/// `plugin adopt NAME --from-data-dir DIR VM…`: move stopped VMs from another
/// flint/flintvm data directory (a `hosts connect` host's private store, a
/// 0.1 `~/.flint`) into flintvmd, owned by this installation, each in one
/// transaction (flintd's `import`).
pub fn adopt_from(
    mc: &Machine,
    name: &str,
    data_dir: &Path,
    image_store: Option<&Path>,
    vms: &[String],
) -> Result<flint_api::VmImportResponse> {
    let rc = require_receipt(&mc.store(), name)?;
    let abs = |p: &Path| {
        std::fs::canonicalize(p)
            .map(|p| p.display().to_string())
            .map_err(|e| Error::new(code::DAEMON_FAILED, format!("{}: {e}", p.display())))
    };
    daemon(mc)
        .import_vms(&flint_api::VmImportRequest {
            data_dir: abs(data_dir)?,
            image_store: image_store.map(abs).transpose()?,
            vms: vms.to_vec(),
            owner: Some(rc.installation.clone()),
        })
        .map_err(|e| match e.status() {
            Some(_) => Error::new(code::DAEMON_FAILED, e.to_string()),
            None => Error::new(code::DAEMON_UNAVAILABLE, "flintvmd is not running")
                .hint("flintvm daemon start"),
        })
}

/// `plugin adopt NAME VM…`: explicitly move unowned VMs (and their
/// snapshots) into this installation's flintvmd namespace.
pub fn adopt(mc: &Machine, name: &str, vms: &[String]) -> Result<flint_api::PluginAdoptResponse> {
    let rc = require_receipt(&mc.store(), name)?;
    daemon(mc)
        .plugin_adopt(
            &rc.installation,
            &flint_api::PluginAdoptRequest { vms: vms.to_vec() },
        )
        .map_err(|e| match e.status() {
            Some(_) => Error::new(code::DAEMON_FAILED, e.to_string()),
            None => Error::new(code::DAEMON_UNAVAILABLE, "flintvmd is not running")
                .hint("flintvm daemon start"),
        })
}

/// `plugin auth NAME login`: (re)run the login with the same installation,
/// then restart the jobs.
pub fn auth_login(mc: &Machine, name: &str, ui: &mut dyn Ui) -> Result<BTreeMap<String, Value>> {
    let store = mc.store();
    let layout = store.layout(name);
    let mut rc = require_receipt(&store, name)?;
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    let inst = load_installed(mc, &rc)?;
    if inst.manifest.auth.is_none() {
        return Err(Error::new(
            code::AUTH_FAILED,
            format!("{name} has no login"),
        ));
    }
    stop_all(mc, &inst.plan)?;
    let outputs = run_login(
        mc,
        &layout,
        &inst.manifest,
        &rc.installation,
        &inst.plan,
        ui,
    )?;
    rc.outputs = outputs.clone();
    rc.state = InstallState::Starting;
    rc.updated_at = fsx::now();
    store.write_receipt(&rc)?;
    let inst = load_installed(mc, &rc)?;
    configure(mc, &layout, &inst.plan)?;
    match activate(mc, &layout, &inst.plan, ui) {
        Ok(()) => rc.state = InstallState::Active,
        Err(e) => {
            let _ = stop_all(mc, &inst.plan);
            rc.state = InstallState::Failed;
            store.write_receipt(&rc)?;
            return Err(e);
        }
    }
    store.write_receipt(&rc)?;
    Ok(outputs)
}

/// `plugin auth NAME logout`: stop jobs, revoke the remote identity, forget
/// the keys. Installed files stay.
pub fn auth_logout(mc: &Machine, name: &str, ui: &mut dyn Ui) -> Result<String> {
    let store = mc.store();
    let layout = store.layout(name);
    let mut rc = require_receipt(&store, name)?;
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    let inst = load_installed(mc, &rc)?;
    let Some(a) = &inst.manifest.auth else {
        return Err(Error::new(
            code::AUTH_FAILED,
            format!("{name} has no login"),
        ));
    };
    stop_all(mc, &inst.plan)?;
    revoke_daemon(mc, &inst.plan, &rc.installation);
    let mut remote = "not-needed".to_string();
    if !a.revoke_args.is_empty() && !rc.outputs.is_empty() {
        ui.say("Revoking the remote identity");
        let program = layout.release(rc.release).join(&a.artifact);
        let log = layout.log("auth");
        let mut on_verify = |_: &str, _: &str, _: u64| {};
        let mut session = crate::auth::Session {
            manifest: &inst.manifest,
            program: &program,
            installation: &rc.installation,
            keychain: mc.keychain.as_ref(),
            log: &log,
            on_verify: &mut on_verify,
        };
        remote = match crate::auth::revoke(&mut session, &rc.outputs) {
            Ok(false) => "revoked".into(),
            Ok(true) => "already-gone".into(),
            Err(e) => format!("failed: {}", e.message),
        };
    }
    for c in &inst.manifest.credentials {
        mc.keychain
            .delete(&keychain::account(name, &rc.installation, &c.id))?;
    }
    rc.outputs.clear();
    rc.state = InstallState::NeedsAuth;
    rc.updated_at = fsx::now();
    store.write_receipt(&rc)?;
    Ok(remote)
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub service: String,
    pub label: String,
    pub loaded: bool,
    pub pid: Option<u32>,
    pub health: Option<launcher::Health>,
    pub expect: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CredentialStatus {
    pub id: String,
    pub stored: bool,
    /// `stored`, `missing` or `needs-approval` (stored by an older flintvm;
    /// `flintvm plugin approve NAME`). Found without reading the secret.
    pub state: &'static str,
    pub readers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub name: String,
    pub version: String,
    pub release: u64,
    pub state: InstallState,
    pub installation: String,
    pub publisher_id: String,
    pub key_id: String,
    pub source: String,
    pub outputs: BTreeMap<String, Value>,
    pub services: Vec<ServiceStatus>,
    pub credentials: Vec<CredentialStatus>,
    pub keychain: String,
    pub grants: Vec<String>,
    /// Current settings with their bounds (`flintvm plugin set` changes them).
    pub settings: Vec<SettingStatus>,
    pub retained: Vec<String>,
    pub interrupted: Option<String>,
    /// flintvmd as this plugin sees it (only for plugins with `[flintvmd]`).
    pub daemon: Option<DaemonStatus>,
    /// The last upgrade that failed and was rolled back.
    pub last_failure: Option<crate::state::Failure>,
    /// Remote revokes of earlier installations of this name, still pending.
    pub pending_revokes: Vec<crate::pending::Pending>,
    /// Everything that needs attention, most important first.
    pub problems: Vec<String>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingStatus {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub value: Value,
    /// `set` (chosen with --set or `plugin set`) or `default`.
    pub source: &'static str,
    /// What `plugin set` accepts, e.g. `1-4` or `warn | info`.
    pub allowed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub sessions: Vec<flint_api::PluginSessionInfo>,
    /// flintvmd's version, when it is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// One credential's outcome in `approve`.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovedItem {
    pub id: String,
    /// `missing`, `already-readable` or `approved`.
    pub result: &'static str,
    /// An older build's copy that could not be removed (no longer used).
    pub legacy_left: bool,
}

/// `flintvm plugin approve NAME`, run in the foreground: make every stored
/// credential of `name` readable by this flintvm without prompts, at most
/// one Keychain dialog per item (items stored by older builds are read once
/// and stored again as items this build owns). Services that stopped with
/// `needs-approval` are started again; their names are returned.
pub fn approve(mc: &Machine, name: &str) -> Result<(Vec<ApprovedItem>, Vec<String>)> {
    let store = mc.store();
    let rc = require_receipt(&store, name)?;
    let inst = load_installed(mc, &rc)?;
    let mut items = Vec::new();
    for c in &inst.manifest.credentials {
        let account = keychain::account(name, &rc.installation, &c.id);
        let (result, legacy_left) = match mc.keychain.approve(&account)? {
            keychain::Approved::Missing => ("missing", false),
            keychain::Approved::AlreadyReadable => ("already-readable", false),
            keychain::Approved::Migrated { legacy_left } => ("approved", legacy_left),
        };
        items.push(ApprovedItem {
            id: c.id.clone(),
            result,
            legacy_left,
        });
    }
    let layout = store.layout(name);
    let blocked: Vec<String> = inst
        .plan
        .agents
        .iter()
        .filter(|a| {
            launcher::read_health(&layout, &a.service).is_some_and(|h| h.state == "needs-approval")
        })
        .map(|a| a.service.clone())
        .collect();
    let mut restarted = Vec::new();
    for svc in &blocked {
        restarted.extend(restart(mc, name, Some(svc))?);
    }
    Ok((items, restarted))
}

pub fn status(mc: &Machine, name: &str) -> Result<Status> {
    let store = mc.store();
    let layout = store.layout(name);
    let rc = require_receipt(&store, name)?;
    let inst = load_installed(mc, &rc)?;
    let mut services = Vec::new();
    for a in &inst.plan.agents {
        let st = mc.launchd.state(&a.label)?;
        services.push(ServiceStatus {
            service: a.service.clone(),
            label: a.label.clone(),
            loaded: st != JobState::NotLoaded,
            pid: match st {
                JobState::Loaded { pid } => pid,
                JobState::NotLoaded => None,
            },
            health: launcher::read_health(&layout, &a.service),
            expect: a.health.as_ref().map(|h| h.expect.clone()),
        });
    }
    let credentials = inst
        .manifest
        .credentials
        .iter()
        .map(|c| {
            // Attributes only: status never reads a secret, so it can never
            // wait on a Keychain dialog.
            let presence = mc
                .keychain
                .presence(&keychain::account(name, &rc.installation, &c.id))
                .unwrap_or(keychain::Presence::Missing);
            CredentialStatus {
                id: c.id.clone(),
                stored: presence != keychain::Presence::Missing,
                state: match presence {
                    keychain::Presence::Stored => "stored",
                    keychain::Presence::Missing => "missing",
                    keychain::Presence::NeedsApproval => "needs-approval",
                },
                readers: c.readers.clone(),
            }
        })
        .collect::<Vec<_>>();
    let daemon =
        inst.plan.vms.as_ref().map(
            |_| match daemon(mc).plugin_sessions(Some(&rc.installation)) {
                Ok(sessions) => DaemonStatus {
                    running: true,
                    sessions,
                    version: daemon(mc).info().ok().map(|i| i.version),
                },
                Err(_) => DaemonStatus {
                    running: false,
                    sessions: Vec::new(),
                    version: None,
                },
            },
        );
    let pending_revokes: Vec<_> = crate::pending::list(mc)
        .into_iter()
        .filter(|p| p.name == name)
        .collect();
    let (problems, next) = diagnose(
        name,
        &rc,
        &services,
        &credentials,
        daemon.as_ref(),
        &pending_revokes,
    );
    let retained = inst
        .manifest
        .uninstall
        .as_ref()
        .map(|u| u.retain.clone())
        .unwrap_or_default();
    Ok(Status {
        name: rc.name.clone(),
        version: rc.version.clone(),
        release: rc.release,
        state: rc.state,
        installation: rc.installation.clone(),
        publisher_id: rc.publisher_id.clone(),
        key_id: inst.key.key_id(),
        source: rc.manifest_url.clone(),
        outputs: rc.outputs.clone(),
        services,
        credentials,
        keychain: mc.keychain.describe().to_string(),
        grants: plan::grants(&inst.plan).into_iter().collect(),
        settings: inst
            .plan
            .settings
            .iter()
            .map(|x| SettingStatus {
                key: x.key.clone(),
                kind: x.kind,
                value: x.value.clone(),
                source: if rc.settings.contains_key(&x.key) {
                    "set"
                } else {
                    "default"
                },
                allowed: x.allowed.clone(),
            })
            .collect(),
        retained,
        interrupted: store
            .journal(name)?
            .map(|j| format!("{} at {}", j.op, j.step.as_str())),
        daemon,
        last_failure: rc.last_failure.clone(),
        pending_revokes,
        problems,
        next,
    })
}

/// What needs attention and the one command to run next.
/// Installed, active plugins with a running launcher that doesn't match this
/// flintvm or flintvmd, and why (an upgrade left it on the previous build).
pub fn stale_plugins(mc: &Machine) -> Result<Vec<(String, Vec<String>)>> {
    let mut out = Vec::new();
    for name in mc.store().names()? {
        let Ok(st) = status(mc, &name) else { continue };
        if st.state != InstallState::Active {
            continue;
        }
        let why: Vec<String> = st
            .services
            .iter()
            .filter_map(|s| {
                stale_launcher(&name, s, st.daemon.as_ref())
                    .filter(|(_, fix)| fix.starts_with("flintvm plugin restart"))
                    .map(|(w, _)| format!("{}: {w}", s.service))
            })
            .collect();
        if !why.is_empty() {
            out.push((name, why));
        }
    }
    Ok(out)
}

/// `0.3.10` > `0.3.9`; a pre-release (`0.3.6-dev`) sorts with its release. (set-version: keep)
fn version_key(v: &str) -> Vec<u64> {
    v.split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

/// Why a running service's launcher doesn't match, and the fix: it runs a
/// different flintvm than flintvmd (an upgrade left one of them running the
/// previous build) or than this flintvm.
pub fn stale_launcher(
    name: &str,
    s: &ServiceStatus,
    daemon: Option<&DaemonStatus>,
) -> Option<(String, String)> {
    let h = s.health.as_ref()?;
    // Only a launcher that is running now.
    if s.pid.is_none() || h.pid.is_none() {
        return None;
    }
    let ours = env!("CARGO_PKG_VERSION");
    let lv = h.launcher_version.as_deref();
    // Launchers before 0.3.6 don't say; they are older than any that do.
    let lkey = lv.map(version_key).unwrap_or_default();
    let launcher = lv.unwrap_or("0.3.5 or older");
    let restart = format!("flintvm plugin restart {name}");
    match daemon.and_then(|d| d.version.as_deref()) {
        Some(dv) if lv != Some(dv) && lkey < version_key(dv) => Some((
            format!(
                "launcher older than flintvmd (the launcher runs flintvm {launcher}, flintvmd is {dv})"
            ),
            restart,
        )),
        Some(dv) if lv != Some(dv) => Some((
            format!("flintvmd {dv} is older than its launcher (flintvm {launcher})"),
            "flintvm daemon restart".into(),
        )),
        _ if lv != Some(ours) => Some((
            format!("its launcher runs flintvm {launcher}, not this flintvm {ours}"),
            restart,
        )),
        _ => None,
    }
}

fn diagnose(
    name: &str,
    rc: &Receipt,
    services: &[ServiceStatus],
    credentials: &[CredentialStatus],
    daemon: Option<&DaemonStatus>,
    pending: &[crate::pending::Pending],
) -> (Vec<String>, Option<String>) {
    let mut problems: Vec<(String, String)> = Vec::new();
    let mut add = |p: String, n: String| problems.push((p, n));
    match rc.state {
        InstallState::NeedsAuth => add(
            "logged out".into(),
            format!("flintvm plugin auth {name} login"),
        ),
        InstallState::Failed | InstallState::Starting => add(
            format!("the install is {}", rc.state.as_str()),
            format!(
                "flintvm plugin install {} --publisher-key {}   # resumes",
                rc.manifest_url, rc.publisher_key
            ),
        ),
        InstallState::Active => {}
    }
    let waiting: Vec<&str> = credentials
        .iter()
        .filter(|c| c.state == "needs-approval")
        .map(|c| c.id.as_str())
        .collect();
    if !waiting.is_empty() {
        add(
            format!(
                "credential needs approval: {} (stored by an older flintvm build)",
                waiting.join(", ")
            ),
            format!("flintvm plugin approve {name}"),
        );
    }
    if rc.state == InstallState::Active {
        if daemon.is_some_and(|d| !d.running) {
            add(
                "flintvmd is not running".into(),
                "flintvm daemon start".into(),
            );
        }
        for s in services {
            let h = s.health.as_ref();
            let state = h.map(|h| h.state.as_str()).unwrap_or("");
            let svc = &s.service;
            if !s.loaded {
                add(
                    format!("{svc} is not loaded"),
                    "flintvm plugin reconcile".into(),
                );
                continue;
            }
            if let Some((why, fix)) = stale_launcher(name, s, daemon) {
                add(format!("{svc}: {why}"), fix);
            }
            match state {
                "crash-loop" | "exited" | "error" | "stopped" => add(
                    format!(
                        "{svc} is {state}{}",
                        h.and_then(|h| h.detail.as_deref())
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default()
                    ),
                    format!(
                        "flintvm plugin logs {name} --service {svc}; then flintvm plugin restart {name}"
                    ),
                ),
                "refused" => add(
                    format!(
                        "{svc} was refused: {}",
                        h.and_then(|h| h.detail.as_deref()).unwrap_or("")
                    ),
                    format!(
                        "flintvm plugin install {} --publisher-key {}   # verifies and repairs",
                        rc.manifest_url, rc.publisher_key
                    ),
                ),
                "needs-auth" => add(
                    format!("{svc} needs its login credentials"),
                    format!("flintvm plugin auth {name} login"),
                ),
                "needs-approval" => add(
                    format!("{svc}: credential needs approval"),
                    format!("flintvm plugin approve {name}; then flintvm plugin restart {name}"),
                ),
                "waiting" => add(
                    format!("{svc} is waiting for flintvmd"),
                    "flintvm daemon start".into(),
                ),
                _ => {
                    if let Some(d) = h
                        .and_then(|h| h.daemon.as_ref())
                        .filter(|d| d.state == "failing")
                    {
                        add(
                            format!(
                                "{svc}'s requests to flintvmd fail{}",
                                d.detail
                                    .as_deref()
                                    .map(|x| format!(": {x}"))
                                    .unwrap_or_default()
                            ),
                            format!("flintvm plugin restart {name}"),
                        );
                    } else if h
                        .and_then(|h| h.daemon.as_ref())
                        .is_some_and(|d| d.state == "unavailable" || d.state == "refused")
                    {
                        add(
                            format!("{svc} cannot reach flintvmd"),
                            "flintvm daemon status".into(),
                        );
                    } else if let Some(e) = &s.expect
                        && state != e
                        && state != "heartbeat"
                    {
                        add(
                            format!(
                                "{svc} reports {:?}, not {e:?}{}",
                                if state.is_empty() { "nothing" } else { state },
                                h.and_then(|h| h.detail.as_deref())
                                    .map(|d| format!(" ({d})"))
                                    .unwrap_or_default()
                            ),
                            format!("flintvm plugin logs {name} --service {svc}"),
                        );
                    }
                }
            }
        }
    }
    for p in pending {
        add(
            format!(
                "an earlier installation's remote revoke is pending ({} attempt{}: {})",
                p.attempts,
                if p.attempts == 1 { "" } else { "s" },
                p.last_error
            ),
            "flintvm plugin reconcile   # retries now; it also retries every 15 minutes".into(),
        );
    }
    let next = problems.first().map(|(_, n)| n.clone());
    (problems.into_iter().map(|(p, _)| p).collect(), next)
}

/// A deliberate restart: clear the job's crash-loop history (it is not a
/// crash), start it again and wait until it is ready.
fn restart_job(mc: &Machine, layout: &Layout, a: &plan::PlanAgent) -> Result<()> {
    if let Some(mut h) = launcher::read_health(layout, &a.service) {
        h.starts.clear();
        let _ = fsx::write_atomic(
            &layout.health_file(&a.service),
            &serde_json::to_vec_pretty(&h).unwrap_or_default(),
            0o600,
        );
    }
    mc.launchd.bootout(&a.label)?;
    let since = launcher::now_ms();
    mc.launchd.bootstrap(&a.label, Path::new(&a.plist_path))?;
    wait_ready(layout, a, since)
}

/// `plugin restart NAME [--service S]`: clear the crash-loop history and
/// start the jobs again, in order, waiting for each to be ready.
pub fn restart(mc: &Machine, name: &str, service: Option<&str>) -> Result<Vec<String>> {
    let store = mc.store();
    let layout = store.layout(name);
    let rc = require_receipt(&store, name)?;
    if rc.state != InstallState::Active {
        return Err(Error::new(
            code::NOT_INSTALLED,
            format!("{name} is {}, not active", rc.state.as_str()),
        )
        .hint(format!("flintvm plugin status {name}")));
    }
    let _lock = fsx::lock(&layout.lock_file(), name)?;
    let inst = load_installed(mc, &rc)?;
    let agents: Vec<_> = inst
        .plan
        .agents
        .iter()
        .filter(|a| service.is_none_or(|s| a.service == s))
        .collect();
    if agents.is_empty() {
        return Err(Error::new(
            code::SERVICE_UNKNOWN,
            format!("{name} has no service {}", service.unwrap_or("")),
        ));
    }
    need_daemon(mc, &inst.plan)?;
    let mut out = Vec::new();
    for a in agents {
        restart_job(mc, &layout, a)?;
        out.push(a.service.clone());
    }
    Ok(out)
}

/// `plugin rm NAME` when only pending remote revokes remain: retry them now,
/// or with `abandon` give up on them (delete what they kept).
pub fn remove_pending(
    mc: &Machine,
    name: &str,
    abandon: bool,
) -> Result<Vec<crate::pending::Outcome>> {
    let mine: Vec<_> = crate::pending::list(mc)
        .into_iter()
        .filter(|p| p.name == name)
        .collect();
    if mine.is_empty() {
        return Err(Error::new(
            code::NOT_INSTALLED,
            format!("{} is not installed", text::escape(name)),
        ));
    }
    let out = if abandon {
        crate::pending::abandon(mc, name)?
            .into_iter()
            .map(|p| crate::pending::Outcome {
                name: p.name,
                installation: p.installation,
                result: "abandoned".into(),
            })
            .collect()
    } else {
        mine.iter().map(|p| crate::pending::retry(mc, p)).collect()
    };
    sync_reconcile_agent(mc, true)?;
    Ok(out)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ReconcileSummary {
    pub started: Vec<String>,
    pub rewritten: Vec<String>,
    pub stopped: Vec<String>,
    pub removed_orphans: Vec<String>,
    pub skipped: Vec<String>,
    /// Pending remote revokes that completed now.
    pub revoked: Vec<String>,
    /// Pending remote revokes that are still pending.
    pub revokes_pending: Vec<String>,
}

/// Make the jobs on this Mac match the receipts: active plugins have their
/// plists and loaded jobs; failed or logged-out ones have none loaded;
/// plugin plists without a receipt are unloaded and deleted.
pub fn reconcile(mc: &Machine) -> Result<ReconcileSummary> {
    let store = mc.store();
    let mut out = ReconcileSummary::default();
    let mut desired: Vec<String> = Vec::new();
    for name in store.names()? {
        let layout = store.layout(&name);
        let Ok(_lock) = fsx::lock(&layout.lock_file(), &name) else {
            out.skipped.push(format!("{name} (busy)"));
            continue;
        };
        let Some(rc) = store.receipt(&name)? else {
            // An interrupted install: leave its jobs for `install` to resume.
            desired.extend(owned_plists(mc, &name).into_iter().map(|(l, _)| l));
            continue;
        };
        let inst = match load_installed(mc, &rc) {
            Ok(i) => i,
            Err(e) => {
                out.skipped.push(format!("{name} ({})", e.message));
                continue;
            }
        };
        match rc.state {
            InstallState::Active | InstallState::Starting => {
                for a in &inst.plan.agents {
                    desired.push(a.label.clone());
                    let on_disk = std::fs::read_to_string(&a.plist_path).unwrap_or_default();
                    if on_disk != a.plist {
                        fsx::write_atomic(Path::new(&a.plist_path), a.plist.as_bytes(), 0o644)?;
                        out.rewritten.push(a.label.clone());
                    }
                    if mc.launchd.state(&a.label)? == JobState::NotLoaded {
                        mc.launchd.bootstrap(&a.label, Path::new(&a.plist_path))?;
                        out.started.push(a.label.clone());
                    }
                }
            }
            InstallState::Failed | InstallState::NeedsAuth => {
                for a in &inst.plan.agents {
                    desired.push(a.label.clone());
                    if mc.launchd.state(&a.label)? != JobState::NotLoaded {
                        mc.launchd.bootout(&a.label)?;
                        out.stopped.push(a.label.clone());
                    }
                }
            }
        }
    }
    // Orphans: our plists with no installation behind them.
    if let Ok(rd) = std::fs::read_dir(&mc.launch_agents_dir) {
        for e in rd.flatten() {
            let file = e.file_name().to_string_lossy().into_owned();
            let Some(label) = file.strip_suffix(".plist") else {
                continue;
            };
            if label.starts_with(launchd::PLUGIN_LABEL_PREFIX)
                && !desired.iter().any(|d| d == label)
            {
                mc.launchd.bootout(label)?;
                fsx::remove_file(&e.path())?;
                out.removed_orphans.push(label.to_string());
            }
        }
    }
    // Remote revokes left by an offline removal. Never reload our own job.
    for p in crate::pending::list(mc) {
        let o = crate::pending::retry(mc, &p);
        if o.result.starts_with("pending") || o.result == "busy" {
            out.revokes_pending
                .push(format!("{} ({})", p.name, o.result));
        } else {
            out.revoked.push(format!("{} ({})", p.name, o.result));
        }
    }
    sync_reconcile_agent(mc, false)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchers_that_dont_match_flintvmd_are_stale() {
        let ours = env!("CARGO_PKG_VERSION");
        let svc = |lv: Option<&str>| ServiceStatus {
            service: "web".into(),
            label: "l".into(),
            loaded: true,
            pid: Some(42),
            health: Some(crate::launcher::Health {
                pid: Some(42),
                launcher_version: lv.map(str::to_string),
                ..Default::default()
            }),
            expect: None,
        };
        let daemon = |v: &str| DaemonStatus {
            running: true,
            sessions: Vec::new(),
            version: Some(v.into()),
        };
        // Matching: nothing to do.
        assert!(stale_launcher("p", &svc(Some(ours)), Some(&daemon(ours))).is_none());
        // A launcher from before version reporting, flintvmd upgraded.
        let (why, fix) = stale_launcher("p", &svc(None), Some(&daemon(ours))).unwrap();
        assert!(
            why.starts_with(
                "launcher older than flintvmd (the launcher runs flintvm 0.3.5 or older"
            ),
            "{why}"
        );
        assert_eq!(fix, "flintvm plugin restart p");
        // Fixed versions (set-version must not touch them):
        let (older, newer) = ("0.3.9", "0.3.10"); // set-version: keep
        let (why, _) = stale_launcher("p", &svc(Some(older)), Some(&daemon(newer))).unwrap();
        assert!(
            why.starts_with("launcher older than flintvmd"),
            "{newer} > {older}: {why}"
        );
        // flintvmd is the old one: restart it instead.
        let (why, fix) = stale_launcher("p", &svc(Some(newer)), Some(&daemon(older))).unwrap();
        assert!(why.contains(&format!("flintvmd {older} is older")), "{why}");
        assert_eq!(fix, "flintvm daemon restart");
        // No daemon (or a stopped service): judged against this flintvm only.
        assert!(stale_launcher("p", &svc(Some("0.0.1")), None).is_some());
        let mut stopped = svc(Some("0.0.1"));
        stopped.pid = None;
        assert!(stale_launcher("p", &stopped, Some(&daemon(ours))).is_none());
        assert_eq!(version_key("0.3.6-dev"), vec![0, 3, 6]);
    }
}
