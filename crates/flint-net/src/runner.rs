//! The per-VM network thread: owns a [`NetStack`] and pumps frames between the
//! guest's virtio-net device and the host, waking on a pipe instead of sleeping.
//!
//! The virtio-net backend side is [`UserNetBackend`]: the vCPU's TX path pushes a
//! frame (cheap: mutex push + one-byte pipe write) and the thread turns it into
//! host traffic. Frames toward the guest come back on an mpsc channel that the
//! caller feeds into the virtio RX queue, exactly like the socket_vmnet backend.

use std::collections::VecDeque;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use flint_devices::virtio::net::NetBackend;

use crate::overlay::PeerDirectoryHandle;
use crate::policy::PolicyHandle;
use crate::stack::{NetConfig, NetStack, NetStats, StatsSnapshot, write_wake};

/// Most frames we buffer from the guest before the thread catches up.
const RX_QUEUE_MAX: usize = 8192;

/// Handle to a running userspace network. Dropping it stops the thread.
pub struct UserNet {
    cfg: NetConfig,
    stats: Arc<NetStats>,
    policy: PolicyHandle,
    stop: Arc<AtomicBool>,
    wake: RawFd,
    resolvers: Vec<std::net::SocketAddrV4>,
    overlay_dir: Option<PeerDirectoryHandle>,
}

impl UserNet {
    pub fn mac(&self) -> [u8; 6] {
        self.cfg.guest_mac
    }

    pub fn config(&self) -> &NetConfig {
        &self.cfg
    }

    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// Shared live counters for lightweight idle/VMM status queries.
    pub fn stats_handle(&self) -> Arc<NetStats> {
        self.stats.clone()
    }

    /// The host resolvers guest DNS is forwarded to.
    pub fn resolvers(&self) -> &[std::net::SocketAddrV4] {
        &self.resolvers
    }

    /// Shared egress policy + audit log. Clone it into the VMM control handler
    /// for live updates (`net_policy`) and log queries (`net_log`).
    pub fn policy(&self) -> PolicyHandle {
        self.policy.clone()
    }

    /// Shared named-network peer directory (clone into the VMM control handler
    /// for live membership pushes).
    pub fn overlay_directory(&self) -> Option<PeerDirectoryHandle> {
        self.overlay_dir.clone()
    }
}

impl Drop for UserNet {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        write_wake(self.wake);
    }
}

/// The virtio-net backend half.
pub struct UserNetBackend {
    rxq: Arc<Mutex<VecDeque<Vec<u8>>>>,
    mac: [u8; 6],
    wake: RawFd,
}

impl NetBackend for UserNetBackend {
    fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        {
            let mut q = self.rxq.lock().unwrap();
            if q.len() >= RX_QUEUE_MAX {
                q.pop_front(); // drop the oldest; TCP retransmits, ARP re-asks
            }
            q.push_back(frame.to_vec());
        }
        write_wake(self.wake);
        Ok(())
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }
}

/// Start the userspace network stack. Returns the handle, the virtio-net backend
/// and the frame receiver to feed into the guest.
pub fn start(cfg: NetConfig) -> io::Result<(UserNet, UserNetBackend, Receiver<Vec<u8>>)> {
    let stats = Arc::new(NetStats::default());
    let mut stack = NetStack::new(cfg.clone(), stats.clone())?;

    let resolvers = stack.resolvers().to_vec();
    let policy = stack.policy();
    let overlay_dir = stack.overlay_directory();
    log::info!(
        "flint-net: guest {} gw {} dns {} (resolver {}) forwards {:?}",
        cfg.guest_ip,
        cfg.gateway_ip,
        cfg.dns_ip,
        resolvers
            .first()
            .map(|r| r.to_string())
            .unwrap_or_else(|| "none".into()),
        cfg.forwards
            .iter()
            .map(|f| format!("{}:{}", f.host_port, f.guest_port))
            .collect::<Vec<_>>()
    );

    let backend = UserNetBackend {
        rxq: stack.rx_queue(),
        mac: cfg.guest_mac,
        wake: stack.wake_fd(),
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let stop = Arc::new(AtomicBool::new(false));
    let wake = stack.wake_fd();
    let stop_thread = stop.clone();

    std::thread::Builder::new()
        .name("flint-net".into())
        .spawn(move || {
            loop {
                let mut fds = stack.poll_fds();
                let timeout = stack.poll_timeout();
                let ms = timeout.as_micros().div_ceil(1000).min(200) as i32;
                // SAFETY: fds is a live, correctly sized pollfd array for this call;
                // poll only writes revents.
                unsafe {
                    libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms);
                }
                for frame in stack.drive() {
                    if tx.send(frame).is_err() {
                        return; // the VM is gone
                    }
                }
                if stop_thread.load(Ordering::Acquire) {
                    return;
                }
            }
        })?;

    Ok((
        UserNet {
            cfg,
            stats,
            policy,
            stop,
            wake,
            resolvers,
            overlay_dir,
        },
        backend,
        rx,
    ))
}
