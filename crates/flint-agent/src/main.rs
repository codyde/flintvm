//! flint-agent: the guest agent that runs as PID 1 (`init=/sbin/flint-agent`)
//! in every flintvm microVM and serves the host on vsock port 5252.
//!
//! Contract: docs/PROTOCOL.md §1. One operation per connection; framed JSON
//! (see `flint-proto`). PID 1 duties live in [`init`], exec in [`exec`], file
//! transfer in [`fsops`], ioctl/netlink networking in [`net`].

mod exec;
mod fsops;
mod growfs;
mod init;
mod net;
mod ready;
mod reseed;
mod secrets;
mod service;
mod tcp;

use std::io::BufReader;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use flint_proto::{
    b64_decode, codes, error_code, read_message, write_message, Event, ExecOptions, FrameError,
    NetConfig, Request, AGENT_FEATURES, AGENT_PORT, AGENT_VERSION,
};

/// Frame writer shared by the connection thread and its output pumps.
pub struct Out {
    stream: Mutex<UnixStream>,
    failed: AtomicBool,
    /// Set just before the final frame (`exec` exit): late output can never
    /// appear after it.
    sealed: AtomicBool,
}

impl Out {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream: Mutex::new(stream),
            failed: AtomicBool::new(false),
            sealed: AtomicBool::new(false),
        }
    }

    /// Write one event; returns false once the connection is unusable or the
    /// frame stream has been sealed for its final frame.
    pub fn send(&self, ev: &Event) -> bool {
        if self.failed.load(Ordering::Relaxed) || self.sealed.load(Ordering::Relaxed) {
            return false;
        }
        self.write(ev)
    }

    /// Seal the stream: only [`Out::send_final`] may write from now on.
    pub fn seal(&self) {
        self.sealed.store(true, Ordering::Relaxed);
    }

    /// Write the final frame (e.g. `exit`), ignoring the seal.
    pub fn send_final(&self, ev: &Event) -> bool {
        if self.failed.load(Ordering::Relaxed) {
            return false;
        }
        self.write(ev)
    }

    fn write(&self, ev: &Event) -> bool {
        let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if write_message(&mut *stream, ev).is_ok() {
            true
        } else {
            self.failed.store(true, Ordering::Relaxed);
            false
        }
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// A dup of the underlying stream for raw byte piping (`tcp_connect`).
    pub fn raw_clone(&self) -> std::io::Result<UnixStream> {
        let stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        stream.try_clone()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flint-agent {AGENT_VERSION}");
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "flint-agent {AGENT_VERSION}: flintvm microVM guest init and vsock agent\n\
             usage: flint-agent [--version] | flint-agent --getrandom [N]   (normally run as init=/sbin/flint-agent)"
        );
        return;
    }
    // Diagnostic helper used by the e2e suite to exercise the guest's
    // getrandom(2) syscall directly (prints N hex bytes; N defaults to 32).
    if let Some(i) = args.iter().position(|a| a == "--getrandom") {
        let n: usize = args
            .get(i + 1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(32)
            .clamp(1, 4096);
        let mut buf = vec![0u8; n];
        let mut off = 0;
        while off < n {
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_getrandom,
                    buf[off..].as_mut_ptr() as *mut libc::c_void,
                    (n - off) as libc::size_t,
                    0,
                )
            };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("getrandom: {e}");
                std::process::exit(1);
            }
            off += rc as usize;
        }
        let mut out = String::with_capacity(n * 2);
        for b in buf {
            out.push_str(&format!("{b:02x}"));
        }
        println!("{out}");
        return;
    }

    let is_init = init::is_init();

    // The reaper must exist before any exec forks.
    init::spawn_reaper();
    init::boot(is_init);
    init::install_shutdown_handler();

    let listener = match listen(AGENT_PORT) {
        Ok(fd) => fd,
        Err(e) => {
            init::console(&format!("vsock listen on {AGENT_PORT} failed: {e}"));
            if is_init {
                // Stay alive as PID 1: the host will see the console line and
                // can retry the VM.
                loop {
                    thread::sleep(Duration::from_secs(3600));
                }
            }
            std::process::exit(1);
        }
    };

    reseed::spawn_listener();
    init::announce_readiness();
    ready::announce("boot");

    loop {
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            // EMFILE/ENOMEM: back off instead of spinning or dying.
            init::console(&format!("vsock accept: {e}"));
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        if let Err(e) = thread::Builder::new()
            .name("conn".into())
            .spawn(move || serve(fd))
        {
            init::console(&format!("spawn connection thread: {e}"));
            unsafe { libc::close(fd) };
        }
    }
}

