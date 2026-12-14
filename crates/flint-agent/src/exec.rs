//! `exec`: spawn argv with pipes or a PTY, stream stdout/stderr, forward
//! stdin/resize/signal frames, deliver the exit code or signal.
//!
//! The child is forked under the child registry lock (see
//! [`crate::init::fork_registered`]) so the PID 1 reaper can never steal its
//! exit status. The main connection thread polls both the client socket and a
//! self-pipe signalled by the exit waiter, so an exec that exits without any
//! more client frames still returns immediately.

use std::collections::VecDeque;
use std::ffi::CString;
use std::io::{self, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use flint_proto::{Event, ExecOptions, Request, b64_decode, read_message};

use crate::init;
use crate::Out;

/// Read buffer for child output. 32 KiB of raw bytes -> ~43 KiB base64 frame.
const PUMP_BUF: usize = 32 * 1024;

/// Run one exec to completion on `rd`/`out`.
///
/// Liveness rules (round 2):
/// - stdin is written by a dedicated poll-based thread, so a child that never
///   reads its input cannot stall the frame loop;
/// - after the main child exits we drain output until EOF or a 100 ms grace
///   period, then stop the pumps and send `exit`, so a grandchild that keeps
///   stdout open cannot hold the operation open;
/// - if the client disconnects we kill the child's process group and return.
pub fn run(
    out: Arc<Out>,
    rd: &mut BufReader<UnixStream>,
    argv: Vec<String>,
    opts: ExecOptions,
) -> io::Result<()> {
    /// How long to keep draining pipes after the main child exits.
    const EXIT_GRACE: Duration = Duration::from_millis(100);
    /// How long to wait for the pumps to notice the stop signal.
    const PUMP_STOP_WAIT: Duration = Duration::from_millis(200);

    if argv.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // Image defaults: /etc/flint/env (KEY=VALUE lines), /etc/flint/workdir and
    // /etc/flint/user, written by the image builder from the OCI config. The
    // request always wins over them.
    let defaults = read_image_defaults();
    let requested_user = opts.user.clone().or_else(|| defaults.user.clone());
    let (user_info, cred) = match requested_user.as_deref() {
        Some(user) => {
            let info = resolve_user(user)?;
            let cred = (info.uid, info.gid);
            (Some(info), Some(cred))
        }
        None => (resolve_uid(0).ok(), None),
    };
    let env = build_env(&opts, &defaults, user_info.as_ref());
    let cwd_value = opts.cwd.clone().or_else(|| defaults.workdir.clone());
    let cwd = match cwd_value.as_deref() {
        Some(dir) => {
            if !std::path::Path::new(dir).is_dir() {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            }
            Some(
                CString::new(dir).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?,
            )
        }
        None => None,
    };
    let prog = resolve_program(&argv[0], env.get("PATH").map(String::as_str))?;
    let cargv = cstrings(&argv)?;
    let cenv = env_strings(&env)?;

    let rows = opts.rows.unwrap_or(24).max(1);
    let cols = opts.cols.unwrap_or(80).max(1);

    let spawned = spawn(SpawnCmd {
        prog,
        argv: cargv,
        envp: cenv,
        cwd,
        cred,
        tty: opts.tty,
        rows,
        cols,
    })?;
    let pid = spawned.pid;

    // `started` goes out before any output pump can write a byte.
    if !out.send(&Event::Started { pid: pid as u32 }) {
        let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
        return Ok(());
    }

    // Separate stop pipes: stopping stdin must not also stop the output pumps
    // before they have drained the child's last bytes.
    let (pump_stop_r, pump_stop_w) = match make_pipe() {
        Ok(p) => p,
        Err(e) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            return Err(e);
        }
    };
    let (stdin_stop_r, stdin_stop_w) = match make_pipe() {
        Ok(p) => p,
        Err(e) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            return Err(e);
        }
    };

    let (done_tx, done_rx) = mpsc::channel::<()>();
    let mut pump_handles = Vec::new();
    let mut pumps = 0usize;
    if let Some(fd) = spawned.stdout {
        match pump(out.clone(), fd, false, dup_owned(pump_stop_r.as_raw_fd())?, done_tx.clone()) {
            Ok(h) => {
                pump_handles.push(h);
                pumps += 1;
            }
            Err(e) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return Err(e);
            }
        }
    }
    if let Some(fd) = spawned.stderr {
        match pump(out.clone(), fd, true, dup_owned(pump_stop_r.as_raw_fd())?, done_tx.clone()) {
            Ok(h) => {
                pump_handles.push(h);
                pumps += 1;
            }
            Err(e) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return Err(e);
            }
        }
    }
    drop(done_tx);

    // Stdin writer: owns the pipe write end, or a dup of the PTY master.
    let (stdin_tx, stdin_handle, control_fd) = match spawn_stdin_writer(
        spawned.stdin,
        opts.tty,
        dup_owned(stdin_stop_r.as_raw_fd())?,
    ) {
        Ok((tx, h, ctl)) => (tx, h, ctl),
        Err(e) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            return Err(e);
        }
    };

    // Wake the poll loop as soon as the reaper delivers the exit status.
    let rx = spawned.exit;
    let mut exit_pipe = [0i32; 2];
    if unsafe { libc::pipe2(exit_pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh, uniquely owned descriptors.
    let exit_r = unsafe { OwnedFd::from_raw_fd(exit_pipe[0]) };
    let exit_w = unsafe { OwnedFd::from_raw_fd(exit_pipe[1]) };
    let waiter = match thread::Builder::new().name("exec-wait".into()).spawn(move || {
        let status = rx.recv().ok();
        let byte = 1u8;
        unsafe { libc::write(exit_w.as_raw_fd(), &byte as *const u8 as *const libc::c_void, 1) };
        status
    }) {
        Ok(h) => h,
        Err(e) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            return Err(e);
        }
    };

    let mut disconnected = false;
    let conn_fd = rd.get_ref().as_raw_fd();

    loop {
        if out.failed() {
            disconnected = true;
            break;
        }
        // Prefer events already buffered by BufReader over polling.
        if rd.buffer().is_empty() {
            let mut fds = [
                libc::pollfd { fd: conn_fd, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: exit_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                disconnected = true;
                break;
            }
            if n == 0 {
                continue;
            }
            // The waiter writes (or the pipe closes) as soon as the child exits.
            if fds[1].revents != 0 {
                break;
            }
            if fds[0].revents & libc::POLLIN == 0 {
                disconnected = true; // POLLHUP/POLLERR: client went away
                break;
            }
        }

        match read_message::<_, Request>(rd) {
            Ok(Some(Request::Stdin { data })) => {
                // Garbage or unbounded stdin must never tear down the child;
                // the writer thread does the blocking work.
                if let Ok(bytes) = b64_decode(&data) {
                    let _ = stdin_tx.send(StdinMsg::Data(bytes));
                }
            }
            Ok(Some(Request::StdinClose)) => {
                let _ = stdin_tx.send(StdinMsg::Close);
            }
            Ok(Some(Request::Resize { rows, cols })) => {
                if let Some(fd) = control_fd.as_ref() {
                    set_winsize(fd.as_raw_fd(), rows, cols);
                }
            }
            Ok(Some(Request::Signal { signal })) => {
                if signal > 0 && signal < 128 {
                    unsafe { libc::kill(-pid, signal) };
                }
            }
            Ok(Some(_)) => {} // not meaningful during exec
            Ok(None) => {
                disconnected = true;
                break;
            }
            Err(_) => {
                disconnected = true;
                break;
            }
        }
    }

    if disconnected || out.failed() {
        // Nobody is left to read the exit frame; do not leave the child behind.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }

    // Stop stdin first so the child can finish, then drain output briefly.
    drop(stdin_tx);
    signal_stop(stdin_stop_w.as_raw_fd());
    let _ = stdin_handle.join();

    let mut pumps_done = 0usize;
    let deadline = Instant::now() + EXIT_GRACE;
    while pumps_done < pumps {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match done_rx.recv_timeout(deadline - now) {
            Ok(()) => pumps_done += 1,
            Err(_) => break,
        }
    }
    if pumps_done < pumps {
        // A grandchild still holds a pipe: stop reading and move on.
        signal_stop(pump_stop_w.as_raw_fd());
        let stop_deadline = Instant::now() + PUMP_STOP_WAIT;
        while pumps_done < pumps {
            let now = Instant::now();
            if now >= stop_deadline {
                break;
            }
            match done_rx.recv_timeout(stop_deadline - now) {
                Ok(()) => pumps_done += 1,
                Err(_) => break,
            }
        }
    }
    for h in pump_handles {
        let _ = h.join();
    }

    let status = waiter.join().ok().flatten();
    let Some(raw) = status else {
        return Err(io::Error::other("lost child exit status"));
    };
    let ev = if libc::WIFEXITED(raw) {
        Event::exit_code(libc::WEXITSTATUS(raw))
    } else if libc::WIFSIGNALED(raw) {
        Event::exit_signal(libc::WTERMSIG(raw))
    } else {
        Event::exit_signal(0)
    };
    // Seal first: a pump that is still winding down can never emit a stale
    // stdout frame after the exit frame.
    out.seal();
    let _ = out.send_final(&ev);
    Ok(())
}

fn signal_stop(fd: libc::c_int) {
    let byte = 1u8;
    unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
}

fn make_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh, uniquely owned descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn dup_owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    set_cloexec(dup);
    // SAFETY: `dup` is a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn set_nonblocking(fd: libc::c_int) {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
}

// ---------------------------------------------------------------------------
// Environment, user and program resolution (all before fork)
// ---------------------------------------------------------------------------

fn build_env(
    opts: &ExecOptions,
    defaults: &ImageDefaults,
    user: Option<&UserInfo>,
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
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
    // The image's OCI Env, then the request's overrides.
    for (k, v) in &defaults.env {
        env.insert(k.clone(), v.clone());
    }
    if opts.tty {
        env.entry("TERM".into()).or_insert_with(|| "xterm-256color".into());
    }
    for (k, v) in &opts.env {
        env.insert(k.clone(), v.clone());
    }
    env
}

fn env_strings(env: &std::collections::BTreeMap<String, String>) -> io::Result<Vec<CString>> {
    env.iter()
        .map(|(k, v)| {
            CString::new(format!("{k}={v}"))
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
        })
        .collect()
}

fn cstrings(args: &[String]) -> io::Result<Vec<CString>> {
    args.iter()
        .map(|a| CString::new(a.as_str()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL)))
        .collect()
}

