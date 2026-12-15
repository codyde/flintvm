# flint-image

OCI images → bootable **arm64 ext4 root disks** for flintvm microVMs.

`flintvm run ubuntu` / `flintvm pull python:3.12` need a root filesystem that the
guest kernel can mount, with the image's ownership and metadata intact, built
without `sudo` on macOS. This crate does that and exposes it as a library for
`flintvmd`, plus a small `flint-image` developer CLI.

```text
reference ──▶ resolve linux/arm64/v8 manifest ──▶ layer blobs (sha256, resumable)
                                                        │
                                          flatten in order, apply whiteouts
                                                        ▼
                                             rootfs.tar (+ flintvm bits)
                                                        │
                                  extract → mke2fs -d staging → debugfs fixups
                                                        ▼
                                    rootfs.ext4 (sparse, immutable) + meta.json
                                                        │
                                          clonefile(2) per VM (APFS)
```

## CLI

```console
$ flint-image pull                 # default image: alpine (latest)
$ flint-image pull alpine:3.21 --agent ~/flint/assets/flint-agent
$ flint-image pull python:3.12-slim --size 4G
$ flint-image build ubuntu:24.04        # rebuild from cached layers
$ flint-image ls
$ flint-image info alpine:3.21
$ flint-image resolve ghcr.io/owner/app:tag
$ flint-image clone alpine:3.21 /tmp/vm.ext4
$ flint-image rm alpine:3.21
$ flint-image prune              # delete layer blobs no built image references
$ flint-image resolve alpine --refresh   # bypass the 10-minute resolve cache
$ flint-image resolve alpine              # cached: no registry request

$ flint-image kernel fetch        # pinned guest kernel -> ~/.flintvm/kernels
$ flint-image kernel ls
$ flint-image kernel path
$ flint-image kernel fetch --from images/kernel/out/flint-kernel-6.18.67-arm64
```

The store defaults to `~/.flintvm/images` (override with `--store` or
`$FLINTVM_IMAGE_STORE`). `pull` resolves, downloads, flattens, injects the agent
and builds the ext4; with no reference it pulls `alpine`. `build` skips the
registry if the layers are cached.

Tag resolutions are cached for 10 minutes (`--manifest-ttl SECS`,
`FLINTVM_MANIFEST_TTL_SECS`, or `BuildOptions::manifest_ttl_secs`; 0 disables the
cache). A cached `resolve` makes the second `flintvm run alpine` instant, while
`--refresh` forces a registry check. Digest references are immutable but use
the same TTL policy.

Measured on the M1: cold default pull + build `alpine` = 1.53 s internally
(1.75 s wall); cached `resolve alpine` = 10.8 ms median; cached
`pull alpine` = 236 ms; `resolve --refresh` = 1.0 s.

## Library

```rust
use flint_image::{BuildOptions, Store};

let store = Store::open_default()?;
let opts = BuildOptions {
    agent: Some("/path/to/flint-agent".into()),
    ..BuildOptions::default()
};
let progress = |p: flint_image::Progress| eprintln!("{} {:?}", p.phase, p.message);
let image = store.pull("python:3.12-slim", &opts, Some(&progress))?;

println!("disk:     {}", image.disk.display());
println!("command:  {:?}", image.meta.config.command()); // Entrypoint + Cmd
println!("env:      {:?}", image.meta.config.env);

// Per-VM writable disk: instant APFS clone of the 0444 base (copy fallback).
image.clone_to("/tmp/vm-python.ext4".as_ref())?;
```

`Store::{resolve, resolve_with, pull, rebuild, list, get, remove, prune}` are
the daemon-facing entry points. `Progress` reports `phase`, `layer_index/layer_count`,
per-layer `layer_done/layer_total` and `overall_done/overall_total`, so a CLI can
draw both per-layer and whole-pull bars. Layers download in parallel
(`BuildOptions::layer_threads`, default 4).

## What gets injected

Only flintvm's own bits are added on top of the image; everything else is left
alone:

- `/sbin/flint-agent` (from `BuildOptions::agent`, mode 0755, uid 0) and
  `/sbin/flint-init` → `flint-agent` for the documented `init=/sbin/flint-init`
  boot path;
- mount points `/proc /sys /dev /run /tmp` (0755, `/tmp` is 01777) — existing
  directories keep their metadata;
- `/etc/resolv.conf` and `/etc/hostname` placeholders, rewritten by the agent at
  boot from the kernel cmdline;
