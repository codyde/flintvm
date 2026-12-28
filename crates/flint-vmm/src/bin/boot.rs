// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// Boot harness: load a real aarch64 Linux kernel + device tree into guest RAM,
// create the in-kernel GIC, and run a vCPU so the kernel's earlycon output
// reaches our 16550 on host stdout.
//
// MUST be codesigned with the hypervisor entitlement before running:
//   cargo build -p flint-vmm-bin --bin flintvm-vmm
//   scripts/sign.sh target/debug/boot
//   target/debug/boot <kernel-Image> [rootfs-disk]
//
// Our diagnostics go to stderr; the guest console goes to stdout, so the kernel's
// earlycon lines are cleanly separable.

use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{env, fs, process};

use flint_arch::aarch64::fdt::{self, FdtConfig};
use flint_arch::aarch64::{kernel, layout};
use flint_devices::boot_timer::BootTimer;
use flint_devices::rtc::Pl031;
use flint_devices::serial::Serial;
use flint_devices::virtio::balloon::Balloon;
use flint_devices::virtio::blk::VirtioBlk;
use flint_devices::virtio::guest_ram::{DirtySink, GuestRam};
use flint_devices::virtio::mmio::VirtioMmio;
use flint_devices::virtio::net::{NetBackend, VirtioNet};
use flint_devices::virtio::rng::VirtioRng;
use flint_devices::virtio::vsock::VsockDevice;
use flint_hvf::bindings::{HV_MEMORY_EXEC, HV_MEMORY_READ};
use flint_hvf::gic::HvfGicV3;
use flint_net::{NetConfig, PortForward};
use flint_vmm::device_manager::{DeviceManager, DeviceRecord, FrozenDevices};
use flint_vmm::dirty::DirtyTracker;
use flint_vmm::names;
use flint_vmm::snapshot::{self, SnapshotWriter, VmConfig, VmSnapshot};
use flint_vmm::vstate::hvf_vm::Vm;
use flint_vmm::vstate::vcpu_manager::{DirtyConfig, VcpuManager, mpidr_for};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Host console escape key: Ctrl-A (0x01).
const CTRL_A: u8 = 0x01;

/// Scanout size baked into legacy GUI snapshots; a restored virtio-gpu device is
/// recreated at the same resolution so its saved state stays coherent.
const GPU_W: u32 = 1400;
const GPU_H: u32 = 880;

/// State of the host-side escape sequence. Ctrl-A then `x` quits the harness;
/// Ctrl-A then anything else forwards a literal Ctrl-A plus that byte.
enum EscState {
    Normal,
    SawCtrlA,
}

/// What the reader thread should do with one input byte.
enum Action {
    /// Forward `Action::Forward(buf, len)` — `buf[..len]` — to the guest RX
    /// FIFO. `buf[1]` is unused (zero) when `len == 1`.
    Forward([u8; 2], usize),
    /// Ctrl-A consumed; awaiting the next byte. Forward nothing yet.
    Pending,
    /// Quit the harness.
    Quit,
    /// Ctrl-A s: request a snapshot.
    Snapshot,
    /// Ctrl-A b: toggle the memory-balloon target.
    Balloon,
    /// Ctrl-A c: mark a reset point (checkpoint current state).
    Checkpoint,
    /// Ctrl-A r: roll back to the current reset point.
    Reset,
}

/// Advance the escape state machine by one input byte. The caller forwards
/// EXACTLY what the returned `Action` says and nothing else:
/// `Forward(buf, len)` -> write `buf[..len]` to the guest; `Pending` -> write
/// nothing (the Ctrl-A was consumed and may be re-emitted by a later call);
/// `Quit` -> stop. The input byte is never forwarded except via the returned
/// `Action`, so a Ctrl-A held in `SawCtrlA` is emitted only if the next byte
/// is not an escape.
fn step(state: &mut EscState, byte: u8) -> Action {
    match state {
        EscState::Normal if byte == CTRL_A => {
            *state = EscState::SawCtrlA;
            Action::Pending
        }
        EscState::Normal => Action::Forward([byte, 0], 1),
        EscState::SawCtrlA => {
            *state = EscState::Normal;
            match byte {
                b'x' => Action::Quit,
                b's' => Action::Snapshot,
                b'b' => Action::Balloon,
                b'c' => Action::Checkpoint,
                b'r' => Action::Reset,
                // Ctrl-A Ctrl-A sends a single literal Ctrl-A to the guest.
                CTRL_A => Action::Forward([CTRL_A, 0], 1),
                // Ctrl-A was not an escape: send it literally, then this byte.
                _ => Action::Forward([CTRL_A, byte], 2),
            }
        }
    }
}

/// Restore previously-saved terminal settings on stdin. No-op if `saved` is
/// `None` (stdin was not a TTY).
fn restore_termios(saved: &Option<libc::termios>) {
    if let Some(t) = saved {
        // SAFETY: `t` is a termios we read from this same fd; tcsetattr on
        // STDIN_FILENO with a valid pointer is sound.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t);
        }
    }
}

/// Puts stdin into raw mode for the lifetime of the guard and restores the
/// original settings on drop. No-op for non-TTY stdin (pipes / CI), so
/// output-only runs are unaffected.
struct TermiosGuard {
    original: Option<libc::termios>,
}

impl TermiosGuard {
    fn new() -> Self {
        // SAFETY: STDIN_FILENO is a valid fd; termios is plain-old-data; all
        // libc calls below receive valid pointers.
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return Self { original: None };
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return Self { original: None };
            }
            let original = t;
            // Raw: drop canonical mode, echo, signal chars (so Ctrl-C reaches the
            // guest), and extended input; drop XON/XOFF and CR->NL translation so
            // every keystroke passes through verbatim.
            t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            t.c_iflag &= !(libc::IXON | libc::ICRNL);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            // TCSAFLUSH: apply on entry after draining any buffered type-ahead.
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &t) != 0 {
                return Self { original: None };
            }
            Self {
                original: Some(original),
            }
        }
    }

    /// A copy of the saved termios for the reader thread to restore before
    /// `process::exit` (which skips `Drop`).
    fn saved(&self) -> Option<libc::termios> {
        self.original
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        restore_termios(&self.original);
    }
}

/// Resources the checkpoint/reset handlers capture. The checkpoint always takes
/// an owned heap copy of live RAM (works for both MAP_ANON fresh boot and
/// MAP_PRIVATE restore), so no backing file is needed.
struct ResetWiring {
    host_usize: usize,
    ram_size: u64,
    frozen: Arc<FrozenDevices>,
    dirty: Option<DirtyTracker>,
    rx_stop: Option<Arc<AtomicBool>>,
    net_mmio: Option<Arc<Mutex<VirtioMmio>>>,
    gpu: Option<Arc<Mutex<VirtioMmio>>>,
}

fn install_reset_handlers(manager: &mut Arc<VcpuManager>, w: ResetWiring) {
    let point = manager.reset_point();

    // Capture RAM and device state while vCPUs and host device writers are stopped.
    {
        let point = point.clone();
        let host_usize = w.host_usize;
        let ram_size = w.ram_size;
        let frozen = w.frozen.clone();
        let dirty = w.dirty.clone();
        manager.set_checkpoint_handler(Box::new(move |checkpoints, _| {
            frozen.with_saved(|devices| {
                let live = unsafe {
                    std::slice::from_raw_parts(host_usize as *const u8, ram_size as usize)
                };
                let pristine = flint_vmm::reset::PristineRam::from_copy(live);
                if let Some(t) = &dirty {
                    flint_hvf::vm_protect_memory(
                        layout::RAM_BASE,
                        ram_size,
                        (HV_MEMORY_READ | HV_MEMORY_EXEC) as u64,
                    )
                    .map_err(|e| e.to_string())?;
                    t.drain();
                }
                *point.lock().unwrap() = Some(flint_vmm::reset::ResetPoint {
                    pristine,
                    vcpus: checkpoints,
                    devices,
                });
                Ok(())
            })
        }));
    }

    // --- reset: roll live RAM/GIC/devices back to the current ResetPoint ---
    {
        let point = point.clone();
        let host_usize = w.host_usize;
        let ram_size = w.ram_size;
        let frozen = w.frozen.clone();
        let dirty = w.dirty.clone();
        let rx_stop = w.rx_stop.clone();
        let net_mmio = w.net_mmio.clone();
        let gpu = w.gpu.clone();
        manager.set_reset_handler(Box::new(move || {
            let guard = point.lock().unwrap();
            let Some(rp) = guard.as_ref() else {
                return;
            };
            let t_reset = std::time::Instant::now();
            // Quiesce the vmnet RX feeder, then DRAIN it: the feeder holds the net
            // device lock across its stop-check + inject, so acquiring that lock
            // once is a barrier guaranteeing no inject is in-flight or can begin
            // before we roll back RAM. Without this the feeder advances the device
            // avail cursor past the rolled-back ring -> "virtio_net ... not a head".
            if let Some(stop) = &rx_stop {
                stop.store(true, Ordering::Release);
            }
            if let Some(net) = &net_mmio {
                drop(net.lock().unwrap_or_else(|p| p.into_inner()));
            }
            let live: &mut [u8] =
                unsafe { std::slice::from_raw_parts_mut(host_usize as *mut u8, ram_size as usize) };
            // Dirty-only rollback when a tracker is armed: device DMA writes are now
            // marked too (GuestRam DirtySink), so the drained set is complete. Full
            // copy only when there is no tracker.
            match &dirty {
                Some(t) => {
                    let pages = t.drain();
                    flint_vmm::reset::rollback_pages(
                        rp.pristine.as_slice(),
                        live,
                        &pages,
                        flint_vmm::dirty::PAGE,
                    );
                    let _ = flint_hvf::vm_protect_memory(
                        layout::RAM_BASE,
                        ram_size,
                        (HV_MEMORY_READ | HV_MEMORY_EXEC) as u64,
                    );
                }
                None => flint_vmm::reset::rollback_full(rp.pristine.as_slice(), live),
            }
            // Deliberately do NOT re-restore the GIC distributor/redistributor here.
            // hv_gic_set_state mid-run (after the GIC has been delivering interrupts)
            // does not re-arm delivery: the vtimer PPI stops firing (RCU stalls) and
            // device used-ring IRQs never arrive (the GPU fence wait hangs -> black
            // screen). The guest does not reprogram the GIC after boot, so the live
            // distributor/redistributor already match the checkpoint; leaving them
            // untouched keeps interrupt delivery alive. Each vCPU still restores its
            // own ICC (CPU-interface) state via restore_state at the reset barrier.
            frozen.restore(&rp.devices);
            if let Some(gpu) = &gpu {
                gpu.lock().unwrap().present_scanout();
            }
            // The synchronous in-place reset (RAM rollback + device restore + repaint)
            // is the "hot restore" snap-back; the net reconnect below is async (~2s).
            eprintln!(
                "[reset] Reset-time = {:.3} ms (snap-back; net reconnect async)",
                t_reset.elapsed().as_secs_f64() * 1000.0
            );
            // Net: restoring the virtio-net device cursor under a live, actively-
            // receiving NIC does not cleanly resync (mergeable-buffer/feature layout,
            // the vmnet feeder's buffered frames, and device-side RX state are not
            // captured) -> "bad gso" / "not a head" after reset. Instead reuse the
            // proven --restore path: bounce the carrier so the guest's netwatch
            // poller rebinds virtio_net (a full guest-side queue tear-down + re-init
            // + re-DHCP), which discards whatever did not round-trip. Keep the RX
            // feeder STOPPED until the link is back up so no frame is injected into
            // torn-down queues; re-enable it shortly after link-up.
            match &net_mmio {
                Some(net) => {
                    net.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .net_set_link(false);
                    let net = net.clone();
                    let rx_stop = rx_stop.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        net.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .net_set_link(true);
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        if let Some(stop) = &rx_stop {
                            stop.store(false, Ordering::Release);
                        }
                    });
                }
                None => {
                    if let Some(stop) = &rx_stop {
                        stop.store(false, Ordering::Release);
                    }
                }
            }
        }));
    }
}

/// Spawn a thread that reads host stdin one byte at a time, runs the escape
/// state machine, and feeds forwarded bytes into the serial's RX FIFO. On
/// Ctrl-A x it restores the terminal and exits the process. On Ctrl-A s it
/// requests a snapshot via the manager. On EOF/error it stops reading and
/// leaves the guest running.
fn spawn_stdin_reader(
    serial: Arc<Mutex<Serial<ConsoleOut>>>,
    saved_termios: Option<libc::termios>,
    manager: Arc<flint_vmm::vstate::vcpu_manager::VcpuManager>,
    balloon_target: Arc<AtomicU32>,
    balloon: Arc<Mutex<flint_devices::virtio::mmio::VirtioMmio>>,
) {
    // Detached: the reader lives for the process lifetime.
    std::thread::spawn(move || {
        let mut state = EscState::Normal;
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: reading 1 byte from STDIN_FILENO into a stack buffer.
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    byte.as_mut_ptr() as *mut libc::c_void,
                    1,
                )
            };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                // EINTR (e.g. SIGWINCH on resize): retry the read.
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return; // real error: stop reading; the guest keeps running.
            }
            if n == 0 {
                return; // EOF on stdin.
            }
            match step(&mut state, byte[0]) {
                Action::Pending => {}
                Action::Forward(buf, len) => {
                    if let Err(e) = serial.lock().unwrap().enqueue(&buf[..len]) {
                        log::warn!("serial RX dropped byte: {e}");
                    }
                }
                Action::Quit => {
                    // process::exit skips destructors: an in-flight virtio-blk
                    // write on the vCPU thread may be truncated. Acceptable for
                    // this spike harness.
                    restore_termios(&saved_termios);
                    eprintln!("\n[console detached]");
                    process::exit(0);
                }
                Action::Snapshot => {
                    eprintln!("\n[snapshot requested]");
                    manager.request_snapshot(None);
                }
                Action::Checkpoint => {
                    eprintln!("\n[reset point marked]");
                    manager.request_checkpoint();
                }
                Action::Reset => {
                    if manager.has_reset_point() {
                        eprintln!("\n[reset to checkpoint]");
                        manager.request_reset();
                    } else {
                        eprintln!("\nreset: no checkpoint - press Ctrl-A c first");
                    }
                }
                Action::Balloon => {
                    const BALLOON_PAGES: u32 = 64 * 256; // 64 MiB in 4 KiB pages
                    let next = if balloon_target.load(Ordering::Relaxed) == 0 {
                        BALLOON_PAGES
                    } else {
                        0
                    };
                    // Release so the vCPU thread's Acquire load in config_read sees
                    // the new target before it services the config-change interrupt.
                    balloon_target.store(next, Ordering::Release);
                    balloon.lock().unwrap().signal_config_change();
                    eprintln!("\n[balloon target -> {} MiB]", next / 256);
                }
            }
        }
    });
}

/// Static facts a control request may report (info op).
struct ControlInfo {
    vcpus: u64,
    mem_mib: u64,
    restored_from: Option<String>,
    store: PathBuf,
    write_name: String,
    clone_id: Option<u64>,
}

/// Everything the control dispatcher may touch: the vCPU manager plus the
/// process-level facts the daemon asks about.
struct ControlCtx {
    manager: Arc<flint_vmm::vstate::vcpu_manager::VcpuManager>,
    info: ControlInfo,
    /// Set when a `stop` op is served; main reports it in the exit event.
    stop_requested: Arc<AtomicBool>,
    /// Userspace-net policy + audit log (None when the NIC is not `--net user`).
    net_policy: Option<flint_net::PolicyHandle>,
    /// Shared userspace-net counters for the additive `stats` op.
    net_stats: Option<Arc<flint_net::NetStats>>,
    /// Named-network peer directory, updated live by flintvmd.
    net_directory: Option<flint_net::PeerDirectoryHandle>,
}

struct ControlReply {
    line: String,
    stop: bool,
}

fn json_line(v: serde_json::Value) -> String {
    serde_json::to_string(&v)
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize\"}".to_string())
}

