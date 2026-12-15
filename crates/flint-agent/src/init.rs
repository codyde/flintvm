//! PID 1 duties: mounts, hostname, early network, zombie reaping, console
//! logging and poweroff. Everything here is best-effort: a missing mount or a
//! failed interface must never stop the agent from answering on vsock.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use flint_proto::AGENT_VERSION;

/// One virtio-fs mount requested by `flint.mounts=TAG:/guest/path[:ro]`.
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct MountSpec {
    pub tag: String,
    pub target: String,
    pub read_only: bool,
}

/// Parsed `flint.*` kernel cmdline arguments (PROTOCOL.md §1).
#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct BootConfig {
    pub hostname: Option<String>,
    pub ip: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub mounts: Vec<MountSpec>,
}

fn parse_mounts(value: &str, out: &mut Vec<MountSpec>) {
    for spec in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((tag, rest)) = spec.split_once(':') else {
            continue;
        };
        let (target, read_only) = match rest.strip_suffix(":ro") {
            Some(t) => (t, true),
            None => (rest, false),
        };
        if tag.is_empty() || !target.starts_with('/') {
            continue;
        }
        out.push(MountSpec {
            tag: tag.to_string(),
            target: target.to_string(),
            read_only,
        });
    }
}

/// Parse `flint.hostname=`, `flint.ip=`, `flint.gw=` and `flint.dns=` tokens.
/// Unknown tokens and duplicates for a key (last wins) are tolerated.
pub fn parse_cmdline(cmdline: &str) -> BootConfig {
    let mut cfg = BootConfig::default();
    for tok in cmdline.split_whitespace() {
        let Some((key, value)) = tok.split_once('=') else {
            continue;
        };
        match key {
            "flint.hostname" => cfg.hostname = Some(value.to_string()),
            "flint.ip" => cfg.ip = Some(value.to_string()),
            "flint.gw" => cfg.gateway = Some(value.to_string()),
            "flint.dns" => {
                cfg.dns = value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "flint.mounts" => parse_mounts(value, &mut cfg.mounts),
            _ => {}
        }
    }
    cfg
}

/// True when the agent is the guest's init (PID 1).
pub fn is_init() -> bool {
    (unsafe { libc::getpid() }) == 1
}

/// Monotonic milliseconds since boot (the clock `ping` reports).
pub fn uptime_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

/// Append an already-formatted line to the guest console (or /dev/kmsg if
/// there is no console).
fn console_raw(line: &str) {
    for path in ["/dev/console", "/dev/kmsg"] {
        let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path) else {
            continue;
        };
        if f.write_all(line.as_bytes()).is_ok() {
            let _ = f.flush();
            return;
        }
    }
}

/// Append a line to the guest console, prefixed for humans reading the log.
pub fn console(msg: &str) {
    console_raw(&format!("flint-agent: {msg}\n"));
}

/// The readiness line from PROTOCOL.md §1, verbatim (no prefix).
fn announce_ready() {
    console_raw(&format!(
        "FLINT_AGENT_READY v={AGENT_VERSION} uptime_ms={}\n",
        uptime_ms()
    ));
}

