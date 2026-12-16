//! Test seams, compiled in only with the `test-hooks` feature.
//!
//! `FLINTVM_PLUGIN_CRASH_AT=<step>` makes the installer exit abruptly (no
//! cleanup, like `kill -9`) right after it durably reaches `<step>`:
//!
//! | step | reached when |
//! |---|---|
//! | `consented` | the journal records consent |
//! | `staged` | the release directory is verified and in place |
//! | `login-verify` | the login helper's verification code was shown |
//! | `login-put` | a credential was stored in the Keychain, before `put_ok` |
//! | `enrolled` | the helper's outputs are in the journal |
//! | `configured` | config files and LaunchAgent plists are written |
//! | `started` | every job is bootstrapped, before health checks finish |
//! | `active` | the receipt is active, before the journal is removed |
//! | `upgrade-switched` | an upgrade's receipt points at the new release |
//! | `rm-booted-out` | removal stopped the jobs, before deleting anything |
//!
//! `FLINTVM_PLUGIN_TEST_NATIVE=1` accepts the build host's own executable
//! format for `executable` artifacts, so Linux CI can run real fixture
//! programs.

pub const CRASH_STEPS: &[&str] = &[
    "consented",
    "staged",
    "login-verify",
    "login-put",
    "enrolled",
    "configured",
    "started",
    "active",
    "upgrade-switched",
    "rm-booted-out",
];

/// Exit code of an injected crash.
pub const CRASH_EXIT: i32 = 86;

#[inline]
pub fn crash_at(step: &str) {
    #[cfg(feature = "test-hooks")]
    if std::env::var("FLINTVM_PLUGIN_CRASH_AT").is_ok_and(|s| s == step) {
        eprintln!("flintvm: injected crash at {step}");
        std::process::exit(CRASH_EXIT);
    }
    let _ = step;
}

/// `FLINTVM_PLUGIN_TEST_FAIL_AT=<step>` makes a step fail (an ordinary
/// error, unlike a crash): `upgrade-configure`, `upgrade-images`,
/// `set-apply`.
#[inline]
pub fn fail_at(step: &str) -> crate::error::Result<()> {
    #[cfg(feature = "test-hooks")]
    if std::env::var("FLINTVM_PLUGIN_TEST_FAIL_AT").is_ok_and(|s| s == step) {
        return Err(crate::error::Error::new(
            "injected_failure",
            format!("injected failure at {step}"),
        ));
    }
    let _ = step;
    Ok(())
}

/// Whether a login may verify on plain `http://127.0.0.1:<declared port>`
/// (tests against hatchway's mock hub only:
/// `FLINTVM_PLUGIN_TEST_LOOPBACK_HTTP=1`).
#[cfg(feature = "test-hooks")]
#[inline]
pub fn loopback_http() -> bool {
    std::env::var("FLINTVM_PLUGIN_TEST_LOOPBACK_HTTP").is_ok_and(|s| s == "1")
}

// Release builds: the hook compiles to a constant and its variable name is
// never linked in (scripts/release.sh refuses binaries that contain it).
#[cfg(not(feature = "test-hooks"))]
#[inline]
pub fn loopback_http() -> bool {
    false
}

/// Whether native (non-Mach-O) executables are acceptable (tests only).
#[cfg(feature = "test-hooks")]
#[inline]
pub fn native_executables() -> bool {
    std::env::var("FLINTVM_PLUGIN_TEST_NATIVE").is_ok_and(|s| s == "1")
}

// Release builds: the hook compiles to a constant and its variable name is
// never linked in (scripts/release.sh refuses binaries that contain it).
#[cfg(not(feature = "test-hooks"))]
#[inline]
pub fn native_executables() -> bool {
    false
}

/// The flintvm version plugin compatibility checks use: `ours`, or (test
/// builds) FLINTVM_PLUGIN_TEST_VERSION, to exercise features of the release
/// being prepared.
pub fn flintvm_version(ours: &'static str) -> &'static str {
    #[cfg(feature = "test-hooks")]
    if let Ok(v) = std::env::var("FLINTVM_PLUGIN_TEST_VERSION") {
        return Box::leak(v.into_boxed_str());
    }
    ours
}