/// Snapshot name from a request: `name` wins, then the basename of `dir` (the
/// older PLAN spelling), else the VM's launch-time write name.
fn snapshot_name(v: &serde_json::Value, default: &str) -> String {
    v.get("name")
        .and_then(|n| n.as_str())
        .or_else(|| {
            v.get("dir")
                .and_then(|d| d.as_str())
                .and_then(|d| Path::new(d).file_name().and_then(|f| f.to_str()))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| default.to_owned())
}

/// Serve one snapshot request. The vCPU rendezvous already parks the guest for
/// the capture; if the guest was explicitly paused we resume it first (a
/// rendezvous cannot start while paused) and re-pause afterwards, so the caller's
/// observable state is unchanged.
fn do_snapshot(ctx: &ControlCtx, name: &str) -> ControlReply {
    let t = std::time::Instant::now();
    let was_paused = ctx.manager.is_paused();
    if was_paused {
        ctx.manager.request_resume();
    }
    let ok = ctx.manager.request_snapshot(Some(name));
    let ms = t.elapsed().as_millis() as u64;
    if was_paused {
        ctx.manager.request_pause();
    }
    let line = if ok {
        let path = snapshot::base_dir(&ctx.info.store, name);
        json_line(serde_json::json!({ "ok": true, "path": path, "ms": ms }))
    } else {
        json_line(serde_json::json!({
            "ok": false,
            "error": "snapshot failed (capture/write error, no handler, or rendezvous busy)",
        }))
    };
    ControlReply { line, stop: false }
}

/// Parse one control line and run the matching operation (PROTOCOL §3 `op` form,
/// plus ignition's legacy `{"action":...}` form). One JSON reply line per request.
/// `snapshot` blocks until its rendezvous + file write complete; `checkpoint` and
/// `reset` are receipts-of-request.
fn dispatch_control(line: &str, ctx: &ControlCtx) -> ControlReply {
    let v: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return ControlReply {
                line: json_line(
                    serde_json::json!({"ok": false, "error": format!("bad json: {e}")}),
                ),
                stop: false,
            };
        }
    };
    if let Some(op) = v.get("op").and_then(|o| o.as_str()) {
        return match op {
            "info" => {
                let state = if ctx.manager.is_paused() {
                    "paused"
                } else {
                    "running"
                };
                ControlReply {
                    line: json_line(serde_json::json!({
                        "ok": true,
                        "state": state,
                        "vcpus": ctx.info.vcpus,
                        "mem_mib": ctx.info.mem_mib,
                        "pid": std::process::id(),
                        "restored_from": ctx.info.restored_from,
                        "clone_id": ctx.info.clone_id,
                    })),
                    stop: false,
                }
            }
            "pause" => {
                let paused = ctx.manager.request_pause();
                let line = if paused {
                    json_line(serde_json::json!({"ok": true}))
                } else {
                    json_line(
                        serde_json::json!({"ok": false, "error": "cannot pause (no vCPUs or another rendezvous is active)"}),
                    )
                };
                ControlReply { line, stop: false }
            }
            "resume" => {
                let resumed = ctx.manager.request_resume();
                let line = if resumed {
                    json_line(serde_json::json!({"ok": true}))
                } else {
                    json_line(serde_json::json!({"ok": false, "error": "resume timed out"}))
                };
                ControlReply { line, stop: false }
            }
            "snapshot" => {
                let name = snapshot_name(&v, &ctx.info.write_name);
                do_snapshot(ctx, &name)
            }
            "stop" => ControlReply {
                line: json_line(serde_json::json!({"ok": true})),
                stop: true,
            },
            "stats" => {
                let (rx_bytes, tx_bytes, open_conns, open_flows) = match &ctx.net_stats {
                    Some(stats) => {
                        let s = stats.snapshot();
                        (
                            s.tcp_rx_bytes + s.udp_rx_bytes,
                            s.tcp_tx_bytes + s.udp_tx_bytes,
                            s.open_conns as u64,
                            s.open_flows as u64,
                        )
                    }
                    None => (0, 0, 0, 0),
                };
                ControlReply {
                    line: json_line(serde_json::json!({
                        "ok": true,
                        "net_rx_bytes": rx_bytes,
                        "net_tx_bytes": tx_bytes,
                        "net_open_conns": open_conns,
                        "net_open_flows": open_flows,
                    })),
                    stop: false,
                }
            }
            "net_policy" => {
                let Some(handle) = ctx.net_policy.clone() else {
                    return ControlReply {
                        line: json_line(serde_json::json!({
                            "ok": false,
                            "error": "network policy needs the userspace network stack (--net user)"
                        })),
                        stop: false,
                    };
                };
                let result = if let Some(spec) = v.get("spec").and_then(|s| s.as_str()) {
                    // Accepts a spec, a JSON object/string, a path or @file.
                    flint_net::Policy::parse_arg(spec).map(|p| handle.set_policy(p))
                } else if let Some(p) = v.get("policy") {
                    flint_net::Policy::from_json(p).map(|p| handle.set_policy(p))
                } else if v.get("mode").is_some() {
                    flint_net::Policy::from_json(&v).map(|p| handle.set_policy(p))
                } else {
                    Ok(handle.policy())
                };
                let line = match result {
                    Ok(_) => json_line(serde_json::json!({
                        "ok": true,
                        "policy": handle.policy_json(),
                    })),
                    Err(e) => json_line(serde_json::json!({"ok": false, "error": e})),
                };
                ControlReply { line, stop: false }
            }
            "net_directory" => {
                let Some(dir) = ctx.net_directory.clone() else {
                    return ControlReply {
                        line: json_line(serde_json::json!({
                            "ok": false,
                            "error": "network directory needs a named network (--net-config)"
                        })),
                        stop: false,
                    };
                };
                let members: Result<Vec<flint_net::NetMember>, _> = match v.get("members") {
                    Some(m) => serde_json::from_value(m.clone()),
                    None => Ok(Vec::new()),
                };
                let line = match members {
                    Ok(members) => {
                        dir.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .replace(&members);
                        json_line(serde_json::json!({"ok": true, "members": members.len()}))
                    }
                    Err(e) => json_line(
                        serde_json::json!({"ok": false, "error": format!("bad members: {e}")}),
                    ),
                };
                ControlReply { line, stop: false }
            }
            "net_log" => {
                let Some(handle) = ctx.net_policy.clone() else {
                    return ControlReply {
                        line: json_line(serde_json::json!({
                            "ok": false,
                            "error": "network audit needs the userspace network stack (--net user)"
                        })),
                        stop: false,
                    };
                };
                let since = v.get("since").and_then(|x| x.as_u64());
                let limit = v
                    .get("limit")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(100)
                    .clamp(1, 512) as usize;
                ControlReply {
                    line: json_line(handle.log_json(since, limit)),
                    stop: false,
                }
            }
            other => ControlReply {
                line: json_line(
                    serde_json::json!({"ok": false, "error": format!("unknown op: {other}")}),
                ),
                stop: false,
            },
        };
    }
    // Legacy ignition form, kept working for existing callers.
    match v.get("action").and_then(|a| a.as_str()) {
        Some("snapshot") => {
            let name = snapshot_name(&v, &ctx.info.write_name);
            do_snapshot(ctx, &name)
        }
        Some("checkpoint") => {
            ctx.manager.request_checkpoint();
            ControlReply {
                line: "{\"ok\":true}".to_string(),
                stop: false,
            }
        }
        Some("reset") => {
            ctx.manager.request_reset();
            ControlReply {
                line: "{\"ok\":true}".to_string(),
                stop: false,
            }
        }
        other => ControlReply {
            line: json_line(
                serde_json::json!({"ok": false, "error": format!("unknown action: {other:?}")}),
            ),
            stop: false,
        },
    }
}

/// Bind a control unix socket and serve line-JSON commands (one request line ->
/// one response line). On `stop`, the reply is flushed before the vCPUs are asked
/// to exit, so the caller always sees `{"ok":true}`. Detached; lives for the
/// process lifetime. Removes any stale socket file first.
fn spawn_control_listener(path: PathBuf, ctx: Arc<ControlCtx>) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            log::error!("control socket bind {path:?} failed: {e}");
            return;
        }
    };
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let stream = match conn {
                Ok(s) => s,
                Err(_) => continue,
            };
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => return, // peer closed
                        Ok(_) => {}
                    }
                    let trimmed = line.trim_end();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let resp = dispatch_control(trimmed, &ctx);
                    // &UnixStream impls Write; writeln! needs a &mut to it.
                    if writeln!(&mut &stream, "{}", resp.line).is_err() {
                        return;
                    }
                    if std::io::Write::flush(&mut &stream).is_err() {
                        return;
                    }
                    if resp.stop {
                        ctx.stop_requested.store(true, Ordering::Release);
                        ctx.manager.request_stop();
                        return;
                    }
                }
            });
        }
    });
}

/// Where this VM's own sockets are: flintvmd's end of a guest's vsock port, and its control socket.
fn own_socket_dirs(vsock_uds: Option<&Path>, control_sock: Option<&Path>) -> Vec<PathBuf> {
    [vsock_uds, control_sock]
        .into_iter()
        .flatten()
        .filter_map(|p| p.parent().map(PathBuf::from))
        .collect()
}

/// flintvmd puts the sockets of a named network's VMs in `net-N/VM/`: this VM binds in its own
/// directory, and connects anywhere in `net-N`. In any other layout, stay in the own directory.
fn overlay_socket_dirs(peer_sock: &Path) -> (Option<PathBuf>, PathBuf) {
    let own = peer_sock.parent().unwrap_or(Path::new("/var/empty"));
    let network = own.parent().filter(|dir| {
        dir.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("net-"))
    });
    match network {
        Some(network) => (Some(own.to_path_buf()), network.to_path_buf()),
        None => {
            log::warn!(
                "peer socket {} is not in a net- directory",
                peer_sock.display()
            );
            (None, own.to_path_buf())
        }
    }
}

/// The files next to the console log that flintvmd, or the next start of this VM, opens by name.
fn protected_files(console_log: Option<&Path>, disk: Option<&Path>) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = disk.map(PathBuf::from).into_iter().collect();
    if let Some(log) = console_log {
        files.push(log.to_path_buf());
        // A restored VM runs on a private copy of the disk, but starts from this one later.
        for name in ["disk.img", "vmm.log", "pid", "net.json"] {
            files.push(log.with_file_name(name));
        }
    }
    files
}

/// Apply the Seatbelt sandbox, or exit. Fail-closed: an apply error terminates
/// the process (a security gate must not silently degrade open). `--no-sandbox`
/// is the one explicit, loudly-logged way to run unconfined.
fn apply_or_exit(paths: &flint_sandbox::SandboxPaths, no_sandbox: bool) {
    if no_sandbox {
        eprintln!("WARN: sandbox disabled (--no-sandbox) — VMM runs unconfined");
        return;
    }
    if let Err(e) = flint_sandbox::apply(paths) {
        eprintln!("FATAL: failed to apply sandbox: {e}");
        process::exit(1);
    }
    eprintln!("sandbox: applied (targeted-deny v1)");
}

/// Poll the vsock device's host connection fds and drive RX. A 200 ms timeout also
/// re-checks for newly-connected fds (TX adds connections between ticks).
fn spawn_vsock_reactor(
    vsock: Arc<Mutex<flint_devices::virtio::mmio::VirtioMmio>>,
    uds_base: Option<PathBuf>,
) {
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::net::UnixListener;

    // Bind the control listener ({uds} itself) for host->guest (E2). Per-port
    // paths {uds}_{port} remain the E1 guest->host listeners (host side).
    let listener: Option<UnixListener> = uds_base.and_then(|base| {
        let _ = std::fs::remove_file(&base); // clear a stale socket
        match UnixListener::bind(&base) {
            Ok(l) => {
                l.set_nonblocking(true).ok();
                Some(l)
            }
            Err(e) => {
                eprintln!("vsock: control listener bind {base:?} failed: {e}");
                None
            }
        }
    });
    let listener_fd: Option<RawFd> = listener.as_ref().map(|l| l.as_raw_fd());

    std::thread::spawn(move || {
        loop {
            let mut interest: Vec<(RawFd, bool)> = { vsock.lock().unwrap().vsock_poll_interest() };
            if let Some(lfd) = listener_fd {
                interest.push((lfd, false));
            }
            if interest.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            } else {
                // POLLIN always; POLLOUT only for a conn with a guest->host backlog,
                // so an idle socket cannot busy-loop. The timeout is a safety net for
                // state changes that do not have an fd of their own.
                let mut pfds: Vec<libc::pollfd> = interest
                    .iter()
                    .map(|&(fd, want_write)| libc::pollfd {
                        fd,
                        events: libc::POLLIN | if want_write { libc::POLLOUT } else { 0 },
                        revents: 0,
                    })
                    .collect();
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 20) };
            }
            // Accept any new control clients (non-blocking) and hand them to the device.
            if let Some(l) = &listener {
                loop {
                    match l.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(true).ok();
                            vsock.lock().unwrap().vsock_accept_control(stream);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
            }
            vsock.lock().unwrap().poll_vsock_rx();
        }
    });
}

/// Where the guest serial console goes: stdout (default) or an append-mode file
/// (`--console-log`). Unbuffered/flushed per write so a prompt with no trailing
/// newline is visible immediately in both cases.
enum ConsoleOut {
    Stdout,
    File(Mutex<fs::File>),
}

impl Default for ConsoleOut {
    fn default() -> Self {
        ConsoleOut::Stdout
    }
}

impl ConsoleOut {
    fn open(path: Option<&Path>) -> io::Result<Self> {
        match path {
            None => Ok(ConsoleOut::Stdout),
            Some(p) => {
                let f =
                    snapshot::open_private(p, fs::OpenOptions::new().create(true).append(true))?;
                Ok(ConsoleOut::File(Mutex::new(f)))
            }
        }
    }
}

impl Write for ConsoleOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            ConsoleOut::Stdout => {
                let n = io::stdout().write(buf)?;
                io::stdout().flush()?;
                Ok(n)
            }
            ConsoleOut::File(f) => {
                let mut f = f.lock().unwrap_or_else(|p| p.into_inner());
                let n = f.write(buf)?;
                f.flush()?;
                Ok(n)
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            ConsoleOut::Stdout => io::stdout().flush(),
            ConsoleOut::File(f) => f.lock().unwrap_or_else(|p| p.into_inner()).flush(),
        }
    }
}

/// The known set of snapshot-able device ids (boot_timer is add_fixed: no record).
const KNOWN_DEVICE_IDS: &[&str] = &[
    "serial",
    "virtio-blk",
    "virtio-rng",
    "rtc",
    "virtio-balloon",
    "vsock",
    "virtio-net",
    "virtio-gpu",
    "virtio-keyboard",
    "virtio-tablet",
];

/// Fail if a snapshot record names a device this binary cannot rebuild.
fn check_known_ids(records: &[DeviceRecord]) -> io::Result<()> {
    for rec in records {
        if !KNOWN_DEVICE_IDS.contains(&rec.id.as_str()) && !rec.id.starts_with("virtio-fs:") {
            return Err(io::Error::other(format!(
                "unknown device id in snapshot: {}",
                rec.id
            )));
        }
    }
    Ok(())
}

/// Whether we are wiring a fresh boot or restoring from a record set.
enum Mode<'a> {
    Boot,
    Restore(&'a [DeviceRecord]),
}

/// How the guest gets a network device.
#[derive(Clone, Debug)]
enum NetMode {
    /// No NIC at all.
    None,
    /// Built-in userspace NAT gateway (no root, no daemons).
    User,
    /// The socket_vmnet daemon (installed separately; holds the privileged vmnet
    /// interface). Path override from --net-socket / $IGN_VMNET_SOCKET.
    Vmnet(Option<PathBuf>),
}

/// A host directory shared with the guest over virtio-fs.
#[derive(Clone, Debug)]
struct Share {
    tag: String,
    host_path: PathBuf,
    read_only: bool,
    owner: (u32, u32),
}

/// Parse `--share TAG=/host/path[:ro]`. Relative paths resolve against `base`.
fn parse_share(spec: &str, base: &Path, owner: (u32, u32)) -> io::Result<Share> {
    let (tag, rest) = spec.split_once('=').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--share {spec:?}: expected TAG=/host/path[:ro]"),
        )
    })?;
    if tag.is_empty() || tag.len() > 36 || tag.contains([':', '/', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--share: invalid tag {tag:?} (1..=36 chars, no ':' or '/')"),
        ));
    }
    let (path_str, read_only) = match rest.strip_suffix(":ro") {
        Some(p) => (p, true),
        None => (rest, false),
    };
    if path_str.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--share {spec:?}: missing host path"),
        ));
    }
    let host_path = absolutize_from(base, Path::new(path_str))?;
    if !host_path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("--share {tag}: {} is not a directory", host_path.display()),
        ));
    }
    Ok(Share {
        tag: tag.to_string(),
        host_path,
        read_only,
        owner,
    })
}

