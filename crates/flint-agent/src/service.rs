//! The VM's supervised main service (the image's ENTRYPOINT + CMD for
//! `flintvm run -d`).
//!
//! PID 1 starts it once on request and reaps it through the regular child
//! registry (see [`crate::init::fork_registered_with_status`]). Its output goes
//! to `/dev/console`, which is the guest serial console that `flintvm logs`
//! reads. Supervision state lives in guest memory, so a snapshot/restore or
//! fork resumes the service process and its supervisor thread unchanged.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::init;

/// Restart policy parsed from the host request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    No,
    OnFailure,
    Always,
}

impl Restart {
    fn parse(text: &str) -> io::Result<Self> {
        match text {
            "" | "no" => Ok(Restart::No),
            "on-failure" => Ok(Restart::OnFailure),
            "always" => Ok(Restart::Always),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown restart policy {other:?}"),
            )),
        }
    }

    fn should_restart(self, code: i32, signal: Option<i32>) -> bool {
        match self {
            Restart::No => false,
            Restart::Always => true,
            Restart::OnFailure => signal.is_some() || code != 0,
        }
    }
}

/// Request payload from the host (`service_start`).
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub user: Option<String>,
    pub restart: String,
    pub stop_signal: Option<String>,
}

/// Status reply for the host (`service_status`).
#[derive(Debug, Clone)]
pub struct Status {
    pub state: &'static str,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub restarts: u32,
    pub error: Option<String>,
}

impl Status {
    fn none() -> Self {
        Self {
            state: "none",
            pid: None,
            exit_code: None,
            signal: None,
            restarts: 0,
            error: None,
        }
    }

    fn running(pid: libc::pid_t, restarts: u32) -> Self {
        Self {
            state: "running",
            pid: Some(pid as u32),
            exit_code: None,
            signal: None,
            restarts,
            error: None,
        }
    }

    fn exited(code: i32, signal: Option<i32>, restarts: u32, error: Option<String>) -> Self {
        Self {
            state: "exited",
            pid: None,
            exit_code: Some(code),
            signal,
            restarts,
            error,
        }
    }
}

/// Fully resolved service plan; shared with the supervisor thread and kept
/// across restarts.
struct Resolved {
    prog: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    cred: Option<(u32, u32)>,
    restart: Restart,
    stop_signal: i32,
}

struct State {
    runtime: Option<Arc<Resolved>>,
    status: Status,
    restarts: u32,
    stopping: bool,
    /// True while a supervisor thread is attached to the current service.
    active: bool,
}

fn global() -> &'static (Mutex<State>, Condvar) {
    static GLOBAL: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        (
            Mutex::new(State {
                runtime: None,
                status: Status::none(),
                restarts: 0,
                stopping: false,
                active: false,
            }),
            Condvar::new(),
        )
    })
}

fn lock_state() -> std::sync::MutexGuard<'static, State> {
    global().0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start the supervised service. Returns the status right after the initial
/// spawn attempt. Starting a second service in one VM is rejected with EINVAL.
pub fn start(cfg: ServiceConfig) -> io::Result<Status> {
    let restart = Restart::parse(&cfg.restart)?;
    let stop_signal = cfg
        .stop_signal
        .as_deref()
        .and_then(parse_signal)
        .unwrap_or(libc::SIGTERM);

    {
        let st = lock_state();
        if st.runtime.is_some() && st.active {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the VM already has a main service",
            ));
        }
    }

    let resolved = match resolve(&cfg, restart, stop_signal) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            let msg = format!("service failed to start: {e}");
            init::console(&msg);
            let mut st = lock_state();
            st.status = Status::exited(127, None, 0, Some(e.to_string()));
            st.active = false;
            st.runtime = Some(Arc::new(Resolved {
                prog: String::new(),
                argv: cfg.argv.clone(),
                env: BTreeMap::new(),
                cwd: None,
                cred: None,
                restart,
                stop_signal,
            }));
            let status = st.status.clone();
            return Ok(status);
        }
    };

    match spawn_child(&resolved) {
        Ok(Spawned { pid, status_r }) => {
            let mut st = lock_state();
            st.runtime = Some(Arc::clone(&resolved));
            st.status = Status::running(pid, 0);
            st.restarts = 0;
            st.stopping = false;
            st.active = true;
            let status = st.status.clone();
            drop(st);
            init::console(&format!(
                "service started (pid {pid}): {}",
                resolved.argv.join(" ")
            ));
            spawn_monitor(status_r, resolved);
            Ok(status)
        }
        Err(e) => {
            let msg = format!("service failed to start: {e}");
            init::console(&msg);
            let mut st = lock_state();
            st.runtime = Some(Arc::clone(&resolved));
            st.status = Status::exited(127, None, 0, Some(e.to_string()));
            st.restarts = 0;
            st.stopping = false;
            st.active = false;
            let status = st.status.clone();
            Ok(status)
        }
    }
}

