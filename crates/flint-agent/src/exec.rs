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
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use flint_proto::{b64_decode, read_message, Event, ExecOptions, Request};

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
    /// How long to wait for the pump to drain buffered output and stop.
    const PUMP_STOP_WAIT: Duration = Duration::from_millis(500);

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
            Some(CString::new(dir).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?)
        }
        None => None,
    };
    let prog = resolve_program(&argv[0], env.get("PATH").map(String::as_str))?;
    let cargv = cstrings(&argv)?;
    let cenv = env_strings(&env)?;

    let rows = opts.rows.unwrap_or(24).max(1);
    let cols = opts.cols.unwrap_or(80).max(1);

    // The reaper writes the raw wait status straight into this pipe, so the
    // connection thread can poll it without a dedicated waiter thread.
    let (exit_r, exit_w) = make_pipe()?;
    let spawned = spawn(
        SpawnCmd {
            prog,
            argv: cargv,
            envp: cenv,
            cwd,
            cred,
            tty: opts.tty,
            rows,
            cols,
        },
        exit_w,
    )?;
    let pid = spawned.pid;
    // stdin is written inline by the connection thread; it must never block on a
    // child that is not reading (the frame loop would stop servicing the client).
    set_nonblocking(spawned.stdin.as_raw_fd());

    // `started` goes out before any output pump can write a byte.
    if !out.send(&Event::Started { pid: pid as u32 }) {
        let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
        return Ok(());
    }

    // One pump thread for both output streams (a PTY has just one).
    let (pump_stop_r, pump_stop_w) = match make_pipe() {
        Ok(p) => p,
        Err(e) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            return Err(e);
        }
    };
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let mut pump_handle = None;
    let mut pumps = 0usize;
    if spawned.stdout.is_some() || spawned.stderr.is_some() {
        match pump_combined(
            out.clone(),
            spawned.stdout,
            spawned.stderr,
            dup_owned(pump_stop_r.as_raw_fd())?,
            done_tx,
        ) {
            Ok(h) => {
                pump_handle = Some(h);
                pumps = 1;
            }
            Err(e) => {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return Err(e);
            }
        }
    }

    // stdin is written inline and non-blocking; no per-exec writer thread. A PTY
    // master is duplicated for writes so the pump can own the read side.
    let tty = opts.tty;
    let control_fd = if tty {
        Some(dup_owned(spawned.stdin.as_raw_fd())?)
    } else {
        None
    };
    let mut stdin_fd = Some(spawned.stdin);
    let mut stdin_pending: VecDeque<u8> = VecDeque::new();
    let mut stdin_closed = false;
    let mut saw_stdin_data = false;

    let conn_fd = rd.get_ref().as_raw_fd();
    let mut child_status: Option<i32> = None;
    let mut disconnected = false;
    let mut exit_buf = [0u8; 4];
    let mut exit_have = 0usize;

    loop {
        if out.failed() {
            disconnected = true;
            break;
        }
        if child_status.is_some() {
            // The child is gone. Drain frames the client already put on the wire
            // (a large stdin burst may still be in flight) so its writes do not
            // fail with EPIPE; stop as soon as nothing is immediately readable.
            if rd.buffer().is_empty() {
                // A client that was still streaming stdin when the child died may
                // have frames in flight; give it a short bounded window (only in
                // that case) so its writes do not fail with EPIPE.
                let wait_ms = if !stdin_closed && saw_stdin_data {
                    5
                } else {
                    0
                };
                let mut pfd = libc::pollfd {
                    fd: conn_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, wait_ms) } <= 0 {
                    break;
                }
            }
            match read_message::<_, Request>(rd) {
                Ok(Some(req)) => {
                    handle_request(
                        req,
                        &mut stdin_closed,
                        &mut stdin_pending,
                        &mut saw_stdin_data,
                        tty,
                        control_fd.as_ref(),
                        pid,
                        true,
                    );
                    continue;
                }
                _ => break,
            }
        }
        if !rd.buffer().is_empty() {
            match read_message::<_, Request>(rd) {
                Ok(Some(req)) => {
                    handle_request(
                        req,
                        &mut stdin_closed,
                        &mut stdin_pending,
                        &mut saw_stdin_data,
                        tty,
                        control_fd.as_ref(),
                        pid,
                        child_status.is_some(),
                    );
                    continue;
                }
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
        flush_pending(&mut stdin_fd, &mut stdin_pending);
        if stdin_closed && stdin_pending.is_empty() {
            // Dropping a pipe write end gives the child EOF. The PTY got ^D
            // appended when StdinClose arrived.
            stdin_fd = None;
        }

        let conn_buffered = !rd.buffer().is_empty();
        let want_stdin = stdin_fd.is_some() && !stdin_pending.is_empty();
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let mut i_conn = usize::MAX;
        let mut i_stdin = usize::MAX;
        if !conn_buffered {
            i_conn = pfds.len();
            pfds.push(libc::pollfd {
                fd: conn_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let i_exit = pfds.len();
        pfds.push(libc::pollfd {
            fd: exit_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if want_stdin {
            i_stdin = pfds.len();
            pfds.push(libc::pollfd {
                fd: stdin_fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1),
                events: libc::POLLOUT,
                revents: 0,
            });
        }
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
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

        if i_stdin != usize::MAX && pfds[i_stdin].revents & libc::POLLOUT != 0 {
            flush_pending(&mut stdin_fd, &mut stdin_pending);
        }

        if pfds[i_exit].revents != 0 {
            while exit_have < 4 {
                let r = unsafe {
                    libc::read(
                        exit_r.as_raw_fd(),
                        exit_buf[exit_have..].as_mut_ptr() as *mut libc::c_void,
                        4 - exit_have,
                    )
                };
                if r > 0 {
                    exit_have += r as usize;
                } else if r == 0 {
                    break;
                } else {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
            }
            if exit_have == 4 {
                child_status = Some(i32::from_le_bytes(exit_buf));
                // The child is gone; discard stdin and drain the rest of the
                // request frames at the top of the loop before finishing.
                stdin_fd = None;
                stdin_pending.clear();
            }
            if pfds[i_exit].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                break;
            }
        }

        let conn_ready =
            conn_buffered || (i_conn != usize::MAX && pfds[i_conn].revents & libc::POLLIN != 0);
        if !conn_ready {
            if i_conn != usize::MAX && pfds[i_conn].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                disconnected = true;
                break;
            }
            continue;
        }

        match read_message::<_, Request>(rd) {
            Ok(Some(req)) => handle_request(
                req,
                &mut stdin_closed,
                &mut stdin_pending,
                &mut saw_stdin_data,
                tty,
                control_fd.as_ref(),
                pid,
                false,
            ),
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
        // Wait briefly for the reaper to deliver the kill's status.
        let deadline = Instant::now() + Duration::from_secs(1);
        while child_status.is_none() && Instant::now() < deadline {
            let mut pfd = libc::pollfd {
                fd: exit_r.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, 50) };
            if n > 0 {
                while exit_have < 4 {
                    let r = unsafe {
                        libc::read(
                            exit_r.as_raw_fd(),
                            exit_buf[exit_have..].as_mut_ptr() as *mut libc::c_void,
                            4 - exit_have,
                        )
                    };
                    if r > 0 {
                        exit_have += r as usize;
                    } else {
                        break;
                    }
                }
                if exit_have == 4 {
                    child_status = Some(i32::from_le_bytes(exit_buf));
                }
            }
        }
    }

    // The main child is gone. Tell the output pump to drain whatever is
    // already buffered in the pipes and stop -- do not wait for inherited
    // descriptors (a background daemon holding stdout must not hold us open).
    let mut pumps_done = 0usize;
    if pumps > 0 {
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
    if let Some(h) = pump_handle {
        let _ = h.join();
    }

    let Some(raw) = child_status else {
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

/// Apply one in-exec request frame. `child_gone` is set while draining frames
/// after the child exited: stdin bytes are discarded (writing would EPIPE).
#[allow(clippy::too_many_arguments)]
fn handle_request(
    req: Request,
    stdin_closed: &mut bool,
    stdin_pending: &mut VecDeque<u8>,
    saw_stdin_data: &mut bool,
    tty: bool,
    control_fd: Option<&OwnedFd>,
    pid: libc::pid_t,
    child_gone: bool,
) {
    match req {
        Request::Stdin { data } => {
            if !*stdin_closed && !child_gone {
                if let Ok(bytes) = b64_decode(&data) {
                    *saw_stdin_data = true;
                    stdin_pending.extend(bytes);
                }
            }
        }
        Request::StdinClose => {
            *stdin_closed = true;
            if tty && !child_gone {
                stdin_pending.push_back(0x04); // terminal EOF
            }
        }
        Request::Resize { rows, cols } => {
            if let Some(fd) = control_fd {
                set_winsize(fd.as_raw_fd(), rows, cols);
            }
        }
        Request::Signal { signal } if signal > 0 && signal < 128 => {
            unsafe { libc::kill(-pid, signal) };
        }
        _ => {} // not meaningful during exec
    }
}

/// Write as much pending stdin as the non-blocking fd accepts right now.
fn flush_pending(fd: &mut Option<OwnedFd>, pending: &mut VecDeque<u8>) {
    let Some(f) = fd.as_ref() else { return };
    let mut failed = false;
    while !pending.is_empty() {
        pending.make_contiguous();
        let (front, _) = pending.as_slices();
        let w = unsafe {
            libc::write(
                f.as_raw_fd(),
                front.as_ptr() as *const libc::c_void,
                front.len(),
            )
        };
        if w > 0 {
            pending.drain(..w as usize);
        } else if w < 0 {
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return,
                _ => {
                    failed = true;
                    break;
                }
            }
        } else {
            return;
        }
    }
    if failed {
        *fd = None;
        pending.clear();
    }
}

/// Poll both child output fds (or one PTY master) on a single thread.
fn pump_combined(
    out: Arc<Out>,
    stdout: Option<OwnedFd>,
    stderr: Option<OwnedFd>,
    stop_fd: OwnedFd,
    done: mpsc::Sender<()>,
) -> io::Result<thread::JoinHandle<()>> {
    if let Some(f) = &stdout {
        set_nonblocking(f.as_raw_fd());
    }
    if let Some(f) = &stderr {
        set_nonblocking(f.as_raw_fd());
    }
    thread::Builder::new()
        .name("exec-out".into())
        .spawn(move || {
            let mut fds: Vec<(OwnedFd, bool)> = Vec::new();
            if let Some(f) = stdout {
                fds.push((f, false));
            }
            if let Some(f) = stderr {
                fds.push((f, true));
            }
            let mut buf = vec![0u8; PUMP_BUF];
            while !fds.is_empty() {
                let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(fds.len() + 1);
                pfds.push(libc::pollfd {
                    fd: stop_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                for (f, _) in &fds {
                    pfds.push(libc::pollfd {
                        fd: f.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 1000) };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    continue;
                }
                let stopping = pfds[0].revents != 0;
                let mut keep: Vec<(OwnedFd, bool)> = Vec::with_capacity(fds.len());
                for (i, (f, is_stderr)) in std::mem::take(&mut fds).into_iter().enumerate() {
                    let re = pfds[i + 1].revents;
                    if re == 0 && !stopping {
                        keep.push((f, is_stderr));
                        continue;
                    }
                    let mut eof = false;
                    // On a stop request, drain only data already buffered: cap
                    // the loop so a writer that inherited the fd and keeps
                    // producing cannot pin us here forever.
                    let mut drained = 0usize;
                    loop {
                        if stopping && drained >= 1024 * 1024 {
                            break;
                        }
                        let r = unsafe {
                            libc::read(
                                f.as_raw_fd(),
                                buf.as_mut_ptr() as *mut libc::c_void,
                                buf.len(),
                            )
                        };
                        if r > 0 {
                            drained += r as usize;
                            let chunk = &buf[..r as usize];
                            let ev = if is_stderr {
                                Event::stderr(chunk)
                            } else {
                                Event::stdout(chunk)
                            };
                            if !out.send(&ev) {
                                return; // client gone
                            }
                        } else if r == 0 {
                            eof = true;
                            break;
                        } else {
                            let e = io::Error::last_os_error();
                            match e.kind() {
                                io::ErrorKind::Interrupted => continue,
                                io::ErrorKind::WouldBlock => break,
                                _ => {
                                    eof = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !stopping && !eof && re & (libc::POLLHUP | libc::POLLERR) == 0 {
                        keep.push((f, is_stderr));
                    }
                }
                if stopping {
                    fds.clear();
                    break;
                }
                fds = keep;
            }
            let _ = done.send(());
        })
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
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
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
        env.entry("TERM".into())
            .or_insert_with(|| "xterm-256color".into());
    }
    for (k, v) in &opts.env {
        env.insert(k.clone(), v.clone());
    }
    env
}

fn env_strings(env: &std::collections::BTreeMap<String, String>) -> io::Result<Vec<CString>> {
    env.iter()
        .map(|(k, v)| {
            CString::new(format!("{k}={v}")).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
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

/// The entry for `uid`, or a synthesized one (root has /root, others /).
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
    Ok(ImageCommand {
        entrypoint: list("entrypoint"),
        cmd: list("cmd"),
    })
}

/// The argv for `image_exec`: entrypoint + `args` when the request passes
/// arguments, else entrypoint + the image's cmd (Docker semantics).
pub fn image_default_argv(args: &[String]) -> io::Result<Vec<String>> {
    image_default_argv_at(std::path::Path::new("/etc/flint"), args)
}

fn image_default_argv_at(dir: &std::path::Path, args: &[String]) -> io::Result<Vec<String>> {
    let text = std::fs::read_to_string(dir.join("cmd.json"))?;
    let command = parse_image_command(&text)?;
    let tail = if args.is_empty() {
        command.cmd
    } else {
        args.to_vec()
    };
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
    let mut d = read_image_defaults_at(std::path::Path::new("/etc/flint"));
    // Runtime overrides written by a fork restore (`--env`) sit above the
    // image's /etc/flint/env and below request env.
    for (k, v) in read_run_env() {
        d.env.insert(k, v);
    }
    d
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
// /run/flint/env and post-restore hooks
// ---------------------------------------------------------------------------

fn run_env_path() -> std::path::PathBuf {
    std::env::var_os("FLINT_RUN_ENV")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/run/flint/env"))
}

pub fn read_run_env() -> std::collections::BTreeMap<String, String> {
    std::fs::read_to_string(run_env_path())
        .map(|text| parse_env_file(&text))
        .unwrap_or_default()
}

/// Replace `/run/flint/env` with `env` (one `KEY=VALUE` per line, sorted).
/// An empty map leaves an empty file so stale overrides do not survive a fork.
pub fn write_run_env(env: &std::collections::BTreeMap<String, String>) -> io::Result<()> {
    let path = run_env_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for (k, v) in env {
        let clean = |s: &str| s.replace(['\n', '\r'], " ");
        text.push_str(&format!("{}={}\n", clean(k), clean(v)));
    }
    std::fs::write(&path, text)?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
    Ok(())
}

/// Open a stdio destination for detached/hook processes: the guest console
/// (captured in the VM's console log by the VMM) or /dev/null as fallback.
fn open_console_or_null() -> OwnedFd {
    for path in ["/dev/console", "/dev/kmsg", "/dev/null"] {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
            let fd = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd >= 0 {
                return unsafe { OwnedFd::from_raw_fd(fd) };
            }
        }
    }
    // Last resort: /dev/null, or dup stdout (should never happen).
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd >= 0 {
        unsafe { OwnedFd::from_raw_fd(fd) }
    } else {
        let d = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        unsafe { OwnedFd::from_raw_fd(d.max(0)) }
    }
}

fn open_null_read() -> OwnedFd {
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd >= 0 {
        unsafe { OwnedFd::from_raw_fd(fd) }
    } else {
        let d = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        unsafe { OwnedFd::from_raw_fd(d.max(0)) }
    }
}

/// Run the post-restore hook as `/bin/sh -c cmd` with the clone's defaults,
/// `/run/flint/env`, secrets and FLINT_* variables, logging to the console.
/// Non-zero exit / exec failure is an error so the Sync reply fails closed.
pub fn run_post_fork_hook(
    cmd: &str,
    extra_env: &std::collections::BTreeMap<String, String>,
) -> io::Result<()> {
    let defaults = read_image_defaults();
    let requested_user = defaults.user.clone();
    let (user_info, cred) = match requested_user.as_deref() {
        Some(user) => {
            let info = resolve_user(user)?;
            let cred = (info.uid, info.gid);
            (Some(info), Some(cred))
        }
        None => (resolve_uid(0).ok(), None),
    };
    let mut opts = ExecOptions {
        env: crate::secrets::env(),
        ..Default::default()
    };
    opts.env.extend(extra_env.clone());
    let env = build_env(&opts, &defaults, user_info.as_ref());
    let cwd = defaults
        .workdir
        .as_deref()
        .filter(|d| std::path::Path::new(d).is_dir())
        .map(|d| CString::new(d).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL)))
        .transpose()?;
    let prog = resolve_program("/bin/sh", env.get("PATH").map(String::as_str))?;
    let argv = cstrings(&["/bin/sh".to_string(), "-c".to_string(), cmd.to_string()])?;
    let envp = env_strings(&env)?;
    let (exit_r, exit_w) = make_pipe()?;
    fork_console_process(prog, argv, envp, cwd, cred, Some(exit_w), true)?;
    let status = wait_status(&exit_r)?;
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        return Ok(());
    }
    let detail = if libc::WIFSIGNALED(status) {
        format!("killed by signal {}", libc::WTERMSIG(status))
    } else {
        format!("exited with status {}", libc::WEXITSTATUS(status))
    };
    Err(io::Error::other(format!("post-restore hook {detail}")))
}

fn wait_status(exit_r: &OwnedFd) -> io::Result<i32> {
    let mut buf = [0u8; 4];
    let mut have = 0usize;
    let deadline = Instant::now() + Duration::from_secs(120);
    while have < 4 {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for hook to exit",
            ));
        }
        let mut pfd = libc::pollfd {
            fd: exit_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, 100) };
        if n > 0 {
            let r = unsafe {
                libc::read(
                    exit_r.as_raw_fd(),
                    buf[have..].as_mut_ptr() as *mut libc::c_void,
                    4 - have,
                )
            };
            if r > 0 {
                have += r as usize;
            } else if r == 0 {
                break;
            } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::last_os_error());
            }
        }
    }
    if have != 4 {
        return Err(io::Error::other("lost hook exit status"));
    }
    Ok(i32::from_le_bytes(buf))
}

/// Start argv detached: new session, stdin /dev/null, stdout+stderr to the
/// VM's console log (or /dev/null). Returns the pid immediately.
pub fn spawn_detached(argv: Vec<String>, opts: ExecOptions) -> io::Result<u32> {
    if argv.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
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
            Some(CString::new(dir).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?)
        }
        None => None,
    };
    let prog = resolve_program(&argv[0], env.get("PATH").map(String::as_str))?;
    let cargv = cstrings(&argv)?;
    let cenv = env_strings(&env)?;
    let pid = fork_console_process(prog, cargv, cenv, cwd, cred, None, false)?;
    Ok(pid as u32)
}

/// Fork a process with setsid and stdio on /dev/null + the guest console.
/// `wait = true` registers a status pipe (hook); `wait = false` detaches
/// (spawn) and leaves reaping to PID 1. Child closure only performs syscalls.
#[allow(clippy::too_many_arguments)]
fn fork_console_process(
    prog: CString,
    argv: Vec<CString>,
    envp: Vec<CString>,
    cwd: Option<CString>,
    cred: Option<(u32, u32)>,
    exit_w: Option<OwnedFd>,
    wait: bool,
) -> io::Result<libc::pid_t> {
    let devnull = open_null_read();
    let console = open_console_or_null();
    let flog = dup_owned(console.as_raw_fd())?;
    let in_fd = devnull.as_raw_fd();
    let out_fd = console.as_raw_fd();
    let err_fd = flog.as_raw_fd();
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
    let child = move || {
        let _keepalive = (&argv, &envp);
        unsafe {
            libc::setsid();
            libc::dup2(in_fd, libc::STDIN_FILENO);
            libc::dup2(out_fd, libc::STDOUT_FILENO);
            libc::dup2(err_fd, libc::STDERR_FILENO);
            if in_fd > 2 {
                libc::close(in_fd);
            }
            if out_fd > 2 && out_fd != in_fd {
                libc::close(out_fd);
            }
            if err_fd > 2 && err_fd != out_fd {
                libc::close(err_fd);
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
    };
    let pid = if wait {
        init::fork_registered_with_status(child, exit_w.expect("wait needs status pipe"))
    } else {
        init::fork_registered_without_status(child)
    }?;
    // Parent drops its copies of the stdio fds here (the child has duped them).
    drop(devnull);
    drop(console);
    drop(flog);
    Ok(pid)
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
}

fn clamp_dim(v: u16) -> u16 {
    v.clamp(1, 4096)
}

fn spawn(cmd: SpawnCmd, exit_w: OwnedFd) -> io::Result<Spawned> {
    let SpawnCmd {
        prog,
        argv,
        envp,
        cwd,
        cred,
        tty,
        rows,
        cols,
    } = cmd;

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

    let pid = init::fork_registered_with_status(child, exit_w)?;

    // Parent: keep only its own ends.
    let owned = |fd: libc::c_int| -> OwnedFd {
        // SAFETY: each raw fd is closed exactly once below and never reused.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    if tty {
        unsafe { libc::close(fds.tty_slave) };
        // A separate read fd lets one thread read while the main thread writes.
        let read_fd = unsafe { libc::fcntl(fds.tty_master, libc::F_DUPFD_CLOEXEC, 0) };
        if read_fd < 0 {
            let e = io::Error::last_os_error();
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::close(fds.tty_master);
            }
            return Err(e);
        }
        Ok(Spawned {
            pid,
            stdin: owned(fds.tty_master),
            stdout: Some(owned(read_fd)),
            stderr: None,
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
#[cfg(test)]
mod tests {
    use super::*;

    /// Descriptors the child of `spawn` sees, via `ls /proc/self/fd`, with a
    /// deliberately leaky (non-CLOEXEC) pipe open in the agent.
    fn child_fds(tty: bool) -> Vec<String> {
        let mut leak = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(leak.as_mut_ptr()) }, 0);
        let (_exit_r, exit_w) = make_pipe().unwrap();
        let cmd = SpawnCmd {
            prog: CString::new("/bin/sh").unwrap(),
            argv: cstrings(&["sh".into(), "-c".into(), "ls /proc/self/fd".into()]).unwrap(),
            envp: cstrings(&["PATH=/usr/bin:/bin".into()]).unwrap(),
            cwd: None,
            cred: None,
            tty,
            rows: 24,
            cols: 80,
        };
        let spawned = spawn(cmd, exit_w).unwrap();
        let mut out = Vec::new();
        let mut f = std::fs::File::from(spawned.stdout.unwrap());
        // A PTY master reads EIO once the child is gone; that's the end.
        let _ = std::io::Read::read_to_end(&mut f, &mut out);
        let mut status = 0;
        unsafe { libc::waitpid(spawned.pid, &mut status, 0) };
        unsafe {
            libc::close(leak[0]);
            libc::close(leak[1]);
        }
        String::from_utf8_lossy(&out)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn spawned_processes_get_only_stdio() {
        // `ls` opens one directory fd of its own (3); nothing else may show.
        for tty in [false, true] {
            let fds = child_fds(tty);
            assert!(
                fds.len() <= 4 && fds[..3] == ["0", "1", "2"],
                "tty={tty}: {fds:?}"
            );
            assert!(fds.len() == 3 || fds[3] == "3", "tty={tty}: {fds:?}");
        }
    }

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
        assert_eq!(
            env.get("USER").map(String::as_str),
            Some(user.name.as_str())
        );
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
        let dir = std::env::temp_dir().join(format!("flint-agent-defaults-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("flint-agent-cmd-{}", std::process::id()));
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
            image_default_argv_at(&dir, &none)
                .unwrap_err()
                .raw_os_error(),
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
        assert_eq!(
            (numeric.uid, numeric.gid, numeric.name.as_str()),
            (0, 0, "root")
        );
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