fn parse_owner(s: &str) -> io::Result<(u32, u32)> {
    let (u, g) = match s.split_once(':') {
        Some((u, g)) => (u, g),
        None => (s, "0"),
    };
    let uid: u32 = u
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("bad uid {u:?}")))?;
    let gid: u32 = g
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("bad gid {g:?}")))?;
    Ok((uid, gid))
}

/// Inputs the device builders read, plus the typed handles they stash for the
/// console reader / Ctrl-A b / vsock reactor.
struct DeviceContext {
    host: *mut u8,
    ram_size: u64,
    disk: Option<PathBuf>, // boot: original rootfs; restore: private instance copy
    vsock_uds: Option<PathBuf>,
    net: NetMode,
    /// Userspace-net config (MACs, guest IPs, forwards); Some iff net is User.
    user_net_cfg: Option<NetConfig>,
    /// Keeps the userspace net thread alive for the VM's lifetime.
    user_net: Option<flint_net::UserNet>,
    /// Stable clone identity; selects a deterministic virtio-net MAC.
    clone_id: Option<u64>,
    /// Host directories exposed as virtio-fs shares.
    shares: Vec<Share>,
    // outputs
    /// Console destination, taken once by the serial builder.
    console: Option<ConsoleOut>,
    serial: Option<Arc<Mutex<Serial<ConsoleOut>>>>,
    balloon_target: Option<Arc<AtomicU32>>,
    balloon: Option<Arc<Mutex<VirtioMmio>>>,
    vsock_mmio: Option<Arc<Mutex<VirtioMmio>>>,
    net_mmio: Option<Arc<Mutex<VirtioMmio>>>,
    rx_stop: Option<std::sync::Arc<AtomicBool>>, // set when a net feeder is running
    /// virtio-gpu handle (Some when a GPU device was wired), used to repaint the
    /// scanout once after a restore.
    gpu_mmio: Option<Arc<Mutex<VirtioMmio>>>,
    /// When set (under --track-dirty), every device GuestRam reports its writes
    /// here so device DMA is captured by dirty tracking. None disables marking.
    dirty: Option<std::sync::Arc<dyn DirtySink>>,
}

impl DeviceContext {
    fn guest_ram(&self) -> GuestRam {
        GuestRam::with_dirty(
            self.host,
            self.ram_size as usize,
            layout::RAM_BASE,
            self.dirty.clone(),
        )
    }
}

/// Place a device once for whichever mode we're in: fresh `add` (boot, new
/// window/SPI) or `add_restored` (restore, saved window/SPI + state applied).
/// In restore mode a device with no matching record is skipped (returns None).
fn place<D, F>(
    mgr: &mut DeviceManager,
    mode: &Mode,
    id: &str,
    window: u64,
    build: F,
) -> io::Result<Option<Arc<Mutex<D>>>>
where
    D: flint_devices::device::MmioDevice + 'static,
    F: FnOnce(Arc<dyn flint_devices::virtio::IrqLine>) -> D,
{
    match mode {
        Mode::Boot => Ok(Some(mgr.add(window, build).map_err(io::Error::other)?)),
        Mode::Restore(recs) => match recs.iter().find(|r| r.id == id) {
            Some(rec) => Ok(Some(
                mgr.add_restored(rec, build).map_err(io::Error::other)?,
            )),
            None => Ok(None),
        },
    }
}

/// The vmnet RX feeder injects a frame only when not quiesced for a snapshot.
fn rx_should_inject(stop_rx: &std::sync::Arc<AtomicBool>) -> bool {
    !stop_rx.load(Ordering::Acquire)
}

/// Place the virtio-net device for whichever backend was started and pump its RX
/// frames into the guest. Shared by the userspace stack and socket_vmnet.
fn wire_net_device<B: NetBackend + 'static>(
    mgr: &mut DeviceManager,
    mode: &Mode,
    ctx: &mut DeviceContext,
    backend: B,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    let mem = ctx.guest_ram();
    let net_dev = VirtioNet::new(backend);
    if let Some(h) = place(mgr, mode, "virtio-net", layout::MMIO_WINDOW, move |irq| {
        VirtioMmio::new("virtio-net", Box::new(net_dev), mem, irq)
    })? {
        let stop_rx = std::sync::Arc::new(AtomicBool::new(false));
        let h2 = h.clone();
        let stop2 = stop_rx.clone();
        std::thread::spawn(move || {
            for frame in rx {
                // Hold the device lock across the stop-check + inject so the
                // snapshot handler's drain-lock is a true barrier: once it sets
                // stop=true and acquires this lock once, no inject can be
                // in-flight or begin afterward.
                let mut dev = h2.lock().unwrap();
                if rx_should_inject(&stop2) {
                    dev.inject_rx(&frame);
                }
            }
        });
        ctx.rx_stop = Some(stop_rx);
        ctx.net_mmio = Some(h);
    }
    Ok(())
}

/// The single device-wiring site. Lists every snapshot-able device once; both
/// fresh boot and restore call it. Fills `ctx`'s output handles. boot_timer is
/// wired separately by the caller (add_fixed: no record/FDT/state).
fn setup_devices(mgr: &mut DeviceManager, ctx: &mut DeviceContext, mode: Mode) -> io::Result<()> {
    if let Mode::Restore(recs) = &mode {
        check_known_ids(recs)?;
    }

    // Serial — always first (its base matches the earlycon address in the cmdline).
    // The console destination is chosen once, before wiring, so both boot and
    // restore share the writer (stdout by default, --console-log when set).
    let console_out = ctx.console.take().unwrap_or_default();
    if let Some(s) = place(mgr, &mode, "serial", layout::MMIO_WINDOW, move |irq| {
        Serial::with_irq(console_out, irq)
    })? {
        ctx.serial = Some(s);
    }

    // PL031 RTC — always-on; ignores irq (time-only).
    place::<Pl031, _>(mgr, &mode, "rtc", layout::MMIO_WINDOW, |_irq| Pl031::new())?;

    // virtio-rng — always-on, stateless.
    {
        let mem = ctx.guest_ram();
        place::<VirtioMmio, _>(mgr, &mode, "virtio-rng", layout::MMIO_WINDOW, move |irq| {
            VirtioMmio::new("virtio-rng", Box::new(VirtioRng::new()), mem, irq)
        })?;
    }

    // virtio-balloon — always-on; the shared target survives restore via its state.
    {
        let mem = ctx.guest_ram();
        let (balloon_dev, target) = Balloon::new();
        if let Some(h) = place(
            mgr,
            &mode,
            "virtio-balloon",
            layout::MMIO_WINDOW,
            move |irq| VirtioMmio::new("virtio-balloon", Box::new(balloon_dev), mem, irq),
        )? {
            ctx.balloon_target = Some(target);
            ctx.balloon = Some(h);
        }
    }

    // virtio-blk — present iff a disk source was provided (boot) or a record exists (restore).
    if let Some(disk) = ctx.disk.clone() {
        let file = snapshot::open_private(&disk, fs::OpenOptions::new().read(true).write(true))
            .map_err(|e| io::Error::other(format!("open disk {}: {e}", disk.display())))?;
        let blk =
            VirtioBlk::new(file).map_err(|e| io::Error::other(format!("VirtioBlk::new: {e}")))?;
        let mem = ctx.guest_ram();
        place::<VirtioMmio, _>(mgr, &mode, "virtio-blk", layout::MMIO_WINDOW, move |irq| {
            VirtioMmio::new("virtio-blk", Box::new(blk), mem, irq)
        })?;
    }

    // virtio-net — boot iff a backend was selected; restore iff a record exists.
    let want_net = match &mode {
        Mode::Boot => !matches!(ctx.net, NetMode::None),
        Mode::Restore(recs) => recs.iter().any(|r| r.id == "virtio-net"),
    };
    if want_net {
        match ctx.net.clone() {
            NetMode::User => {
                let mut cfg = ctx
                    .user_net_cfg
                    .clone()
                    .ok_or_else(|| io::Error::other("userspace net selected without a config"))?;
                // Clone identity: give each clone a distinct guest MAC so the
                // gateway's ARP/port mapping cannot confuse siblings. Without an
                // id, keep the stable MAC (the private subnet needs no uniqueness
                // and a restore keeps the guest's ARP cache valid).
                if let Some(id) = ctx.clone_id {
                    cfg.guest_mac = flint_vmnet::mac_for_clone(id);
                }
                let (handle, backend, rx) = flint_net::start(cfg)?;
                ctx.user_net = Some(handle);
                wire_net_device(mgr, &mode, ctx, backend, rx)?;
            }
            NetMode::Vmnet(socket) => {
                let path = socket.unwrap_or_else(default_socket_path);
                // start() already returns an io::Error carrying the install hint.
                let mac = ctx.clone_id.map(flint_vmnet::mac_for_clone);
                let (backend, rx) = flint_vmnet::SocketVmnetBackend::start_with_mac(&path, mac)?;
                wire_net_device(mgr, &mode, ctx, backend, rx)?;
            }
            NetMode::None => {
                if matches!(&mode, Mode::Restore(_)) {
                    return Err(io::Error::other(
                        "snapshot contains virtio-net: pass --net (user|socket_vmnet) to wire it",
                    ));
                }
            }
        }
    }

    // virtio-vsock — present iff a uds base was provided (boot) or a record exists (restore).
    let want_vsock = match &mode {
        Mode::Boot => ctx.vsock_uds.is_some(),
        Mode::Restore(recs) => recs.iter().any(|r| r.id == "vsock"),
    };
    if want_vsock {
        let uds = ctx
            .vsock_uds
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("ignition-vsock"));
        let mem = ctx.guest_ram();
        let vsock_dev = VsockDevice::new(uds);
        if let Some(h) = place(mgr, &mode, "vsock", layout::MMIO_WINDOW, move |irq| {
            VirtioMmio::new("vsock", Box::new(vsock_dev), mem, irq)
        })? {
            ctx.vsock_mmio = Some(h);
        }
    }

    // virtio-fs shares — one device per share, id "virtio-fs:<tag>".
    {
        let want_tags: Vec<String> = match &mode {
            Mode::Boot => ctx.shares.iter().map(|s| s.tag.clone()).collect(),
            Mode::Restore(recs) => recs
                .iter()
                .filter_map(|r| r.id.strip_prefix("virtio-fs:").map(str::to_string))
                .collect(),
        };
        for tag in want_tags {
            let share = ctx
                .shares
                .iter()
                .find(|s| s.tag == tag)
                .cloned()
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "snapshot contains virtio-fs share {tag:?}: pass --share {tag}=/host/path{} to restore it",
                        ""
                    ))
                })?;
            let dev = flint_devices::virtio::fs::VirtioFs::new(
                &share.tag,
                &share.host_path.to_string_lossy(),
                share.read_only,
                share.owner,
                flint_devices::virtio::fs::CachePolicy::Auto,
            )
            .map_err(|e| io::Error::other(format!("virtio-fs {}: {e}", share.tag)))?;
            let dev_id: &'static str =
                Box::leak(format!("virtio-fs:{}", share.tag).into_boxed_str());
            let mem = ctx.guest_ram();
            let tag_out = share.tag.clone();
            let host_out = share.host_path.clone();
            let ro_out = share.read_only;
            place::<VirtioMmio, _>(mgr, &mode, dev_id, layout::MMIO_WINDOW, move |irq| {
                VirtioMmio::new(dev_id, Box::new(dev), mem, irq)
            })?;
            let mode_txt = if ro_out { "read-only" } else { "read-write" };
            eprintln!(
                "virtio-fs: tag {tag_out} -> {} ({mode_txt})",
                host_out.display()
            );
        }
    }

    // virtio-gpu + virtio-input — only when a restore record exists (a snapshot
    // taken by the legacy --gui harness). flintvm-vmm is headless: frames go to a
    // NoopSink, and the input devices are rebuilt inert so their MMIO windows and
    // saved state line up. A fresh boot never wires a GPU.
    let want_gpu = match &mode {
        Mode::Boot => false,
        Mode::Restore(recs) => recs.iter().any(|r| r.id == "virtio-gpu"),
    };
    if want_gpu {
        let sink = Box::new(flint_devices::display::NoopSink);
        let mem = ctx.guest_ram();
        if let Some(h) =
            place::<VirtioMmio, _>(mgr, &mode, "virtio-gpu", layout::MMIO_WINDOW, move |irq| {
                VirtioMmio::new(
                    "virtio-gpu",
                    Box::new(flint_devices::virtio::gpu::VirtioGpu::new(
                        GPU_W, GPU_H, sink,
                    )),
                    mem,
                    irq,
                )
            })?
        {
            ctx.gpu_mmio = Some(h);
        }
        let mem_kbd = ctx.guest_ram();
        place::<VirtioMmio, _>(
            mgr,
            &mode,
            "virtio-keyboard",
            layout::MMIO_WINDOW,
            move |irq| {
                VirtioMmio::new(
                    "virtio-keyboard",
                    Box::new(flint_devices::virtio::input::VirtioInput::keyboard()),
                    mem_kbd,
                    irq,
                )
            },
        )?;
        let mem_tab = ctx.guest_ram();
        place::<VirtioMmio, _>(
            mgr,
            &mode,
            "virtio-tablet",
            layout::MMIO_WINDOW,
            move |irq| {
                VirtioMmio::new(
                    "virtio-tablet",
                    Box::new(flint_devices::virtio::input::VirtioInput::tablet(
                        GPU_W, GPU_H,
                    )),
                    mem_tab,
                    irq,
                )
            },
        )?;
    }

    Ok(())
}

struct SnapshotWiring {
    writer: SnapshotWriter,
    disk: Option<PathBuf>,
    host_usize: usize,
    ram_size: u64,
    gic: Arc<HvfGicV3>,
    frozen: Arc<FrozenDevices>,
    dirty: Option<DirtyTracker>,
}

fn install_snapshot_handler(manager: &mut Arc<VcpuManager>, w: SnapshotWiring) {
    let writer = Mutex::new(w.writer);
    manager.set_snapshot_handler(Box::new(move |checkpoints, name| {
        let result: io::Result<()> = w.frozen.with_saved(|devices| {
            // The rendezvous parks vCPUs; with_saved holds every device lock so
            // host RX/input threads cannot mutate RAM or IRQs during capture.
            let gic = w.gic.save_state().map_err(io::Error::other)?;
            let ram = unsafe {
                std::slice::from_raw_parts(w.host_usize as *const u8, w.ram_size as usize)
            };
            let disk = match &w.disk {
                Some(path) => path.clone(),
                None => {
                    let path =
                        std::env::temp_dir().join(format!("ignition-empty-disk-{}", process::id()));
                    fs::write(&path, b"")?;
                    path
                }
            };
            let config = VmConfig {
                mem_size: w.ram_size,
                vcpu_count: checkpoints.len() as u64,
            };
            let snap = VmSnapshot::new(config, checkpoints, devices);
            let pages = w.dirty.as_ref().map(DirtyTracker::pages);
            writer.lock().unwrap().write(
                name.as_deref(),
                &snap,
                ram,
                &gic,
                &disk,
                pages.as_deref(),
            )?;
            // Preserve the dirty set on any error. Clear only after publication
            // and successful reprotection, while all memory writers are stopped.
            if let Some(tracker) = &w.dirty {
                flint_hvf::vm_protect_memory(
                    layout::RAM_BASE,
                    w.ram_size,
                    (HV_MEMORY_READ | HV_MEMORY_EXEC) as u64,
                )
                .map_err(io::Error::other)?;
                tracker.drain();
            }
            Ok(())
        });
        result.map_err(|e| e.to_string())
    }));
}

/// How `cmdline` / `--cmdline` combines with flint's default kernel command line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CmdlineMode {
    /// Append extra args to flint's default cmdline (historical behaviour).
    #[default]
    Append,
    /// Use the supplied string verbatim, dropping flint's defaults.
    Replace,
}