/// A passwd entry, for the exec environment and credentials.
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
    Some(UserInfo { name, uid, gid, home, shell })
}

fn passwd_entries() -> Vec<UserInfo> {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(parse_passwd_entry)
        .collect()
}

/// The entry for `uid`, or a synthesized one (root has /root, others /).
fn resolve_uid(uid: u32) -> io::Result<UserInfo> {
    if let Some(entry) = passwd_entries().into_iter().find(|e| e.uid == uid) {
        return Ok(entry);
    }
    Ok(UserInfo {
        name: if uid == 0 { "root".into() } else { uid.to_string() },
        uid,
        gid: uid,
        home: if uid == 0 { "/root".into() } else { "/".into() },
        shell: "/bin/sh".into(),
    })
}

/// Resolve `user` (a passwd name, a numeric uid, or `user:group` / `uid:gid`,
/// the OCI user form).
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

/// A numeric gid or a group name from /etc/group.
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

// ---------------------------------------------------------------------------
// The image's default command (/etc/flint/cmd.json)
// ---------------------------------------------------------------------------

/// The OCI entrypoint/cmd the image builder writes to `/etc/flint/cmd.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ImageCommand {
    entrypoint: Vec<String>,
    cmd: Vec<String>,
}

fn parse_image_command(text: &str) -> io::Result<ImageCommand> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("cmd.json: {e}")))?;
    let list = |key: &str| -> Vec<String> {
        value
            .get(key)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok(ImageCommand { entrypoint: list("entrypoint"), cmd: list("cmd") })
}

