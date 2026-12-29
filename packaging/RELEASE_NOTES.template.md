# flintvm @VERSION@

**Linux microVMs on Apple silicon, fast enough to feel local.**

flintvm runs real ARM64 Linux virtual machines on your Mac — with fast cold
boots, millisecond snapshot restores, copy-on-write forks, OCI images,
userspace networking, virtio-fs host mounts, and persistent agent workspaces.

**Platform:** Apple silicon (M1 or newer) and macOS 15 (Sequoia) or newer.
Built for trusted workloads — there is no security boundary between guest and
host yet.

## Install

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh
```

Website and distribution: <https://flintvm.buildwithcode.io/>

## Corresponding source and license materials

Every release carries the complete corresponding source for the GPL-2.0
components next to the binary tarball (and the same files are served under
`https://flintvm.buildwithcode.io/dist/v@VERSION@/`):

- Guest kernel (GPL-2.0) — Linux @KERNEL_VERSION@ built from the unmodified
  upstream tarball with the pinned config:
  [`@KERNEL_SOURCE@`](https://flintvm.buildwithcode.io/dist/v@VERSION@/@KERNEL_SOURCE@)
  ([sha256](https://flintvm.buildwithcode.io/dist/v@VERSION@/@KERNEL_SOURCE@.sha256))
  and the metadata / written-offer bundle
  [`@KERNEL_META@`](https://flintvm.buildwithcode.io/dist/v@VERSION@/@KERNEL_META@)
  ([sha256](https://flintvm.buildwithcode.io/dist/v@VERSION@/@KERNEL_META@.sha256)).
- e2fsprogs @E2FS_VERSION@ (GPL-2.0 with library exceptions; bundled
  `mke2fs`/`debugfs` in the tarball's `share/flintvm/`):
  [`@E2FS_SOURCE@`](https://flintvm.buildwithcode.io/dist/v@VERSION@/@E2FS_SOURCE@)
  ([sha256](https://flintvm.buildwithcode.io/dist/v@VERSION@/@E2FS_SOURCE@.sha256)),
  [`e2fsprogs-NOTICE`](https://flintvm.buildwithcode.io/dist/v@VERSION@/e2fsprogs-NOTICE),
  and the rebuild script `share/flintvm/build-e2fsprogs.sh` inside the tarball.
- Notices and third-party license texts ship in the tarball (`LICENSE`,
  `NOTICE`, `THIRD_PARTY.md`, `third_party/`); the bundled Rust dependency
  license list is `third_party/dependency-licenses.tsv` and the audit is in
  `docs/license-audit.md`. `flintvm licenses` prints the bundled components and
  their licenses.

## Binary artifact

- `@TARBALL@` (sha256
  `@SHA256@`)
  and `@TARBALL@.sha256`.

Tarball layout:

```
flintvm-@VERSION@-darwin-arm64/
  bin/{flintvm,flintvmd,flintvm-vmm}
  bin/{flint,flintd,flint-vmm}   0.1 names until 0.4.0 (shim, symlinks)
  share/flintvm/{vmlinux,flint-agent,Flintfile,presets.json,
               mke2fs,debugfs,mke2fs.conf,e2fsprogs-NOTICE,
               @E2FS_SOURCE@,build-e2fsprogs.sh}
  third_party/{licenses/,dependency-licenses.tsv}
  LICENSE  NOTICE  THIRD_PARTY.md  README.md
```

## Known limitations

- Apple silicon + macOS 15+ only; ARM64 Linux guests only.
- Trusted workloads only: the guest is not yet a security boundary against the
  host.
- Snapshots and forks via the CLI (and workspace warm stop/fork) are limited to
  VMs with at most 2 vCPUs in this release.
- Userspace networking is IPv4-only; `-p` forwards bind host loopback.
- Snapshots are host/VMM-build-specific and plaintext at rest; managed secrets
  are scrubbed before snapshots but running processes keep their own copies.
- The built-in `agent` image needs network on first use and contains the CLIs
  but no credentials.

## License

Apache-2.0 (see `LICENSE`). The guest kernel and e2fsprogs are GPL-2.0; their
corresponding sources are linked above and shipped with every release.
Third-party attributions are in `NOTICE` and `THIRD_PARTY.md`.