fn set_send_timeout(fd: RawFd) {
    let tv = libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
}

fn listen(port: u32) -> std::io::Result<OwnedFd> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, len) != 0
            || libc::listen(fd, 128) != 0
        {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        // SAFETY: freshly created, uniquely owned listener fd.
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn serve(fd: RawFd) {
    // SAFETY: accept4 returned a fresh descriptor owned by this thread.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    serve_stream(stream);
}

/// Serve one client connection. Split out from [`serve`] so tests can drive it
/// over a `UnixStream::pair()` without vsock.
fn serve_stream(stream: UnixStream) {
    // Bound blocking writes: a client that stops reading must not wedge a
    // pump (or PID 1) forever.
    set_send_timeout(stream.as_raw_fd());
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut rd = BufReader::new(read_half);
    let out = Arc::new(Out::new(stream));

    let req = match read_message::<_, Request>(&mut rd) {
        Ok(Some(req)) => req,
        Ok(None) => return, // client connected and left without a request
        Err(FrameError::TooLarge(n)) => {
            out.send(&Event::error(
                format!(
                    "frame of {n} bytes exceeds the {}-byte limit",
                    flint_proto::MAX_FRAME
                ),
                codes::UNSUPPORTED,
            ));
            return;
        }
        Err(FrameError::Decode(e)) => {
            out.send(&Event::error(
                format!("invalid request: {e}"),
                codes::UNSUPPORTED,
            ));
            return;
        }
        Err(FrameError::Io(e)) => {
            // Truncated header: nothing sensible to reply on.
            init::console(&format!("connection read error: {e}"));
            return;
        }
        Err(FrameError::Eof) => return,
    };

    if let Request::TcpConnect { port } = req {
        // This op takes over the connection as a raw byte pipe; framing ends
        // after the `connected` reply.
        if let Err(e) = tcp::serve(&out, &mut rd, port) {
            let code = error_code(&e);
            init::console(&format!("tcp_connect failed ({code}): {e}"));
            out.send(&Event::error(e.to_string(), code));
        }
        return;
    }

    if let Err(e) = dispatch(&out, &mut rd, req) {
        let code = error_code(&e);
        // Also leave a line on the serial console: host-side clients cannot
        // always read the error frame (e.g. they are mid-upload when we fail).
        init::console(&format!("request failed ({code}): {e}"));
        out.send(&Event::error(e.to_string(), code));
    }
}

fn dispatch(out: &Arc<Out>, rd: &mut BufReader<UnixStream>, req: Request) -> std::io::Result<()> {
    match req {
        Request::Ping => {
            let (root_bytes, root_error) = growfs::report();
            out.send(&Event::Pong {
                version: AGENT_VERSION.to_string(),
                uptime_ms: init::uptime_ms(),
                features: AGENT_FEATURES.iter().map(|s| s.to_string()).collect(),
                root_bytes,
                root_error,
            });
            Ok(())
        }
        Request::Exec {
            argv,
            env,
            cwd,
            tty,
            rows,
            cols,
            user,
        } => {
            let mut merged = crate::secrets::env();
            merged.extend(env);
            exec::run(
                out.clone(),
                rd,
                argv,
                ExecOptions {
                    env: merged,
                    cwd,
                    tty,
                    rows,
                    cols,
                    user,
                },
            )
        }
        // The image's default command (OCI entrypoint + args or cmd), then the
        // same exec streaming path.
        Request::ImageExec {
            args,
            env,
            cwd,
            tty,
            rows,
            cols,
            user,
        } => {
            let argv = exec::image_default_argv(&args)?;
            let mut merged = crate::secrets::env();
            merged.extend(env);
            exec::run(
                out.clone(),
                rd,
                argv,
                ExecOptions {
                    env: merged,
                    cwd,
                    tty,
                    rows,
                    cols,
                    user,
                },
            )
        }
        Request::ServiceStart {
            argv,
            env,
            cwd,
            user,
            restart,
            stop_signal,
        } => {
            let status = service::start(service::ServiceConfig {
                argv,
                env,
                cwd,
                user,
                restart,
                stop_signal,
            })?;
            out.send(&Event::ServiceStarted { pid: status.pid });
            Ok(())
        }
        Request::ServiceStatus => {
            let s = service::status();
            out.send(&Event::ServiceStatus {
                state: s.state.to_string(),
                pid: s.pid,
                exit_code: s.exit_code,
                signal: s.signal,
                restarts: s.restarts,
                error: s.error,
            });
            Ok(())
        }
        Request::ReadFile { path } => fsops::read_file(out, &path),
        Request::WriteFile { path, mode, mkdirs } => {
            fsops::write_file(out, rd, &path, mode, mkdirs.unwrap_or(false))
        }
        Request::Sync {
            unix_time_ns,
            entropy,
            hostname,
            secrets,
            on_fork,
            env,
            fork_index,
            parent,
            fork_name,
        } => {
            // A combined restore op: hostname, env overrides, secrets, clock,
            // entropy reseed and the optional post-restore hook in one
            // connection. The reply is only sent after every step succeeds.
            if let Some(h) = hostname.as_deref() {
                do_configure(Some(h), None)?;
            }
            if let Some(map) = env {
                exec::write_run_env(&map)?;
            }
            if let Some(map) = secrets {
                crate::secrets::apply(map)?;
            }
            do_sync(unix_time_ns, &entropy)?;
            if let Some(cmd) = on_fork.as_deref() {
                let hook_env = fork_hook_env(
                    fork_name.or(hostname).unwrap_or_default(),
                    fork_index.map(|i| i.to_string()).unwrap_or_default(),
                    parent.unwrap_or_default(),
                );
                exec::run_post_fork_hook(cmd, &hook_env)?;
            }
            // `sync` is the host's restore/fork signal: tell it the guest is
            // ready again only after reseed/hook completed.
            ready::announce("sync");
            out.send(&Event::Synced);
            Ok(())
        }
        Request::Secrets { secrets } => {
            crate::secrets::apply(secrets)?;
            out.send(&Event::SecretsApplied);
            Ok(())
        }
        Request::SecretsStatus => {
            let (count, files) = crate::secrets::status()?;
            out.send(&Event::SecretsStatus { count, files });
            Ok(())
        }
        Request::Spawn {
            argv,
            env,
            cwd,
            user,
        } => {
            let mut merged = crate::secrets::env();
            merged.extend(env);
            let pid = exec::spawn_detached(
                argv,
                ExecOptions {
                    env: merged,
                    cwd,
                    tty: false,
                    rows: None,
                    cols: None,
                    user,
                },
            )?;
            out.send(&Event::Spawned { pid });
            Ok(())
        }
        Request::Configure { hostname, net } => {
            do_configure(hostname.as_deref(), net.as_ref())?;
            out.send(&Event::Configured);
            Ok(())
        }
        Request::Shutdown { reboot } => {
            out.send(&Event::Ok);
            // Give the reply a moment to reach the host before the VM stops.
            thread::sleep(Duration::from_millis(50));
            init::poweroff(reboot.unwrap_or(false));
        }
        // In-operation frames are only valid after `exec`/`write_file`.
        // Handled directly in `serve_stream` (it takes over the connection).
        Request::TcpConnect { .. } => Err(std::io::Error::other(
            "tcp_connect must be dispatched by the connection handler",
        )),
        // In-operation frames are only valid after `exec`/`write_file`.
        Request::Stdin { .. }
        | Request::StdinClose
        | Request::Resize { .. }
        | Request::Signal { .. }
        | Request::Chunk { .. }
        | Request::Eof => Err(std::io::Error::other(
            "operation frame received before an exec/write_file request",
        )),
    }
}

// ---------------------------------------------------------------------------
// sync: clock + entropy (used after snapshot restore and fork)
// ---------------------------------------------------------------------------

/// Environment for the `on_fork` hook. `FLINTVM_*` are the documented names;
/// the `FLINT_*` spellings are kept until hooks written for them are updated.
fn fork_hook_env(
    vm_name: String,
    fork_index: String,
    parent: String,
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for prefix in ["FLINTVM", "FLINT"] {
        env.insert(format!("{prefix}_VM_NAME"), vm_name.clone());
        env.insert(format!("{prefix}_FORK_INDEX"), fork_index.clone());
        env.insert(format!("{prefix}_PARENT"), parent.clone());
    }
    env
}

fn do_sync(unix_time_ns: i64, entropy_b64: &str) -> std::io::Result<()> {
    let entropy =
        b64_decode(entropy_b64).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    if entropy.len() < 32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sync needs at least 32 bytes of entropy",
        ));
    }
    let ts = libc::timespec {
        tv_sec: unix_time_ns.div_euclid(1_000_000_000),
        tv_nsec: unix_time_ns.rem_euclid(1_000_000_000) as libc::c_long,
    };
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    reseed::add_entropy(&entropy)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// configure
// ---------------------------------------------------------------------------

