// Derived from ignition (https://github.com/vadika/ignition, commit
// 0282ea0f317e6fc8992acc330af797d857422888), Copyright 2026 Vadim Likholetov,
// licensed under Apache-2.0. Modified by the flint authors, 2026-12-14:
// renamed and extended for flint. See NOTICE and THIRD_PARTY.md.

fn main() {
    // Link Hypervisor.framework. Emitted here (the crate that actually calls
    // hv_*) so every downstream binary links it transitively. Mirrors libkrun's
    // vmm/build.rs. The binary still needs an ad-hoc codesign with the
    // com.apple.security.hypervisor entitlement at runtime (see scripts/sign.sh).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-lib=framework=Hypervisor");
    }
}