/// `--config <file.json>` shape (PLAN.md "flintvm-vmm config"). Every field is
/// optional so a file can be partial and CLI flags fill the rest; the CLI always
/// wins over the file. Relative paths inside the file are resolved against the
/// config file's directory.
#[derive(Default, Deserialize)]
struct FileConfig {
    kernel: Option<PathBuf>,
    /// Kernel args: appended to flint's default cmdline, or the whole cmdline
    /// when `cmdline_mode` is `"replace"`.
    cmdline: Option<String>,
    #[serde(default)]
    cmdline_mode: CmdlineMode,
    rootfs: Option<PathBuf>,
    vcpus: Option<u64>,
    mem_mib: Option<u64>,
    vsock_uds: Option<PathBuf>,
    control: Option<PathBuf>,
    console_log: Option<PathBuf>,
    restore_from: Option<String>,
    net: Option<bool>,
    net_socket: Option<PathBuf>,
    /// Userspace-net port forwards, "HOST:GUEST" or "ADDR:HOST:GUEST".
    net_ports: Option<Vec<String>>,
    /// Override the host resolver guest DNS is forwarded to (port 53).
    net_dns: Option<String>,
    /// Set false to keep the guest static (no DHCP server).
    net_dhcp: Option<bool>,
    /// Egress policy: full | none | dev | llm | allow:<...>, a JSON object, or
    /// "@path" to a JSON file.
    net_policy: Option<String>,
    /// Allow the host LAN / link-local / metadata ranges in `full` mode.
    allow_lan: Option<bool>,
    /// Named-network membership file written by flintvmd.
    net_config: Option<PathBuf>,
    store: Option<PathBuf>,
    /// Stable per-clone identity; sets a deterministic virtio-net MAC.
    clone_id: Option<u64>,
    /// Host directory shares, "TAG=/host/path[:ro]" (relative paths resolve
    /// against the config file's directory).
    shares: Option<Vec<String>>,
    /// Guest-visible owner for shared files, "UID[:GID]" (default root).
    share_owner: Option<String>,
}

/// Resolve `p` against `base` when relative (config paths are relative to the
/// config file's directory).
fn resolve_against(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// Absolute form of `p`, resolving relative paths against `base`, then
/// canonicalizing the deepest existing ancestor so sandbox rules see the real
/// path (macOS: `/tmp` -> `/private/tmp`). The leaf itself may not exist yet.
fn absolutize_from(base: &Path, p: &Path) -> io::Result<PathBuf> {
    let abs = resolve_against(base, p);
    if let Ok(c) = fs::canonicalize(&abs) {
        return Ok(c);
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut out = c;
            for name in missing.iter().rev() {
                out.push(name);
            }
            return Ok(out);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                cur = parent;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("cannot make {} absolute", p.display()),
                ));
            }
        }
    }
}

/// Like [`path_or_exit`] for a file or socket of the VM: a symlink in its last component is not
/// resolved here, so that opening it can refuse the symlink.
fn keep_name_or_exit(flag: &str, p: &Path, base: &Path) -> PathBuf {
    let abs = resolve_against(base, p);
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => path_or_exit(flag, dir, base).join(name),
        _ => path_or_exit(flag, p, base),
    }
}

/// Make a path absolute or exit with a one-line error naming the flag and path.
fn path_or_exit(flag: &str, p: &Path, base: &Path) -> PathBuf {
    absolutize_from(base, p).unwrap_or_else(|e| {
        eprintln!("{flag} {}: {e}", p.display());
        process::exit(2);
    })
}

/// Like [`path_or_exit`], but the file must already exist (kernel, rootfs).
fn require_file_or_exit(flag: &str, p: &Path, base: &Path) -> PathBuf {
    let abs = path_or_exit(flag, p, base);
    if !abs.is_file() {
        eprintln!("{flag} {}: not found", p.display());
        process::exit(2);
    }
    abs
}

/// Like [`require_file_or_exit`], keeping the name of the VM's own disk.
fn require_disk_or_exit(flag: &str, p: &Path, base: &Path) -> PathBuf {
    require_file_or_exit(flag, p, base);
    keep_name_or_exit(flag, p, base)
}

/// Create the parent directory if needed, then return the absolute path (for
/// socket/log outputs whose leaf is created later).
fn prepare_parent(flag: &str, p: &Path, base: &Path) -> PathBuf {
    let abs = resolve_against(base, p);
    if let Some(parent) = abs.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = fs::create_dir_all(parent)
    {
        eprintln!(
            "{flag} {}: cannot create {}: {e}",
            p.display(),
            parent.display()
        );
        process::exit(2);
    }
    keep_name_or_exit(flag, p, base)
}

/// Create the directory itself if needed, then return the absolute path.
fn prepare_dir(flag: &str, p: &Path, base: &Path) -> PathBuf {
    let abs = resolve_against(base, p);
    if let Err(e) = fs::create_dir_all(&abs) {
        eprintln!("{flag} {}: cannot create: {e}", p.display());
        process::exit(2);
    }
    path_or_exit(flag, p, base)
}

fn load_file_config(path: &Path) -> FileConfig {
    let abs = fs::canonicalize(path).unwrap_or_else(|e| {
        eprintln!("--config {}: {e}", path.display());
        process::exit(2);
    });
    let bytes = fs::read(&abs).unwrap_or_else(|e| {
        eprintln!("--config {}: {e}", path.display());
        process::exit(2);
    });
    let mut cfg: FileConfig = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        eprintln!("--config parse {}: {e}", path.display());
        process::exit(2);
    });
    let base = abs.parent().unwrap_or(Path::new("/"));
    let fix = |p: &mut Option<PathBuf>| {
        if let Some(v) = p {
            *v = resolve_against(base, v);
        }
    };
    fix(&mut cfg.kernel);
    fix(&mut cfg.rootfs);
    fix(&mut cfg.vsock_uds);
    fix(&mut cfg.control);
    fix(&mut cfg.console_log);
    fix(&mut cfg.net_socket);
    fix(&mut cfg.store);
    if let Some(shares) = &mut cfg.shares {
        for spec in shares.iter_mut() {
            if let Some((tag, rest)) = spec.split_once('=') {
                let (path, ro) = match rest.strip_suffix(":ro") {
                    Some(p) => (p, ":ro"),
                    None => (rest, ""),
                };
                let p = Path::new(path);
                if !p.is_absolute() {
                    let abs = resolve_against(base, p);
                    *spec = format!("{tag}={}{ro}", abs.display());
                }
            }
        }
    }
    cfg
}

/// One machine-readable line on stderr (flintvmd parses these; diagnostics remain
/// free-form). Used for "running" and "exit".
fn emit_event(v: serde_json::Value) {
    eprintln!("{v}");
}

/// Emit `{"event":"running",...}` once the first vCPU has actually registered
/// (the socket/setup exist earlier, but guest code is not executing until then).
fn spawn_running_event(
    manager: Arc<flint_vmm::vstate::vcpu_manager::VcpuManager>,
    restored: bool,
    start: std::time::Instant,
) {
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !manager.has_vcpus() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        emit_event(serde_json::json!({
            "event": "running",
            "restored": restored,
            "ms": start.elapsed().as_millis() as u64,
        }));
    });
}

/// Set by the SIGTERM/SIGINT handler (the only async-signal-safe action).
static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn signal_stop_handler(_sig: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::Release);
}

/// SIGTERM/SIGINT take the same clean path as control `stop`: the handler only
/// flips an atomic; this watcher thread then broadcasts the vCPU exit and sets the
/// shutdown flag, so the run loop returns, the instance dir is removed, and the
/// exit event is emitted.
fn install_signal_watch(
    manager: &Arc<flint_vmm::vstate::vcpu_manager::VcpuManager>,
    stop_requested: &Arc<AtomicBool>,
) {
    // SAFETY: the handler performs only an atomic store (async-signal-safe).
    unsafe {
        libc::signal(
            libc::SIGTERM,
            signal_stop_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            signal_stop_handler as *const () as libc::sighandler_t,
        );
    }
    let mgr = manager.clone();
    let stop = stop_requested.clone();
    std::thread::spawn(move || {
        while !SIGNAL_STOP.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        stop.store(true, Ordering::Release);
        mgr.request_stop();
    });
}

