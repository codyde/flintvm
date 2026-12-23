//! Render a plan for a terminal. Everything that came from the manifest or
//! the network goes through `text::escape`; paths under `$HOME` are shown
//! as `~/…`.

use std::fmt::Write as _;

use crate::plan::{Plan, PlanAgent, PlanArtifact};
use crate::text::escape;

const W: usize = 11;

pub struct Style {
    /// Abbreviate this prefix to `~`.
    pub home: Option<String>,
}

impl Style {
    pub fn from_env() -> Self {
        Self {
            home: std::env::var("HOME").ok().filter(|h| h.len() > 1),
        }
    }

    fn path(&self, p: &str) -> String {
        match &self.home {
            Some(h) if p.starts_with(h.as_str()) && p[h.len()..].starts_with('/') => {
                escape(&format!("~{}", &p[h.len()..]))
            }
            _ => escape(p),
        }
    }

    /// Paths inside argv and env values.
    fn arg(&self, a: &str) -> String {
        let a = match &self.home {
            Some(h) => a.replace(&format!("{h}/"), "~/"),
            None => a.to_string(),
        };
        let a = escape(&a);
        if a.is_empty()
            || a.contains([
                ' ', '"', '\'', '$', '`', '*', '?', '[', ']', '{', '}', ';', '&', '|', '<', '>',
                '(', ')',
            ])
        {
            format!("'{}'", a.replace('\'', "'\\''"))
        } else {
            a
        }
    }
}

fn list(items: &[String]) -> String {
    items
        .iter()
        .map(|s| escape(s))
        .collect::<Vec<_>>()
        .join(", ")
}

fn row(out: &mut String, label: &str, text: &str) {
    let _ = writeln!(out, "{label:<W$}{text}");
}

fn cont(out: &mut String, text: &str) {
    let _ = writeln!(out, "{:<W$}{text}", "");
}

/// `SHA256:20ac909d…4c75`: enough to compare by eye; `--plan` shows it in full.
fn short_fingerprint(h: &str) -> String {
    let (prefix, hex) = h.split_once(':').unwrap_or(("", h));
    if hex.len() > 12 {
        format!("{prefix}:{}…{}", &hex[..8], &hex[hex.len() - 4..])
    } else {
        h.to_string()
    }
}

/// `5.0 GiB`, `812 KiB`, `96 bytes`.
pub fn size(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f >= K * K * K {
        format!("{:.1} GiB", f / (K * K * K))
    } else if f >= K * K {
        format!("{:.1} MiB", f / (K * K))
    } else if f >= K {
        format!("{:.0} KiB", f / K)
    } else {
        format!("{n} bytes")
    }
}

/// `sha256 20ac909d…4c75`.
fn short_sha(h: &str) -> String {
    if h.len() > 12 {
        format!("sha256 {}…{}", &h[..8], &h[h.len() - 4..])
    } else {
        format!("sha256 {h}")
    }
}

/// One artifact in a line: kind, installed size, and the download when it
/// differs (`zstd, 1.2 GiB download`).
fn artifact_line(a: &PlanArtifact, full: bool) -> String {
    let sha = if full {
        format!("sha256 {}", a.sha256)
    } else {
        short_sha(&a.sha256)
    };
    let mut s = format!(
        "{}, {}, {sha}",
        a.kind,
        a.size
            .map(|n| format!("{n} bytes"))
            .unwrap_or_else(|| "size not pinned".into())
    );
    if a.kind == "file" {
        s.push_str(&format!(", mode {}", a.mode));
        if a.mode
            .bytes()
            .any(|c| matches!(c, b'1' | b'3' | b'5' | b'7'))
        {
            s.push_str(" (executable on this Mac)");
        }
    }
    if let (Some(c), Some(n)) = (a.compression, a.download_size) {
        s.push_str(&format!("; downloads {} {c}", size(n)));
        if full && let Some(h) = &a.download_sha256 {
            s.push_str(&format!(" ({n} bytes, sha256 {h})"));
        }
    }
    s
}

const TRUST_LINE: &str =
    "Native software runs as you, at login. Install only if you trust this publisher.";
const FIREWALL_LINE: &str = "Host network destinations are declarations, not an OS firewall.";