/// Current service status (`none` before any service was configured).
pub fn status() -> Status {
    let st = lock_state();
    st.status.clone()
}

/// Stop the service with its configured StopSignal (SIGTERM by default),
/// escalating to SIGKILL after `timeout`. Called from `poweroff` and therefore
/// from both the `shutdown` op and SIGTERM/SIGINT to PID 1. Idempotent.
pub fn stop_for_shutdown(timeout: Duration) {
    let (sig, pid) = {
        let mut st = lock_state();
        st.stopping = true;
        let sig = st
            .runtime
            .as_ref()
            .map(|r| r.stop_signal)
            .unwrap_or(libc::SIGTERM);
        let pid = if st.status.state == "running" {
            st.status.pid.map(|p| p as libc::pid_t)
        } else {
            None
        };
        global().1.notify_all();
        (sig, pid)
    };
    let Some(pid) = pid else {
        return;
    };
    unsafe {
        libc::kill(-pid, sig);
        libc::kill(pid, sig);
    }
    let deadline = Instant::now() + timeout;
    let timed_out = {
        let st = lock_state();
        let mut st = st;
        while st.status.state == "running" {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, res) = global()
                .1
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
            if res.timed_out() {
                break;
            }
        }
        st.status.state == "running"
    };
    if timed_out {
        init::console(&format!(
            "service did not stop after {} ms; sending SIGKILL",
            timeout.as_millis()
        ));
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        let mut st = lock_state();
        while st.status.state == "running" && Instant::now() < kill_deadline {
            let now = Instant::now();
            if now >= kill_deadline {
                break;
            }
            let (g, _) = global()
                .1
                .wait_timeout(st, kill_deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
        }
    }
}

fn spawn_monitor(status_r: OwnedFd, resolved: Arc<Resolved>) {
    let _ = thread::Builder::new()
        .name("service".into())
        .spawn(move || {
            monitor(status_r, resolved);
            let mut st = lock_state();
            st.active = false;
            global().1.notify_all();
        });
}

