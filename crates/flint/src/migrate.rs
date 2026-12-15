//! Moving a pre-0.2 `~/.flint` store to `~/.flintvm` on first use.
//!
//! The move itself runs in `flintvmd migrate` (the daemon also runs it before
//! serving on the default store); the CLI only checks whether it is needed,
//! reports the result and swaps the old launchd job for a new one.

use std::process::Command;

use flint_api::legacy::{MigrateError, Outcome, Paths, Report};

use crate::error::CliError;
use crate::ui::Ui;

/// True when the CLI uses the default store (no data-dir or socket override),
/// which is the only case that migrates.
pub fn uses_default_store(socket_flag: bool) -> bool {
    !socket_flag && !flint_api::env::is_set("DATA_DIR") && !flint_api::env::is_set("SOCKET")
}

/// Migrate if needed, printing one line when something moved.
pub fn ensure(ui: &Ui) -> Result<Option<Report>, MigrateError> {
    let paths = Paths::default_for_user();
    if !flint_api::legacy::pending(&paths) {
        return Ok(None);
    }
    let had_launch_agent = flint_api::legacy::launch_agent_path().exists();
    let daemon = crate::daemon::find_daemon().map_err(|e| MigrateError::Failed {
        message: format!(
            "{} needs to move to {}, but {}",
            flint_api::legacy::tilde(&paths.old),
            flint_api::legacy::tilde(&paths.new),
            e.message
        ),
        hint: e.hint.clone(),
    })?;
    let out = Command::new(&daemon).arg("migrate").output().map_err(|e| {
        MigrateError::failed(
            format!("could not run {} migrate: {e}", daemon.display()),
            "reinstall flintvm",
        )
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let outcome: Outcome = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok())
        .ok_or_else(|| {
            MigrateError::failed(
                format!(
                    "{} migrate failed: {}",
                    daemon.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                "run `flintvmd migrate` to see the error",
            )
        })?;
    let report = match outcome {
        Outcome::Nothing => return Ok(None),
        Outcome::Blocked { error } => return Err(error),
        Outcome::Migrated { report } => report,
    };
    eprintln!(
        "{} flint is now flintvm: {}",
        ui.green("✓"),
        report.summary(&paths)
    );
    if had_launch_agent {
        replace_launch_agent(ui);
    }
    Ok(Some(report))
}

/// The old launchd job would start the old binary path at login: swap it for
/// a `flintvmd` job (install_agent removes the old one).
fn replace_launch_agent(ui: &Ui) {
    let socket = crate::daemon::default_socket();
    match crate::daemon::install_agent(&socket, ui) {
        Ok(path) => eprintln!(
            "{} replaced the {} launchd job with {}",
            ui.green("✓"),
            flint_api::legacy::LAUNCH_LABEL,
            path.display()
        ),
        Err(e) => eprintln!(
            "{} the {} launchd job could not be replaced ({}); run `flintvm daemon install`",
            ui.yellow("!"),
            flint_api::legacy::LAUNCH_LABEL,
            e.message
        ),
    }
}

pub fn cli_error(e: &MigrateError) -> CliError {
    let paths = Paths::default_for_user();
    let mut err = CliError::new(e.message(&paths));
    if let Some(hint) = e.hint() {
        err = err.hint(hint);
    }
    err
}
