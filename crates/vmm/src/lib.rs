// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// ignition VMM core.
//
// This is the seam that, in upstream Firecracker, lives in
// `src/vmm/src/vstate/{kvm,vm,vcpu}.rs` and is hard-wired to KVM. Here it is
// being rebuilt on Apple's Hypervisor.framework. The `vstate` module is the
// HVF replacement for that seam.
//
// Status: Phase 0 (skeleton). The validated `hvf` crate is wired in; the
// threading model, WFE/WFI idle loop, PSCI secondary-vCPU bringup, and the
// device manager / MMIO bus still need to be lifted from libkrun's
// `macos/vstate.rs` and Firecracker's `device_manager` in Phase 1.

pub mod device_manager;
pub mod dirty;
pub mod fuzz;
pub mod memory_prefetch;
pub mod names;
pub mod reset;
pub mod snapshot;
pub mod vstate;
pub mod waker;