fn header(p: &Plan) -> String {
    format!(
        "{} {} · release {} · {} · verified publisher key {} ({})",
        escape(&p.plugin.name),
        escape(&p.plugin.version),
        p.plugin.release,
        escape(&p.publisher.id),
        p.publisher.key.key_id,
        short_fingerprint(&p.publisher.key.fingerprint),
    )
}

fn full_egress(p: &Plan) -> bool {
    p.vms
        .as_ref()
        .is_some_and(|v| v.egress.iter().any(|e| e == "full"))
}

fn vm_summary(p: &Plan) -> Vec<String> {
    let Some(v) = &p.vms else {
        return vec!["none".into()];
    };
    let images = v
        .images
        .iter()
        .map(|i| escape(&i.id))
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = vec![format!(
        "Up to {}, {} CPUs each, {} MiB total; images: {}",
        v.max_vms,
        v.max_cpus_per_vm,
        v.max_total_mem_mib,
        if images.is_empty() {
            "none".into()
        } else {
            images
        }
    )];
    if let Some(d) = v.max_disk_gib {
        lines.push(match v.default_disk_gib {
            Some(def) => format!("disks up to {d} GiB each (default {def} GiB)"),
            None => format!("disks up to {d} GiB each"),
        });
    }
    if !v.host_ports.is_empty() {
        let ports: Vec<String> = v.host_ports.iter().map(u16::to_string).collect();
        lines.push(format!(
            "boxes can reach host port{} {} on this Mac",
            if ports.len() == 1 { "" } else { "s" },
            ports.join(", ")
        ));
    }
    lines.push(format!("operations: {}", list(&v.operations)));
    let mut extra = Vec::new();
    if !v.egress.is_empty() {
        extra.push(format!("guest egress: {}", list(&v.egress)));
    }
    if !v.events.is_empty() {
        extra.push(format!("events: {}", list(&v.events)));
    }
    if !extra.is_empty() {
        lines.push(extra.join("; "));
    }
    lines
}

/// The steps an install takes, for `--plan`.
fn setup(out: &mut String, p: &Plan) {
    let Some(v) = &p.vms else { return };
    if v.images.is_empty() {
        return;
    }
    row(out, "Setup", "Download and verify selected artifacts");
    if p.auth.is_some() {
        cont(out, "Sign in if needed");
    }
    for i in &v.images {
        let size = i.size.map(|n| format!(" ({n} bytes)")).unwrap_or_default();
        cont(
            out,
            &format!("Register prebuilt guest image {}{size}", escape(&i.id)),
        );
        if !i.capabilities.is_empty() {
            cont(
                out,
                &format!("Publisher declares: {}", list(&i.capabilities)),
            );
        }
    }
    if !p.agents.is_empty() {
        cont(out, "Start services and check readiness");
    }
    if let Some(key) = &v.image_setting {
        for i in &v.alternatives {
            let caps = if i.capabilities.is_empty() {
                String::new()
            } else {
                format!(" ({})", list(&i.capabilities))
            };
            cont(
                out,
                &format!(
                    "Not selected: --set {}={}{caps}",
                    escape(key),
                    escape(&i.id)
                ),
            );
        }
    }
}

/// How a piece of the consent screen is meant to look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Heading,
    Text,
    /// A grant worth a second look.
    Warn,
    Dim,
}

/// The consent screen, laid out for one terminal.
struct Screen<'a> {
    out: String,
    width: usize,
    paint: &'a dyn Fn(Tone, &str) -> String,
}

impl Screen<'_> {
    fn blank(&mut self) {
        self.out.push('\n');
    }

    /// Wrap already escaped `text` at word boundaries, `indent` spaces in and
    /// continuation lines two more.
    fn text(&mut self, indent: usize, tone: Tone, text: &str) {
        let mut lines = vec![String::new()];
        let mut len = 0;
        for word in text.split(' ') {
            let w = word.chars().count();
            let room = self
                .width
                .saturating_sub(indent + if lines.len() > 1 { 2 } else { 0 });
            if len > 0 && len + 1 + w > room {
                lines.push(String::new());
                len = 0;
            }
            let line = lines.last_mut().expect("never empty");
            if len > 0 {
                line.push(' ');
                len += 1;
            }
            line.push_str(word);
            len += w;
        }
        for (i, l) in lines.iter().enumerate() {
            let pad = indent + if i > 0 { 2 } else { 0 };
            let _ = writeln!(self.out, "{:pad$}{}", "", (self.paint)(tone, l));
        }
    }

    fn section(&mut self, title: &str) {
        self.blank();
        self.text(2, Tone::Heading, title);
    }

    fn line(&mut self, text: &str) {
        self.text(4, Tone::Text, text);
    }

    fn warn(&mut self, text: &str) {
        self.text(4, Tone::Warn, &format!("! {text}"));
    }
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// `12 GiB`, `4.5 GiB`, `512 MiB`.
fn mib(n: u32) -> String {
    if n >= 1024 && n.is_multiple_of(1024) {
        format!("{} GiB", n / 1024)
    } else {
        size(u64::from(n) * 1024 * 1024)
    }
}

