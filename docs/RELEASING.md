# Releasing flintvm

Releases are built on an Apple-silicon Mac with `scripts/release.sh` (or by the
tag workflow in `.github/workflows/release.yml`). No release may be published
without the GPL corresponding-source artifacts for the guest kernel and
e2fsprogs, and the third-party notices. `scripts/release.sh` enforces this:
it runs `scripts/check-attribution.sh`, builds/verifies the kernel source
bundles and the e2fsprogs source archive, and refuses to finish if any of them
is missing or fails its checksum.

## Release assets (one directory, two channels)

Every release — the GitHub Release and the self-hosted
`https://flintvm.buildwithcode.io/dist/v<version>/` directory — carries the same
complete set:

| File | What |
|---|---|
| `flintvm-<version>-darwin-arm64.tar.gz` | Signed `flintvm`, `flintvmd`, `flintvm-vmm`, kernel Image, agent, `Flintfile`, presets, bundled `mke2fs`/`debugfs` + `mke2fs.conf`, e2fsprogs NOTICE + source + rebuild script, `LICENSE`, `NOTICE`, `THIRD_PARTY.md`, `third_party/`, `README.md` |
| `flintvm-<version>-darwin-arm64.tar.gz.sha256` | sha256 of the tarball |
| `flint-kernel-<kernel>-source.tar.xz` + `.sha256` | Linux kernel GPL-2.0 corresponding source: unmodified upstream tarball, `COPYING.linux`, pinned config, build scripts, manifest |
| `flint-kernel-<kernel>-source-metadata.tar.xz` + `.sha256` | Metadata / written-offer bundle: upstream URL + sha256, config, build scripts |
| `e2fsprogs-<version>.tar.xz` + `.sha256` | e2fsprogs GPL-2.0 corresponding source (also inside the tarball at `share/flintvm/`) |
| `e2fsprogs-NOTICE` | Upstream e2fsprogs NOTICE (also inside the tarball) |
| `RELEASE_NOTES.md` | User-facing notes; **must link** every corresponding-source file above |
| `install.sh` (self-hosted directory) | Installer matching the release (GitHub by default; `FLINTVM_DIST_URL=https://flintvm.buildwithcode.io/dist` selects the mirror) |

## Build

```sh
# on the Mac, from the tree to release
scripts/release.sh --kernel ~/flint/assets/vmlinux-flint --version <version> --jobs 4
```

`release.sh`:

1. builds `flintvm`, `flintvmd`, `flintvm-vmm` and the reproducible guest agent;
2. stages the tarball and builds the bundled `mke2fs`/`debugfs` + e2fsprogs
   source;
3. runs `scripts/check-attribution.sh` (NOTICE, THIRD_PARTY.md, license texts,
   file headers, kernel config notice);
4. ensures `images/kernel/out/flint-kernel-<kernel>-source.tar.xz` and
   `…-source-metadata.tar.xz` exist (building them with
   `images/kernel/source-bundle.sh` when absent), verifies their contents and
   checksums;
5. verifies the pinned e2fsprogs source sha256 and that the source, NOTICE and
   rebuild script are in the tarball;
6. copies the kernel source + metadata bundles and the e2fsprogs source/NOTICE
   next to the tarball in `dist/` with `.sha256` files;
7. writes `dist/RELEASE_NOTES.md` from `packaging/RELEASE_NOTES.template.md`
   if absent, or verifies that existing notes link every corresponding-source
   asset;
8. prints the full `gh release upload` command (binary + sources) and reminds
   that `dist/v<version>/` must carry the same files.

## Publish

- **GitHub Release:** upload every file printed by `release.sh` (binary
  tarball + sha, kernel source + sha, kernel metadata + sha, e2fsprogs source
  + sha + NOTICE, `RELEASE_NOTES.md`). The tag workflow does this automatically;
  when a Mac-built tarball is already attached it still uploads/refreshes the
  corresponding-source assets.
- **Website:** `https://flintvm.buildwithcode.io/dist/v<version>/` redirects to the
  GitHub release, so there is nothing to upload. Once the GitHub release is
  public, put the version in `site/latest` and merge it.

## Release checklist

- [ ] `scripts/check-attribution.sh` passes (also run in CI on Linux).
- [ ] `cargo about generate --format json -o /tmp/licenses.json` exits 0 with
      `about.toml`; update `third_party/dependency-licenses.tsv` and
      `docs/license-audit.md` if dependencies changed.
- [ ] Kernel source and metadata bundles are attached / present in
      `dist/v<version>/` and linked from `RELEASE_NOTES.md`.
- [ ] e2fsprogs source, NOTICE and rebuild script are in the tarball
      (`share/flintvm/`) and as standalone assets.
- [ ] Tarball signature/entitlement verified; checksums verify.
- [ ] `tests/ftue-mac.sh <tarball>` and `tests/e2e-mac.sh` pass against the
      installed binaries; `flintvm licenses` prints the component list.

## The old address

Installed copies of flintvm read the plugin index from
`https://flint.hatchway.run/plugins/index.toml`, which the `flint-feed` box
serves. Keep it up, and copy a changed `site/plugins/index.toml` and its
`.minisig` there too:

```sh
hatchway cp site/plugins/index.toml.minisig flint-feed:/srv/site/plugins/index.toml.minisig
hatchway cp site/plugins/index.toml flint-feed:/srv/site/plugins/index.toml
```

`scripts/publish-dist.sh` still updates the installer and downloads on that box.