fn monitor(mut status_r: OwnedFd, resolved: Arc<Resolved>) {
    let mut started_at = Instant::now();
    let mut backoff = Duration::ZERO;
    let mut raw = read_wait_status(&mut status_r);
    loop {
        let (code, signal) = decode_status(raw);
        let ran_for = started_at.elapsed();
        if ran_for >= Duration::from_secs(10) {
            backoff = Duration::ZERO;
        }
        if signal.is_some() {
            init::console(&format!(
                "service exited on signal {}",
                signal.unwrap_or_default()
            ));
        } else {
            init::console(&format!("service exited with code {code}"));
        }
        let (should_restart, restarts) = {
            let mut st = lock_state();
            st.status = Status::exited(code, signal, st.restarts, None);
            global().1.notify_all();
            let restart = st
                .runtime
                .as_ref()
                .map(|r| r.restart)
                .unwrap_or(Restart::No);
            let should = !st.stopping && restart.should_restart(code, signal);
            (should, st.restarts)
        };
        if !should_restart {
            return;
        }
        backoff = if backoff.is_zero() {
            Duration::from_millis(100)
        } else {
            (backoff * 2).min(Duration::from_secs(1))
        };
        if !wait_backoff(backoff) {
            return;
        }
        match spawn_child(&resolved) {
            Ok(Spawned {
                pid,
                status_r: next_r,
            }) => {
                status_r = next_r;
                started_at = Instant::now();
                let mut st = lock_state();
                if st.stopping {
                    drop(st);
                    // Shutdown raced with a restart: stop the freshly spawned child.
                    unsafe {
                        libc::kill(-pid, libc::SIGTERM);
                        libc::kill(pid, libc::SIGTERM);
                    }
                    return;
                }
                st.restarts = restarts + 1;
                st.status = Status::running(pid, st.restarts);
                global().1.notify_all();
                drop(st);
                init::console(&format!(
                    "service restarted (pid {pid}, restart #{}): {}",
                    restarts + 1,
                    resolved.argv.join(" ")
                ));
                raw = read_wait_status(&mut status_r);
            }
            Err(e) => {
                let msg = format!("service restart failed: {e}");
                init::console(&msg);
                {
                    let mut st = lock_state();
                    st.status = Status::exited(127, None, st.restarts, Some(e.to_string()));
                    global().1.notify_all();
                }
                // Treat the spawn failure like an immediate exit 127 so the
                // restart policy/backoff loop still applies.
                let restart = resolved.restart;
                if !restart.should_restart(127, None) {
                    return;
                }
                raw = 127 << 8;
                started_at = Instant::now();
            }
        }
    }
}

/// Wait out restart backoff, waking early if shutdown was requested.
/// Returns false when the service should stop (shutdown requested).
fn wait_backoff(d: Duration) -> bool {
    let deadline = Instant::now() + d;
    let mut st = lock_state();
    loop {
        if st.stopping {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let (g, _) = global()
            .1
            .wait_timeout(st, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        st = g;
    }
}

fn read_wait_status(fd: &mut OwnedFd) -> i32 {
    let mut buf = [0u8; 4];
    let mut have = 0usize;
    while have < 4 {
        let r = unsafe {
            libc::read(
                fd.as_raw_fd(),
                buf[have..].as_mut_ptr() as *mut libc::c_void,
                4 - have,
            )
        };
        if r > 0 {
            have += r as usize;
        } else if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        } else {
            // The reaper closed the pipe without a status: report a hard exit.
            return 255 << 8;
        }
    }
    i32::from_le_bytes(buf)
}

fn decode_status(raw: i32) -> (i32, Option<i32>) {
    if libc::WIFEXITED(raw) {
        (libc::WEXITSTATUS(raw), None)
    } else if libc::WIFSIGNALED(raw) {
        let sig = libc::WTERMSIG(raw);
        (128 + sig, Some(sig))
    } else {
        (255, None)
    }
}

struct Spawned {
    pid: libc::pid_t,
    status_r: OwnedFd,
}

fn spawn_child(resolved: &Resolved) -> io::Result<Spawned> {
    let prog = CString::new(resolved.prog.as_str())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let argv: Vec<CString> = resolved
        .argv
        .iter()
        .map(|a| CString::new(a.as_str()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL)))
        .collect::<io::Result<_>>()?;
    let envp: Vec<CString> = resolved
        .env
        .iter()
        .map(|(k, v)| {
            CString::new(format!("{k}={v}")).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
        })
        .collect::<io::Result<_>>()?;
    let cwd = resolved
        .cwd
        .as_ref()
        .map(|d| CString::new(d.as_str()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL)))
        .transpose()?;
    let argv_ptrs: Vec<*const libc::c_char> = argv
        .iter()
        .map(|c| c.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let envp_ptrs: Vec<*const libc::c_char> = envp
        .iter()
        .map(|c| c.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();

    let stdin_fd = open_console_file("/dev/null", false)?;
    let out_fd = open_console_file("/dev/console", true)
        .or_else(|_| open_console_file("/dev/null", true))?;
    let in_raw = stdin_fd.as_raw_fd();
    let out_raw = out_fd.as_raw_fd();

    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh, uniquely owned descriptors.
    let (status_r, status_w) =
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    let cred = resolved.cred;
    let child = {
        // No allocation or locking in the child: it may only run syscalls.
        move || {
            let _keepalive = (&argv, &envp);
            unsafe {
                libc::setpgid(0, 0);
                libc::dup2(in_raw, libc::STDIN_FILENO);
                libc::dup2(out_raw, libc::STDOUT_FILENO);
                libc::dup2(out_raw, libc::STDERR_FILENO);
                for fd in [in_raw, out_raw] {
                    if fd > libc::STDERR_FILENO {
                        libc::close(fd);
                    }
                }
                if let Some(cwd) = cwd.as_ref() {
                    if libc::chdir(cwd.as_ptr()) != 0 {
                        child_fail(b"flint-agent: service chdir failed\n");
                    }
                }
                if let Some((uid, gid)) = cred {
                    libc::setgroups(0, std::ptr::null());
                    if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                        child_fail(b"flint-agent: service setuid/setgid failed\n");
                    }
                }
                libc::execve(prog.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                child_fail(b"flint-agent: service execve failed\n");
            }
        }
    };

    let pid = init::fork_registered_with_status(child, status_w)?;
    // Best-effort: close the setpgid race so a fast stop reaches the group.
    unsafe {
        libc::setpgid(pid, pid);
    }
    drop(stdin_fd);
    drop(out_fd);
    Ok(Spawned { pid, status_r })
}

fn open_console_file(path: &str, write: bool) -> io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    if write {
        opts.write(true);
    } else {
        opts.read(true);
    }
    opts.custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY);
    let f = opts.open(path)?;
    let fd = f.as_raw_fd();
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe { libc::fcntl(dup, libc::F_SETFD, libc::FD_CLOEXEC) };
    // SAFETY: dup is a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