/// The granted daemon operations in words. One this doesn't know is shown by
/// name: a grant is never left out.
fn operations(ops: &[String]) -> Vec<String> {
    let mut manage = Vec::new();
    let mut other = Vec::new();
    let mut see = false;
    for op in ops {
        match op.as_str() {
            "vm.create" => manage.push("create"),
            "vm.start" => manage.push("start"),
            "vm.stop" => manage.push("stop"),
            "vm.remove" => manage.push("delete"),
            "vm.fork" => manage.push("fork"),
            "vm.exec" => other.push("run commands".to_string()),
            "vm.files.read" => other.push("read files".to_string()),
            "vm.files.write" => other.push("write files".to_string()),
            "vm.logs" => other.push("read logs".to_string()),
            "snapshot.create" => other.push("take snapshots".to_string()),
            "snapshot.remove" => other.push("delete snapshots".to_string()),
            "guest.connect" | "guest.tcp" => {
                let s = "connect to services inside".to_string();
                if !other.contains(&s) {
                    other.push(s);
                }
            }
            "health" | "vm.list" | "vm.inspect" | "snapshot.list" | "events.read" => see = true,
            o => other.push(escape(o)),
        }
    }
    let mut out = Vec::new();
    if !manage.is_empty() {
        out.push(format!("{} VMs", manage.join(", ")));
    }
    out.extend(other);
    if see {
        out.push("see their status".into());
    }
    out
}

/// The consent screen: what `flintvm plugin install NAME` shows before
/// asking. Plain text, 80 columns.
pub fn summary(p: &Plan, style: &Style) -> String {
    summary_styled(p, style, 80, &|_, s| s.to_string())
}

/// [`summary`] for a terminal `width` columns wide, painted by `paint`.
/// Every kind of grant in the plan is here in words; exact argv, hashes and
/// paths are in `--plan`.
pub fn summary_styled(
    p: &Plan,
    style: &Style,
    width: usize,
    paint: &dyn Fn(Tone, &str) -> String,
) -> String {
    let mut s = Screen {
        out: String::new(),
        width: width.clamp(40, 100),
        paint,
    };
    s.blank();
    s.text(
        0,
        Tone::Heading,
        &format!(
            "{} plugin {} (release {})",
            escape(&p.plugin.name),
            escape(&p.plugin.version),
            p.plugin.release
        ),
    );
    s.text(
        0,
        Tone::Dim,
        &format!(
            "from {} · verified publisher key {} ({})",
            escape(&p.publisher.id),
            p.publisher.key.key_id,
            short_fingerprint(&p.publisher.key.fingerprint),
        ),
    );
    s.blank();
    s.text(0, Tone::Warn, TRUST_LINE);

    s.section("Installs");
    install_lines(&mut s, p, style);
    if let Some(a) = &p.auth {
        s.section("Signs in");
        s.line(&format!(
            "in your browser at {} ({})",
            escape(&a.origin),
            list(&a.scopes)
        ));
        if !a.revoke_argv.is_empty() {
            s.line("revoked when you remove the plugin");
        }
    }
    if !p.keychain.is_empty() {
        s.section("Stores in your Keychain");
        s.line(&list(
            &p.keychain.iter().map(|k| k.id.clone()).collect::<Vec<_>>(),
        ));
    }
    s.section("Network");
    if p.network.host_outbound.is_empty() {
        s.line("connects to: none declared");
    } else {
        s.line(&format!("connects to {}", list(&p.network.host_outbound)));
    }
    if !p.network.inbound.is_empty() {
        s.line(&format!(
            "listens on {} (this Mac only)",
            list(&p.network.inbound)
        ));
    }
    if !p.remote.reports.is_empty() {
        s.line(&format!("reports {}", list(&p.remote.reports)));
    }
    if !p.remote.remote_config.is_empty() {
        s.line(&format!(
            "its service may change {}{}",
            list(&p.remote.remote_config),
            if p.remote.reload.is_empty() {
                String::new()
            } else {
                format!(", and reload {}", list(&p.remote.reload))
            }
        ));
    }
    if !p.network.host_outbound.is_empty() {
        s.text(4, Tone::Dim, FIREWALL_LINE);
    }
    vm_section(&mut s, p);
    s.blank();
    s.out
}