/// The argv for `image_exec`: entrypoint + `args` when the request passes
/// arguments, else entrypoint + the image's cmd (Docker semantics).
pub fn image_default_argv(args: &[String]) -> io::Result<Vec<String>> {
    image_default_argv_at(std::path::Path::new("/etc/flint"), args)
}

fn image_default_argv_at(dir: &std::path::Path, args: &[String]) -> io::Result<Vec<String>> {
    let text = std::fs::read_to_string(dir.join("cmd.json"))?;
    let command = parse_image_command(&text)?;
    let tail = if args.is_empty() { command.cmd } else { args.to_vec() };
    let argv: Vec<String> = command.entrypoint.into_iter().chain(tail).collect();
    if argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the image has no entrypoint or cmd; pass a command",
        ));
    }
    Ok(argv)
}

// ---------------------------------------------------------------------------
// Image defaults (/etc/flint/{env,workdir,user})
// ---------------------------------------------------------------------------

/// Defaults the image builder writes from the OCI config.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ImageDefaults {
    env: std::collections::BTreeMap<String, String>,
    workdir: Option<String>,
    user: Option<String>,
}

fn read_image_defaults() -> ImageDefaults {
    read_image_defaults_at(std::path::Path::new("/etc/flint"))
}

fn read_image_defaults_at(dir: &std::path::Path) -> ImageDefaults {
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

/// Parse the image env file: one `KEY=VALUE` per line. Blank lines, `#`
/// comments and lines without `=` are ignored; the value is everything after
/// the first `=` (no quoting or expansion). Later duplicates win.
fn parse_env_file(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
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

/// Resolve argv[0] to an absolute path using `$PATH` when it has no slash.
fn resolve_program(prog: &str, path: Option<&str>) -> io::Result<CString> {
    if prog.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if prog.contains('/') {
        return CString::new(prog).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
    }
    let dirs = path.unwrap_or("/usr/bin:/bin");
    for dir in dirs.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = format!("{dir}/{prog}");
        let c = CString::new(candidate.clone())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let ok = unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0;
        if ok && std::path::Path::new(&candidate).is_file() {
            return Ok(c);
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOENT))
}

// ---------------------------------------------------------------------------
// Spawning
// ---------------------------------------------------------------------------

struct SpawnCmd {
    prog: CString,
    argv: Vec<CString>,
    envp: Vec<CString>,
    cwd: Option<CString>,
    cred: Option<(u32, u32)>,
    tty: bool,
    rows: u16,
    cols: u16,
}

struct Spawned {
    pid: libc::pid_t,
    stdin: OwnedFd,
    stdout: Option<OwnedFd>,
    stderr: Option<OwnedFd>,
    exit: std::sync::mpsc::Receiver<i32>,
}

fn clamp_dim(v: u16) -> u16 {
    v.max(1).min(4096)
}

fn spawn(cmd: SpawnCmd) -> io::Result<Spawned> {
    let SpawnCmd { prog, argv, envp, cwd, cred, tty, rows, cols } = cmd;

    // Pointer arrays built before fork: the child may only run syscalls.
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

    #[derive(Clone, Copy)]
    struct ChildFds {
        tty_master: libc::c_int,
        tty_slave: libc::c_int,
        in_read: libc::c_int,
        in_write: libc::c_int,
        out_read: libc::c_int,
        out_write: libc::c_int,
        err_read: libc::c_int,
        err_write: libc::c_int,
    }

    let mut fds = ChildFds {
        tty_master: -1,
        tty_slave: -1,
        in_read: -1,
        in_write: -1,
        out_read: -1,
        out_write: -1,
        err_read: -1,
        err_write: -1,
    };

    if tty {
        let ws = libc::winsize {
            ws_row: clamp_dim(rows),
            ws_col: clamp_dim(cols),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut fds.tty_master,
                &mut fds.tty_slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(fds.tty_master);
        set_cloexec(fds.tty_slave);
    } else {
        let mut inp = [0i32; 2];
        let mut outp = [0i32; 2];
        let mut errp = [0i32; 2];
        for p in [&mut inp, &mut outp, &mut errp] {
            if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        fds.in_read = inp[0];
        fds.in_write = inp[1];
        fds.out_read = outp[0];
        fds.out_write = outp[1];
        fds.err_read = errp[0];
        fds.err_write = errp[1];
    }

    let child = {
        // Move everything the child needs into the closure. It must not
        // allocate and must not take locks (the registry lock is held).
        // `argv`/`envp` are captured so the CString buffers outlive execve:
        // the parent may return and free its own copies immediately after fork.
        move || {
            let _keepalive = (&argv, &envp);
            unsafe {
                if tty {
                    // New session + controlling terminal: job control and ^C work.
                    libc::setsid();
                    libc::ioctl(fds.tty_slave, libc::TIOCSCTTY, 0);
                    libc::dup2(fds.tty_slave, libc::STDIN_FILENO);
                    libc::dup2(fds.tty_slave, libc::STDOUT_FILENO);
                    libc::dup2(fds.tty_slave, libc::STDERR_FILENO);
                    libc::close(fds.tty_slave);
                    libc::close(fds.tty_master);
                } else {
                    // Own process group so `signal` reaches the whole pipeline.
                    libc::setpgid(0, 0);
                    libc::dup2(fds.in_read, libc::STDIN_FILENO);
                    libc::dup2(fds.out_write, libc::STDOUT_FILENO);
                    libc::dup2(fds.err_write, libc::STDERR_FILENO);
                    for fd in [
                        fds.in_read,
                        fds.in_write,
                        fds.out_read,
                        fds.out_write,
                        fds.err_read,
                        fds.err_write,
                    ] {
                        if fd > libc::STDERR_FILENO {
                            libc::close(fd);
                        }
                    }
                }
                if let Some(cwd) = cwd.as_ref() {
                    if libc::chdir(cwd.as_ptr()) != 0 {
                        child_fail(b"flint-agent: chdir failed\n");
                    }
                }
                if let Some((uid, gid)) = cred {
                    libc::setgroups(0, std::ptr::null());
                    if libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                        child_fail(b"flint-agent: setuid/setgid failed\n");
                    }
                }
                libc::execve(prog.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                child_fail(b"flint-agent: execve failed\n");
            }
        }
    };

    let (pid, exit) = init::fork_registered(child)?;

    // Parent: keep only its own ends.
    let owned = |fd: libc::c_int| -> OwnedFd {
        // SAFETY: each raw fd is closed exactly once below and never reused.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    if tty {
        unsafe { libc::close(fds.tty_slave) };
        // A separate read fd lets one thread read while the main thread writes.
        let read_fd = unsafe { libc::dup(fds.tty_master) };
        if read_fd < 0 {
            let e = io::Error::last_os_error();
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::close(fds.tty_master);
            }
            return Err(e);
        }
        set_cloexec(read_fd);
        Ok(Spawned {
            pid,
            stdin: owned(fds.tty_master),
            stdout: Some(owned(read_fd)),
            stderr: None,
            exit,
        })
    } else {
        unsafe {
            libc::close(fds.in_read);
            libc::close(fds.out_write);
            libc::close(fds.err_write);
        }
        Ok(Spawned {
            pid,
            stdin: owned(fds.in_write),
            stdout: Some(owned(fds.out_read)),
            stderr: Some(owned(fds.err_read)),
            exit,
        })
    }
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

fn set_cloexec(fd: libc::c_int) {
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
}

fn set_winsize(fd: libc::c_int, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: clamp_dim(rows),
        ws_col: clamp_dim(cols),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws as *const libc::winsize) };
}

// ---------------------------------------------------------------------------
// Output pump
// ---------------------------------------------------------------------------

/// Drain one child output fd into `out` until EOF, a hard error, or the stop
/// pipe. Non-blocking reads + poll mean the thread always exits promptly when
/// a grandchild keeps the pipe open after the main child exits.
fn pump(
    out: Arc<Out>,
    fd: OwnedFd,
    is_stderr: bool,
    stop_fd: OwnedFd,
    done: mpsc::Sender<()>,
) -> io::Result<thread::JoinHandle<()>> {
    set_nonblocking(fd.as_raw_fd());
    thread::Builder::new()
        .name(if is_stderr { "exec-stderr".into() } else { "exec-stdout".into() })
        .spawn(move || {
            let mut buf = vec![0u8; PUMP_BUF];
            'outer: loop {
                let mut fds = [
                    libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: stop_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                ];
                let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 1000) };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if fds[1].revents != 0 {
                    break;
                }
                if fds[0].revents == 0 {
                    continue;
                }
                loop {
                    let r = unsafe {
                        libc::read(
                            fd.as_raw_fd(),
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if r > 0 {
                        let chunk = &buf[..r as usize];
                        let ev =
                            if is_stderr { Event::stderr(chunk) } else { Event::stdout(chunk) };
                        if !out.send(&ev) {
                            break 'outer;
                        }
                    } else if r == 0 {
                        break 'outer; // EOF
                    } else {
                        let e = io::Error::last_os_error();
                        match e.kind() {
                            io::ErrorKind::Interrupted => continue,
                            io::ErrorKind::WouldBlock => break,
                            // EIO on a PTY master means every slave fd closed.
                            _ => break 'outer,
                        }
                    }
                }
                if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    break;
                }
            }
            let _ = done.send(());
        })
}

