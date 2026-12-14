// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// aarch64 architecture support.
//
// `sysreg` is lifted verbatim from libkrun's
// `src/arch/src/aarch64/macos/sysreg.rs`. The hvf crate imports
// `flint_arch::aarch64::sysreg::{SYSREG_MASK, sys_reg_name}` from here.

pub mod fdt;
pub mod kernel;
pub mod layout;
pub mod sysreg;
