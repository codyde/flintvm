//! Spike guest PID 1: mount the basics, announce readiness on the console, and
//! answer one-line requests on vsock port 1024.
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

const PORT: u32 = 1024;

fn uptime_ms() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

fn mount(src: &str, dst: &str, fstype: &str) {
    let _ = std::fs::create_dir_all(dst);
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let rc = unsafe {
        libc::mount(c(src).as_ptr(), c(dst).as_ptr(), c(fstype).as_ptr(), 0, std::ptr::null())
    };
    if rc != 0 {
        println!("flint-init: mount {dst} failed: {}", std::io::Error::last_os_error());
    }
}

fn listen() -> std::io::Result<i32> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = PORT;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, len) != 0
            || libc::listen(fd, 16) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }
}

fn serve(stream: UnixStream) {
    let mut out = stream.try_clone().unwrap();
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { return };
        let reply = match line.trim() {
            "ping" => format!("pong {}", uptime_ms()),
            "meminfo" => std::fs::read_to_string("/proc/meminfo")
                .map(|m| m.lines().take(3).collect::<Vec<_>>().join(" | "))
                .unwrap_or_else(|e| e.to_string()),
            "poweroff" => {
                let _ = writeln!(out, "bye");
                unsafe { libc::sync() };
                unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF) };
                return;
            }
            other => format!("err unknown request {other:?}"),
        };
        if writeln!(out, "{reply}").is_err() {
            return;
        }
    }
}

fn main() {
    mount("devtmpfs", "/dev", "devtmpfs");
    mount("proc", "/proc", "proc");
    mount("sysfs", "/sys", "sysfs");
    match listen() {
        Ok(fd) => {
            println!("FLINT_READY uptime_ms={}", uptime_ms());
            loop {
                let c = unsafe { libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC) };
                if c < 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                // A connected vsock fd reads and writes like any stream socket.
                let stream = unsafe { UnixStream::from_raw_fd(c) };
                std::thread::spawn(move || serve(stream));
            }
        }
        Err(e) => {
            println!("flint-init: vsock listen failed: {e}");
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }
}