fn install_lines(s: &mut Screen<'_>, p: &Plan, style: &Style) {
    let count = |kind: &str| p.artifacts.iter().filter(|a| a.kind == kind).count();
    let mut what = Vec::new();
    for (kind, name) in [
        ("executable", "program"),
        ("guest-ext4", "VM image"),
        ("file", "file"),
    ] {
        if count(kind) > 0 {
            what.push(plural(count(kind), name));
        }
    }
    if !what.is_empty() {
        let download = |a: &PlanArtifact| a.download_size.or(a.size);
        let bytes: u64 = p.artifacts.iter().filter_map(download).sum();
        let installed: u64 = p.artifacts.iter().filter_map(|a| a.size).sum();
        let pinned = p.artifacts.iter().all(|a| download(a).is_some());
        let mut l = what.join(", ");
        if bytes > 0 {
            l.push_str(&format!(
                " · {}{} to download",
                if pinned { "" } else { "at least " },
                size(bytes)
            ));
        }
        if installed > bytes {
            l.push_str(&format!(", {} once installed", size(installed)));
        }
        s.line(&l);
    }
    s.line(&format!("into {}/", style.path(&p.root)));
    for a in p.artifacts.iter().filter(|a| {
        a.kind == "file"
            && a.mode
                .bytes()
                .any(|c| matches!(c, b'1' | b'3' | b'5' | b'7'))
    }) {
        s.warn(&format!(
            "{}: a file that is executable on this Mac (mode {})",
            escape(&a.id),
            a.mode
        ));
    }
    if !p.agents.is_empty() {
        let names = p
            .agents
            .iter()
            .map(|a| escape(&a.service))
            .collect::<Vec<_>>();
        let always = p.agents.iter().any(|a| a.restart == "always");
        s.line(&format!(
            "starts at login: {} (restarted {})",
            names.join(" → "),
            if always {
                "whenever they exit"
            } else {
                "if they fail"
            }
        ));
    }
}

fn vm_section(s: &mut Screen<'_>, p: &Plan) {
    let Some(v) = &p.vms else { return };
    s.section("VMs it creates");
    s.line(&format!(
        "up to {} · {} CPUs each · {} memory in total",
        v.max_vms,
        v.max_cpus_per_vm,
        mib(v.max_total_mem_mib)
    ));
    if let Some(d) = v.max_disk_gib {
        s.line(&match v.default_disk_gib {
            Some(def) => format!("disks up to {d} GiB each (default {def} GiB)"),
            None => format!("disks up to {d} GiB each"),
        });
    }
    for i in &v.images {
        s.line(&format!("image {}", escape(&i.id)));
        if !i.capabilities.is_empty() {
            s.line(&format!("Publisher declares: {}", list(&i.capabilities)));
        }
    }
    if let Some(key) = &v.image_setting {
        for i in &v.alternatives {
            let caps = if i.capabilities.is_empty() {
                String::new()
            } else {
                format!(" ({})", list(&i.capabilities))
            };
            s.line(&format!(
                "not selected: --set {}={}{caps}",
                escape(key),
                escape(&i.id)
            ));
        }
    }
    if full_egress(p) {
        s.warn("they can reach the whole internet, but not your LAN");
    } else if !v.egress.is_empty() {
        s.line(&format!("network access: {}", list(&v.egress)));
    }
    if !v.host_ports.is_empty() {
        let ports: Vec<String> = v.host_ports.iter().map(u16::to_string).collect();
        s.line(&format!(
            "they can reach port{} {} on this Mac",
            if ports.len() == 1 { "" } else { "s" },
            ports.join(", ")
        ));
    }
    let ops = operations(&v.operations);
    if !ops.is_empty() {
        s.line(&format!("the plugin can {}", ops.join(", ")));
    }
}