unsafe fn child_fail(msg: &[u8]) -> ! {
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            msg.as_ptr() as *const libc::c_void,
            msg.len(),
        );
        libc::_exit(127)
    }
}

// ---------------------------------------------------------------------------
// Resolution (env, user, workdir, program), all before fork
// ---------------------------------------------------------------------------

fn resolve(cfg: &ServiceConfig, restart: Restart, stop_signal: i32) -> io::Result<Resolved> {
    if cfg.argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service needs an argv",
        ));
    }
    let dir = Path::new("/etc/flint");
    let defaults = read_image_defaults(dir);
    let requested_user = cfg.user.clone().or(defaults.user.clone());
    let (user_info, cred) = match requested_user.as_deref() {
        Some(user) => {
            let info = resolve_user(user)?;
            let cred = (info.uid, info.gid);
            (Some(info), Some(cred))
        }
        None => (resolve_uid(0).ok(), None),
    };
    let env = build_env(cfg, &defaults, user_info.as_ref());
    let cwd = cfg.cwd.clone().or(defaults.workdir.clone());
    let cwd = match cwd.as_deref() {
        Some(d) => {
            if !Path::new(d).is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("working directory {d:?} does not exist"),
                ));
            }
            Some(d.to_string())
        }
        None => None,
    };
    let prog = resolve_program(&cfg.argv[0], env.get("PATH").map(String::as_str))?;
    Ok(Resolved {
        prog,
        argv: cfg.argv.clone(),
        env,
        cwd,
        cred,
        restart,
        stop_signal,
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ImageDefaults {
    env: BTreeMap<String, String>,
    workdir: Option<String>,
    user: Option<String>,
}

fn read_image_defaults(dir: &Path) -> ImageDefaults {
    let env = std::fs::read_to_string(dir.join("env"))
        .map(|text| parse_env_file(&text))
        .unwrap_or_default();
    let read_trimmed = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    ImageDefaults {
        env,
        workdir: read_trimmed("workdir"),
        user: read_trimmed("user"),
    }
}

fn parse_env_file(text: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                env.insert(key.to_string(), value.to_string());
            }
        }
    }
    env
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UserInfo {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
}

fn parse_passwd_entry(line: &str) -> Option<UserInfo> {
    let mut fields = line.split(':');
    let name = fields.next()?.to_string();
    let _password = fields.next()?;
    let uid = fields.next()?.parse().ok()?;
    let gid = fields.next()?.parse().ok()?;
    let _gecos = fields.next()?;
    let home = fields.next().unwrap_or("/").to_string();
    let shell = fields.next().unwrap_or("/bin/sh").to_string();
    Some(UserInfo {
        name,
        uid,
        gid,
        home,
        shell,
    })
}

