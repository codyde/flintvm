//! `exec`: spawn argv with pipes or a PTY, stream stdout/stderr, forward
//! stdin/resize/signal frames, deliver the exit code or signal.
//!
//! The child is forked under the child registry lock (see
//! [`crate::init::fork_registered`]) so the PID 1 reaper can never steal its
//! exit status. The main connection thread polls both the client socket and a
//! self-pipe signalled by the exit waiter, so an exec that exits without any
//! more client frames still returns immediately.

use std::ffi::CString;
use std::io::{self, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;

use flint_proto::{Event, ExecOptions, Request, b64_decode, read_message};

use crate::init;
use crate::Out;

/// Read buffer for child output. 32 KiB of raw bytes -> ~43 KiB base64 frame.
const PUMP_BUF: usize = 32 * 1024;

/// Run one exec to completion on `rd`/`out`.
pub fn run(
    out: Arc<Out>,
    rd: &mut BufReader<UnixStream>,
    argv: Vec<String>,
    opts: ExecOptions,
) -> io::Result<()> {
    if argv.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let env = build_env(&opts);
    let cred = match opts.user.as_deref() {
        Some(user) => Some(resolve_user(user)?),
        None => None,
    };
    let cwd = match opts.cwd.as_deref() {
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

    let mut pumps = Vec::new();
    if let Some(fd) = spawned.stdout {
        match pump(out.clone(), fd, false) {
            Ok(h) => pumps.push(h),
            Err(e) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return Err(e);
            }
        }
    }
    if let Some(fd) = spawned.stderr {
        match pump(out.clone(), fd, true) {
            Ok(h) => pumps.push(h),
            Err(e) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return Err(e);
            }
        }
    }

    // Wake the poll loop as soon as the reaper delivers the exit status.
    let rx = spawned.exit;
    let mut pipe = [0i32; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh, uniquely owned descriptors.
    let exit_r = unsafe { OwnedFd::from_raw_fd(pipe[0]) };
    let exit_w = unsafe { OwnedFd::from_raw_fd(pipe[1]) };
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

    let mut stdin = Some(spawned.stdin);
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
                // Garbage stdin must not tear down a running child.
                if let Ok(bytes) = b64_decode(&data) {
                    if let Some(fd) = stdin.as_ref() {
                        write_all_fd(fd.as_raw_fd(), &bytes, opts.tty);
                    }
                }
            }
            Ok(Some(Request::StdinClose)) => {
                if opts.tty {
                    // A PTY cannot be half-closed; send the terminal EOF char.
                    if let Some(fd) = stdin.as_ref() {
                        write_all_fd(fd.as_raw_fd(), b"\x04", true);
                    }
                } else {
                    stdin = None;
                }
            }
            Ok(Some(Request::Resize { rows, cols })) => {
                if opts.tty {
                    if let Some(fd) = stdin.as_ref() {
                        set_winsize(fd.as_raw_fd(), rows, cols);
                    }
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
    drop(stdin);
    for p in pumps {
        let _ = p.join();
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
    let _ = out.send(&ev);
    Ok(())
}

// ---------------------------------------------------------------------------
// Environment, user and program resolution (all before fork)
// ---------------------------------------------------------------------------

fn build_env(opts: &ExecOptions) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
    );
    env.insert("HOME".into(), "/root".into());
    env.insert("USER".into(), "root".into());
    env.insert("LOGNAME".into(), "root".into());
    env.insert("SHELL".into(), "/bin/sh".into());
    env.insert("LANG".into(), "C.UTF-8".into());
    if opts.tty {
        env.insert("TERM".into(), "xterm-256color".into());
    }
    if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        env.insert("HOSTNAME".into(), host.trim().to_string());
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

/// Resolve `user` (name in /etc/passwd, or a numeric uid) to (uid, gid).
fn resolve_user(user: &str) -> io::Result<(u32, u32)> {
    if let Ok(uid) = user.parse::<u32>() {
        return Ok((uid, uid));
    }
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let name = fields.next().unwrap_or_default();
        let _passwd = fields.next();
        let uid = fields.next().and_then(|s| s.parse::<u32>().ok());
        let gid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if name == user {
            if let (Some(uid), Some(gid)) = (uid, gid) {
                return Ok((uid, gid));
            }
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOENT))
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

fn pump(out: Arc<Out>, fd: OwnedFd, is_stderr: bool) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name(if is_stderr { "exec-stderr".into() } else { "exec-stdout".into() })
        .spawn(move || {
            let mut buf = vec![0u8; PUMP_BUF];
            loop {
                let n = unsafe {
                    libc::read(
                        fd.as_raw_fd(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n > 0 {
                    let chunk = &buf[..n as usize];
                    let ev = if is_stderr { Event::stderr(chunk) } else { Event::stdout(chunk) };
                    if !out.send(&ev) {
                        return;
                    }
                } else if n == 0 {
                    return;
                } else {
                    let e = io::Error::last_os_error();
                    match e.kind() {
                        io::ErrorKind::Interrupted => continue,
                        // EIO on a PTY master means every slave fd closed.
                        _ => return,
                    }
                }
            }
        })
}

/// Write all bytes to `fd`, retrying EINTR and ignoring EPIPE/EIO (the child
/// may already be gone).
fn write_all_fd(fd: libc::c_int, mut data: &[u8], is_tty: bool) {
    while !data.is_empty() {
        let n = unsafe {
            libc::write(fd, data.as_ptr() as *const libc::c_void, data.len())
        };
        if n > 0 {
            data = &data[n as usize..];
            continue;
        }
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if is_tty && e.raw_os_error() == Some(libc::EIO) {
                return;
            }
            return;
        }
        return;
    }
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
        let env = build_env(&opts);
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert!(env.contains_key("PATH"));
        assert!(!env.contains_key("TERM"));
        opts.tty = true;
        assert_eq!(build_env(&opts).get("TERM").map(String::as_str), Some("xterm-256color"));
    }

    #[test]
    fn numeric_user_is_uid_and_gid() {
        assert_eq!(resolve_user("0").unwrap(), (0, 0));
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