fn agent_block(out: &mut String, a: &PlanAgent, style: &Style) {
    let _ = writeln!(out, "  {}  {}", escape(&a.service), escape(&a.label));
    let argv = a
        .argv
        .iter()
        .map(|x| style.arg(x))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = writeln!(out, "      run      {argv}");
    if a.env.is_empty() {
        let _ = writeln!(out, "      env      (clean; nothing inherited)");
    } else {
        let env = a
            .env
            .iter()
            .map(|(k, v)| format!("{}={}", escape(k), style.arg(v)))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(out, "      env      {env} (nothing else inherited)");
    }
    let mut policy = format!("restart {}, throttle {}s", a.restart, a.throttle_seconds);
    if !a.after.is_empty() {
        policy.push_str(&format!(", after {}", list(&a.after)));
    }
    if let Some(h) = &a.health {
        policy.push_str(&format!(
            ", ready when it reports {:?} within {}s",
            escape(&h.expect),
            h.timeout_seconds
        ));
    }
    let _ = writeln!(out, "      policy   {policy}");
    let mut grants = Vec::new();
    if a.flintvmd_client {
        grants.push("flintvmd client (scoped)".to_string());
    }
    if !a.reads_credentials.is_empty() {
        grants.push(format!("reads {}", list(&a.reads_credentials)));
    }
    if !a.writes_credentials.is_empty() {
        grants.push(format!("writes {}", list(&a.writes_credentials)));
    }
    let _ = writeln!(
        out,
        "      grants   {}",
        if grants.is_empty() {
            "none".to_string()
        } else {
            grants.join("; ")
        }
    );
    let launcher = a
        .launcher_argv
        .iter()
        .map(|x| style.arg(x))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = writeln!(
        out,
        "      launchd  gui/$UID, RunAtLoad, KeepAlive {}, ThrottleInterval {}, ProcessType Background",
        if a.restart == "always" {
            "true"
        } else {
            "{SuccessfulExit=false}"
        },
        a.throttle_seconds
    );
    let _ = writeln!(out, "               ProgramArguments: {launcher}");
}

