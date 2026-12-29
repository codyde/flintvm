# Third-party components and licenses

flintvm (formerly flint) itself is licensed under Apache-2.0 (see [LICENSE](LICENSE)). This file
lists every third-party component bundled with or linked into a flintvm release,
its license and its upstream source. The same summary is available from the CLI
with `flintvm licenses` (machine-readable with `flintvm licenses --json`); full
license texts and notices are in [NOTICE](NOTICE) and
[third_party/licenses/](third_party/licenses/).

## Bundled / derived components

| Component | Used in flintvm | License | Source |
|---|---|---|---|
| **flintvm** | CLI `flintvm`, daemon `flintvmd`, libs | Apache-2.0 | https://flintvm.buildwithcode.io/ |
| **ignition** (commit `0282ea0f317e6fc8992acc330af797d857422888`) | Most of the VMM crates: `crates/arch`, `crates/hvf`, `crates/devices`, `crates/vmm`, `crates/vmnet`, `crates/sandbox`, launcher in `crates/flint-vmm` (modified by flint; see file headers) | Apache-2.0 (Copyright 2026 Vadim Likholetov) | https://github.com/vadika/ignition/tree/0282ea0f317e6fc8992acc330af797d857422888 |
| **libkrun** (commit `5b6dc943c3534649b98721cbf9ce241280d817b0`) | HVF backend in `crates/hvf` (via ignition); virtio-fs device and macOS passthrough FUSE server in `crates/devices/src/virtio/fs` (modified by flint) | Apache-2.0 (Copyright the libkrun authors) | https://github.com/containers/libkrun/tree/5b6dc943c3534649b98721cbf9ce241280d817b0 |
| **crosvm** | FUSE protocol/server code underlying the virtio-fs port (via libkrun) | BSD-3-Clause (Copyright 2019 The Chromium OS Authors) — full text in [third_party/licenses/crosvm-LICENSE.txt](third_party/licenses/crosvm-LICENSE.txt) | https://github.com/google/crosvm |
| **AWS Firecracker** | `images/kernel/config-flint-aarch64` derived from `microvm-kernel-ci-aarch64-6.1.config` (resolved for Linux 6.18.67; changes in `images/kernel/README.md`); hybrid-vsock UDS protocol compatibility | Apache-2.0 (Copyright Amazon.com, Inc. or its affiliates); NOTICE in [third_party/licenses/firecracker-NOTICE.txt](third_party/licenses/firecracker-NOTICE.txt) | https://github.com/firecracker-microvm/firecracker |
| **rust-vmm crates** (`vm-fdt` 0.3.0, `vm-superio` 0.8.2, virtio/vhost building blocks) | VMM device tree/serial console and virtio support | Apache-2.0 OR BSD-3-Clause (per crate; see dependency list) | https://github.com/rust-vmm |
| **smoltcp** 0.12.0 | TCP/IP stack in `crates/flint-net` (user-space NAT gateway) | 0BSD | https://github.com/smoltcp-rs/smoltcp |
| **Linux kernel** 6.18.67 (`6.18.67-flint`) | Guest kernel `Image` in `share/flintvm/vmlinux`, built from the pinned upstream tarball with `images/kernel/config-flint-aarch64` (no source patches) | GPL-2.0 (with Linux syscall note) | https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.67.tar.xz (source + build recipe in `flint-kernel-6.18.67-source.tar.xz` and `flint-kernel-6.18.67-source-metadata.tar.xz`) |
| **e2fsprogs** 1.47.3 (`mke2fs`, `debugfs`) | Separate host programs in `share/flintvm/mke2fs`, `share/flintvm/debugfs` (bundled in the macOS release tarball; invoked by the image builder) | GPL-2.0 with library exceptions (upstream NOTICE ships as `share/flintvm/e2fsprogs-NOTICE`; full text in the upstream tarball) | https://e2fsprogs.sourceforge.net/ and https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v1.47.3/ (source `e2fsprogs-1.47.3.tar.xz`, rebuild script `build-e2fsprogs.sh`) |