- `/etc/flint/env` (OCI `Env`, one `KEY=VALUE` per line), `/etc/flint/cmd.json`
  (`{"entrypoint":[...],"cmd":[...]}`), and `/etc/flint/workdir` /
  `/etc/flint/user` when the image sets them. These are exec defaults for
  `flint-agent`; they are written through merged-usr parent symlinks and
  replaced idempotently on every build. `/etc/flint` is reserved: a stale
  workdir/user inherited from an image is removed when the config does not set
  one.

The image's full OCI config (`Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User`,
labels, exposed ports, stop signal) is also stored in `meta.json` next to the
disk.

## Guest kernel assets

`assets.rs` pins flintvm's own kernel (`images/kernel/`, Linux 6.18.67 LTS,
`uname` `6.18.67-flint`, 18,266,624 bytes, sha256
`128a279a…`). `fetch_kernel` downloads the asset by URL, streams it to a
`.part` file while hashing, verifies the sha256 and renames it into
`~/.flintvm/kernels/` (override with `FLINTVM_KERNEL_DIR`). Existing correct files
are skipped. The release URL is a placeholder for now; override it with
`FLINTVM_KERNEL_URL` / `FLINTVM_KERNEL_SHA256` (or `--kernel-url` / `--kernel-sha256`)
and install a local build with `install_from_file` / `kernel fetch --from`.
`ensure_default_kernel()` is the daemon's one-call first-run path.

## Store layout

```
$STORE/
  blobs/sha256/<hex>           layer blobs (content-addressed, sha256 verified)
  blobs/sha256/<hex>.ok        completion marker (cheap skip on later pulls)
  blobs/sha256/<hex>.part      in-progress download; resumed with HTTP Range
  images/<key>/rootfs.ext4     sparse base disk, mode 0444 (treat as immutable)
  images/<key>/rootfs.tar      flattened tar (unless --no-tar)
  images/<key>/meta.json       resolved digest, config, sizes, layer list, timings
```

`<key>` is the sanitised canonical reference, e.g.
`docker.io_library_python_3.12-slim`.

## Design notes

### Registry / auth

Blocking `ureq` + rustls. Anonymous bearer-token exchange from the registry's
`WWW-Authenticate` challenge works for Docker Hub (token realm
`auth.docker.io`), GHCR, quay.io and any distribution-spec registry; tokens are
cached per repository. Manifest lists and OCI indexes are resolved to
`linux/arm64` with variant `v8` (a missing variant is accepted). Layer blobs are
streamed to disk, hashed while writing, and only renamed into place when the
sha256 matches. Range requests make interrupted downloads resumable, and a
completed blob is skipped on the next pull via its `.ok` marker.

### Injection and merged usr

flintvm adds its agent and placeholders after flattening, but does not blindly
create `/sbin/flint-agent`: Ubuntu and Debian use merged-usr, where `/sbin`,
`/bin` and `/lib` are symlinks into `/usr`. Parent symlinks are resolved against
the merged tree, so the agent lands in `usr/sbin/flint-agent` and
`/sbin/flint-agent` still works. Replacing `/sbin` with a directory used to
break `ldconfig.real` and make `apt-get install` fail on Ubuntu; the matrix test
below covers it. Existing mount-point symlinks are left alone.

### Flattening and whiteouts

Each layer is materialised (gzip, zstd or plain tar; detected by magic) and
scanned once, recording entry metadata and data offsets. A merged tree applies
layers in order with OCI semantics:

- `.wh.<name>` removes the named path (and any subtree) from **lower** layers;
- `.wh..wh..opq` hides all lower-layer children of its directory, but the
  directory itself (and entries from the same layer) survive;
- a later file replaces a directory subtree, and a later directory replaces a
  file;
- parent directories that a layer omits are synthesised as root-owned 0755.

The output is one tar with parents before children and hardlinks after their
targets. uid/gid/mode, setuid bits, symlinks, hardlinks, device nodes and PAX
xattrs (`SCHILY.xattr.*`) are preserved. Sparse tar entries are expanded into a
spool file. The whiteout logic is pure Rust and covered by
`cargo test -p flint-image` on any host.

### ext4 without root

The original plan was `mke2fs -t ext4 -d rootfs.tar`, which populates an ext4
image straight from a tar and would keep ownership exactly. **Homebrew's
e2fsprogs 1.47.4 is compiled `--without-libarchive`**, so that path fails with:

```
__populate_fs_from_tar: you need to compile e2fsprogs without --without-libarchive
```

