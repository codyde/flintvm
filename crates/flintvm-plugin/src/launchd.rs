//! Per-user LaunchAgents: `launchctl bootstrap gui/$UID <plist>` and
//! `bootout gui/$UID/<label>`, always by exact, plugin-owned label.
//!
//! With the `test-hooks` feature, `FLINTVM_PLUGIN_TEST_LAUNCHD=<dir>`
//! substitutes a fake that runs each job's ProgramArguments as a detached
//! process (no KeepAlive), so Linux CI can run the whole lifecycle.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result, code};

/// Labels flintvm owns. Nothing outside these prefixes is ever booted out.
pub const PLUGIN_LABEL_PREFIX: &str = "org.flintvm.plugin.";
pub const RECONCILE_LABEL: &str = "org.flintvm.plugins.reconcile";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    NotLoaded,
    Loaded { pid: Option<u32> },
}

pub trait Launchd: Send + Sync {
    /// Load (and start) the job defined by `plist`; replaces a loaded job of
    /// the same label.
    fn bootstrap(&self, label: &str, plist: &Path) -> Result<()>;
    /// Stop and unload `label`; not loaded is fine.
    fn bootout(&self, label: &str) -> Result<()>;
    fn state(&self, label: &str) -> Result<JobState>;
}

fn owned(label: &str) -> Result<()> {
    if label.starts_with(PLUGIN_LABEL_PREFIX) || label == RECONCILE_LABEL {
        Ok(())
    } else {
        Err(Error::new(
            code::LAUNCHD_FAILED,
            format!("refusing to manage {label}: not a flintvm plugin job"),
        ))
    }
}