fn print_usage(bin: &str) {
    println!(
        "flintvm-vmm {} (flintvm microVM monitor, HVF)",
        env!("CARGO_PKG_VERSION")
    );
    println!(
        "usage: {bin} [--config <file.json>] [--smp N] [--mem MiB] [--net [user|socket_vmnet|none]] [--net-policy SPEC|@FILE] [--allow-lan] [--net-config <path>] [--port HOST:GUEST] [--net-socket <path>] [--vsock-uds <path>] [--control-sock <path>] [--console-log <path>] [--store <dir>] [--name <name>] [--clone-id N] [--share TAG=/host/path[:ro]] [--share-owner UID[:GID]] [--cmdline <str> | --append <str>] [--force] [--track-dirty] [--no-sandbox] [--no-reseed] <kernel-Image> [rootfs-disk]"
    );
    println!(
        "   or: {bin} --restore <snapshot> [--store <dir>] [--vsock-uds <path>] [--control-sock <path>]"
    );
    println!("   or: {bin} --config <file.json>");
    println!();
    println!("Control socket ops: info, pause, resume, snapshot (with a name), stop.");
    println!(
        "Readiness: one JSON line on stderr: {{\"event\":\"running\",...}} / {{\"event\":\"exit\",...}}."
    );
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let process_start = std::time::Instant::now();

    let args: Vec<String> = env::args().collect();
    if args.iter().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("flintvm-vmm {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().skip(1).any(|a| a == "--help" || a == "-h") {
        print_usage(&args[0]);
        return;
    }
    // Parse `--smp N` (default 1, capped at 8); kernel/rootfs stay positional.
    // Cap matches the FDT/GIC sizing we exercise; raise if a guest needs more.
    const MAX_VCPUS: u64 = 8;
    let mut smp: Option<u64> = None;
    let mut mem_mib: Option<u64> = None;
    let mut net_mode = NetMode::None;
    let mut net_forwards: Vec<PortForward> = Vec::new();
    let mut net_dns: Option<std::net::Ipv4Addr> = None;
    let mut net_dhcp = true;
    let mut net_policy: Option<String> = None;
    let mut net_allow_lan = false;
    let mut net_config_path: Option<PathBuf> = None;
    let mut vsock_uds: Option<PathBuf> = None;
    let mut store: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut force = false;
    let mut no_sandbox = false;
    let mut no_reseed = false;
    let mut track_dirty = false;
    let mut restore_name: Option<String> = None;
    let mut control_sock: Option<PathBuf> = None;
    let mut console_log: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut append: Option<String> = None;
    let mut cmdline: Option<String> = None;
    let mut clone_id: Option<u64> = None;
    let mut share_specs: Vec<String> = Vec::new();
    let mut share_owner_arg: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--smp" => {
                let n = it
                    .next()
                    .expect("--smp needs a value")
                    .parse::<u64>()
                    .expect("--smp value must be a number");
                assert!(
                    (1..=MAX_VCPUS).contains(&n),
                    "--smp must be 1..={MAX_VCPUS}"
                );
                smp = Some(n);
            }
            "--mem" => {
                let n = it
                    .next()
                    .expect("--mem needs a value")
                    .parse::<u64>()
                    .expect("--mem value must be a number (MiB)");
                assert!((1..=65536).contains(&n), "--mem must be 1..=65536 MiB");
                mem_mib = Some(n);
            }
            "--net" => {
                // Bare `--net` means the zero-setup userspace stack. An explicit
                // mode may follow as a separate token or as --net=user.
                let mode = match it.clone().next().map(String::as_str) {
                    Some(m @ ("user" | "socket_vmnet" | "vmnet" | "none")) => {
                        it.next();
                        Some(m.to_string())
                    }
                    _ => None,
                };
                net_mode = match mode.as_deref() {
                    Some("socket_vmnet") | Some("vmnet") => NetMode::Vmnet(None),
                    Some("none") => NetMode::None,
                    _ => NetMode::User,
                };
            }
            other if other.starts_with("--net=") => {
                net_mode = match &other["--net=".len()..] {
                    "user" => NetMode::User,
                    "socket_vmnet" | "vmnet" => NetMode::Vmnet(None),
                    "none" => NetMode::None,
                    m => {
                        eprintln!("--net: unknown mode {m:?} (use user|socket_vmnet|none)");
                        process::exit(2);
                    }
                };
            }
            "--port" => {
                let v = it.next().expect("--port needs HOST:GUEST");
                match PortForward::parse(&v) {
                    Ok(f) => net_forwards.push(f),
                    Err(e) => {
                        eprintln!("{e}");
                        process::exit(2);
                    }
                }
            }
            "--net-dns" => {
                let v = it.next().expect("--net-dns needs an IP");
                net_dns = Some(v.parse().unwrap_or_else(|e| {
                    eprintln!("--net-dns: bad IP {v:?}: {e}");
                    process::exit(2)
                }));
            }
            "--no-net-dhcp" => net_dhcp = false,
            "--net-policy" => {
                net_policy = Some(
                    it.next()
                        .expect("--net-policy needs full|none|dev|llm|allow:<...>|JSON|@file")
                        .to_string(),
                );
            }
            "--allow-lan" => net_allow_lan = true,
            "--net-config" => {
                net_config_path =
                    Some(PathBuf::from(it.next().expect("--net-config needs a path")));
            }
            "--store" => {
                store = Some(PathBuf::from(it.next().expect("--store needs a path")));
            }
            "--name" => {
                name = Some(it.next().expect("--name needs a value").to_string());
            }
            "--force" => {
                force = true;
            }
            "--no-sandbox" => {
                no_sandbox = true;
            }
            "--no-reseed" => {
                no_reseed = true;
            }
            "--track-dirty" => {
                track_dirty = true;
            }
            "--net-socket" => {
                net_mode = NetMode::Vmnet(Some(PathBuf::from(
                    it.next().expect("--net-socket needs a path"),
                )));
            }
            "--vsock-uds" => {
                let v = it.next().expect("--vsock-uds needs a path");
                vsock_uds = Some(PathBuf::from(v));
            }
            "--control-sock" => {
                control_sock = Some(PathBuf::from(
                    it.next().expect("--control-sock needs a path"),
                ));
            }
            "--console-log" => {
                console_log = Some(PathBuf::from(
                    it.next().expect("--console-log needs a path"),
                ));
            }
            "--config" => {
                config_path = Some(PathBuf::from(it.next().expect("--config needs a path")));
            }
            "--restore" => {
                restore_name = Some(
                    it.next()
                        .expect("--restore needs a snapshot name")
                        .to_string(),
                );
            }
            "--append" => {
                append = Some(it.next().expect("--append needs a string").to_string());
            }
            "--cmdline" => {
                cmdline = Some(it.next().expect("--cmdline needs a string").to_string());
            }
            "--share" => {
                share_specs.push(
                    it.next()
                        .expect("--share needs TAG=/host/path[:ro]")
                        .to_string(),
                );
            }
            "--share-owner" => {
                share_owner_arg = Some(
                    it.next()
                        .expect("--share-owner needs UID[:GID]")
                        .to_string(),
                );
            }
            "--clone-id" => {
                let n = it
                    .next()
                    .expect("--clone-id needs a number")
                    .parse::<u64>()
                    .expect("--clone-id value must be a number");
                clone_id = Some(n);
            }
            other if other.starts_with('-') => {
                eprintln!("unknown flag: {other}");
                process::exit(2);
            }
            other => positionals.push(other.to_string()),
        }
    }

    if cmdline.is_some() && append.is_some() {
        eprintln!(
            "use either --cmdline (replace the cmdline) or --append (append to it), not both"
        );
        process::exit(2);
    }
    let cwd = env::current_dir().unwrap_or_else(|e| {
        eprintln!("cannot determine current directory: {e}");
        process::exit(2);
    });

    // Config file first, then explicit CLI flags, then hard defaults. Every path
    // is made absolute before it reaches the sandbox (Seatbelt needs real paths)
    // and output parents are created so relative flags like `--store st` work.
    let cfg = config_path
        .as_deref()
        .map(load_file_config)
        .unwrap_or_default();
    let smp = smp.or(cfg.vcpus).unwrap_or(1);
    assert!(
        (1..=MAX_VCPUS).contains(&smp),
        "--smp/vcpus must be 1..={MAX_VCPUS}"
    );
    let mem_mib = mem_mib.or(cfg.mem_mib).unwrap_or(512);
    assert!(
        (1..=65536).contains(&mem_mib),
        "--mem/mem_mib must be 1..=65536 MiB"
    );
    let ram_size: u64 = mem_mib << 20; // MiB -> bytes
    // Network: CLI flags win over the config file. `net: true` in a config means
    // the zero-setup userspace stack unless a socket_vmnet path is given.
    let mut net_mode = match net_mode {
        NetMode::None => match (cfg.net.unwrap_or(false), cfg.net_socket) {
            (_, Some(socket)) => NetMode::Vmnet(Some(path_or_exit("--net-socket", &socket, &cwd))),
            (true, None) => NetMode::User,
            (false, None) => NetMode::None,
        },
        NetMode::Vmnet(Some(p)) => NetMode::Vmnet(Some(path_or_exit("--net-socket", &p, &cwd))),
        cli => cli,
    };
    if let Some(specs) = &cfg.net_ports {
        for spec in specs {
            match PortForward::parse(spec) {
                Ok(f) => net_forwards.push(f),
                Err(e) => {
                    eprintln!("config net_ports: {e}");
                    process::exit(2);
                }
            }
        }
    }
    if net_dns.is_none() {
        if let Some(dns) = &cfg.net_dns {
            net_dns = Some(dns.parse().unwrap_or_else(|e| {
                eprintln!("config net_dns: bad IP {dns:?}: {e}");
                process::exit(2)
            }));
        }
    }
    if let Some(dhcp) = cfg.net_dhcp {
        net_dhcp = dhcp;
    }
    if net_policy.is_none() {
        net_policy = cfg.net_policy.clone();
    }
    if net_config_path.is_none() {
        net_config_path = cfg
            .net_config
            .as_deref()
            .map(|p| path_or_exit("config net_config", p, &cwd));
    }
    if net_config_path.is_some() {
        if matches!(net_mode, NetMode::None) {
            net_mode = NetMode::User;
        }
        if matches!(net_mode, NetMode::Vmnet(_)) {
            eprintln!("--net-config needs the userspace network stack (--net user)");
            process::exit(2);
        }
    }
    if cfg.allow_lan == Some(true) {
        net_allow_lan = true;
    }
    // A policy needs the userspace gateway; select it when no mode was given.
    if net_policy.is_some() && matches!(net_mode, NetMode::None) {
        net_mode = NetMode::User;
    }
    if net_policy.is_some() && matches!(net_mode, NetMode::Vmnet(_)) {
        eprintln!("--net-policy needs --net user; socket_vmnet has no policy engine");
        process::exit(2);
    }
    let policy = match &net_policy {
        Some(spec) => {
            let mut policy = flint_net::Policy::parse_arg(spec).unwrap_or_else(|e| {
                eprintln!("--net-policy: {e}");
                process::exit(2);
            });
            policy.allow_lan |= net_allow_lan;
            Some(policy)
        }
        None if net_allow_lan => {
            let mut policy = flint_net::Policy::full();
            policy.allow_lan = true;
            Some(policy)
        }
        None => None,
    };
    if !net_forwards.is_empty() && !matches!(net_mode, NetMode::User) {
        eprintln!(
            "--port/net_ports needs the userspace network stack: pass --net (built-in). \
             socket_vmnet port forwards are configured on the daemon."
        );
        process::exit(2);
    }

    let owner = parse_owner(
        share_owner_arg
            .as_deref()
            .or(cfg.share_owner.as_deref())
            .unwrap_or("0:0"),
    )
    .unwrap_or_else(|e| {
        eprintln!("--share-owner: {e}");
        process::exit(2);
    });
    let mut shares: Vec<Share> = Vec::new();
    for spec in cfg
        .shares
        .clone()
        .unwrap_or_default()
        .into_iter()
        .chain(share_specs)
    {
        let sh = parse_share(&spec, &cwd, owner).unwrap_or_else(|e| {
            eprintln!("{e}");
            process::exit(2);
        });
        if shares.iter().any(|s| s.tag == sh.tag) {
            eprintln!("--share: duplicate tag {:?}", sh.tag);
            process::exit(2);
        }
        shares.push(sh);
    }
    let clone_id = clone_id.or(cfg.clone_id);
    let cmdline_mode = if cmdline.is_some() {
        CmdlineMode::Replace
    } else if append.is_some() {
        CmdlineMode::Append
    } else {
        cfg.cmdline_mode
    };
    let cmdline_text = cmdline.or(append).or(cfg.cmdline);
    if cmdline_mode == CmdlineMode::Replace && cmdline_text.as_deref().unwrap_or("").is_empty() {
        eprintln!(
            "cmdline_mode=replace needs a non-empty cmdline (--cmdline or config \"cmdline\")"
        );
        process::exit(2);
    }

    // Named-network membership (optional): overlay IP, self names and the peer
    // directory. Parsed before the sandbox is applied.
    let overlay_cfg = match &net_config_path {
        Some(path) => {
            let text = fs::read_to_string(path).unwrap_or_else(|e| {
                eprintln!("--net-config {}: {e}", path.display());
                process::exit(2);
            });
            let parsed: flint_net::NetConfigFile =
                serde_json::from_str(&text).unwrap_or_else(|e| {
                    eprintln!("--net-config {}: {e}", path.display());
                    process::exit(2);
                });
            Some(
                flint_net::OverlayConfig::from_file(&parsed).unwrap_or_else(|e| {
                    eprintln!("--net-config: {e}");
                    process::exit(2);
                }),
            )
        }
        None => None,
    };

    // Build the userspace config once so the virtio device and the guest cmdline
    // agree. The guest MAC is stable unless a clone id selects a distinct one;
    // the gateway MAC is always stable (a restore keeps the guest's ARP cache
    // pointing at the same gateway).
    let user_net_cfg = if matches!(net_mode, NetMode::User) {
        let guest_mac = clone_id
            .map(flint_vmnet::mac_for_clone)
            .unwrap_or([0x02, 0x00, 0x00, 0x00, 0x00, 0x15]);
        let host_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
        let mut net_cfg = NetConfig::new(guest_mac, host_mac);
        net_cfg.forwards = net_forwards;
        net_cfg.dhcp = net_dhcp;
        if let Some(policy) = policy.clone() {
            net_cfg.policy = policy;
        }
        net_cfg.emit_denial_events = true;
        net_cfg.overlay = overlay_cfg;
        if let Some(dns) = net_dns {
            net_cfg.dns_server = Some(std::net::SocketAddrV4::new(dns, 53));
        }
        Some(net_cfg)
    } else {
        None
    };
    let net_cmdline = user_net_cfg.as_ref().map(|c| {
        format!(
            "flint.ip={}/{} flint.gw={} flint.dns={}",
            c.guest_ip, c.prefix_len, c.gateway_ip, c.dns_ip
        )
    });
    if cmdline_mode == CmdlineMode::Replace
        && net_cmdline.is_some()
        && !cmdline_text.as_deref().unwrap_or("").contains("flint.ip=")
    {
        eprintln!(
            "WARN: cmdline_mode=replace with a userspace network: add {} to the cmdline \
             or the guest will not configure eth0",
            net_cmdline.as_deref().unwrap_or("")
        );
    }
    let cmdline = final_cmdline(
        cmdline_mode,
        cmdline_text.as_deref(),
        net_cmdline.as_deref(),
    );

    let store = prepare_dir(
        "--store",
        &store
            .or(cfg.store)
            .unwrap_or_else(|| PathBuf::from("./vmstore")),
        &cwd,
    );
    let console_log = console_log
        .or(cfg.console_log)
        .map(|p| prepare_parent("--console-log", &p, &cwd));
    let vsock_uds = vsock_uds
        .or(cfg.vsock_uds)
        .map(|p| prepare_parent("--vsock-uds", &p, &cwd));
    let control_sock = control_sock
        .or(cfg.control)
        .map(|p| prepare_parent("--control-sock", &p, &cwd));

    let restore_name = restore_name.or(cfg.restore_from);
    let kernel_path = positionals
        .get(0)
        .map(PathBuf::from)
        .or(cfg.kernel)
        .map(|p| require_file_or_exit("kernel", &p, &cwd));
    let disk_path = positionals
        .get(1)
        .map(PathBuf::from)
        .or(cfg.rootfs)
        .map(|p| require_disk_or_exit("rootfs", &p, &cwd));

    // Restore path: skip normal boot entirely. `restore_from` in the config and
    // `--restore` are the same thing; the CLI wins.
    if let Some(rname) = restore_name {
        match run_restore(&RestoreArgs {
            store: &store,
            restore_name: &rname,
            name,
            force,
            track_dirty,
            vsock_uds,
            no_sandbox,
            no_reseed,
            net: net_mode,
            user_net_cfg,
            control_sock,
            console_log,
            clone_id,
            shares,
            process_start,
        }) {
            Ok(reason) => {
                emit_event(serde_json::json!({
                    "event": "exit",
                    "reason": reason,
                    "ms": process_start.elapsed().as_millis() as u64,
                }));
            }
            Err(e) => {
                eprintln!("\n[restore error: {e}]");
                emit_event(serde_json::json!({
                    "event": "exit",
                    "reason": "error",
                    "error": e.to_string(),
                    "ms": process_start.elapsed().as_millis() as u64,
                }));
                process::exit(1);
            }
        }
        return;
    }

    let Some(kernel_path) = kernel_path else {
        print_usage(&args[0]);
        process::exit(2);
    };

    // Capture the start instant as early as possible in the fresh-boot path so
    // the boot-timer measures total VM startup time, not just kernel load.
    let boot_start = process_start;
    let kernel_image = fs::read(&kernel_path).unwrap_or_else(|e| {
        eprintln!("read kernel {}: {e}", kernel_path.display());
        process::exit(2);
    });

    // Allocate guest RAM on the host.
    let host = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ram_size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert!(host != libc::MAP_FAILED, "mmap failed");
    let host_addr = host as u64;
    let ram: &mut [u8] =
        unsafe { std::slice::from_raw_parts_mut(host as *mut u8, ram_size as usize) };

    // Load the kernel; entry is where the vCPU's PC starts.
    let entry =
        kernel::load_kernel(ram, layout::RAM_BASE, &kernel_image).expect("load_kernel failed");

    // The FDT occupies the top FDT_MAX_SIZE of RAM; the kernel must stay below it.
    let fdt_addr = layout::fdt_addr(ram_size);
    let fdt_off = (fdt_addr - layout::RAM_BASE) as usize;

    // VM, then the in-kernel GIC (must be created before any vCPU).
    let mut vm = Vm::new().expect("hv_vm_create failed (entitlement?)");
    let gic = Arc::new(HvfGicV3::new(smp, layout::RAM_BASE).expect("hv_gic_create failed"));

    // Device manager: bump-allocates MMIO windows + SPIs, mints GIC IRQs.
    let mut mgr = DeviceManager::new(
        gic.clone(),
        layout::MMIO_BASE,
        layout::MMIO_LEN,
        layout::SPI_BASE,
        layout::SPI_COUNT,
    );

    // Create the dirty tracker (the shared Arc bitmap) BEFORE the DeviceContext so
    // every device GuestRam built in setup_devices reports its DMA writes into it
    // (GuestRam DirtySink). The actual write-protect (vm.protect_memory) is deferred
    // until AFTER vm.map_memory below: stage-2 protection requires the guest mapping
    // to exist, and the DTB is written into RAM after setup_devices. The tracker and
    // the protect step share one bitmap (DirtyTracker is Clone).
    let dirty_tracker: Option<DirtyTracker> = if track_dirty {
        let tracker = DirtyTracker::new(layout::RAM_BASE, ram_size);
        eprintln!(
            "dirty  : tracking armed ({} pages of {} bytes, RAM write-protected)",
            tracker.page_count(),
            flint_vmm::dirty::PAGE
        );
        Some(tracker)
    } else {
        None
    };

    let console_out = ConsoleOut::open(console_log.as_deref()).unwrap_or_else(|e| {
        eprintln!(
            "--console-log {}: {e}",
            console_log.as_ref().unwrap().display()
        );
        process::exit(2);
    });
    let mut ctx = DeviceContext {
        host: host as *mut u8,
        ram_size,
        disk: disk_path.clone(),
        vsock_uds: vsock_uds.clone(),
        net: net_mode.clone(),
        user_net_cfg: user_net_cfg.clone(),
        user_net: None,
        clone_id,
        shares,
        console: Some(console_out),
        serial: None,
        balloon_target: None,
        balloon: None,
        vsock_mmio: None,
        net_mmio: None,
        rx_stop: None,
        gpu_mmio: None,
        dirty: dirty_tracker
            .as_ref()
            .map(|t| std::sync::Arc::new(t.clone()) as std::sync::Arc<dyn DirtySink>),
    };
    setup_devices(&mut mgr, &mut ctx, Mode::Boot).expect("device setup failed");
    let serial = ctx.serial.clone().expect("serial device");
    let balloon_target = ctx.balloon_target.clone().expect("balloon target");
    let balloon = ctx.balloon.clone().expect("balloon device");
    if let Some(vsock_mmio) = ctx.vsock_mmio.clone() {
        spawn_vsock_reactor(vsock_mmio, ctx.vsock_uds.clone());
        eprintln!(
            "virtio-vsock: enabled (host uds base {})",
            ctx.vsock_uds.as_ref().unwrap().display()
        );
    }
    if let Some(dp) = &disk_path {
        eprintln!("virtio : /dev/vda backed by {}", dp.display());
    }
    match &ctx.net {
        NetMode::User => {
            let c = ctx.user_net_cfg.as_ref().expect("user net config");
            eprintln!(
                "virtio-net: userspace NAT, no root (guest {}/{} gw {} dns {})",
                c.guest_ip, c.prefix_len, c.gateway_ip, c.dns_ip
            );
            if let Some(net) = &ctx.user_net {
                let r: Vec<String> = net.resolvers().iter().map(|r| r.to_string()).collect();
                eprintln!("net    : DNS via host resolver {}", r.join(", "));
            }
            eprintln!("net    : policy {}", c.policy.summary());
            if c.policy.mode == flint_net::Mode::Allow {
                let shown: Vec<&str> = c
                    .policy
                    .domains
                    .iter()
                    .take(8)
                    .map(String::as_str)
                    .collect();
                if !shown.is_empty() {
                    let more = c.policy.domains.len().saturating_sub(shown.len());
                    eprintln!(
                        "net    : allow {}{}",
                        shown.join(", "),
                        if more > 0 {
                            format!(" (+{more} more)")
                        } else {
                            String::new()
                        }
                    );
                }
                if !c.policy.cidrs.is_empty() {
                    eprintln!(
                        "net    : cidrs {}",
                        c.policy
                            .cidrs
                            .iter()
                            .map(|x| x.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            for f in &c.forwards {
                eprintln!(
                    "net    : forward {}:{} -> guest:{}",
                    f.bind, f.host_port, f.guest_port
                );
            }
        }
        NetMode::Vmnet(_) => eprintln!("virtio-net: socket_vmnet daemon (shared/NAT)"),
        NetMode::None => {}
    }

    // Boot-timer: plain BusDevice at a fixed MMIO address (no FDT node, no SPI).
    // The guest writes magic byte 123 to signal userspace-reached; we log elapsed ms.
    mgr.add_fixed(
        layout::BOOT_TIMER_ADDR,
        0x1000,
        Arc::new(Mutex::new(BootTimer::new(boot_start))),
    )
    .expect("add boot_timer");

    // VMGenID: a 16-byte generation ID in its own page. Linux maps it through the
    // DT node and reseeds its CRNG when the interrupt fires after a clone. The SPI
    // is allocated last, after every device, so a restore allocates the same index.
    let (vmgenid_spi, _vmgenid_irq) = mgr.alloc_irq().expect("vmgenid SPI");
    let mut fdt_devices = mgr.fdt_devices();
    fdt_devices.push(fdt::FdtDevice::VmGenId(fdt::VmGenIdDev {
        addr: layout::VMGENID_ADDR,
        size: layout::VMGENID_SIZE,
        irq: vmgenid_spi,
    }));

    // Build and place the device tree.
    let cfg = FdtConfig {
        mem_base: layout::RAM_BASE,
        mem_size: ram_size,
        cpu_mpidrs: (0..smp).map(mpidr_for).collect(),
        cmdline: cmdline.clone(),
        devices: fdt_devices,
        gic: gic.fdt_info(),
        initrd: None,
    };
    let dtb = fdt::generate(&cfg).expect("fdt generate failed");
    assert!(fdt_off + dtb.len() <= ram.len(), "DTB does not fit in RAM");
    ram[fdt_off..fdt_off + dtb.len()].copy_from_slice(&dtb);

    // Map the populated RAM into the guest.
    vm.map_memory(host_addr, layout::RAM_BASE, ram_size)
        .expect("hv_vm_map failed");

    // VMGenID's page is mapped after RAM (HVF wants the main memory region in
    // place first; mapping it earlier fails with "error registering memory").
    setup_vmgenid_page(&mut vm).expect("vmgenid page");

    // Arm dirty-page tracking: write-protect all guest RAM (drop WRITE) so the
    // first guest write to each page traps as a DirtyFault. The shared tracker
    // bitmap (created above, before setup_devices, so device DMA marks it too) is
    // marked by every vCPU's run loop on fault and drained by the snapshot handler.
    // This protect step MUST run after vm.map_memory above.
    if dirty_tracker.is_some() {
        vm.protect_memory(
            layout::RAM_BASE,
            ram_size,
            (HV_MEMORY_READ | HV_MEMORY_EXEC) as u64,
        )
        .expect("write-protect guest RAM for dirty tracking");
    }

    // Diagnostics (stderr) so a silent boot is debuggable.
    let g = gic.fdt_info();
    eprintln!("== flint boot ==");
    eprintln!("kernel : {} bytes, entry={entry:#x}", kernel_image.len());
    eprintln!("dtb    : {} bytes @ {fdt_addr:#x}", dtb.len());
    eprintln!(
        "gic    : dist=[{:#x}, {:#x}] redist=[{:#x}, {:#x}]",
        g.dist_base, g.dist_size, g.redist_base, g.redist_size
    );
    eprintln!("cmdline: {cmdline}");
    eprintln!("--- guest console (stdout) ---");
    io::stderr().flush().ok();

    // Freeze the device set: transfers bus ownership to the run loop.
    let frozen = Arc::new(mgr.freeze());
    let bus = frozen.bus();

    // Build the VcpuManager and install the snapshot handler before run.
    let mut manager = VcpuManager::new(smp, bus);

    let write_name = name.clone().unwrap_or_else(names::generate);

    let rx_stop_reset = ctx.rx_stop.clone();
    let net_mmio_reset = ctx.net_mmio.clone();
    let gpu_handle = ctx.gpu_mmio.clone();

    install_snapshot_handler(
        &mut manager,
        SnapshotWiring {
            writer: SnapshotWriter {
                store: store.clone(),
                name: write_name.clone(),
                parent: None,
                restored_from: None,
                force,
            },
            disk: disk_path.clone(),
            host_usize: host as usize,
            ram_size,
            gic: gic.clone(),
            frozen: frozen.clone(),
            dirty: dirty_tracker.clone(),
        },
    );

    // Arm dirty tracking on the manager BEFORE it is cloned (set_dirty_config,
    // like set_snapshot_handler, needs sole Arc ownership). Each vCPU thread
    // then sets its dirty window and the run loop handles DirtyFault.
    if let Some(tracker) = &dirty_tracker {
        manager.set_dirty_config(DirtyConfig {
            base: layout::RAM_BASE,
            size: ram_size,
            tracker: tracker.clone(),
        });
    }

    // Install the checkpoint/reset handlers (Ctrl-A c / Ctrl-A r) BEFORE `manager`
    // is cloned (set_*_handler requires sole Arc ownership). Fresh boot seeds no
    // reset point: the user marks one with Ctrl-A c.
    install_reset_handlers(
        &mut manager,
        ResetWiring {
            host_usize: host as usize,
            ram_size,
            frozen: frozen.clone(),
            dirty: dirty_tracker.clone(),
            rx_stop: rx_stop_reset,
            net_mmio: net_mmio_reset,
            gpu: gpu_handle.clone(),
        },
    );

    // Raw terminal + host stdin reader for the interactive console. The guard
    // restores the terminal on drop (guest-initiated exit); the reader restores
    // it before process::exit on Ctrl-A x.
    let termios = TermiosGuard::new();
    spawn_stdin_reader(
        serial.clone(),
        termios.saved(),
        manager.clone(),
        balloon_target.clone(),
        balloon.clone(),
    );

    let stop_requested = Arc::new(AtomicBool::new(false));
    if let Some(ctl) = control_sock.clone() {
        spawn_control_listener(
            ctl,
            Arc::new(ControlCtx {
                manager: manager.clone(),
                info: ControlInfo {
                    vcpus: smp,
                    mem_mib,
                    restored_from: None,
                    store: store.clone(),
                    write_name: write_name.clone(),
                    clone_id,
                },
                stop_requested: stop_requested.clone(),
                net_policy: ctx.user_net.as_ref().map(|n| n.policy()),
                net_stats: ctx.user_net.as_ref().map(|n| n.stats_handle()),
                net_directory: ctx.user_net.as_ref().and_then(|n| n.overlay_directory()),
            }),
        );
    }
    install_signal_watch(&manager, &stop_requested);
    eprintln!(
        "--- console attached (quit: Ctrl-A x, snapshot: Ctrl-A s, balloon: Ctrl-A b, checkpoint: Ctrl-A c, reset: Ctrl-A r), {smp} vCPU(s) ---"
    );
    eprintln!(
        "--- snapshots will be saved as '{write_name}' under {} ---",
        store.display()
    );

    // Jail the VMM before running guest code. Reads of kernel/rootfs are already
    // done or held; writes must stay open for snapshot-on-demand to the store.
    let sb_protected = protected_files(console_log.as_deref(), disk_path.as_deref());
    let console_parent = console_log
        .as_ref()
        .and_then(|p| p.parent().map(PathBuf::from));
    let mut sb_readable: Vec<PathBuf> = [Some(kernel_path.clone()), disk_path.clone()]
        .into_iter()
        .flatten()
        .collect();
    let mut sb_writable: Vec<PathBuf> = [
        Some(store.clone()),
        Some(std::env::temp_dir()),
        vsock_uds
            .as_ref()
            .and_then(|u| u.parent().map(PathBuf::from)),
        console_parent,
    ]
    .into_iter()
    .flatten()
    .collect();
    for sh in &ctx.shares {
        sb_readable.push(sh.host_path.clone());
        if !sh.read_only {
            sb_writable.push(sh.host_path.clone());
        }
    }
    let mut sb_sockets = own_socket_dirs(vsock_uds.as_deref(), control_sock.as_deref());
    if let Some(ov) = user_net_cfg.as_ref().and_then(|c| c.overlay.as_ref()) {
        let (own, network) = overlay_socket_dirs(&ov.peer_sock);
        sb_writable.extend(own);
        sb_sockets.push(network);
    }
    let sb_paths = flint_sandbox::SandboxPaths {
        readable: sb_readable,
        writable: sb_writable,
        protected: sb_protected,
        // The userspace NAT gateway necessarily opens host sockets (that is the
        // feature); every other mode keeps the VMM off the network.
        unix_sockets: sb_sockets,
        allow_network: user_net_cfg.is_some(),
    };
    apply_or_exit(&sb_paths, no_sandbox);

    spawn_running_event(manager.clone(), false, process_start);

    // Run. Earlycon + virtio MMIO exits are dispatched through the bus.
    let run = manager.run(entry, fdt_addr);
    let reason = match &run {
        Ok(()) => {
            eprintln!("\n[vcpus exited cleanly]");
            if stop_requested.load(Ordering::Acquire) {
                "stopped"
            } else {
                "guest_shutdown"
            }
        }
        Err(e) => {
            eprintln!("\n[vcpu error: {e}]");
            "error"
        }
    };
    emit_event(serde_json::json!({
        "event": "exit",
        "reason": reason,
        "ms": process_start.elapsed().as_millis() as u64,
    }));
    if run.is_err() {
        process::exit(1);
    }
}

/// The normal-boot kernel command line, optionally with extra args appended
/// (`--append`). Used to pass e.g. `init=/sbin/overlay-init` for the overlay-root
/// browser rootfs. Absent `--append` reproduces `layout::default_cmdline()`.
fn build_cmdline(append: Option<&str>, net: Option<&str>) -> String {
    let mut cmd = layout::default_cmdline();
    if let Some(net) = net.filter(|n| !n.is_empty()) {
        cmd.push(' ');
        cmd.push_str(net);
    }
    if let Some(extra) = append.filter(|e| !e.is_empty()) {
        cmd.push(' ');
        cmd.push_str(extra);
    }
    cmd
}

/// The cmdline placed in the FDT. `Replace` uses the supplied text verbatim
/// (the caller owns console=/root=); `Append` keeps flint's defaults and appends.
fn final_cmdline(mode: CmdlineMode, text: Option<&str>, net: Option<&str>) -> String {
    match mode {
        CmdlineMode::Append => build_cmdline(text, net),
        // Replace: the caller owns the whole cmdline, including any flint.ip=
        // network settings (a warning is emitted when user net is configured).
        CmdlineMode::Replace => text.unwrap_or("").to_string(),
    }
}

/// Dedicated guest vsock port the vmid reseed listener (socat) binds.
const VMID_PORT: u32 = 9000;

/// Fill `buf` with host CSPRNG bytes. `getentropy` fills fully or fails; on the
/// unexpected failure path, fall back to /dev/urandom.
fn host_random(buf: &mut [u8]) {
    let rc = unsafe { libc::getentropy(buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if rc != 0 {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let _ = f.read_exact(buf);
        }
    }
}

/// Map a 4 KiB host page for the VMGenID generation ID and seed it with random
/// bytes. The page is mapped at a fixed GPA outside guest RAM, so restoring does
/// not need to touch the snapshot: the restore hook rewrites it.
fn setup_vmgenid_page(vm: &mut Vm) -> io::Result<usize> {
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            layout::VMGENID_PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return Err(io::Error::other("mmap vmgenid page failed"));
    }
    refresh_vmgenid(page as usize);
    vm.map_memory(page as u64, layout::VMGENID_ADDR, layout::VMGENID_PAGE)
        .map_err(|e| io::Error::other(format!("hv_vm_map vmgenid: {e}")))?;
    Ok(page as usize)
}

/// Overwrite the 16-byte generation ID with fresh host randomness. Called at
/// boot and again for every restore/clone before its interrupt is raised.
fn refresh_vmgenid(host: usize) {
    let mut id = [0u8; layout::VMGENID_SIZE as usize];
    host_random(&mut id);
    // SAFETY: `host` points at the 4 KiB VMGenID page, mapped for the process.
    unsafe {
        std::ptr::copy_nonoverlapping(id.as_ptr(), host as *mut u8, id.len());
    }
}

/// Build the 37-byte vmid frame: magic "VMID" | version 0x01 | 32-byte seed.
fn build_reseed_msg(seed: &[u8; 32]) -> [u8; 37] {
    let mut msg = [0u8; 37];
    msg[..4].copy_from_slice(b"VMID");
    msg[4] = 0x01;
    msg[5..].copy_from_slice(seed);
    msg
}

/// One attempt: open the control UDS, CONNECT to the guest vmid port, await the
/// `OK <host_port>` ack, then write the seed frame. Returns true on a clean push.
fn try_push(uds: &Path, msg: &[u8]) -> bool {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let mut s = match UnixStream::connect(uds) {
        Ok(s) => s,
        Err(_) => return false,
    };
    s.set_read_timeout(Some(Duration::from_millis(300))).ok();
    s.set_write_timeout(Some(Duration::from_millis(300))).ok();
    if s.write_all(format!("CONNECT {VMID_PORT}\n").as_bytes())
        .is_err()
    {
        return false;
    }
    // The muxer emits "OK <host_port>\n" once the guest listener RESPONDs.
    let mut ack = Vec::new();
    let mut tmp = [0u8; 64];
    loop {
        match s.read(&mut tmp) {
            Ok(0) => return false,
            Ok(n) => {
                ack.extend_from_slice(&tmp[..n]);
                if ack.contains(&b'\n') {
                    break;
                }
                if ack.len() > 128 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    if !ack.starts_with(b"OK ") {
        return false;
    }
    if s.write_all(msg).is_err() {
        return false;
    }
    // The agent-side reseed listener replies "OK\n" only after both
    // RNDADDENTROPY and RNDRESEEDCRNG succeeded; wait for that confirmation
    // instead of assuming a successful write means the kernel reseeded.
    let mut reply = Vec::new();
    let mut b = [0u8; 32];
    loop {
        match s.read(&mut b) {
            Ok(0) => return false,
            Ok(n) => {
                reply.extend_from_slice(&b[..n]);
                if reply.contains(&b'\n') {
                    break;
                }
                if reply.len() > 32 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    reply.starts_with(b"OK")
}

/// Best-effort: push a fresh CRNG seed to the guest after restore so sibling
/// clones diverge. Retries until the in-guest listener answers (it resumes only
/// once the restored vCPUs run and the scheduler reschedules socat), then WARNs.
fn reseed_guest(uds: &Path) {
    use std::time::Duration;

    let mut seed = [0u8; 32];
    host_random(&mut seed);
    let msg = build_reseed_msg(&seed);

    for _ in 0..30 {
        if try_push(uds, &msg) {
            eprintln!("vmid: pushed fresh CRNG seed to guest (vsock port {VMID_PORT}, confirmed)");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "WARN: vmid reseed push failed (guest listener never answered); clone \
         shares restored CRNG state until the kernel reseeds"
    );
}

/// Inputs for the restore path (a struct because there are many).
struct RestoreArgs<'a> {
    store: &'a Path,
    restore_name: &'a str,
    name: Option<String>,
    force: bool,
    track_dirty: bool,
    vsock_uds: Option<PathBuf>,
    no_sandbox: bool,
    no_reseed: bool,
    net: NetMode,
    user_net_cfg: Option<NetConfig>,
    control_sock: Option<PathBuf>,
    console_log: Option<PathBuf>,
    clone_id: Option<u64>,
    shares: Vec<Share>,
    /// Process start (for the readiness/exit event `ms` fields).
    process_start: std::time::Instant,
}

/// Restore a (possibly diff-chained) base snapshot from
/// `<store>/snapshots/<restore_name>/` and resume the guest. `restore_name` is the
/// LEAF of the chain; the chain is resolved root..leaf, the root's whole-RAM image
/// is cloned + mmap'd, every Diff layer is overlaid in order, and the vCPU/GIC/device
/// state of the LEAF is restored. Does NOT load a kernel, generate an FDT, or call
/// set_initial_state — the running kernel + DTB are already in the reassembled RAM.
/// The socket_vmnet daemon socket: `--net-socket` wins, else $IGN_VMNET_SOCKET,
/// else the Homebrew default.
fn default_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("IGN_VMNET_SOCKET") {
        return PathBuf::from(p);
    }
    PathBuf::from("/opt/homebrew/var/run/socket_vmnet")
}

fn run_restore(a: &RestoreArgs) -> io::Result<&'static str> {
    let store = a.store;
    let restore_name = a.restore_name;
    let name = a.name.clone();
    let force = a.force;
    let track_dirty = a.track_dirty;
    let vsock_uds = a.vsock_uds.clone();
    let no_sandbox = a.no_sandbox;
    let no_reseed = a.no_reseed;
    let net = a.net.clone();
    let user_net_cfg = a.user_net_cfg.clone();
    let control_sock = a.control_sock.clone();
    let console_log = a.console_log.clone();
    let clone_id = a.clone_id;
    let shares = a.shares.clone();
    let process_start = a.process_start;
    // Host-side restore clock: chain resolution + mmap + diff overlay + GIC/device/vCPU
    // state restore, up to handing the guest to the run loop. The boot-timer device
    // can't measure restore (the guest's init does not re-run), so this is the
    // restore analog of `Guest-boot-time`.
    let restore_start = std::time::Instant::now();

    // 1. Resolve the immutable diff chain root..leaf. resolve_chain rejects a missing
    //    parent layer and a cycle. Validate the shape: chain[0] must be the Full root,
    //    every later layer a Diff, and all layers must agree on mem_size.
    let chain = snapshot::resolve_chain(store, restore_name)?;
    let root = &chain[0];
    if root.snapshot_type != snapshot::SnapshotType::Full {
        return Err(io::Error::other(format!(
            "chain root '{}' is not a Full snapshot (got {:?})",
            root.name, root.snapshot_type
        )));
    }
    let mem_size = root.mem_size;
    for m in &chain[1..] {
        if m.snapshot_type != snapshot::SnapshotType::Diff {
            return Err(io::Error::other(format!(
                "non-root layer '{}' is not a Diff snapshot (got {:?})",
                m.name, m.snapshot_type
            )));
        }
        if m.mem_size != mem_size {
            return Err(io::Error::other(format!(
                "layer '{}' mem_size {} != root mem_size {mem_size}",
                m.name, m.mem_size
            )));
        }
    }
    let t_chain = restore_start.elapsed();

    // The LEAF carries the vCPU/GIC/device state to resume from. read_snapshot
    // version-guards (check_version) the leaf's vmstate.json, so we validate v3 here;
    // each overlaid Diff layer's own manifest was validated by resolve_chain.
    let leaf = chain.last().expect("resolve_chain returns >= 1 layer");
    let leaf_dir = snapshot::base_dir(store, &leaf.name);
    let (snap, gic_blob, leaf_paths) = snapshot::read_snapshot(&leaf_dir)?;
    if snap.config.mem_size != mem_size {
        return Err(io::Error::other(format!(
            "leaf vmstate mem_size {} != chain mem_size {mem_size}",
            snap.config.mem_size
        )));
    }

    // The ROOT's whole-RAM image is the base we clone + map. Validate its length.
    let root_dir = snapshot::base_dir(store, &root.name);
    let root_paths = snapshot::paths(&root_dir);
    let base_len = fs::metadata(&root_paths.memory)?.len();
    if base_len != mem_size {
        return Err(io::Error::other(format!(
            "root memory.bin length {base_len} != mem_size {mem_size}"
        )));
    }
    let t_read = restore_start.elapsed();

    // Per-restore instance dir: CoW clones of the immutable base live here, so the
    // running guest never writes back into the base. (A later task moves this under the store.)
    let inst_dir = snapshot::instance_dir(store, restore_name, process::id());
    let _ = fs::remove_dir_all(&inst_dir);
    fs::create_dir_all(&inst_dir)?;
    let t_clone = restore_start.elapsed();

    // 2. Map the shared, immutable base memory.bin MAP_PRIVATE as guest RAM:
    //    guest writes copy-on-write to anonymous pages (the base is never
    //    modified), and every restore maps the SAME base vnode, so its page
    //    cache stays warm across launches. No per-instance memory clone.
    let basef = snapshot::open_private(&root_paths.memory, fs::OpenOptions::new().read(true))?;
    // Discover the sparse file's allocated extents before closing the fd. We
    // prefetch these into the page cache with MADV_WILLNEED, overlapped with
    // VM/GIC/device setup, so the guest's first touches don't pay one random
    // cold disk read per 16 KiB fault. Existing v3 snapshots work unchanged:
    // SEEK_DATA/SEEK_HOLE reads the layout already on disk. Any failure here is
    // non-fatal; restore falls back to the previous lazy-fault path.
    let mut root_extents = match flint_vmm::memory_prefetch::data_extents(&basef, mem_size) {
        Ok(extents) => extents,
        Err(e) => {
            log::debug!("snapshot memory extent scan failed: {e}");
            Vec::new()
        }
    };
    let host = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mem_size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE,
            basef.as_raw_fd(),
            0,
        )
    };
    if host == libc::MAP_FAILED {
        return Err(io::Error::other("mmap of base memory.bin failed"));
    }
    drop(basef); // the mapping keeps the underlying file alive after the fd closes
    let host_addr = host as u64;
    let t_mmap = restore_start.elapsed();
    let start_prefetch =
        |extents: Vec<flint_vmm::memory_prefetch::Extent>| -> Option<flint_vmm::memory_prefetch::PrefetchHandle> {
            if extents.is_empty() {
                None
            } else {
                Some(flint_vmm::memory_prefetch::prefetch_async(
                    &root_paths.memory,
                    mem_size as usize,
                    extents,
                    flint_vmm::memory_prefetch::PREFETCH_THREADS,
                ))
            }
        };
    // Single-layer (full) snapshot: start prefetching immediately so it
    // overlaps the VM/GIC/device setup below. Diff chains write into the
    // mapping in step 2b, so they start prefetch after the overlay instead.
    let mut prefetch = if chain.len() == 1 {
        start_prefetch(std::mem::take(&mut root_extents))
    } else {
        None
    };

    // 2b. Overlay each Diff layer in order onto the MAP_PRIVATE mapping. Writes
    //     copy-on-write to private anon pages (the base file stays immutable),
    //     so every stored layer — root and diffs — stays byte-for-byte immutable.
    //     Done BEFORE the vCPUs run so the guest sees the fully reassembled RAM.
    if chain.len() > 1 {
        let ram_overlay: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(host as *mut u8, mem_size as usize) };
        for m in &chain[1..] {
            let d = snapshot::base_dir(store, &m.name);
            let (idx, packed) = snapshot::read_diff_pages(&d)?;
            snapshot::apply_diff(ram_overlay, &idx, &packed)?;
        }
        eprintln!(
            "[restore] reassembled chain: root '{}' + {} diff layer(s) -> leaf '{}'",
            root.name,
            chain.len() - 1,
            leaf.name
        );
        // Now that the private overlay writes are done, prefetch the root's
        // still-file-backed pages for the remaining setup window.
        prefetch = start_prefetch(std::mem::take(&mut root_extents));
    }
    let t_diff = restore_start.elapsed();

    // 3. Create the HVF VM (must precede GIC and vCPU creation).
    let mut vm = Vm::new().map_err(|e| io::Error::other(format!("Vm::new: {e}")))?;
    let t_vm = restore_start.elapsed();

    // 4. Create the in-kernel GIC (same placement as a fresh boot). Its saved
    //    distributor/redistributor state is restored later via `gic_restore`, after
    //    the vCPU exists (see VcpuManager::run_restored / gic_restore).
    let gic = Arc::new(
        HvfGicV3::new(snap.config.vcpu_count, layout::RAM_BASE)
            .map_err(|e| io::Error::other(format!("GIC create: {e}")))?,
    );
    let t_gic = restore_start.elapsed();

    // 5. Map the populated RAM into the guest.
    vm.map_memory(host_addr, layout::RAM_BASE, mem_size)
        .map_err(|e| io::Error::other(format!("hv_vm_map: {e}")))?;
    let t_map = restore_start.elapsed();

    // 5b. Arm dirty-page tracking on the restored guest if --track-dirty: write-protect
    //     all guest RAM (drop WRITE) so the first guest write to each page traps as a
    //     DirtyFault. The chain is already fully overlaid above, so the next interval
    //     starts clean and the first re-snapshot's Diff carries only pages dirtied AFTER
    //     this restore. Same mechanism as the boot path (Task 7).
    let dirty_tracker: Option<DirtyTracker> = if track_dirty {
        vm.protect_memory(
            layout::RAM_BASE,
            mem_size,
            (HV_MEMORY_READ | HV_MEMORY_EXEC) as u64,
        )
        .map_err(|e| io::Error::other(format!("write-protect restored RAM: {e}")))?;
        let tracker = DirtyTracker::new(layout::RAM_BASE, mem_size);
        eprintln!(
            "dirty  : tracking armed on restore ({} pages of {} bytes, RAM write-protected)",
            tracker.page_count(),
            flint_vmm::dirty::PAGE
        );
        Some(tracker)
    } else {
        None
    };
    let t_protect = restore_start.elapsed();

    // 6. Restore devices at their saved addresses via DeviceManager.
    let mut mgr = DeviceManager::new(
        gic.clone(),
        layout::MMIO_BASE,
        layout::MMIO_LEN,
        layout::SPI_BASE,
        layout::SPI_COUNT,
    );
    // Private CoW disk instance so clones are independent and the base disk.img is
    // never mutated (only if the snapshot has a disk).
    let disk = if snap.devices.iter().any(|r| r.id == "virtio-blk") {
        let instance_disk = inst_dir.join("disk.img");
        // The leaf's disk.img is a full clonefile (Full and Diff layers both write the
        // whole disk), so it is the authoritative disk state for the resumed guest.
        snapshot::clonefile_or_copy(&leaf_paths.disk, &instance_disk)?;
        Some(instance_disk)
    } else {
        None
    };

    let console_out = ConsoleOut::open(console_log.as_deref())?;
    let mut ctx = DeviceContext {
        host: host as *mut u8,
        ram_size: mem_size,
        disk: disk.clone(),
        vsock_uds: vsock_uds.clone(),
        net, // snapshots never contain net; setup_devices re-wires if a record exists
        user_net_cfg: user_net_cfg.clone(),
        user_net: None,
        clone_id,
        shares,
        console: Some(console_out),
        serial: None,
        balloon_target: None,
        balloon: None,
        vsock_mmio: None,
        net_mmio: None,
        rx_stop: None,
        gpu_mmio: None,
        // Tracker created above (before this DeviceContext), so device DMA marks it.
        dirty: dirty_tracker
            .as_ref()
            .map(|t| std::sync::Arc::new(t.clone()) as std::sync::Arc<dyn DirtySink>),
    };
    // The device state comes from the snapshot, and restoring it reopens files of the shares:
    // confine this process first.
    // The private copy of the disk is not protected: nothing else opens it, and it is removed
    // on exit.
    let sb_protected = protected_files(console_log.as_deref(), None);
    let console_parent = console_log
        .as_ref()
        .and_then(|p| p.parent().map(PathBuf::from));
    let mut sb_readable: Vec<PathBuf> = vec![store.to_path_buf()];
    let mut sb_writable: Vec<PathBuf> = [
        Some(store.to_path_buf()),
        Some(std::env::temp_dir()),
        vsock_uds
            .as_ref()
            .and_then(|u| u.parent().map(PathBuf::from)),
        console_parent,
        control_sock
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from)),
    ]
    .into_iter()
    .flatten()
    .collect();
    for sh in &ctx.shares {
        sb_readable.push(sh.host_path.clone());
        if !sh.read_only {
            sb_writable.push(sh.host_path.clone());
        }
    }
    let mut sb_sockets = own_socket_dirs(vsock_uds.as_deref(), control_sock.as_deref());
    if let Some(ov) = user_net_cfg.as_ref().and_then(|c| c.overlay.as_ref()) {
        let (own, network) = overlay_socket_dirs(&ov.peer_sock);
        sb_writable.extend(own);
        sb_sockets.push(network);
    }
    if let NetMode::Vmnet(path) = &ctx.net {
        // Connected to below, after the sandbox applies.
        sb_sockets.push(path.clone().unwrap_or_else(default_socket_path));
    }
    let sb_paths = flint_sandbox::SandboxPaths {
        readable: sb_readable,
        writable: sb_writable,
        protected: sb_protected,
        unix_sockets: sb_sockets,
        allow_network: user_net_cfg.is_some(),
    };
    if let Some(cfg) = &mut ctx.user_net_cfg
        && cfg.dns_server.is_none()
    {
        // Runs scutil, which the sandbox would refuse.
        cfg.host_resolvers = Some(flint_net::resolver::host_resolvers());
    }
    apply_or_exit(&sb_paths, no_sandbox);
    setup_devices(&mut mgr, &mut ctx, Mode::Restore(&snap.devices))?;
    // Match the boot-time SPI allocation order: VMGenID's IRQ is allocated after
    // all recorded devices. The FDT is already in the restored RAM; only the
    // generation ID and interrupt are fresh.
    let (_vmgenid_spi, vmgenid_irq) = mgr
        .alloc_irq()
        .map_err(|e| io::Error::other(format!("vmgenid SPI: {e:?}")))?;
    let vmgenid_host = setup_vmgenid_page(&mut vm)?;
    let gpu_handle = ctx.gpu_mmio.clone();
    let t_dev = restore_start.elapsed();

    let serial = ctx
        .serial
        .clone()
        .ok_or_else(|| io::Error::other("snapshot had no serial device"))?;
    let balloon_target = ctx
        .balloon_target
        .clone()
        .ok_or_else(|| io::Error::other("snapshot had no balloon device"))?;
    let balloon = ctx
        .balloon
        .clone()
        .ok_or_else(|| io::Error::other("snapshot had no balloon device"))?;
    if let Some(vsock_mmio) = ctx.vsock_mmio.clone() {
        spawn_vsock_reactor(vsock_mmio, ctx.vsock_uds.clone());
        // vmid: push a fresh CRNG seed to the restored guest so sibling clones do
        // not share RNG state. Best-effort, on its own thread because the run loop
        // below blocks the main thread.
        if !no_reseed && let Some(uds) = ctx.vsock_uds.clone() {
            std::thread::spawn(move || reseed_guest(&uds));
        }
    }
    let net_mmio_restore = ctx.net_mmio.clone();
    let rx_stop_reset = ctx.rx_stop.clone();
    let net_mmio_reset = ctx.net_mmio.clone();
    let q_vsock = restore_start.elapsed();
    let frozen = Arc::new(mgr.freeze());
    let bus = frozen.bus();
    let q_freeze = restore_start.elapsed();

    // 7. Set up the interactive console (raw terminal + stdin reader).
    let termios = TermiosGuard::new();
    let mut manager = VcpuManager::new(snap.config.vcpu_count, bus);
    {
        let irq = vmgenid_irq.clone();
        manager.set_post_restore_hook(Box::new(move || {
            refresh_vmgenid(vmgenid_host);
            // Pulse the SPI: the Linux driver re-reads the ID on the interrupt
            // and reseeds when it changed. The GIC latches the edge even though
            // no vCPU is running yet (barrier 3 gates guest execution).
            irq.set_spi(true);
            irq.set_spi(false);
        }));
    }
    let q_console = restore_start.elapsed();

    let write_name = name.unwrap_or_else(names::generate);
    install_snapshot_handler(
        &mut manager,
        SnapshotWiring {
            writer: SnapshotWriter {
                store: store.to_path_buf(),
                name: write_name.clone(),
                parent: track_dirty.then(|| restore_name.to_owned()),
                restored_from: Some(restore_name.to_owned()),
                force,
            },
            disk: disk.clone(),
            host_usize: host as usize,
            ram_size: mem_size,
            gic: gic.clone(),
            frozen: frozen.clone(),
            dirty: dirty_tracker.clone(),
        },
    );
    let q_handler = restore_start.elapsed();

    // Arm dirty tracking on the manager BEFORE it is cloned (set_dirty_config, like
    // set_snapshot_handler, needs sole Arc ownership). Each restored/secondary vCPU
    // thread then sets its dirty window and the run loop handles DirtyFault.
    if let Some(tracker) = &dirty_tracker {
        manager.set_dirty_config(DirtyConfig {
            base: layout::RAM_BASE,
            size: mem_size,
            tracker: tracker.clone(),
        });
    }
    let q_dirty = restore_start.elapsed();

    // Seed the reset point: the restored snapshot IS the default Ctrl-A r target.
    // Full snapshot (single layer): the immutable base file IS the post-restore
    // image, so map it read-only (zero copy, shares the warm vnode). Diff chain:
    // the reassembled image lives only in the MAP_PRIVATE pages, so take an owned
    // heap copy of live RAM.
    {
        let pristine = if chain.len() == 1 {
            flint_vmm::reset::PristineRam::map_file_ro(&root_paths.memory, mem_size as usize)
                .map_err(|e| io::Error::other(format!("seed pristine map_file_ro: {e}")))?
        } else {
            let live: &[u8] =
                unsafe { std::slice::from_raw_parts(host as *const u8, mem_size as usize) };
            flint_vmm::reset::PristineRam::from_copy(live)
        };
        *manager.reset_point().lock().unwrap() = Some(flint_vmm::reset::ResetPoint {
            pristine,
            vcpus: snap.vcpus.clone(),
            devices: snap.devices.clone(),
        });
    }
    // Install checkpoint/reset handlers BEFORE `manager` is cloned (by
    // spawn_stdin_reader / the control listener): set_*_handler requires sole Arc
    // ownership.
    install_reset_handlers(
        &mut manager,
        ResetWiring {
            host_usize: host as usize,
            ram_size: mem_size,
            frozen: frozen.clone(),
            dirty: dirty_tracker.clone(),
            rx_stop: rx_stop_reset,
            net_mmio: net_mmio_reset,
            gpu: gpu_handle.clone(),
        },
    );

    spawn_stdin_reader(
        serial.clone(),
        termios.saved(),
        manager.clone(),
        balloon_target.clone(),
        balloon.clone(),
    );
    let stop_requested = Arc::new(AtomicBool::new(false));
    if let Some(ctl) = control_sock.clone() {
        spawn_control_listener(
            ctl,
            Arc::new(ControlCtx {
                manager: manager.clone(),
                info: ControlInfo {
                    vcpus: snap.config.vcpu_count,
                    mem_mib: mem_size >> 20,
                    restored_from: Some(restore_name.to_owned()),
                    store: store.to_path_buf(),
                    write_name: write_name.clone(),
                    clone_id,
                },
                stop_requested: stop_requested.clone(),
                net_policy: ctx.user_net.as_ref().map(|n| n.policy()),
                net_stats: ctx.user_net.as_ref().map(|n| n.stats_handle()),
                net_directory: ctx.user_net.as_ref().and_then(|n| n.overlay_directory()),
            }),
        );
    }
    install_signal_watch(&manager, &stop_requested);
    let q_stdin = restore_start.elapsed();
    eprintln!(
        "--- restore console attached (quit: Ctrl-A x, balloon: Ctrl-A b, checkpoint: Ctrl-A c, reset: Ctrl-A r) ---"
    );

    // Net restore: present the link as DOWN, then raise it after resume so the
    // guest's carrier-watch sees a down->up edge and re-inits (new MAC + DHCP).
    if let Some(net) = net_mmio_restore {
        net.lock().unwrap().net_set_link(false);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            net.lock().unwrap().net_set_link(true);
        });
    }

    eprintln!("== flint restore == (no kernel boot; resuming from saved PC)");
    // Ensure every prefetch worker has finished before the vCPUs run. On a
    // warm cache this wait is ~0 because the workers finished during setup.
    let t_prefetch_join = std::time::Instant::now();
    if let Some(p) = prefetch.take() {
        p.wait();
    }
    let t_prefetch_wait = t_prefetch_join.elapsed();
    let total = restore_start.elapsed();
    let us = |d: std::time::Duration| d.as_micros();
    log::info!(
        "Restore-breakdown = chain:{}us read:{}us clone:{}us mmap:{}us diff:{}us \
         vm:{}us gic:{}us map:{}us protect:{}us dev:{}us prefetch:{}us total:{}us",
        us(t_chain),
        us(t_read - t_chain),
        us(t_clone - t_read),
        us(t_mmap - t_clone),
        us(t_diff - t_mmap),
        us(t_vm - t_diff),
        us(t_gic - t_vm),
        us(t_map - t_gic),
        us(t_protect - t_map),
        us(t_dev - t_protect),
        us(t_prefetch_wait),
        us(total),
    );
    log::info!("Restore-time = {} ms", total.as_millis());
    log::info!(
        "Restore-tail = dev:{}us vsock:{}us freeze:{}us console:{}us handler:{}us dirty:{}us stdin:{}us net:{}us total:{}us",
        us(t_dev),
        us(q_vsock - t_dev),
        us(q_freeze - q_vsock),
        us(q_console - q_freeze),
        us(q_handler - q_console),
        us(q_dirty - q_handler),
        us(q_stdin - q_dirty),
        us(total - q_stdin),
        us(total),
    );
    eprintln!("--- guest console (stdout) ---");
    io::stderr().flush().ok();

    // 8. Run. Headless: the VMM owns the main thread. The restored scanout is
    //    repainted once up front so a legacy GUI snapshot's frame is coherent.
    if let Some(gpu) = &gpu_handle {
        gpu.lock().unwrap().present_scanout();
    }

    spawn_running_event(manager.clone(), true, process_start);

    // VcpuManager creates + restores the vCPU on the vCPU thread (thread-affinity).
    let run_result = manager.run_restored(snap.vcpus, Some(gic_blob));

    // Best-effort cleanup of the CoW instance dir (memory.bin + disk.img clones).
    // A Ctrl-A x exit calls process::exit and intentionally skips this — a leftover
    // instance dir is harmless because the base is never mutated.
    let _ = fs::remove_dir_all(&inst_dir);

    match run_result {
        Ok(()) => {
            eprintln!("\n[vcpus exited cleanly]");
            Ok(if stop_requested.load(Ordering::Acquire) {
                "stopped"
            } else {
                "guest_shutdown"
            })
        }
        Err(e) => Err(io::Error::other(format!("run_restored: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmid_msg_framing() {
        let seed = [0xABu8; 32];
        let msg = build_reseed_msg(&seed);
        assert_eq!(msg.len(), 37);
        assert_eq!(&msg[..4], b"VMID");
        assert_eq!(msg[4], 0x01);
        assert_eq!(&msg[5..], &seed[..]);
    }

    #[test]
    fn vmid_seed_is_random() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        host_random(&mut a);
        host_random(&mut b);
        // Two CSPRNG draws colliding (or being all-zero) has probability ~2^-256.
        assert_ne!(a, b);
        assert_ne!(a, [0u8; 32]);
    }

    #[test]
    fn plain_byte_forwards_one() {
        let mut s = EscState::Normal;
        match step(&mut s, b'r') {
            Action::Forward(buf, 1) => assert_eq!(buf[0], b'r'),
            _ => panic!("expected Forward of one byte"),
        }
    }

    #[test]
    fn ctrl_a_then_x_quits() {
        let mut s = EscState::Normal;
        assert!(matches!(step(&mut s, CTRL_A), Action::Pending));
        assert!(matches!(step(&mut s, b'x'), Action::Quit));
    }

    #[test]
    fn ctrl_a_then_other_forwards_both() {
        let mut s = EscState::Normal;
        let _ = step(&mut s, CTRL_A);
        match step(&mut s, b'a') {
            Action::Forward(buf, 2) => assert_eq!(&buf, &[CTRL_A, b'a']),
            _ => panic!("expected Forward of [Ctrl-A, 'a']"),
        }
    }

    #[test]
    fn ctrl_a_twice_forwards_one_literal() {
        let mut s = EscState::Normal;
        let _ = step(&mut s, CTRL_A);
        match step(&mut s, CTRL_A) {
            Action::Forward(buf, 1) => assert_eq!(buf[0], CTRL_A),
            _ => panic!("expected one literal Ctrl-A"),
        }
    }

    #[test]
    fn ctrl_a_then_s_snapshots() {
        let mut s = EscState::Normal;
        assert!(matches!(step(&mut s, CTRL_A), Action::Pending));
        assert!(matches!(step(&mut s, b's'), Action::Snapshot));
    }

    #[test]
    fn ctrl_a_c_is_checkpoint() {
        let mut s = EscState::Normal;
        assert!(matches!(step(&mut s, CTRL_A), Action::Pending));
        assert!(matches!(step(&mut s, b'c'), Action::Checkpoint));
    }

    #[test]
    fn ctrl_a_r_is_reset() {
        let mut s = EscState::Normal;
        assert!(matches!(step(&mut s, CTRL_A), Action::Pending));
        assert!(matches!(step(&mut s, b'r'), Action::Reset));
    }

    #[test]
    fn check_known_ids_accepts_known_and_rejects_unknown() {
        use flint_devices::device::FdtKind;
        use flint_vmm::device_manager::DeviceRecord;
        let rec = |id: &str| DeviceRecord {
            id: id.into(),
            base: 0,
            size: 0x200,
            spi: 0,
            fdt_kind: FdtKind::VirtioMmio,
            state: serde_json::Value::Null,
        };
        let ok = vec![
            rec("serial"),
            rec("virtio-blk"),
            rec("virtio-balloon"),
            rec("vsock"),
            rec("virtio-fs:work"),
        ];
        assert!(super::check_known_ids(&ok).is_ok());
        let bad = vec![rec("serial"), rec("mystery-device")];
        assert!(super::check_known_ids(&bad).is_err());
    }

    #[test]
    fn rx_gate_skips_when_stopped() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = Arc::new(AtomicBool::new(false));
        assert!(super::rx_should_inject(&stop));
        stop.store(true, Ordering::Release);
        assert!(!super::rx_should_inject(&stop));
    }

    #[test]
    fn build_cmdline_without_append_is_default() {
        assert_eq!(build_cmdline(None, None), layout::default_cmdline());
    }

    #[test]
    fn build_cmdline_appends_extra_args() {
        let got = build_cmdline(Some("init=/sbin/overlay-init"), None);
        assert!(got.starts_with(&layout::default_cmdline()));
        assert!(got.ends_with(" init=/sbin/overlay-init"));
    }

    #[test]
    fn parse_share_handles_rw_ro_and_rejects_bad_specs() {
        let base = std::env::temp_dir().join(format!("flint-share-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let sh = super::parse_share(&format!("work={}", base.display()), &base, (0, 0)).unwrap();
        assert_eq!(sh.tag, "work");
        assert!(!sh.read_only);
        let ro =
            super::parse_share(&format!("src={}:ro", base.display()), &base, (1000, 1000)).unwrap();
        assert_eq!(ro.tag, "src");
        assert!(ro.read_only);
        assert_eq!(ro.owner, (1000, 1000));
        assert!(super::parse_share("noeq", &base, (0, 0)).is_err());
        assert!(super::parse_share("bad/tag=/tmp", &base, (0, 0)).is_err());
        assert!(super::parse_share("x=/definitely/missing/path", &base, (0, 0)).is_err());
        assert_eq!(super::parse_owner("0").unwrap(), (0, 0));
        assert_eq!(super::parse_owner("1000:1001").unwrap(), (1000, 1001));
        let _ = std::fs::remove_dir(&base);
    }

    #[test]
    fn build_cmdline_carries_net_settings_before_append() {
        let net = "flint.ip=10.0.2.15/24 flint.gw=10.0.2.2 flint.dns=10.0.2.3";
        let got = build_cmdline(Some("init=/x"), Some(net));
        assert!(got.ends_with(&format!(" {net} init=/x")));
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    fn ctx() -> ControlCtx {
        let bus = Arc::new(flint_devices::bus::Bus::new());
        ControlCtx {
            manager: flint_vmm::vstate::vcpu_manager::VcpuManager::new(1, bus),
            info: ControlInfo {
                vcpus: 1,
                mem_mib: 512,
                restored_from: None,
                store: PathBuf::from("/tmp/flint-ctl-test"),
                write_name: "w".into(),
                clone_id: None,
            },
            stop_requested: Arc::new(AtomicBool::new(false)),
            net_policy: None,
            net_stats: None,
            net_directory: None,
        }
    }
    #[test]
    fn info_reports_state_and_shape() {
        let c = ctx();
        let r = dispatch_control("{\"op\":\"info\"}", &c).line;
        assert!(r.contains("\"state\":\"running\""), "got: {r}");
        assert!(r.contains("\"vcpus\":1"), "got: {r}");
        assert!(r.contains("\"mem_mib\":512"), "got: {r}");
        assert!(r.contains("\"pid\":"), "got: {r}");
    }
    #[test]
    fn legacy_actions_ack() {
        let c = ctx();
        for a in ["checkpoint", "reset"] {
            let r = dispatch_control(&format!("{{\"action\":\"{a}\"}}"), &c).line;
            assert_eq!(r, "{\"ok\":true}", "action {a}");
        }
        // Legacy pause/resume were never ignition actions; they stay errors.
        for a in ["pause", "resume"] {
            let r = dispatch_control(&format!("{{\"action\":\"{a}\"}}"), &c).line;
            assert!(r.contains("unknown action"), "action {a}: {r}");
        }
    }
    #[test]
    fn pause_without_vcpus_reports_error() {
        let c = ctx();
        let r = dispatch_control("{\"op\":\"pause\"}", &c).line;
        assert!(r.contains("\"ok\":false"), "got: {r}");
        // Resume is a no-op success when not paused.
        let r = dispatch_control("{\"op\":\"resume\"}", &c).line;
        assert!(r.contains("\"ok\":true"), "got: {r}");
    }
    #[test]
    fn snapshot_takes_name() {
        let c = ctx();
        // No snapshot handler is installed on a bare VcpuManager, so request_snapshot
        // no-ops and reports false; dispatch_control surfaces that as an error reply.
        let r = dispatch_control("{\"op\":\"snapshot\",\"name\":\"s1\"}", &c).line;
        assert!(r.contains("\"ok\":false"), "got: {r}");
        assert!(r.contains("snapshot failed"), "got: {r}");
    }
    #[test]
    fn stats_reports_net_counters() {
        let c = ctx();
        let r = dispatch_control("{\"op\":\"stats\"}", &c).line;
        assert!(r.contains("\"ok\":true"), "got: {r}");
        assert!(r.contains("\"net_rx_bytes\":0"), "got: {r}");
        assert!(r.contains("\"net_open_conns\":0"), "got: {r}");
    }
    #[test]
    fn stop_acks_and_signals_exit() {
        let c = ctx();
        let r = dispatch_control("{\"op\":\"stop\"}", &c);
        assert_eq!(r.line, "{\"ok\":true}");
        assert!(r.stop);
    }
    #[test]
    fn bad_json_and_unknown_ops_error() {
        let c = ctx();
        assert!(
            dispatch_control("not json", &c)
                .line
                .contains("\"ok\":false")
        );
        assert!(
            dispatch_control("{\"action\":\"nope\"}", &c)
                .line
                .contains("unknown action")
        );
        assert!(
            dispatch_control("{\"op\":\"nope\"}", &c)
                .line
                .contains("unknown op")
        );
    }
    #[test]
    fn config_file_fields_parse() {
        let cfg: FileConfig = serde_json::from_str(
            r#"{"kernel":"/k","cmdline":"init=/sbin/flint-init","rootfs":"/r",
                "vcpus":2,"mem_mib":256,"vsock_uds":"/tmp/v","control":"/tmp/c",
                "console_log":"/tmp/l","restore_from":"snap1","net":true,"clone_id":5}"#,
        )
        .unwrap();
        assert_eq!(cfg.kernel.as_deref(), Some(Path::new("/k")));
        assert_eq!(cfg.vcpus, Some(2));
        assert_eq!(cfg.mem_mib, Some(256));
        assert_eq!(cfg.restore_from.as_deref(), Some("snap1"));
        assert_eq!(cfg.control.as_deref(), Some(Path::new("/tmp/c")));
        assert_eq!(cfg.net, Some(true));
        assert_eq!(cfg.clone_id, Some(5));
        assert_eq!(cfg.cmdline_mode, CmdlineMode::Append, "default mode");
    }

    #[test]
    fn config_cmdline_mode_replaces() {
        let cfg: FileConfig =
            serde_json::from_str(r#"{"cmdline":"console=ttyS0 init=/x","cmdline_mode":"replace"}"#)
                .unwrap();
        assert_eq!(cfg.cmdline_mode, CmdlineMode::Replace);
        assert_eq!(
            final_cmdline(cfg.cmdline_mode, cfg.cmdline.as_deref(), None),
            "console=ttyS0 init=/x"
        );
    }

    #[test]
    fn final_cmdline_append_vs_replace() {
        let appended = final_cmdline(CmdlineMode::Append, Some("init=/sbin/flint-init"), None);
        assert!(appended.starts_with(&layout::default_cmdline()));
        assert!(appended.ends_with(" init=/sbin/flint-init"));
        assert_eq!(
            final_cmdline(CmdlineMode::Replace, Some("console=ttyS0"), None),
            "console=ttyS0"
        );
    }

    #[test]
    fn relative_paths_are_made_absolute_against_a_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let canonical_base = fs::canonicalize(base).unwrap();
        assert_eq!(
            absolutize_from(base, Path::new("st")).unwrap(),
            canonical_base.join("st")
        );
        // An existing leaf is canonicalized too (symlink-resolved).
        let f = base.join("x.txt");
        fs::write(&f, b"x").unwrap();
        assert_eq!(
            absolutize_from(base, Path::new("x.txt")).unwrap(),
            fs::canonicalize(&f).unwrap()
        );
        // An absolute path ignores the base.
        assert_eq!(
            absolutize_from(Path::new("/nope"), Path::new("/tmp")).unwrap(),
            fs::canonicalize("/tmp").unwrap()
        );
    }

    #[test]
    fn a_link_in_place_of_a_vm_file_is_not_resolved_and_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::write(base.join("secret"), b"host secret").unwrap();
        for name in ["console.log", "disk.img"] {
            std::os::unix::fs::symlink(base.join("secret"), base.join(name)).unwrap();
        }
        let log = prepare_parent("--console-log", &base.join("console.log"), &base);
        assert_eq!(log, base.join("console.log"));
        assert!(ConsoleOut::open(Some(&log)).is_err());
        let disk = require_disk_or_exit("disk", &base.join("disk.img"), &base);
        assert_eq!(disk, base.join("disk.img"));
        assert!(snapshot::open_private(&disk, fs::OpenOptions::new().read(true)).is_err());
        assert_eq!(fs::read(base.join("secret")).unwrap(), b"host secret");
    }

    #[test]
    fn prepare_parent_creates_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let got = prepare_parent("--console-log", Path::new("logs/a/con.log"), base);
        assert_eq!(got, fs::canonicalize(base).unwrap().join("logs/a/con.log"));
        assert!(base.join("logs/a").is_dir());
    }

    #[test]
    fn relative_store_dir_is_created_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let got = prepare_dir("--store", Path::new("st"), base);
        assert_eq!(got, fs::canonicalize(base).unwrap().join("st"));
        assert!(got.is_dir());
    }
}
