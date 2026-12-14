# Dependency license audit

Audit date: 2026-12-14. Scope: every third-party crate linked into the flint
CLI, daemon, VMM, image builder, network stack and guest agent (main workspace
plus `crates/flint-agent`), and the non-Cargo components bundled in a release.
This is an engineering license-metadata audit, not legal advice.

## Tools and method

- **cargo-about 0.9.3** with [about.toml](../about.toml) (accepted-license list)
  and `cargo about generate --format json` — exited 0 with no unresolved
  licenses after adding the accepted list below. (`cargo-deny` is not installed
  in the build environment; its license check is equivalent for this purpose
  and `cargo-about` was already available.)
- **cargo metadata --locked --format-version 1** for the root workspace and
  `crates/flint-agent`; local workspace members were dropped and the remaining
  packages deduplicated by `name@version` into
  [third_party/dependency-licenses.tsv](../third_party/dependency-licenses.tsv).
- Fixed during the audit: `crates/flint-vmm` (`flint-vmm-bin`) had no
  `license` field; it now uses `license.workspace = true` (Apache-2.0). The
  `cargo-about` warning about `flint-vmm-bin` disappeared.

Reproduce:

```sh
cargo about generate --format json -o /tmp/licenses.json
cargo metadata --locked --format-version 1 > /tmp/meta.json
cargo metadata --locked --format-version 1 \
  --manifest-path crates/flint-agent/Cargo.toml > /tmp/meta-agent.json
```

Accepted license identifiers in `about.toml`:
`0BSD`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `BSD-2-Clause`,
`BSD-3-Clause`, `BSL-1.0`, `CC0-1.0`, `CDLA-Permissive-2.0`, `ISC`, `MIT`,
`MIT-0`, `MPL-2.0`, `Unicode-3.0`, `Unlicense`, `Zlib`.

## Results

- **208 third-party crates** across the two workspaces (deduplicated). Full
  list: [third_party/dependency-licenses.tsv](../third_party/dependency-licenses.tsv).
- **No GPL, AGPL or LGPL-only crate is linked.** Every dual/triple-licensed
  crate offers a permissive option that flint relies on.
- License expression distribution (unique expressions):

| Crates | Expression |
|---:|---|
| 124 | MIT OR Apache-2.0 |
| 30 | MIT |
| 7 | Unlicense OR MIT |
| 7 | Apache-2.0 OR MIT |
| 7 | MIT/Apache-2.0 (legacy SPDX form) |
| 5 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| 3 | BSD-3-Clause |
| 2 | 0BSD |
| 2 | MIT OR Apache-2.0 OR LGPL-2.1-or-later |
| 2 | ISC |
| 2 | Apache-2.0 OR BSD-3-Clause |
| 2 | BSD-2-Clause OR Apache-2.0 OR MIT |
| 1 each | remaining permissive combinations (0BSD, Apache-2.0, BSL-1.0, CC0-1.0, CDLA-Permissive-2.0, MPL-2.0, Unicode-3.0, Zlib, Zstd's BSD-2/3, AWS-LC's ISC/Apache/MIT/BSD) |

### Notable licenses and decisions

| Crate | Version | License | Note |
|---|---|---|---|
| `fdt` | 0.1.5 | MPL-2.0 | **Dev-dependency only** of `flint-arch` (tests). Not linked into shipped binaries and not modified; source available at https://github.com/fdt-rs/fdt. File-level copyleft would apply only if distributed in modified form. |
| `webpki-roots` | 1.0.12 | CDLA-Permissive-2.0 | TLS root certificate data; data-only permissive license. |
| `smoltcp` | 0.12.0 | 0BSD | User-space TCP/IP stack in `crates/flint-net`. |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | TLS/crypto for `ureq` (image registry). |
| `aws-lc-rs` / `aws-lc-sys` | 1.20.0 / 0.48.0 | ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 … | Alternative crypto backend selected by `rustls`. |
| `r-efi` | 5.3.0, 7.2.0 | MIT OR Apache-2.0 OR LGPL-2.1-or-later | We rely on the MIT/Apache option; no LGPL code is linked under LGPL terms. |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 | Unicode data license notice required (preserved in crate sources). |
| `zlib-rs`, `miniz_oxide`, `ryu`, `dunce`, `zstd-sys` | — | Zlib / BSL-1.0 / CC0-1.0 / BSD-2-Clause / BSD-3-Clause | Permissive, attribution preserved in `third_party/dependency-licenses.tsv` and crate sources. |

## Non-Cargo components in a release

Audited in [THIRD_PARTY.md](../THIRD_PARTY.md) and [NOTICE](../NOTICE):

| Component | License | Corresponding source / notice |
|---|---|---|
| ignition (commit `0282ea0…`) | Apache-2.0 | NOTICE appendix, `third_party/licenses/ignition-NOTICE.txt` |
| libkrun (commit `5b6dc94…`) | Apache-2.0 | NOTICE; root LICENSE is the same Apache-2.0 text |
| crosvm (virtio-fs FUSE code) | BSD-3-Clause | `third_party/licenses/crosvm-LICENSE.txt`, shipped in the tarball |
| AWS Firecracker (kernel config base, protocol) | Apache-2.0 | NOTICE + `third_party/licenses/firecracker-NOTICE.txt` |
| Linux kernel 6.18.67-flint | GPL-2.0 | `flint-kernel-6.18.67-source.tar.xz` + metadata offer bundle on every release |
| e2fsprogs 1.47.3 (`mke2fs`, `debugfs`) | GPL-2.0 with exceptions | `e2fsprogs-1.47.3.tar.xz`, `e2fsprogs-NOTICE`, `build-e2fsprogs.sh` inside the tarball and as separate release assets |

`scripts/release.sh` refuses to produce a release unless the corresponding-source
artifacts for the kernel and e2fsprogs are present, and `scripts/check-attribution.sh`
checks the notices and file headers.

## Limitations

- License expressions come from crate manifests (cargo metadata), not a
  file-by-file scan of every vendored source tree; crates are unmodified
  upstream releases from crates.io (or git pins in `Cargo.lock`).
- The dev-only dependency graph includes test-only crates (for example `fdt`);
  they are not shipped in the release binaries.
- Transitive copyright notices inside crates.io sources are preserved inside
  the crates themselves; binary distributions rely on the license texts and
  this manifest. A full `cargo-about` HTML attribution bundle (license texts
  for every crate) can be generated from `about.toml` for a release if desired.
- OCI guest images and the built-in `agent` image's Ubuntu packages are
  third-party works fetched at runtime, not redistributed by flint.
