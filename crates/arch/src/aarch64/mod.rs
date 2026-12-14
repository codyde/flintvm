// aarch64 architecture support.
//
// `sysreg` is lifted verbatim from libkrun's
// `src/arch/src/aarch64/macos/sysreg.rs`. The hvf crate imports
// `flint_arch::aarch64::sysreg::{SYSREG_MASK, sys_reg_name}` from here.

pub mod fdt;
pub mod kernel;
pub mod layout;
pub mod sysreg;
