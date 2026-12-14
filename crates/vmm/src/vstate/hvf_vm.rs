// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// VM lifecycle and guest-memory mapping over Hypervisor.framework.
//
// Replaces: firecracker/src/vmm/src/vstate/vm.rs (+ the kvm.rs bits).

use flint_hvf::HvfVm;

/// Owns the HVF VM handle.
pub struct Vm {
    hvf: HvfVm,
}

impl Vm {
    pub fn new() -> Result<Self, flint_hvf::Error> {
        Ok(Self { hvf: HvfVm::new()? })
    }

    /// Map a host range into the guest. Same argument order as
    /// `flint_hvf::HvfVm::map_memory` (host, guest, size). No dedup/overlap check here:
    /// the caller is responsible for not requesting overlapping guest ranges
    /// (HVF rejects re-mapping the same IPA but does not guarantee rejecting
    /// every overlap).
    pub fn map_memory(
        &mut self,
        host_addr: u64,
        guest_addr: u64,
        size: u64,
    ) -> Result<(), flint_hvf::Error> {
        self.hvf.map_memory(host_addr, guest_addr, size)
    }

    /// Re-protect an already-mapped guest range. `flags` is a bitwise-or of
    /// `flint_hvf::bindings::HV_MEMORY_{READ,WRITE,EXEC}` (as u64). Dropping
    /// WRITE arms write-protect dirty tracking; re-adding WRITE re-grants a
    /// faulting page. Delegates to the process-global `hv_vm_protect`.
    pub fn protect_memory(
        &self,
        guest_addr: u64,
        size: u64,
        flags: u64,
    ) -> Result<(), flint_hvf::Error> {
        flint_hvf::vm_protect_memory(guest_addr, size, flags)
    }
}
