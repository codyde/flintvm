// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// HVF-backed virtual machine state — the replacement for Firecracker's
// KVM-coupled `vstate` seam (`kvm.rs` / `vm.rs` / `vcpu.rs`).
//
// Split mirrors libkrun:
//   hvf_vm.rs    <- VM lifecycle + guest memory mapping  (FC vm.rs / kvm.rs)
//   hvf_vcpu.rs  <- per-vCPU thread, run loop, exit handling (FC vcpu.rs)
//
// Reference to lift from in Phase 1:
//   libkrun/src/vmm/src/macos/vstate.rs            (threading, WFE parking, run_emulation)
//   firecracker/src/vmm/src/vstate/{vm,vcpu}.rs    (the API shape to preserve)

pub mod hvf_vcpu;
pub mod hvf_vm;
pub mod vcpu_manager;