fn passwd_entries() -> Vec<UserInfo> {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(parse_passwd_entry)
        .collect()
}

fn resolve_uid(uid: u32) -> io::Result<UserInfo> {
    if let Some(entry) = passwd_entries().into_iter().find(|e| e.uid == uid) {
        return Ok(entry);
    }
    Ok(UserInfo {
        name: if uid == 0 {
            "root".into()
        } else {
            uid.to_string()
        },
        uid,
        gid: uid,
        home: if uid == 0 { "/root".into() } else { "/".into() },
        shell: "/bin/sh".into(),
    })
}

fn resolve_user(user: &str) -> io::Result<UserInfo> {
    let (user_part, group_part) = match user.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (user, None),
    };
    let mut info = if user_part.is_empty() {
        resolve_uid(0)?
    } else if let Ok(uid) = user_part.parse::<u32>() {
        resolve_uid(uid)?
    } else {
        passwd_entries()
            .into_iter()
            .find(|e| e.name == user_part)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))?
    };
    if let Some(group) = group_part {
        info.gid = resolve_gid(group)?;
    }
    Ok(info)
}

fn resolve_gid(group: &str) -> io::Result<u32> {
    if let Ok(gid) = group.parse::<u32>() {
        return Ok(gid);
    }
    let text = std::fs::read_to_string("/etc/group").unwrap_or_default();
    for line in text.lines() {
        let mut fields = line.split(':');
        let name = fields.next().unwrap_or_default();
        let _password = fields.next();
        let gid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if name == group {
            if let Some(gid) = gid {
                return Ok(gid);
            }
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOENT))
}

fn build_env(
    cfg: &ServiceConfig,
    defaults: &ImageDefaults,
    user: Option<&UserInfo>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let (name, home, shell) = user
        .map(|u| (u.name.as_str(), u.home.as_str(), u.shell.as_str()))
        .unwrap_or(("root", "/root", "/bin/sh"));
    env.insert(
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
    );
    env.insert("HOME".into(), home.into());
    env.insert("USER".into(), name.into());
    env.insert("LOGNAME".into(), name.into());
    env.insert("SHELL".into(), shell.into());
    env.insert("LANG".into(), "C.UTF-8".into());
    if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        env.insert("HOSTNAME".into(), host.trim().to_string());
    }
    for (k, v) in &defaults.env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in crate::secrets::env() {
        env.insert(k, v);
    }
    for (k, v) in &cfg.env {
        env.insert(k.clone(), v.clone());
    }
    env
}

fn resolve_program(prog: &str, path: Option<&str>) -> io::Result<String> {
    if prog.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if prog.contains('/') {
        return Ok(prog.to_string());
    }
    let dirs = path.unwrap_or("/usr/bin:/bin");
    for dir in dirs.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = format!("{dir}/{prog}");
        let c = CString::new(candidate.as_str())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let ok = unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0;
        if ok && Path::new(&candidate).is_file() {
            return Ok(candidate);
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOENT))
}

