//! flint spike: boot an ARM64 Linux guest through Virtualization.framework and
//! measure boot-to-agent, save and restore.
//!
//!   flint-spike boot    <kernel> <initrd>
//!   flint-spike cycle   <kernel> <initrd> <n>
//!   flint-spike save    <kernel> <initrd> <state-file>
//!   flint-spike restore <kernel> <initrd> <state-file>
//!
//! FLINT_MEM_MIB (default 512), FLINT_CPUS (default 2), FLINT_CONSOLE (log
//! path, default ./console.log), FLINT_CMDLINE override the defaults.
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_foundation::{NSArray, NSData, NSDate, NSDefaultRunLoopMode, NSError, NSFileHandle, NSRunLoop, NSString, NSURL};
use objc2_virtualization::*;

const AGENT_PORT: u32 = 1024;

fn env_or(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn url(path: &str) -> Retained<NSURL> {
    // VZ rejects relative URLs, including for a save file that does not exist yet.
    let abs = std::env::current_dir().unwrap().join(path);
    NSURL::fileURLWithPath(&NSString::from_str(abs.to_str().unwrap()))
}

/// `machine_id` must be the saved VM's identifier when restoring: VZ refuses a
/// restore into any configuration that differs, and a new generic platform gets
/// a random identifier.
fn config(kernel: &str, initrd: &str, machine_id: Option<&[u8]>) -> Retained<VZVirtualMachineConfiguration> {
    let console_path = std::env::var("FLINT_CONSOLE").unwrap_or_else(|_| "console.log".into());
    let cmdline = std::env::var("FLINT_CMDLINE").unwrap_or_else(|_| "console=hvc0 rdinit=/init quiet".into());
    unsafe {
        let boot = VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &url(kernel));
        boot.setInitialRamdiskURL(Some(&url(initrd)));
        boot.setCommandLine(&NSString::from_str(&cmdline));

        let cfg = VZVirtualMachineConfiguration::new();
        let platform = VZGenericPlatformConfiguration::new();
        if let Some(bytes) = machine_id {
            let data = NSData::with_bytes(bytes);
            let id = VZGenericMachineIdentifier::initWithDataRepresentation(VZGenericMachineIdentifier::alloc(), &data)
                .expect("bad machine identifier");
            platform.setMachineIdentifier(&id);
        }
        cfg.setPlatform(&platform);
        cfg.setBootLoader(Some(&boot));
        cfg.setCPUCount(env_or("FLINT_CPUS", 2) as usize);
        cfg.setMemorySize(env_or("FLINT_MEM_MIB", 512) << 20);

        let log = std::fs::File::create(&console_path).expect("console log");
        let handle = NSFileHandle::initWithFileDescriptor(NSFileHandle::alloc(), log.into_raw_fd());
        let attach = VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
            VZFileHandleSerialPortAttachment::alloc(),
            None,
            Some(&handle),
        );
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        serial.setAttachment(Some(&attach));
        cfg.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(serial)]));

        cfg.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )]));
        cfg.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioSocketDeviceConfiguration::new(),
        )]));
        cfg.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new(),
        )]));

        cfg.validateWithError().unwrap_or_else(|e| panic!("invalid config: {}", e.localizedDescription()));
        cfg
    }
}

/// Pump the main run loop until `done` holds a value or `timeout` passes.
fn wait<T: Clone>(done: &Rc<RefCell<Option<T>>>, timeout: Duration) -> Option<T> {
    let deadline = Instant::now() + timeout;
    let rl = NSRunLoop::currentRunLoop();
    while Instant::now() < deadline {
        if let Some(v) = done.borrow().clone() {
            return Some(v);
        }
        unsafe { rl.runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(0.002)) };
    }
    done.borrow().clone()
}

/// Turn a VZ completion handler's NSError into a waitable result.
fn err_block(slot: Rc<RefCell<Option<Result<(), String>>>>) -> RcBlock<dyn Fn(*mut NSError)> {
    RcBlock::new(move |err: *mut NSError| {
        let r = match unsafe { err.as_ref() } {
            None => Ok(()),
            Some(e) => Err(e.localizedDescription().to_string()),
        };
        *slot.borrow_mut() = Some(r);
    })
}

fn call(f: impl FnOnce(&RcBlock<dyn Fn(*mut NSError)>), what: &str) -> Duration {
    let slot = Rc::new(RefCell::new(None));
    let block = err_block(slot.clone());
    let t = Instant::now();
    f(&block);
    match wait(&slot, Duration::from_secs(120)) {
        Some(Ok(())) => t.elapsed(),
        Some(Err(e)) => panic!("{what} failed: {e}"),
        None => panic!("{what} timed out"),
    }
}

/// Connect to the guest agent over vsock; the returned stream owns a dup of
/// the connection's fd, so it outlives the VZVirtioSocketConnection.
fn connect(vm: &VZVirtualMachine) -> Result<UnixStream, String> {
    let dev = unsafe { vm.socketDevices().firstObject().expect("no socket device") };
    let dev: Retained<VZVirtioSocketDevice> = unsafe { Retained::cast_unchecked(dev) };
    let slot: Rc<RefCell<Option<Result<i32, String>>>> = Rc::new(RefCell::new(None));
    let s = slot.clone();
    let block = RcBlock::new(move |conn: *mut VZVirtioSocketConnection, err: *mut NSError| {
        let r = match (unsafe { conn.as_ref() }, unsafe { err.as_ref() }) {
            (Some(c), _) => Ok(unsafe { libc::dup(c.fileDescriptor()) }),
            (None, Some(e)) => Err(e.localizedDescription().to_string()),
            (None, None) => Err("no connection".into()),
        };
        *s.borrow_mut() = Some(r);
    });
    unsafe { dev.connectToPort_completionHandler(AGENT_PORT, &block) };
    match wait(&slot, Duration::from_secs(5)) {
        Some(Ok(fd)) => Ok(unsafe { UnixStream::from_raw_fd(fd) }),
        Some(Err(e)) => Err(e),
        None => Err("connect timed out".into()),
    }
}