/// The full `--plan` output.
pub fn full(p: &Plan, digest: &str, style: &Style) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", header(p));
    row(
        &mut out,
        "Publisher",
        &format!(
            "{} · {} · Apple team {}",
            escape(&p.publisher.id),
            escape(&p.publisher.website),
            escape(&p.publisher.team_id)
        ),
    );
    row(
        &mut out,
        "Key",
        &format!(
            "{} (key ID {})",
            escape(&p.publisher.key.key),
            p.publisher.key.key_id
        ),
    );
    cont(&mut out, &p.publisher.key.fingerprint);
    row(
        &mut out,
        "Signed",
        &format!(
            "minisign Ed25519 signature verified over manifest sha256:{}",
            p.source.manifest_sha256
        ),
    );
    row(&mut out, "Source", &escape(&p.source.manifest_url));
    match &p.source.index {
        Some(i) => cont(
            &mut out,
            &format!(
                "{} {} v{} (key ID {}, expires {}, minimum release {})",
                if i.label.is_some() {
                    "from"
                } else {
                    "via plugin index"
                },
                escape(i.label.as_deref().unwrap_or(&i.url)),
                i.version,
                i.key_id,
                i.expires,
                i.min_release
            ),
        ),
        None => cont(&mut out, "direct URL; key given with --publisher-key"),
    }
    row(
        &mut out,
        "About",
        &format!(
            "\"{}\" (publisher text; grants nothing)",
            escape(&p.plugin.description)
        ),
    );
    row(
        &mut out,
        "Needs",
        &format!(
            "flintvm ≥ {}, plugin API {}",
            escape(&p.plugin.min_flintvm),
            p.plugin.plugin_api
        ),
    );
    match &p.installed {
        crate::state::Installed::NotInstalled => {}
        crate::state::Installed::SameRelease { release } => {
            row(
                &mut out,
                "Installed",
                &format!("release {release} (same release; install would verify and repair)"),
            );
        }
        crate::state::Installed::Upgrade {
            from_version,
            from_release,
        } => row(
            &mut out,
            "Installed",
            &format!(
                "{} (release {from_release}); use `flintvm plugin upgrade` for new releases",
                escape(from_version)
            ),
        ),
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "{TRUST_LINE}");
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "Files ({}/, mode 0700, umask 077)",
        style.path(&p.root)
    );
    for f in &p.files {
        if f.path == p.root {
            continue;
        }
        // Inside the plugin directory: relative. Elsewhere (the LaunchAgent
        // plists in ~/Library/LaunchAgents): the full path.
        let shown = match f.path.strip_prefix(&p.root) {
            Some(r) => escape(r.trim_start_matches('/')),
            None => style.path(&f.path),
        };
        let mut line = format!("  {:<52} {} {}", shown, f.mode, f.kind);
        if let Some(h) = &f.sha256 {
            line.push_str(&format!(" sha256:{h}"));
        }
        let _ = writeln!(out, "{line}");
        if let Some(c) = &f.content {
            for l in c.lines() {
                let _ = writeln!(out, "      │ {}", style.arg_inline(l));
            }
            if !f.pending.is_empty() {
                let _ = writeln!(out, "      │ (filled at enrolment: {})", list(&f.pending));
            }
        }
    }
    let _ = writeln!(out);

    if !p.artifacts.is_empty() {
        let _ = writeln!(
            out,
            "Downloads (each verified against the signed manifest before it is used)"
        );
        for a in &p.artifacts {
            let _ = writeln!(out, "  {:<20} {}", escape(&a.id), artifact_line(a, true));
            let _ = writeln!(out, "  {:<20} from {}", "", escape(&a.url));
        }
        let _ = writeln!(out);
    }

    if p.agents.is_empty() {
        let _ = writeln!(out, "Agents    none");
    } else {
        let _ = writeln!(
            out,
            "Agents (per-user LaunchAgents, started in this order; launchd runs the flintvm launcher, which re-verifies the program)"
        );
        for a in &p.agents {
            agent_block(&mut out, a, style);
        }
    }
    let _ = writeln!(out);

    match &p.auth {
        Some(a) => {
            row(
                &mut out,
                "Login",
                &format!(
                    "{} (delegated device login, {}s timeout; no terminal, no inherited tokens)",
                    a.login_argv
                        .iter()
                        .map(|x| style.arg(x))
                        .collect::<Vec<_>>()
                        .join(" "),
                    a.timeout_seconds
                ),
            );
            cont(
                &mut out,
                &format!(
                    "browser opens {} only; scopes: {}",
                    escape(&a.origin),
                    list(&a.scopes)
                ),
            );
            if !a.outputs.is_empty() {
                cont(
                    &mut out,
                    &format!(
                        "public outputs: {}",
                        a.outputs
                            .iter()
                            .map(|(k, v)| format!("{} ({v})", escape(k)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            if !a.writes_credentials.is_empty() {
                cont(
                    &mut out,
                    &format!("writes Keychain: {}", list(&a.writes_credentials)),
                );
            }
            if !a.revoke_argv.is_empty() {
                row(
                    &mut out,
                    "Revoke",
                    &a.revoke_argv
                        .iter()
                        .map(|x| style.arg(x))
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
        }
        None => row(&mut out, "Login", "none"),
    }

    if p.network.host_outbound.is_empty() {
        row(&mut out, "Remote", "no host destinations declared");
    } else {
        row(
            &mut out,
            "Remote",
            &format!(
                "{} (declared by the publisher's programs)",
                list(&p.network.host_outbound)
            ),
        );
    }
    cont(
        &mut out,
        &format!("downloads by flintvm: {}", list(&p.network.downloads)),
    );
    if !p.network.inbound.is_empty() {
        cont(
            &mut out,
            &format!("listens on: {} (loopback only)", list(&p.network.inbound)),
        );
    }
    if !p.network.host_outbound.is_empty() {
        cont(&mut out, FIREWALL_LINE);
    }
    if !p.remote.reports.is_empty() {
        row(&mut out, "Reports", &list(&p.remote.reports));
    }
    if !p.remote.remote_config.is_empty() {
        row(
            &mut out,
            "Config",
            &format!("remote may set: {}", list(&p.remote.remote_config)),
        );
        if !p.remote.reload.is_empty() {
            cont(&mut out, &format!("and reload: {}", list(&p.remote.reload)));
        }
    }

    setup(&mut out, p);
    match &p.vms {
        Some(v) => {
            if full_egress(p) {
                row(
                    &mut out,
                    "Internet",
                    "boxes this plugin creates can reach the whole internet (full egress; not your LAN or this Mac)",
                );
            }
            row(
                &mut out,
                "VMs",
                &format!(
                    "via {} on a restricted flintvmd listener; scope: VMs it creates",
                    escape(&v.client_service)
                ),
            );
            for l in vm_summary(p) {
                cont(&mut out, &l);
            }
            for i in &v.images {
                cont(
                    &mut out,
                    &format!(
                        "image {} sha256:{} (registered by digest)",
                        escape(&i.id),
                        i.sha256
                    ),
                );
            }
            let mut ports = Vec::new();
            if !v.guest_vsock_ports.is_empty() {
                ports.push(format!(
                    "guest vsock {}",
                    v.guest_vsock_ports
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !v.guest_tcp_ports.is_empty() {
                ports.push(format!(
                    "guest tcp {}",
                    v.guest_tcp_ports
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !v.forward.is_empty() {
                ports.push(format!("forward {}", list(&v.forward)));
            }
            if !ports.is_empty() {
                cont(&mut out, &ports.join("; "));
            }
            let mut defaults = Vec::new();
            if let Some(i) = &v.default_image {
                defaults.push(format!("image {}", escape(i)));
            }
            if let Some(e) = &v.default_egress {
                defaults.push(format!("egress {}", escape(e)));
            }
            for (k, val) in &v.default_env {
                defaults.push(format!("{}={}", escape(k), style.arg(val)));
            }
            if !defaults.is_empty() {
                cont(&mut out, &format!("defaults: {}", defaults.join(", ")));
            }
        }
        None => row(&mut out, "VMs", "none"),
    }

    if p.keychain.is_empty() {
        row(&mut out, "Keys", "none");
    } else {
        row(
            &mut out,
            "Keys",
            "login Keychain (this Mac only, not synced); never in argv, env, files or logs",
        );
        for k in &p.keychain {
            let readers = if k.readers.is_empty() {
                "nobody (stored only)".to_string()
            } else {
                list(&k.readers)
            };
            let writer = if k.writer == "auth" {
                "login".to_string()
            } else {
                escape(&k.writer)
            };
            cont(
                &mut out,
                &format!("{}: written by {writer}, read by {readers}", escape(&k.id)),
            );
        }
    }

    if p.settings.is_empty() {
        row(&mut out, "Settings", "none");
    } else {
        for (i, s) in p.settings.iter().enumerate() {
            let text = format!(
                "{} = {} ({}; {}: {})",
                escape(&s.key),
                escape(&s.value.to_string()),
                s.source,
                s.kind,
                escape(&s.allowed)
            );
            if i == 0 {
                row(&mut out, "Settings", &text);
            } else {
                cont(&mut out, &text);
            }
        }
    }

    for (i, n) in p.never.iter().enumerate() {
        let n = style.arg_inline(n);
        if i == 0 {
            row(&mut out, "Never", &n);
        } else {
            cont(&mut out, &n);
        }
    }

    if let Some(u) = &p.upgrade {
        row(
            &mut out,
            "Upgrade",
            &format!(
                "{}, keep {} previous release{}, state schema {}",
                match u.strategy {
                    crate::manifest::UpgradeStrategy::DrainAndReplace =>
                        format!("drain for up to {}s, then replace", u.drain_seconds),
                    crate::manifest::UpgradeStrategy::StopAndReplace =>
                        "stop, then replace".to_string(),
                },
                u.retain_previous,
                if u.retain_previous == 1 { "" } else { "s" },
                u.state_schema
            ),
        );
    }
    let mut removal = Vec::new();
    if p.uninstall.revoke {
        removal.push("revokes the remote identity".to_string());
    }
    removal.push("removes jobs, programs, config and Keychain items".to_string());
    if !p.uninstall.retain.is_empty() {
        removal.push(format!("keeps {}", list(&p.uninstall.retain)));
    }
    row(&mut out, "Removal", &removal.join("; "));
    row(&mut out, "Digest", digest);
    out
}

impl Style {
    /// A line of generated file content: escape, abbreviate home, no quoting.
    fn arg_inline(&self, l: &str) -> String {
        match &self.home {
            Some(h) => escape(&l.replace(&format!("{h}/"), "~/")),
            None => escape(l),
        }
    }
}
