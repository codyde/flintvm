# Dependency license audit

Audit date: 2026-12-14; dependency list refreshed 2026-12-15 for the plugin
crate (`crates/flintvm-plugin`, milestones 1-2). Scope: every third-party crate linked into the flintvm
CLI, daemon, VMM, image builder, network stack and guest agent (main workspace
plus `crates/flint-agent`), and the non-Cargo components bundled in a release.
This is an engineering license-metadata audit, not legal advice.

## Tools and method

- **cargo-about 0.9.3** with [about.toml](../about.toml) (accepted-license list)
  and `cargo about generate --format json` — exited 0 with no unresolved
  licenses after adding the accepted list below.
- **cargo-deny 0.22.3** with [deny.toml](../deny.toml): `cargo deny check`
  (advisories, bans, licenses, sources) passes for the root workspace and for
  `crates/flint-agent`. CI runs it on Linux.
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

- **267 third-party crates** across the two workspaces (deduplicated). Full
  list: [third_party/dependency-licenses.tsv](../third_party/dependency-licenses.tsv).
- **No GPL, AGPL or LGPL-only crate is linked.** Every dual/triple-licensed
  crate offers a permissive option that flintvm relies on.
- License expression distribution (unique expressions):

| Crates | Expression |
|---:|---|
| 158 | MIT OR Apache-2.0 |
| 42 | MIT |
| 13 | Apache-2.0 OR MIT |
| 10 | MIT/Apache-2.0 (legacy SPDX form) |
| 6 | Unlicense OR MIT |
| 5 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| 3 | Apache-2.0 |
| 3 | ISC |
| 3 | BSD-3-Clause |
| 2 | Zlib |
| 2 | 0BSD |
| 2 | MIT OR Apache-2.0 OR LGPL-2.1-or-later |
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
| `sha2-asm` | 0.6.4 | MIT | Enabled through `sha2`'s `asm` feature: SHA-256 with the ARMv8 crypto instructions (runtime-detected), for hashing multi-GiB plugin guest images. RustCrypto. |
| `minisign-verify` | 0.3.2 | MIT | Plugin manifest/index signature verification in `crates/flintvm-plugin` (linked into `flintvm`). No dependencies. |
| `plist`, `quick-xml`, `time`, `toml`, `semver` | 1.10.5, 0.42.0, 0.3.55, 1.2.3, 1.0.28 | MIT / MIT OR Apache-2.0 | Plugin plans: LaunchAgent property lists, manifest parsing, version checks (`crates/flintvm-plugin`). |
| `minisign` (+ `scrypt`, `salsa20`, `pbkdf2`, `hmac`, `ct-codecs`, `rpassword`, `rtoolbox`) | 0.11.0 | MIT / Apache-2.0 / MIT OR Apache-2.0 | **Test and publisher tooling only** (`flintvm-plugin` feature `fixtures`: key generation and signing for fixtures). Not linked into shipped binaries. |
| `security-framework`, `security-framework-sys`, `core-foundation`, `core-foundation-sys` | 3.7.0, 2.17.0, 0.10.1, 0.8.7 | MIT OR Apache-2.0 | macOS only: the plugin Keychain broker (login Keychain generic passwords) in `crates/flintvm-plugin`. |
| `rcgen` (+ `pem`, `yasna`; `x509-parser`/`asn1-rs` family listed by cargo metadata as optional) | 0.14.12 | MIT OR Apache-2.0 / MIT / ISC | **Test and publisher tooling only** (`fixtures` feature): throwaway TLS CA and leaf certificates generated at test time, so no private keys are committed. Not linked into shipped binaries. |

### cargo-deny findings and fixes (2026-12-14)

`cargo deny check` initially failed on advisories and bans; both were fixed
rather than ignored:

| Finding | Resolution |
|---|---|
| **RUSTSEC-2026-0459** — `libsqlite3-sys` 0.30.1 (via `rusqlite` 0.32.1) bundles SQLite < 3.54.0, which can return uninitialized page-cache memory for a crafted database + WAL pair | Upgraded `rusqlite` 0.32 → **0.41.1** / `libsqlite3-sys` 0.30.1 → **0.39.1** (SQLite 3.54.1). Requires Rust 1.89+ (flintvm builds with stable ≥1.98); two `u64` bind parameters in `crates/flintd/src/store.rs` were cast to `i64`. `flintvmd` tests pass. |
| **RUSTSEC-2026-0649 / -0650 / related serde_json advisories** — `serde_json` 1.0.154 in the guest-agent workspace lockfile (RawValue validation, stack-overflow depth bypass, bool map-key message) | `cargo update` in `crates/flint-agent`: `serde_json` 1.0.154 → **1.0.157**, serde 1.0.230. The root workspace already used 1.0.157. |
| **Wildcard path dependencies** (`wildcards = "deny"`) — workspace crates are publishable, so cargo-deny flags `path = "…"` without a version | Added `publish = false` to all workspace crates (never published to crates.io); `allow-wildcard-paths` then applies. |
| Duplicate crate versions (`base64`, `bitflags`, `getrandom`, `r-efi`, `syn` 2/3, `windows-*`) | Allowed as warnings (`multiple-versions = "warn"`); each duplicate is a transitive dependency pinned by different upstreams. |

`deny.toml` policy: advisories `yanked = "warn"` with no ignores; licenses
allow-list identical to `about.toml`; bans deny wildcards, multiple versions
warn; sources allow only the crates.io registry and no git sources. Results:
`advisories ok, bans ok, licenses ok, sources ok` for both workspaces.
`cargo-about` also emits no unresolved-license errors (one benign warning that
the dev-only `fdt` MPL-2.0 allowance was not encountered in a non-dev graph).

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
- `python3 scripts/rust-notices.py` collects top-level license and notice
  files from both locked dependency graphs into the release's
  `third_party/licenses/rust-dependencies.txt`. For packages missing these
  files it uses the Apache-2.0 option where available or the pinned MIT
  license copies described in THIRD_PARTY.md. This does not inspect every
  source file for additional notices.
- OCI guest images and the built-in `agent` image's Ubuntu packages are
  third-party works fetched at runtime, not redistributed by flintvm.
