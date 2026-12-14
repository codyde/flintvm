// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// Per-vCPU types over Hypervisor.framework.
//
// HVF vCPUs are thread-affine: hv_vcpu_create MUST run on the thread that runs
// the vCPU. The actual run loop lives in `VcpuManager` (vcpu_manager.rs); this
// module just re-exports the hvf vCPU primitives consumers build on.
//
// Replaces: firecracker/src/vmm/src/vstate/vcpu.rs (KVM-coupled there).

pub use flint_hvf::{HvfVcpu, NoIrqVcpus, VcpuExit, Vcpus};