Linux and e2fsprogs are GPL-2.0 works distributed as separate programs/archives
(Linux is the guest kernel; e2fsprogs tools run as child processes from the host
and are not linked into flint's binaries). Their complete corresponding source,
license texts, configs and build scripts are distributed with every release:
inside the release tarball (`share/flintvm/e2fsprogs-*`, Linux source bundles are
attached separately) and as standalone assets next to the binary tarball
(`flint-kernel-6.18.67-source.tar.xz`, `flint-kernel-6.18.67-source-metadata.tar.xz`,
`e2fsprogs-1.47.3.tar.xz`, and their `.sha256` files). See
[docs/RELEASING.md](docs/RELEASING.md) for the distribution layout.

## Rust dependencies (linked into the binaries)

The Rust dependency graphs of the main workspace and the guest-agent workspace
contain 267 third-party crates. Every license expression is composed of
permissive or notice-preserving licenses; there is no GPL/AGPL dependency in the
shipped Rust binaries. The complete list (crate, version, license expression,
repository) is in [third_party/dependency-licenses.tsv](third_party/dependency-licenses.tsv);
the audit method, notable licenses and open items are recorded in
[docs/license-audit.md](docs/license-audit.md).

Notable entries:

- `fdt` 0.1.5 — MPL-2.0, **dev-dependency only** of `flint-arch` (tests; not
  linked into shipped binaries, not modified).
- `webpki-roots` 1.0.12 — CDLA-Permissive-2.0 (TLS root certificate data).
- `ring` 0.17.14 / `aws-lc-rs` / `aws-lc-sys` — Apache-2.0 AND/OR ISC.
- `r-efi` — MIT OR Apache-2.0 OR LGPL-2.1-or-later (flint uses the MIT/Apache
  option).
- `smoltcp` 0.12.0 — 0BSD.
- `minisign-verify` 0.3.2 — MIT (plugin signature verification);
  `security-framework` 3.7.0 — MIT OR Apache-2.0 (macOS Keychain broker for
  plugin credentials). The
  `minisign` signing and `rcgen` certificate crates and their dependencies are
  used only by tests and the
  publisher fixture tool (`flintvm-plugin` feature `fixtures`) and are not
  linked into shipped binaries.
- `unicode-ident` — (MIT OR Apache-2.0) AND Unicode-3.0.
- `zlib-rs`, `miniz_oxide`, `ryu`, `dunce`, `zstd-sys` — Zlib / BSL-1.0 /
  CC0-1.0 / BSD-2-Clause / BSD-3-Clause style permissive terms.

## Guest images

OCI images pulled with `flintvm pull` are third-party works under their own
licenses and are not redistributed with flintvm. The built-in `agent` image is
built from Ubuntu 24.04 and upstream packages at first use; its components keep
their own licenses.

## Files under `third_party/`

- `licenses/rust-dependencies.txt` — deduplicated crate notices. Regenerate with
  `python3 scripts/rust-notices.py` after changing either Cargo lockfile.
- `licenses/valuable-LICENSE.txt` and `licenses/rsqlite-vfs-LICENSE.txt` — MIT texts
  omitted from the published crates, from the corresponding repository revisions
  [valuable](https://github.com/tokio-rs/valuable/blob/9efc29b6e58cef28f6566a47aa7e142a55fead77/LICENSE)
  and [sqlite-wasm-rs](https://github.com/Spxg/sqlite-wasm-rs/blob/3d8318430bacd7d6a1aafdf5b5e54fb0fee8d451/LICENSE).

- `licenses/crosvm-LICENSE.txt` — BSD-3-Clause license for crosvm-derived
  virtio-fs code.
- `licenses/ignition-NOTICE.txt` — upstream ignition NOTICE.
- `licenses/firecracker-NOTICE.txt` — upstream Firecracker NOTICE.
- `dependency-licenses.tsv` — audited Rust dependency list.

Modified source files derived from ignition, libkrun or crosvm carry a
prominent change notice in their header (verified by
`scripts/check-attribution.sh`, run in CI and by `scripts/release.sh`).