fn mount(
    source: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> std::io::Result<()> {
    let _ = std::fs::create_dir_all(target);
    let c = |s: &str| CString::new(s).unwrap_or_default();
    let data = data.map(c);
    let rc = unsafe {
        libc::mount(
            c(source).as_ptr(),
            c(target).as_ptr(),
            c(fstype).as_ptr(),
            flags,
            data.as_ref()
                .map(|d| d.as_ptr() as *const libc::c_void)
                .unwrap_or(std::ptr::null()),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let e = std::io::Error::last_os_error();
        // A second boot path (or a kernel that pre-mounted /) is not fatal.
        if e.raw_os_error() == Some(libc::EBUSY) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

fn symlink_if_missing(target: &str, link: &str) {
    if std::fs::symlink_metadata(link).is_err() {
        let _ = std::os::unix::fs::symlink(target, link);
    }
}

/// Mount the standard virtual filesystems. Called once, before the vsock
/// listener opens, so /dev/console and /dev/ptmx exist for everything after.
pub fn mount_basics() {
    let _ = mount("devtmpfs", "/dev", "devtmpfs", 0, None);
    let _ = mount("proc", "/proc", "proc", 0, None);
    let _ = mount("sysfs", "/sys", "sysfs", 0, None);
    match mount(
        "devpts",
        "/dev/pts",
        "devpts",
        0,
        Some("mode=0620,gid=5,ptmxmode=0666"),
    ) {
        Ok(()) => {}
        Err(e) => console(&format!("mount /dev/pts: {e}")),
    }
    let _ = mount("tmpfs", "/run", "tmpfs", 0, Some("mode=0755"));
    let _ = mount("tmpfs", "/tmp", "tmpfs", 0, Some("mode=1777"));
    let _ = mount("tmpfs", "/dev/shm", "tmpfs", 0, Some("mode=1777"));
    // POSIX message queues: optional (some kernels are built without it).
    let _ = mount("mqueue", "/dev/mqueue", "mqueue", 0, None);
    // cgroup v2 is what dockerd and containerd look for. A kernel without it
    // must not stop init; the mount simply logs and is skipped.
    match mount("none", "/sys/fs/cgroup", "cgroup2", 0, None) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {}
        Err(e) => console(&format!("mount /sys/fs/cgroup (cgroup2): {e}")),
    }

    // devtmpfs usually provides /dev/ptmx, but busybox/minimal images may not.
    symlink_if_missing("pts/ptmx", "/dev/ptmx");
    symlink_if_missing("/proc/self/fd", "/dev/fd");
    symlink_if_missing("/proc/self/fd/0", "/dev/stdin");
    symlink_if_missing("/proc/self/fd/1", "/dev/stdout");
    symlink_if_missing("/proc/self/fd/2", "/dev/stderr");
}

pub fn set_hostname(name: &str) -> std::io::Result<()> {
    let c = CString::new(name).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let rc = unsafe { libc::sethostname(c.as_ptr(), name.len()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Keep /etc/hostname in sync for tools that read it.
    let _ = std::fs::write("/etc/hostname", format!("{name}\n"));
    Ok(())
}

/// Mount each virtio-fs share named by `flint.mounts=`. The virtio-fs driver is
/// built into the kernel, but the device may probe after PID 1 starts, so retry
/// briefly on ENODEV/ENOENT/EINVAL.
pub fn apply_mounts(mounts: &[MountSpec]) {
    for m in mounts {
        if let Err(e) = std::fs::create_dir_all(&m.target) {
            console(&format!("mount {} on {}: mkdir: {e}", m.tag, m.target));
            continue;
        }
        let flags = if m.read_only {
            libc::MS_RDONLY as libc::c_ulong
        } else {
            0
        };
        let mut attempt = 0;
        loop {
            match mount(&m.tag, &m.target, "virtiofs", flags, None) {
                Ok(()) => {
                    console(&format!(
                        "mounted virtiofs {} on {}{}",
                        m.tag,
                        m.target,
                        if m.read_only { " (ro)" } else { "" }
                    ));
                    break;
                }
                Err(e)
                    if attempt < 40
                        && matches!(
                            e.raw_os_error(),
                            Some(libc::ENODEV) | Some(libc::ENOENT) | Some(libc::EINVAL)
                        ) =>
                {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    console(&format!("mount virtiofs {} on {}: {e}", m.tag, m.target));
                    break;
                }
            }
        }
    }
}

/// PID 1 boot sequence. Safe to call when not PID 1 (skips mounts/reboot).
pub fn boot(is_init: bool) {
    unsafe { libc::umask(0o022) };

    if is_init {
        mount_basics();
        // Before anything writes much: fill the disk the host gave us.
        crate::growfs::grow_root();
    }

    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let cfg = parse_cmdline(&cmdline);
    apply_mounts(&cfg.mounts);
    if let Some(h) = &cfg.hostname {
        if let Err(e) = set_hostname(h) {
            console(&format!("set hostname {h}: {e}"));
        }
    }

    // lo is always configured; eth0 only when the host supplied flint.ip.
    if let Err(e) = crate::net::iface_up("lo") {
        console(&format!("bring up lo: {e}"));
    }
    if let Some(cidr) = &cfg.ip {
        // The virtio-net device may probe after PID 1 starts (the cmdline says
        // a NIC is expected), so retry ENODEV briefly instead of leaving the
        // guest without a network because of an init-order race.
        let mut attempt = 0;
        loop {
            match crate::net::configure_from_cidr("eth0", cidr, cfg.gateway.as_deref(), &cfg.dns) {
                Ok(()) => {
                    console(&format!("eth0 up ({cidr})"));
                    break;
                }
                Err(e)
                    if attempt < 30
                        && matches!(
                            e.raw_os_error(),
                            Some(libc::ENODEV) | Some(libc::EADDRNOTAVAIL)
                        ) =>
                {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => {
                    console(&format!("configure eth0 ({cidr}): {e}"));
                    break;
                }
            }
        }
    }
}

pub fn announce_readiness() {
    announce_ready();
}

// ---------------------------------------------------------------------------
// Zombie reaping and child exit delivery
// ---------------------------------------------------------------------------

type ExitSender = mpsc::Sender<i32>;

/// Registry entry for one forked child. `tx` is the mpsc form used by
/// `fork_registered`; `status_w` is a pipe the reaper writes the raw wait status
/// to (an exec loop can then poll it instead of dedicating a thread).
struct ChildEntry {
    tx: Option<ExitSender>,
    status_w: Option<std::os::fd::OwnedFd>,
}

/// Wake pipe for the reaper. `waitpid(-1)` returns ECHILD when the agent has no
/// children, so an idle reaper must block on something; sleeping (the old 25 ms
/// poll) delayed exit delivery — and therefore every `exec` — by up to a tick.
/// `fork_registered` writes one byte after registering the child.
fn reaper_wake_pipe() -> &'static (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    static PIPE: std::sync::OnceLock<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> =
        std::sync::OnceLock::new();
    PIPE.get_or_init(|| {
        let mut fds = [0i32; 2];
        // Close-on-exec like every agent fd: user processes get only 0/1/2.
        // Keep both blocking; the write side tolerates a full pipe.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(
            rc,
            0,
            "reaper wake pipe: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: pipe() returned two fresh, uniquely owned descriptors.
        unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        }
    })
}

fn wake_reaper() {
    let (_, w) = reaper_wake_pipe();
    let byte = 1u8;
    // Non-blocking best effort: a full pipe already guarantees a pending wake.
    let flags = unsafe { libc::fcntl(w.as_raw_fd(), libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(w.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    unsafe { libc::write(w.as_raw_fd(), &byte as *const u8 as *const libc::c_void, 1) };
}

fn children() -> &'static Mutex<HashMap<libc::pid_t, ChildEntry>> {
    static CHILDREN: OnceLock<Mutex<HashMap<libc::pid_t, ChildEntry>>> = OnceLock::new();
    CHILDREN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Fork a child that runs `child` and (if it returns) exits 127.
///
/// The parent registers the pid *before* releasing the registry lock, so the
/// reaper can never consume an exit status before the caller can wait for it.
/// The child closure must not allocate or lock: it runs between fork and exec.
#[allow(dead_code)] // used by tests; exec uses the status-pipe variant
pub fn fork_registered<F>(child: F) -> std::io::Result<(libc::pid_t, mpsc::Receiver<i32>)>
where
    F: FnOnce(),
{
    let (pid, rx) = fork_common(child, None)?;
    Ok((pid, rx))
}

/// Fork a child whose exit status nobody waits for (detached `spawn`); the
/// PID 1 reaper still reaps it, and the dropped receiver makes delivery a
/// no-op without sending a signal.
pub fn fork_registered_without_status<F>(child: F) -> std::io::Result<libc::pid_t>
where
    F: FnOnce(),
{
    let (pid, rx) = fork_common(child, None)?;
    drop(rx);
    Ok(pid)
}

/// Fork a child whose raw wait status is written to `status_w` by the reaper.
/// The caller polls the pipe; no executor thread is needed.
pub fn fork_registered_with_status<F>(
    child: F,
    status_w: std::os::fd::OwnedFd,
) -> std::io::Result<libc::pid_t>
where
    F: FnOnce(),
{
    let (pid, rx) = fork_common(child, Some(status_w))?;
    drop(rx);
    Ok(pid)
}

fn fork_common<F>(
    child: F,
    status_w: Option<std::os::fd::OwnedFd>,
) -> std::io::Result<(libc::pid_t, mpsc::Receiver<i32>)>
where
    F: FnOnce(),
{
    let mut map = children().lock().unwrap_or_else(|e| e.into_inner());
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // Backstop for fds another thread opened without O_CLOEXEC (or
        // between a dup and its F_SETFD): nothing above stdio survives exec.
        // The child still dup2s what it needs onto 0/1/2 (dup2 clears it).
        cloexec_from(3);
        child();
        unsafe { libc::_exit(127) };
    }
    if pid < 0 {
        let e = std::io::Error::last_os_error();
        drop(map);
        return Err(e);
    }
    let (tx, rx) = mpsc::channel();
    let tx = if status_w.is_some() { None } else { Some(tx) };
    map.insert(pid, ChildEntry { tx, status_w });
    drop(map);
    wake_reaper();
    Ok((pid, rx))
}

/// Mark every descriptor >= `low` close-on-exec. Async-signal-safe (runs
/// between fork and exec): `close_range(CLOSE_RANGE_CLOEXEC)` on Linux 5.11+,
/// else `getdents64` over /proc/self/fd into a stack buffer.
pub fn cloexec_from(low: libc::c_int) {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            low as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if rc == 0 {
        return;
    }
    cloexec_from_proc(low);
}

fn cloexec_from_proc(low: libc::c_int) {
    let dir = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if dir < 0 {
        // No /proc: walk the descriptor table up to the limit.
        let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, 65_536) as libc::c_int;
        for fd in low..max {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        return;
    }
    let mut buf = [0u8; 2048];
    loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len()) };
        if n <= 0 {
            break;
        }
        let mut off = 0usize;
        while off + 19 < n as usize {
            // linux_dirent64: ino u64, off i64, reclen u16, type u8, name.
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen == 0 {
                break;
            }
            match parse_fd(&buf[off + 19..off + reclen]) {
                Some(fd) if fd >= low && fd != dir => unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                },
                _ => {}
            }
            off += reclen;
        }
    }
    unsafe { libc::close(dir) };
}

/// A NUL-terminated decimal directory entry name as an fd.
fn parse_fd(name: &[u8]) -> Option<libc::c_int> {
    let mut fd: libc::c_int = 0;
    let mut any = false;
    for &b in name {
        match b {
            0 => break,
            b'0'..=b'9' => {
                fd = fd.checked_mul(10)?.checked_add((b - b'0') as libc::c_int)?;
                any = true;
            }
            _ => return None,
        }
    }
    any.then_some(fd)
}

/// Reap every child. Exit waiters registered through `fork_registered` get one
/// status each; orphans (grandchildren reparented to PID 1) are reaped here and
/// dropped. Runs on its own thread forever.
pub fn spawn_reaper() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        thread::Builder::new()
            .name("reaper".into())
            .spawn(|| {
                let (wake_r, _) = reaper_wake_pipe();
                loop {
                    let mut status: libc::c_int = 0;
                    let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
                    if pid > 0 {
                        let entry = children()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&pid);
                        if let Some(entry) = entry {
                            if let Some(w) = entry.status_w {
                                let bytes = status.to_le_bytes();
                                let _ = unsafe {
                                    libc::write(
                                        w.as_raw_fd(),
                                        bytes.as_ptr() as *const libc::c_void,
                                        bytes.len(),
                                    )
                                };
                            }
                            if let Some(tx) = entry.tx {
                                let _ = tx.send(status);
                            }
                        }
                        continue;
                    }
                    let e = std::io::Error::last_os_error();
                    match e.raw_os_error() {
                        Some(libc::EINTR) => continue,
                        // No children: block until fork_registered wakes us.
                        // (waitpid has no "wait for the next child" mode.)
                        Some(libc::ECHILD) => {
                            let mut buf = [0u8; 64];
                            let _ = unsafe {
                                libc::read(
                                    wake_r.as_raw_fd(),
                                    buf.as_mut_ptr() as *mut libc::c_void,
                                    buf.len(),
                                )
                            };
                        }
                        _ => thread::sleep(Duration::from_millis(25)),
                    }
                }
            })
            .expect("spawn reaper");
    });
}