/// Parse an OCI StopSignal (`SIGTERM`, `TERM`, `15`) into a signal number.
pub fn parse_signal(text: &str) -> Option<i32> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<i32>() {
        return (1..=64).contains(&n).then_some(n);
    }
    let name = t
        .strip_prefix("SIG")
        .or_else(|| t.strip_prefix("sig"))
        .unwrap_or(t)
        .to_ascii_uppercase();
    Some(match name.as_str() {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" | "POLL" => libc::SIGIO,
        "PWR" => libc::SIGPWR,
        "SYS" => libc::SIGSYS,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_restart_policies() {
        assert_eq!(Restart::parse("").unwrap(), Restart::No);
        assert_eq!(Restart::parse("no").unwrap(), Restart::No);
        assert_eq!(Restart::parse("on-failure").unwrap(), Restart::OnFailure);
        assert_eq!(Restart::parse("always").unwrap(), Restart::Always);
        assert!(Restart::parse("sometimes").is_err());
        assert!(!Restart::No.should_restart(1, None));
        assert!(Restart::OnFailure.should_restart(1, None));
        assert!(!Restart::OnFailure.should_restart(0, None));
        assert!(Restart::OnFailure.should_restart(137, Some(9)));
        assert!(Restart::Always.should_restart(0, None));
    }

    #[test]
    fn parses_stop_signals() {
        assert_eq!(parse_signal("SIGTERM"), Some(libc::SIGTERM));
        assert_eq!(parse_signal("term"), Some(libc::SIGTERM));
        assert_eq!(parse_signal("9"), Some(libc::SIGKILL));
        assert_eq!(parse_signal("SIGINT"), Some(libc::SIGINT));
        assert_eq!(parse_signal("nope"), None);
        assert_eq!(parse_signal(""), None);
        assert_eq!(parse_signal("999"), None);
    }

    #[test]
    fn env_file_parsing() {
        let env = parse_env_file(
            "# comment\nPATH=/custom/bin\nFOO=bar=baz\nno-equals\n\n=bad\nFOO=second\n",
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some("/custom/bin"));
        assert_eq!(env.get("FOO").map(String::as_str), Some("second"));
        assert!(!env.contains_key(""));
    }

    /// One test owns the process-wide service singleton so the checks stay
    /// deterministic. It exercises running status, exit reporting, on-failure
    /// restart and graceful stop on the Linux test host.
    #[test]
    fn service_lifecycle_status_restart_and_stop() {
        let wait_for = |pred: &dyn Fn(&Status) -> bool, what: &str| -> Status {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                let s = status();
                if pred(&s) {
                    return s;
                }
                assert!(
                    Instant::now() < deadline,
                    "timeout waiting for {what}: {s:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        let base = || ServiceConfig {
            argv: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            user: None,
            restart: "no".into(),
            stop_signal: None,
        };

        // A clean exit with restart=on-failure stays exited(0) with no restart.
        let mut cfg = base();
        cfg.argv = vec!["/bin/sh".into(), "-c".into(), "echo svc-out; exit 0".into()];
        cfg.restart = "on-failure".into();
        let initial = start(cfg.clone()).expect("start service");
        assert_eq!(initial.state, "running");
        assert!(initial.pid.is_some());
        let exited = wait_for(&|s| s.state == "exited", "clean exit");
        assert_eq!(exited.exit_code, Some(0));
        assert_eq!(exited.restarts, 0);
        // Wait for the supervisor thread to detach before reusing the slot.
        for _ in 0..100 {
            if start(cfg.clone()).is_err() {
                thread::sleep(Duration::from_millis(10));
            } else {
                break;
            }
        }
        // (The loop above started a second identical service; wait for it.)
        let _ = wait_for(&|s| s.state == "exited", "second clean exit");

        // on-failure restarts a non-zero exit.
        let mut failing = base();
        failing.argv = vec!["/bin/sh".into(), "-c".into(), "exit 7".into()];
        failing.restart = "on-failure".into();
        start(failing).expect("start failing service");
        let restarted = wait_for(&|s| s.restarts >= 1, "on-failure restart");
        assert!(restarted.restarts >= 1);
        stop_for_shutdown(Duration::from_millis(500));
        // Give the supervisor a moment to observe `stopping`.
        thread::sleep(Duration::from_millis(150));

        // A long-running service is stopped with SIGTERM (default StopSignal).
        let mut sleeper = base();
        sleeper.argv = vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()];
        sleeper.restart = "always".into();
        sleeper.stop_signal = Some("SIGTERM".into());
        let running = start(sleeper).expect("start sleeper");
        assert_eq!(running.state, "running");
        stop_for_shutdown(Duration::from_secs(1));
        let stopped = wait_for(&|s| s.state == "exited", "stop");
        assert_eq!(stopped.signal, Some(libc::SIGTERM));
        assert_eq!(stopped.exit_code, Some(128 + libc::SIGTERM));
        // `always` must not restart after shutdown was requested.
        thread::sleep(Duration::from_millis(250));
        assert_eq!(status().state, "exited");
    }
}
