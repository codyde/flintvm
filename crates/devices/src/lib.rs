// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// Device models for ignition.
//
// Phase 0: empty. Phase 1 lands the serial/UART MMIO device (first consumer of
// the MMIO-write exit the spike already produces) so a guest kernel reaches a
// serial prompt, then virtio-blk (sync engine — io_uring dropped on macOS).
//
// References to lift from:
//   firecracker/src/vmm/src/devices/legacy/serial.rs   (UART model)
//   libkrun/src/devices/src/legacy/{vcpu.rs,gicv3.rs,hvfgicv3.rs}  (GIC + ICC traps)
//   libkrun/src/vmm/src/device_manager/hvf/mmio.rs     (MMIO bus without irqfd)

pub mod boot_timer;
pub mod bus;
pub mod device;
pub mod display;
pub mod fuzz;
pub mod rtc;
pub mod serial;
pub mod virtio;
