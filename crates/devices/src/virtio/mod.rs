// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! Synchronous, exit-driven virtio-mmio block device.

pub mod balloon;
pub mod blk;
#[cfg(target_os = "macos")]
pub mod fs;
pub mod gpu;
pub mod guest_ram;
pub mod input;
pub mod mmio;
pub mod net;
pub mod queue;
pub mod rng;
pub mod vsock;

/// A device interrupt line. Implemented by the boot harness over the GIC.
pub trait IrqLine: Send + Sync {
    /// Assert (`true`) or deassert (`false`) the device's interrupt.
    fn set_spi(&self, level: bool);
}

/// An `IrqLine` that drops all assertions — for irq-less construction (tests,
/// and the manager before a real GIC line is attached).
pub struct NoopIrq;
impl IrqLine for NoopIrq {
    fn set_spi(&self, _level: bool) {}
}
