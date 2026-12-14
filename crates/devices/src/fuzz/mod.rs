// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.
//! The `ignition-fuzz` MMIO device and host/guest control protocol (M0).

pub mod device;
pub mod protocol;

pub use device::FuzzDevice;