// ---------------------------------------------------------------------------
// Shutdown
// ---------------------------------------------------------------------------

static SHUTDOWN_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_shutdown_signal(_sig: libc::c_int) {
    let fd = SHUTDOWN_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
    }
}

/// Install SIGTERM/SIGINT handlers and a thread that powers off when signalled.
pub fn install_shutdown_handler() {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        console(&format!(
            "shutdown pipe: {}",
            std::io::Error::last_os_error()
        ));
        return;
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // SAFETY: the handler only writes one byte to a pipe created above.
    SHUTDOWN_FD.store(write_fd, Ordering::Relaxed);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_shutdown_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_shutdown_signal as *const () as libc::sighandler_t,
        );
    }
    let _ = thread::Builder::new()
        .name("shutdown".into())
        .spawn(move || {
            let mut byte = 0u8;
            loop {
                let n =
                    unsafe { libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    break;
                }
                if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                return;
            }
            poweroff(false);
        });
}

/// `sync` then power off (or reboot). Never returns (unless reboot is denied,
/// e.g. when the agent is not PID 1, in which case the process exits).
pub fn poweroff(reboot: bool) -> ! {
    console(if reboot {
        "reboot requested"
    } else {
        "poweroff requested"
    });
    // Give the supervised main service its StopSignal before powering off.
    crate::service::stop_for_shutdown(Duration::from_secs(2));
    unsafe { libc::sync() };
    let cmd = if reboot {
        libc::LINUX_REBOOT_CMD_RESTART
    } else {
        libc::LINUX_REBOOT_CMD_POWER_OFF
    };
    unsafe { libc::reboot(cmd) };
    let e = std::io::Error::last_os_error();
    console(&format!("reboot syscall failed: {e}"));
    std::process::exit(if reboot { 1 } else { 0 });
}