/// `~/Library/LaunchAgents` (or the test override).
pub fn agents_dir() -> PathBuf {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = std::env::var_os("FLINTVM_PLUGIN_TEST_LAUNCH_AGENTS").filter(|d| !d.is_empty())
    {
        return d.into();
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/LaunchAgents")
}

/// Whether jobs run under the test fake (no real launchd involved).
#[cfg(feature = "test-hooks")]
pub fn is_fake() -> bool {
    std::env::var_os("FLINTVM_PLUGIN_TEST_LAUNCHD").is_some_and(|d| !d.is_empty())
}

// Release builds: the hook compiles to a constant and its variable name is
// never linked in (scripts/release.sh refuses binaries that contain it).
#[cfg(not(feature = "test-hooks"))]
pub fn is_fake() -> bool {
    false
}

pub fn default_launchd() -> Box<dyn Launchd> {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = std::env::var_os("FLINTVM_PLUGIN_TEST_LAUNCHD").filter(|d| !d.is_empty()) {
        return Box::new(fake::FakeLaunchd(d.into()));
    }
    Box::new(Launchctl::current_user())
}

pub struct Launchctl {
    domain: String,
}

impl Launchctl {
    pub fn current_user() -> Self {
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        Self {
            domain: format!("gui/{uid}"),
        }
    }

    fn run(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("/bin/launchctl").args(args).output()
    }
}

impl Launchd for Launchctl {
    fn bootstrap(&self, label: &str, plist: &Path) -> Result<()> {
        owned(label)?;
        if self.state(label)? != JobState::NotLoaded {
            self.bootout(label)?;
        }
        let out = self
            .run(&["bootstrap", &self.domain, &plist.to_string_lossy()])
            .map_err(|e| Error::new(code::LAUNCHD_FAILED, format!("cannot run launchctl: {e}")))?;
        if !out.status.success() {
            return Err(Error::new(
                code::LAUNCHD_FAILED,
                format!(
                    "launchctl bootstrap {} {} failed: {}",
                    self.domain,
                    label,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            )
            .hint("you must be logged in to this Mac's desktop (a GUI session); plugins don't run before login"));
        }
        Ok(())
    }

    fn bootout(&self, label: &str) -> Result<()> {
        owned(label)?;
        if self.state(label)? == JobState::NotLoaded {
            return Ok(());
        }
        let target = format!("{}/{label}", self.domain);
        let out = self
            .run(&["bootout", &target])
            .map_err(|e| Error::new(code::LAUNCHD_FAILED, format!("cannot run launchctl: {e}")))?;
        // bootout returns once the job has been sent SIGTERM; wait until it is gone.
        for _ in 0..100 {
            if self.state(label)? == JobState::NotLoaded {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Err(Error::new(
            code::LAUNCHD_FAILED,
            format!(
                "launchctl bootout {target} did not unload the job: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ))
    }

    fn state(&self, label: &str) -> Result<JobState> {
        let target = format!("{}/{label}", self.domain);
        let out = self
            .run(&["print", &target])
            .map_err(|e| Error::new(code::LAUNCHD_FAILED, format!("cannot run launchctl: {e}")))?;
        if !out.status.success() {
            return Ok(JobState::NotLoaded);
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let pid = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("pid = "))
            .and_then(|p| p.trim().parse().ok());
        Ok(JobState::Loaded { pid })
    }
}

/// Read `ProgramArguments` from a plist we generated.
pub fn program_arguments(plist: &Path) -> Result<Vec<String>> {
    let v: plist::Value = plist::from_file(plist).map_err(|e| {
        Error::new(
            code::LAUNCHD_FAILED,
            format!("cannot read {}: {e}", plist.display()),
        )
    })?;
    Ok(v.as_dictionary()
        .and_then(|d| d.get("ProgramArguments"))
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_string().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

#[cfg(feature = "test-hooks")]
pub mod fake {
    use super::*;
    use std::os::unix::process::CommandExt;

    pub struct FakeLaunchd(pub PathBuf);

    impl FakeLaunchd {
        fn pid_file(&self, label: &str) -> PathBuf {
            self.0.join(format!("{label}.pid"))
        }
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence. A zombie still counts as
        // alive, so reap our own children first.
        unsafe {
            libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
            libc::kill(pid, 0) == 0
        }
    }

    impl Launchd for FakeLaunchd {
        fn bootstrap(&self, label: &str, plist: &Path) -> Result<()> {
            owned(label)?;
            self.bootout(label)?;
            std::fs::create_dir_all(&self.0).ok();
            let argv = program_arguments(plist)?;
            let out = std::fs::File::create(self.0.join(format!("{label}.out")))
                .map_err(|e| Error::new(code::LAUNCHD_FAILED, e.to_string()))?;
            let child = Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::null())
                .stdout(
                    out.try_clone()
                        .map_err(|e| Error::new(code::LAUNCHD_FAILED, e.to_string()))?,
                )
                .stderr(out)
                .process_group(0)
                .spawn()
                .map_err(|e| {
                    Error::new(code::LAUNCHD_FAILED, format!("fake launchd spawn: {e}"))
                })?;
            std::fs::write(self.pid_file(label), child.id().to_string())
                .map_err(|e| Error::new(code::LAUNCHD_FAILED, e.to_string()))
        }

        fn bootout(&self, label: &str) -> Result<()> {
            owned(label)?;
            let Some(pid) = std::fs::read_to_string(self.pid_file(label))
                .ok()
                .and_then(|p| p.trim().parse::<i32>().ok())
            else {
                return Ok(());
            };
            // SAFETY: plain signals to a process we started.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            for _ in 0..100 {
                if !alive(pid) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if alive(pid) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let _ = std::fs::remove_file(self.pid_file(label));
            Ok(())
        }

        fn state(&self, label: &str) -> Result<JobState> {
            match std::fs::read_to_string(self.pid_file(label))
                .ok()
                .and_then(|p| p.trim().parse::<i32>().ok())
            {
                Some(pid) if alive(pid) => Ok(JobState::Loaded {
                    pid: Some(pid as u32),
                }),
                Some(_) => Ok(JobState::Loaded { pid: None }),
                None => Ok(JobState::NotLoaded),
            }
        }
    }
}
