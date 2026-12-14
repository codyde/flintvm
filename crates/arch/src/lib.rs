// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

// Architecture support crate for the ignition VMM (lib `flint_arch`).
//
// Layout mirrors libkrun's `krun-arch`; modules lifted from libkrun were
// updated to import `flint_arch::aarch64::...`. Today this holds the aarch64
// sysreg tables the hvf crate needs plus FDT generation and boot-register setup.

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