// ---------------------------------------------------------------------------
// Small fd helpers shared with exec
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn is_cloexec(fd: libc::c_int) -> bool {
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    #[test]
    fn leaked_descriptors_are_marked_close_on_exec() {
        for proc_walk in [false, true] {
            let mut p = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
            assert!(!is_cloexec(p[0]) && !is_cloexec(p[1]));
            if proc_walk {
                super::cloexec_from_proc(p[0].min(p[1]));
            } else {
                super::cloexec_from(p[0].min(p[1]));
            }
            assert!(
                is_cloexec(p[0]) && is_cloexec(p[1]),
                "proc_walk={proc_walk}"
            );
            assert!(!is_cloexec(0) && !is_cloexec(2), "stdio is left alone");
            unsafe {
                libc::close(p[0]);
                libc::close(p[1]);
            }
        }
        assert_eq!(super::parse_fd(b"17\0junk"), Some(17));
        assert_eq!(super::parse_fd(b".\0"), None);
        assert_eq!(super::parse_fd(b"\0"), None);
        assert_eq!(super::parse_fd(b"99999999999\0"), None);
    }

    #[test]
    fn parses_flint_cmdline_args() {
        let cfg = parse_cmdline(
            "console=ttyS0 root=/dev/vda flint.hostname=demo flint.ip=10.0.0.2/24 \
             flint.gw=10.0.0.1 flint.dns=1.1.1.1,8.8.8.8 flint.other=x",
        );
        assert_eq!(cfg.hostname.as_deref(), Some("demo"));
        assert_eq!(cfg.ip.as_deref(), Some("10.0.0.2/24"));
        assert_eq!(cfg.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(cfg.dns, ["1.1.1.1", "8.8.8.8"]);
    }

    #[test]
    fn cmdline_without_flint_args_is_empty() {
        assert_eq!(
            parse_cmdline("console=ttyS0 root=/dev/vda rw"),
            BootConfig::default()
        );
        assert_eq!(parse_cmdline(""), BootConfig::default());
    }

    #[test]
    fn reaper_delivers_exit_status_after_an_idle_period() {
        // Regression: the reaper used to poll with a 25 ms sleep when it had no
        // children, delaying every exec's exit frame by up to a tick.
        spawn_reaper();
        thread::sleep(Duration::from_millis(50)); // let it block on the wake pipe
        let start = std::time::Instant::now();
        let (pid, rx) = fork_registered(|| unsafe { libc::_exit(7) }).unwrap();
        assert!(pid > 0);
        let status = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reaper must deliver the exit status");
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 7);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "exit delivery took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn parses_mounts() {
        let cfg = parse_cmdline("console=ttyS0 flint.mounts=work:/work,src:/src:ro,ro2:/ro:ro");
        assert_eq!(
            cfg.mounts,
            vec![
                MountSpec {
                    tag: "work".into(),
                    target: "/work".into(),
                    read_only: false
                },
                MountSpec {
                    tag: "src".into(),
                    target: "/src".into(),
                    read_only: true
                },
                MountSpec {
                    tag: "ro2".into(),
                    target: "/ro".into(),
                    read_only: true
                },
            ]
        );
    }

    #[test]
    fn dns_list_tolerates_empty_entries() {
        let cfg = parse_cmdline("flint.dns=,9.9.9.9,");
        assert_eq!(cfg.dns, ["9.9.9.9"]);
    }
}