enum StdinMsg {
    Data(Vec<u8>),
    Close,
}

/// Write client stdin into the child without ever blocking the frame loop.
///
/// For pipes this thread owns the write end, so `Close` (or the stop signal)
/// delivers a clean EOF. For a PTY it writes a dup of the master and turns
/// `Close` into the terminal EOF character (0x04); the caller keeps the master
/// fd for `TIOCSWINSZ`.
fn spawn_stdin_writer(
    fd: OwnedFd,
    tty: bool,
    stop_fd: OwnedFd,
) -> io::Result<(mpsc::Sender<StdinMsg>, thread::JoinHandle<()>, Option<OwnedFd>)> {
    let (tx, rx) = mpsc::channel::<StdinMsg>();
    let (write_fd, control_fd) = if tty {
        // The main thread keeps the master for resize ioctls.
        let dup = dup_owned(fd.as_raw_fd())?;
        (dup, Some(fd))
    } else {
        (fd, None)
    };
    set_nonblocking(write_fd.as_raw_fd());
    let handle = thread::Builder::new().name("exec-stdin".into()).spawn(move || {
        let mut queue: VecDeque<u8> = VecDeque::new();
        let mut closing = false;
        loop {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    StdinMsg::Data(data) if !closing => queue.extend(data),
                    StdinMsg::Data(_) => {}
                    StdinMsg::Close => {
                        closing = true;
                        if tty {
                            queue.push_back(0x04);
                        }
                    }
                }
            }
            if closing && queue.is_empty() {
                return; // dropping a pipe write end gives the child EOF
            }
            let mut fds = [
                libc::pollfd { fd: write_fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 },
                libc::pollfd { fd: stop_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
            if n < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if fds[1].revents != 0 {
                return;
            }
            if fds[0].revents & libc::POLLOUT == 0 || queue.is_empty() {
                continue;
            }
            queue.make_contiguous();
            let (front, _) = queue.as_slices();
            let take = front.len().min(4096);
            let w = unsafe {
                libc::write(write_fd.as_raw_fd(), front.as_ptr() as *const libc::c_void, take)
            };
            if w > 0 {
                queue.drain(..w as usize);
            } else if w < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                    _ => return,
                }
            }
        }
    })?;
    Ok((tx, handle, control_fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_programs_through_path() {
        // /bin/sh exists on every build/test host we use (Linux and macOS).
        let p = resolve_program("sh", Some("/usr/bin:/bin")).unwrap();
        assert!(p.to_str().unwrap().ends_with("/sh"));
        assert!(resolve_program("/bin/sh", None).is_ok());
        assert!(matches!(
            resolve_program("definitely-not-a-real-binary-xyz", Some("/bin")),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT)
        ));
        assert!(resolve_program("", None).is_err());
    }

    #[test]
    fn env_merges_over_defaults_and_sets_term_only_for_tty() {
        let mut opts = ExecOptions::default();
        opts.env.insert("FOO".into(), "bar".into());
        let defaults = ImageDefaults::default();
        let env = build_env(&opts, &defaults, None);
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert!(env.contains_key("PATH"));
        assert!(!env.contains_key("TERM"));
        opts.tty = true;
        assert_eq!(
            build_env(&opts, &defaults, None)
                .get("TERM")
                .map(String::as_str),
            Some("xterm-256color")
        );
    }

    #[test]
    fn image_env_sits_under_the_request_and_sets_home_from_passwd() {
        let mut defaults = ImageDefaults::default();
        defaults
            .env
            .insert("PATH".into(), "/usr/local/go/bin:/usr/bin:/bin".into());
        defaults.env.insert("GOPATH".into(), "/go".into());
        defaults.env.insert("FOO".into(), "image".into());
        defaults.env.insert("HOME".into(), "/home/image".into());
        let mut opts = ExecOptions::default();
        opts.env.insert("FOO".into(), "request".into());
        let user = resolve_uid(0).unwrap();
        let env = build_env(&opts, &defaults, Some(&user));
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/usr/local/go/bin:/usr/bin:/bin"),
            "image PATH overrides the fallback (go on PATH)"
        );
        assert_eq!(env.get("GOPATH").map(String::as_str), Some("/go"));
        assert_eq!(
            env.get("FOO").map(String::as_str),
            Some("request"),
            "request env wins over the image"
        );
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some("/home/image"),
            "an explicit image HOME wins over passwd"
        );

        // Without an image HOME, the user's passwd home is the fallback.
        let defaults = ImageDefaults::default();
        let env = build_env(&opts, &defaults, Some(&user));
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(user.home.as_str())
        );
        assert_eq!(env.get("USER").map(String::as_str), Some(user.name.as_str()));
    }

    #[test]
    fn image_env_file_parsing() {
        let text = "# generated by flint-image\n                    PATH=/usr/local/go/bin:/usr/bin\n                    GOPATH=/go\n                    \n                    WITH_EQUALS=a=b\n                    SPACED= two spaces \n                    no-equals-ignored\n                    =novaluekey\n                    CRLF=value\r\n                    PATH=/second/wins\n";
        let env = parse_env_file(text);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/second/wins"));
        assert_eq!(env.get("GOPATH").map(String::as_str), Some("/go"));
        assert_eq!(env.get("WITH_EQUALS").map(String::as_str), Some("a=b"));
        assert_eq!(env.get("SPACED").map(String::as_str), Some(" two spaces "));
        assert_eq!(env.get("CRLF").map(String::as_str), Some("value"));
        assert!(!env.contains_key("no-equals-ignored"));
        assert!(!env.contains_key(""));
    }

    #[test]
    fn image_defaults_directory() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-defaults-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("env"), "PATH=/custom/bin\nFOO=bar\n").unwrap();
        std::fs::write(dir.join("workdir"), "/workspace\n").unwrap();
        std::fs::write(dir.join("user"), "1000\n").unwrap();
        let d = read_image_defaults_at(&dir);
        assert_eq!(d.env.get("PATH").map(String::as_str), Some("/custom/bin"));
        assert_eq!(d.env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(d.workdir.as_deref(), Some("/workspace"));
        assert_eq!(d.user.as_deref(), Some("1000"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_image_defaults_at(&dir), ImageDefaults::default());
    }

    #[test]
    fn image_default_command_follows_docker_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-cmd-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cmd.json"),
            "{\"entrypoint\":[\"/bin/sh\",\"-c\"],\"cmd\":[\"echo hi\"],\"other\":1}\n",
        )
        .unwrap();
        let none: Vec<String> = Vec::new();
        assert_eq!(
            image_default_argv_at(&dir, &none).unwrap(),
            ["/bin/sh", "-c", "echo hi"]
        );
        assert_eq!(
            image_default_argv_at(&dir, &["echo bye".to_string()]).unwrap(),
            ["/bin/sh", "-c", "echo bye"],
            "request args replace the image cmd"
        );
        // Only an entrypoint: no args means entrypoint alone.
        std::fs::write(
            dir.join("cmd.json"),
            "{\"entrypoint\":[\"/bin/sh\"],\"cmd\":[]}",
        )
        .unwrap();
        assert_eq!(image_default_argv_at(&dir, &none).unwrap(), ["/bin/sh"]);
        // Nothing at all is an error unless the request passes argv.
        std::fs::write(dir.join("cmd.json"), "{\"entrypoint\":[],\"cmd\":[]}").unwrap();
        assert!(image_default_argv_at(&dir, &none).is_err());
        assert_eq!(
            image_default_argv_at(&dir, &["/bin/true".to_string()]).unwrap(),
            ["/bin/true"]
        );
        // Missing and malformed files are clean errors.
        let _ = std::fs::remove_file(dir.join("cmd.json"));
        assert_eq!(
            image_default_argv_at(&dir, &none).unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        std::fs::write(dir.join("cmd.json"), "not json").unwrap();
        assert!(image_default_argv_at(&dir, &none).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oci_user_with_group() {
        let root = resolve_user("root:root").unwrap();
        assert_eq!(root.name, "root");
        assert_eq!(root.gid, 0);
        let explicit = resolve_user("1000:65534").unwrap();
        assert_eq!((explicit.uid, explicit.gid), (1000, 65534));
        let numeric = resolve_user("0:0").unwrap();
        assert_eq!((numeric.uid, numeric.gid, numeric.name.as_str()), (0, 0, "root"));
    }

    #[test]
    fn numeric_user_is_uid_and_gid() {
        let root = resolve_user("0").unwrap();
        assert_eq!((root.uid, root.gid), (0, 0));
        assert_eq!(root.name, "root");
        // A numeric uid without a passwd entry is synthesized.
        let ghost = resolve_user("54321").unwrap();
        assert_eq!((ghost.uid, ghost.gid), (54321, 54321));
        assert_eq!(ghost.home, "/");
        assert!(resolve_user("no-such-user-xyz").is_err());
    }

    #[test]
    fn env_strings_are_key_value_pairs() {
        let mut env = std::collections::BTreeMap::new();
        env.insert("A".to_string(), "b".to_string());
        let out = env_strings(&env).unwrap();
        assert_eq!(out[0].to_str().unwrap(), "A=b");
    }
}
