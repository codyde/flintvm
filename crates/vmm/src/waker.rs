// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! Wake parked vCPU threads when a device raises an interrupt.
//!
//! A vCPU that exits `hv_vcpu_run` because the guest executed WFI is parked for
//! up to `MAX_PARK` on the host. Without a wakeup, a device interrupt asserted
//! during that sleep is only observed when the sleep ends, adding up to
//! `MAX_PARK` of latency to every host->guest request (measured ~10 ms on the
//! agent ping path). Every GIC SPI raise bumps a generation and notifies the
//! parking threads; they re-enter the guest immediately.
//!
//! The generation is checked *before* parking (`park_since`): a raise that lands
//! between `hv_vcpu_run` returning and the thread entering the wait would
//! otherwise be lost and cost the full park timeout.
//!
//! One VM per process (HVF requires it), so a process-global is unambiguous.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

static GENERATION: AtomicU64 = AtomicU64::new(0);
static WAKE_LOCK: Mutex<()> = Mutex::new(());
static WAKE: Condvar = Condvar::new();

/// Current wake generation. Capture this before running the guest and pass it to
/// [`park_since`].
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Wake every vCPU currently parked after a WFI exit.
pub fn wake_all() {
    GENERATION.fetch_add(1, Ordering::Release);
    // Taking the lock closes the race where a waiter has checked the generation
    // but has not yet called wait(): it holds the lock until wait() releases it,
    // and the predicate is re-checked on wakeup.
    let guard = match WAKE_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    drop(guard); // make sure the increment is visible before the notify
    WAKE.notify_all();
}

/// Park the calling vCPU thread until `timeout` elapses or the wake generation
/// moves past `seen`. Returns the new generation.
pub fn park_since(seen: u64, timeout: Duration) -> u64 {
    let mut guard = match WAKE_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if GENERATION.load(Ordering::Acquire) != seen {
        return GENERATION.load(Ordering::Acquire);
    }
    let _ = WAKE.wait_timeout_while(guard, timeout, |_| {
        GENERATION.load(Ordering::Acquire) == seen
    });
    GENERATION.load(Ordering::Acquire)
}

/// Park for `timeout` regardless of earlier wakes (tests, simple callers).
pub fn park(timeout: Duration) {
    let seen = generation();
    let _ = park_since(seen, timeout);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    /// `wake_all` reaches every parked thread in the process, also those of another test.
    fn alone() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn park_returns_on_wake_before_timeout() {
        let _alone = alone();
        let woke = Arc::new(AtomicBool::new(false));
        let flag = woke.clone();
        let waiter = std::thread::spawn(move || {
            park(Duration::from_secs(10));
            flag.store(true, Ordering::Release);
        });
        std::thread::sleep(Duration::from_millis(20));
        wake_all();
        waiter.join().unwrap();
        assert!(woke.load(Ordering::Acquire));
    }

    #[test]
    fn park_times_out_on_its_own() {
        let _alone = alone();
        let start = std::time::Instant::now();
        park(Duration::from_millis(20));
        assert!(start.elapsed() >= Duration::from_millis(15));
    }

    #[test]
    fn a_wake_before_park_is_not_lost() {
        let _alone = alone();
        let seen = generation();
        wake_all();
        let start = std::time::Instant::now();
        let now = park_since(seen, Duration::from_secs(10));
        assert_ne!(now, seen);
        assert!(start.elapsed() < Duration::from_secs(1), "must not sleep");
    }
}