fn request(stream: &UnixStream, line: &str) -> String {
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(&*stream, "{line}").unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    reply.trim().to_string()
}

/// Retry the agent until it answers; returns the reply and time waited.
fn ping_until_ready(vm: &VZVirtualMachine) -> (UnixStream, String, Duration) {
    let t = Instant::now();
    loop {
        if let Ok(s) = connect(vm) {
            let reply = request(&s, "ping");
            if reply.starts_with("pong") {
                return (s, reply, t.elapsed());
            }
        }
        if t.elapsed() > Duration::from_secs(30) {
            panic!("guest agent never answered");
        }
        let rl = NSRunLoop::currentRunLoop();
        unsafe { rl.runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(0.005)) };
    }
}

fn new_vm(cfg: &VZVirtualMachineConfiguration) -> Retained<VZVirtualMachine> {
    // Default initializer binds the VM to the main queue, which `wait` pumps.
    unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), cfg) }
}

fn boot(kernel: &str, initrd: &str) -> (Retained<VZVirtualMachine>, Retained<VZVirtualMachineConfiguration>, UnixStream, [Duration; 3]) {
    let t0 = Instant::now();
    let cfg = config(kernel, initrd, None);
    let vm = new_vm(&cfg);
    let created = t0.elapsed();
    let started = call(|b| unsafe { vm.startWithCompletionHandler(b) }, "start");
    let (stream, reply, ready) = ping_until_ready(&vm);
    println!("boot: create={created:?} start={started:?} agent={ready:?} total={:?} guest={reply}", t0.elapsed());
    (vm, cfg, stream, [created, started, t0.elapsed()])
}

fn stop(vm: &VZVirtualMachine) -> Duration {
    call(|b| unsafe { vm.stopWithCompletionHandler(b) }, "stop")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let usage = "usage: flint-spike boot|cycle|save|restore <kernel> <initrd> [n|state-file]";
    let (mode, kernel, initrd) = match args.as_slice() {
        [_, m, k, i, ..] => (m.as_str(), k.as_str(), i.as_str()),
        _ => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    unsafe {
        let ok = VZVirtualMachine::isSupported();
        println!("VZ supported: {ok}");
    }
    match mode {
        "boot" => {
            let (vm, _, s, _) = boot(kernel, initrd);
            println!("guest meminfo: {}", request(&s, "meminfo"));
            println!("stop: {:?}", stop(&vm));
        }
        "cycle" => {
            let n: usize = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(10);
            let mut totals = Vec::new();
            for _ in 0..n {
                let (vm, _, _s, t) = boot(kernel, initrd);
                stop(&vm);
                totals.push(t[2]);
            }
            totals.sort();
            let p = |q: f64| totals[((totals.len() - 1) as f64 * q).round() as usize];
            println!("cycle n={n}: p50={:?} p95={:?} max={:?}", p(0.5), p(0.95), totals[totals.len() - 1]);
        }
        "save" => {
            let state = args.get(4).expect(usage);
            let (vm, cfg, _s, _) = boot(kernel, initrd);
            let platform: Retained<VZGenericPlatformConfiguration> = unsafe { Retained::cast_unchecked(cfg.platform()) };
            let id = unsafe { platform.machineIdentifier().dataRepresentation() };
            std::fs::write(format!("{state}.id"), id.to_vec()).expect("write machine id");
            let paused = call(|b| unsafe { vm.pauseWithCompletionHandler(b) }, "pause");
            let _ = std::fs::remove_file(state);
            let saved = call(|b| unsafe { vm.saveMachineStateToURL_completionHandler(&url(state), b) }, "save");
            let size = std::fs::metadata(state).map(|m| m.len()).unwrap_or(0);
            println!("save: pause={paused:?} save={saved:?} file={} MiB", size >> 20);
            println!("stop: {:?}", stop(&vm));
        }
        "restore" => {
            let state = args.get(4).expect(usage);
            let t0 = Instant::now();
            let id = std::fs::read(format!("{state}.id")).expect("read machine id");
            let cfg = config(kernel, initrd, Some(&id));
            unsafe { cfg.validateSaveRestoreSupportWithError() }
                .unwrap_or_else(|e| panic!("save/restore unsupported: {}", e.localizedDescription()));
            let vm = new_vm(&cfg);
            let restored = call(|b| unsafe { vm.restoreMachineStateFromURL_completionHandler(&url(state), b) }, "restore");
            let resumed = call(|b| unsafe { vm.resumeWithCompletionHandler(b) }, "resume");
            let (_s, reply, ready) = ping_until_ready(&vm);
            println!(
                "restore: restore={restored:?} resume={resumed:?} agent={ready:?} total={:?} guest={reply}",
                t0.elapsed()
            );
            println!("stop: {:?}", stop(&vm));
        }
        _ => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
}