Instead, the flattened tar is extracted to a staging directory as the current
user and fed to `mke2fs -d <dir>`. mke2fs preserves modes, setuid, symlinks,
hardlinks and timestamps from the directory, but ownership necessarily becomes
the macOS user. A `debugfs` script then replays the tar's metadata directly into
the image's inodes:

```
sif "/path" uid 0
sif "/path" gid 0
sif "/path" mtime 1700000000
ea_set -f <xattr-bytes> "/path" security.capability
mknod "/path" c 1 3
```

`debugfs` recalculates inode checksums, and 10k fixups take about 0.2 s. This
needs only stock e2fsprogs (`brew install e2fsprogs`); the tar-based mke2fs
path can be added later if Homebrew enables libarchive.

Some images (the official `golang` image has both
`xt_connmark.h` and `xt_CONNMARK.h`) cannot be staged on default
case-insensitive APFS. flintvm detects case-colliding paths and switches to a
`debugfs` populator that creates the tree inside the ext4 image itself
(`mkdir`, `write`, `symlink`, `ln`, `mknod`, then `sif`/`ea_set`), so names never
touch the host filesystem. `FLINTVM_DEBUGFS_POPULATE=1` forces that path for
testing; it is slower (tens of seconds; 47 s for the 33k-entry golang image under load) but exact.

Other build choices: 4 KiB blocks, 256-byte inodes (`ea_set` needs the extra
inode space), no journal (`^has_journal`; per-VM disks are clones and microVMs
are killed, so journal replay is not worth it), `-m 0` (no reserved blocks).
The disk is the larger of 2 GiB (configurable), or content + 12.5% + 256 MiB
headroom. It is a sparse file: Python 3.12-slim is a 2.0 GiB disk using 124 MiB.
The base is chmod 0444; `clone_disk(src, dst)` uses `clonefile(2)` on APFS
(instant, copy-on-write) and falls back to a byte copy elsewhere.

### Limitations

- Linux/arm64 only, one platform per store. References with no arm64 manifest
  fail with `image X has no linux/arm64 variant; available: amd64, ...`.
- Staging normally happens on the store's filesystem; case-colliding images use
  the slower in-image `debugfs` populator instead. Non-UTF-8 paths are lossily
  converted.
- Layer blobs are never garbage-collected by `remove`; they are shared by
  digest between tags.
- OCI zstd layers and gzip layers are supported; foreign/non-distributable
  layers (Windows base images) are not relevant for arm64 Linux.
- The flattened tar is kept by default for debugging; `--no-tar` saves space.

## Testing

```console
$ cargo test -p flint-image                        # 48 pure-Rust tests
$ cargo test -p flint-image -- --ignored           # xattr -> ext4 roundtrip
$ cargo build --release -p flint-image
$ ./target/release/flint-image pull alpine:3.21 --agent ~/flint/assets/flint-init-spike
```

Measured on the M1 Pro testbed (fresh store, anonymous Docker Hub, current
agent and the 6.18.67-flint kernel). Pull+build and boot columns are separate
runs; boot uses 1 GiB / 2 vCPU and `--net user`.

| image | pull+build | boot→ping | disk (sparse / allocated) | check |
|---|---|---|---|---|
| alpine:3.21 | 1.5 s | 465 ms | 2.0 GiB / 10 MiB | Alpine 3.21 |
| debian:bookworm-slim | 5.4 s | 430 ms | 2.0 GiB / 80 MiB | Debian 12 |
| ubuntu:24.04 | 5.9 s | 454 ms | 2.0 GiB / 81 MiB | Ubuntu 24.04.5 |
| python:3.12-slim | 8.6 s | 760 ms | 2.0 GiB / 124 MiB | OpenSSL 3.5.9 |
| node:22-slim | 7.7 s | 641 ms | 2.0 GiB / 229 MiB | Node v22.24.0 |
| golang:1.23 | 46 s | 638 ms | 2.0 GiB / 858 MiB | go1.23.12 (debugfs path) |

All six install `curl` over the network, fetch `https://example.com` with HTTP
200, and `image_exec` runs with the image's `/etc/flint` env/workdir (golang
lands in `/go`, Node uses its entrypoint). `docker:27-dind` starts with a plain
`dockerd` (no flags) in 3.4 s, runs hello-world, publishes nginx on `:8080`
inside the guest, and a container reaches `https://example.com` through
Docker's bridge NAT plus flintvm's userspace network.

Boot timings vary with host load (earlier runs: 430–760 ms; the kernel bench
with the spike init is 154–218 ms). The kernel Image is 18,266,624 bytes,
sha256 `128a279a…`, built reproducibly (two fresh builds, same hash).