fn do_configure(hostname: Option<&str>, net: Option<&NetConfig>) -> std::io::Result<()> {
    if let Some(h) = hostname {
        init::set_hostname(h)?;
    }
    if let Some(net) = net {
        let dns = net.dns.clone();
        net::configure_from_cidr("eth0", &net.ip, net.gateway.as_deref(), &dns)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_entropy_shorter_than_32_bytes() {
        let e = do_sync(0, &flint_proto::b64_encode(&[0u8; 16])).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rejects_garbage_entropy() {
        assert!(do_sync(0, "%%%").is_err());
    }

    #[test]
    fn rndaddentropy_matches_linux_encoding() {
        // `_IOW('R', 3, int[2])` and `_IO('R', 7)` from linux/random.h.
        assert_eq!(crate::reseed::RNDADDENTROPY, 0x4008_5203);
        assert_eq!(crate::reseed::RNDRESEEDCRNG, 0x0000_5207);
    }
}

/// End-to-end protocol tests over a socketpair: the real agent serve loop and
/// the real host client, no vsock. These exercise fork/exec, PTY allocation,
/// stream separation, file transfer and sync on the build host.
#[cfg(test)]
mod loopback_tests {
    use super::*;
    use flint_agent_client::AgentClient;
    use flint_proto::ExecOptions;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    fn connect() -> AgentClient {
        init::spawn_reaper();
        let (client, server) = UnixStream::pair().expect("socketpair");
        thread::spawn(move || serve_stream(server));
        AgentClient::from_stream(client).expect("client")
    }

    fn tmp_path(name: &str) -> String {
        format!("/tmp/flint-agent-test-{}-{name}", std::process::id())
    }

    #[test]
    fn ping_reports_version() {
        let mut c = connect();
        let pong = c.ping().unwrap();
        assert_eq!(pong.version, AGENT_VERSION);
        assert!(pong.uptime_ms > 0);
    }

    #[test]
    fn exec_separates_streams_and_returns_exit_code() {
        let mut c = connect();
        let out = c
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "echo out; echo err >&2; exit 3".into(),
                ],
                ExecOptions::default(),
            )
            .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");
    }

    #[test]
    fn exec_reports_signal_death() {
        let mut c = connect();
        let out = c
            .run(
                vec!["sh".into(), "-c".into(), "kill -TERM $$".into()],
                ExecOptions::default(),
            )
            .unwrap();
        assert_eq!(out.code, None);
        assert_eq!(out.signal, Some(libc::SIGTERM));
    }

    #[test]
    fn exec_feeds_stdin() {
        let mut c = connect();
        let out = c
            .run_with_input(vec!["cat".into()], ExecOptions::default(), b"hello stdin\n")
            .unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"hello stdin\n");
    }

    #[test]
    fn exec_env_cwd_and_user() {
        let mut c = connect();
        let mut opts = ExecOptions::default();
        opts.env.insert("FLINT_TEST".into(), "yes".into());
        opts.cwd = Some("/".into());
        let out = c
            .run(
                vec!["sh".into(), "-c".into(), "echo $FLINT_TEST; pwd".into()],
                opts,
            )
            .unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"yes\n/\n");

        // Resolving a bogus user fails before the child starts.
        let opts = ExecOptions {
            user: Some("definitely-no-such-user".into()),
            ..Default::default()
        };
        assert!(c.run(vec!["true".into()], opts).is_err());
    }

    #[test]
    fn exec_missing_binary_is_an_error() {
        let mut c = connect();
        assert!(c
            .run(
                vec!["definitely-not-a-binary-xyz".into()],
                ExecOptions::default()
            )
            .is_err());
    }

    #[test]
    fn pty_exec_has_a_terminal_and_no_stderr() {
        let mut c = connect();
        let opts = ExecOptions {
            tty: true,
            rows: Some(30),
            cols: Some(100),
            ..Default::default()
        };
        // `tty` prints the terminal path; on a PTY that is /dev/pts/N.
        let out = c.run(vec!["tty".into()], opts).unwrap();
        assert_eq!(out.code, Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("/dev/pts/"), "tty output: {text:?}");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn pty_reports_its_size() {
        let mut c = connect();
        let opts = ExecOptions {
            tty: true,
            rows: Some(31),
            cols: Some(101),
            ..Default::default()
        };
        let out = c
            .run(vec!["sh".into(), "-c".into(), "stty size".into()], opts)
            .unwrap();
        assert_eq!(out.code, Some(0));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("31 101"),
            "stty output: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn write_read_roundtrip_with_exact_mode() {
        let path = tmp_path("roundtrip");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut c = connect();
        let n = c.write_file(&path, Some(0o600), false, &data).unwrap();
        assert_eq!(n, data.len() as u64);

        let mut c = connect();
        let (mode, got) = c.read_file(&path).unwrap();
        assert_eq!(mode, 0o600);
        assert_eq!(got, data);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_file_creates_parent_directories() {
        let dir = tmp_path("mkdirs");
        let path = format!("{dir}/a/b/c.txt");
        let mut c = connect();
        let n = c.write_file(&path, None, true, b"nested").unwrap();
        assert_eq!(n, 6);
        assert_eq!(std::fs::read(&path).unwrap(), b"nested");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_missing_file_is_an_error() {
        let mut c = connect();
        let err = match c.read_file("/definitely/missing/file") {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("ENOENT"), "{err}");
    }

    #[test]
    fn sync_sets_clock_and_mixes_entropy() {
        let mut c = connect();
        match c.sync() {
            Ok(()) => {
                // Sanity: the clock should be near "now".
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let mut ts = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
                assert!((ts.tv_sec as u64).abs_diff(now) < 120);
            }
            // Unprivileged test hosts cannot set the clock; that must still be
            // a clean protocol error rather than a hang.
            Err(e) => assert!(
                e.to_string().contains("EACCES") || e.to_string().contains("EIO"),
                "unexpected sync error: {e}"
            ),
        }
    }

    #[test]
    fn exec_streams_stdin_before_eof() {
        let mut c = connect();
        c.set_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut session = c
            .start_exec(vec!["cat".into()], ExecOptions::default())
            .unwrap();
        session.write_stdin(b"first\n").unwrap();
        let ev = session.next_event().unwrap().expect("stdout event");
        match ev {
            Event::Stdout { data } => {
                assert_eq!(flint_proto::b64_decode(&data).unwrap(), b"first\n")
            }
            other => panic!("expected stdout before stdin close, got {other:?}"),
        }
        // EOF semantics still end cat and produce the exit frame.
        session.write_stdin(b"second\n").unwrap();
        session.close_stdin().unwrap();
        let rest = session.collect().unwrap();
        assert_eq!(rest.code, Some(0));
        assert_eq!(rest.stdout, b"first\nsecond\n");
    }

    #[test]
    fn exec_drains_buffered_output_and_ignores_inherited_stdio() {
        let mut c = connect();
        let t = Instant::now();
        let out = c
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "printf buffered; (sleep 5) &".into(),
                ],
                ExecOptions::default(),
            )
            .unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"buffered");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "exec waited for inherited stdout: {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn tcp_connect_sequential_and_concurrent_echo_are_byte_exact() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut conn) = incoming else { break };
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    loop {
                        match conn.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if conn.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        // 50 sequential sessions.
        for i in 0..50u32 {
            let mut c = connect();
            c.connect_tcp(port).unwrap();
            let pipe = c.into_pipe();
            assert!(pipe.pending.is_empty());
            let mut s = pipe.stream;
            let msg = format!("sequential-{i}-payload\n");
            s.write_all(msg.as_bytes()).unwrap();
            let mut got = vec![0u8; msg.len()];
            s.read_exact(&mut got).unwrap();
            assert_eq!(got, msg.as_bytes());
        }
        // 10 concurrent sessions, each with a distinct payload.
        let mut clients = Vec::new();
        for i in 0..10u32 {
            clients.push(thread::spawn(move || {
                let mut c = connect();
                c.connect_tcp(port).unwrap();
                let pipe = c.into_pipe();
                let mut s = pipe.stream;
                let msg = format!("concurrent-{i}-{}", "x".repeat(1024));
                s.write_all(msg.as_bytes()).unwrap();
                let mut got = vec![0u8; msg.len()];
                s.read_exact(&mut got).unwrap();
                assert_eq!(got, msg.as_bytes());
            }));
        }
        for cl in clients {
            cl.join().unwrap();
        }
        drop(server);
    }

    #[test]
    fn post_fork_hook_receives_env_and_fails_closed_on_nonzero() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-hook-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let mut env = fork_hook_env("clone-3".into(), "3".into(), "base/snap".into());
        env.insert("HOOK_EXTRA".to_string(), "yes".to_string());
        let cmd = format!(
            "printf '%s|%s|%s|%s|%s' \"$FLINTVM_VM_NAME\" \"$FLINTVM_FORK_INDEX\" \"$FLINTVM_PARENT\" \"$FLINT_FORK_INDEX\" \"$HOOK_EXTRA\" > {}",
            marker.display()
        );
        exec::run_post_fork_hook(&cmd, &env).unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "clone-3|3|base/snap|3|yes"
        );
        assert!(exec::run_post_fork_hook("exit 7", &env).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_does_not_block_on_unread_stdin() {
        let mut c = connect();
        let mut session = c
            .start_exec(
                vec!["sh".into(), "-c".into(), "sleep 0.2; echo done".into()],
                ExecOptions::default(),
            )
            .unwrap();
        // Nobody reads this: the child must still exit and the op must finish.
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..16 {
            session.write_stdin(&chunk).unwrap();
        }
        session.close_stdin().unwrap();
        let t = Instant::now();
        let out = session.collect().unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"done\n");
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn exec_returns_without_waiting_for_a_grandchild_holding_stdout() {
        let mut c = connect();
        let t = Instant::now();
        let out = c
            .run(
                vec!["sh".into(), "-c".into(), "sleep 2 & echo hi".into()],
                ExecOptions::default(),
            )
            .unwrap();
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout, b"hi\n");
        // The background sleep still holds the pipe write end for 2 s.
        assert!(
            t.elapsed() < Duration::from_millis(1500),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn tcp_connect_pipes_bytes_to_a_guest_listener() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = conn.read(&mut buf).unwrap();
            conn.write_all(&buf[..n]).unwrap();
        });

        let mut c = connect();
        c.connect_tcp(port).unwrap();
        let pipe = c.into_pipe();
        assert!(pipe.pending.is_empty());
        let mut stream = pipe.stream;
        stream.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[test]
    fn tcp_connect_to_a_closed_port_is_an_error() {
        let mut c = connect();
        // Port 1 on loopback is essentially never listening in the test env.
        assert!(c.connect_tcp(1).is_err());
    }

    #[test]
    fn configure_with_nothing_is_a_noop_and_bad_cidr_is_an_error() {
        let mut c = connect();
        c.configure(None, None).unwrap();

        // Parsing fails before any interface is touched, so this is safe on a
        // test host (and must return an error frame, not hang).
        let mut c = connect();
        let net = flint_proto::NetConfig {
            ip: "not-a-cidr".into(),
            gateway: None,
            dns: vec![],
        };
        assert!(c.configure(None, Some(net)).is_err());
    }
}
