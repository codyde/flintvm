# Host directory sharing (virtio-fs)

`flintvm run -v HOST:GUEST[:ro] IMAGE` gives the guest a live, writable view of a
host directory. The guest mounts it with `mount -t virtiofs TAG GUEST` (done at
boot by `flint-agent` from the `flint.mounts=` kernel cmdline token).

## Implementation

- **Device**: `crates/devices/src/virtio/fs` implements virtio-fs
  (`VIRTIO_ID_FS = 26`) over the existing synchronous virtio-mmio transport:
  two queues (0 = high-priority `forget`, 1 = FUSE requests), tag + 
  `num_request_queues=1` in config space, no DAX, plain FUSE read/write.
  Requests are serviced in `handle_notify` on the vCPU MMIO exit (same model as
  blk/net); no worker thread, no shared-memory region.
- **FUSE stack**: ported from libkrun's `src/devices/src/virtio/fs/` (Apache-2.0)
  including its **macOS passthrough** backend; see `NOTICE` and file headers.
  The FUSE protocol definitions, `Server` dispatch, `FileSystem` trait, inode
  allocator and multi-key map come from libkrun/crosvm. DAX/SHM mapping and the
  gpuvm worker plumbing were removed.
- **macOS handling** (in `macos/passthrough.rs`):
  - files and directories are addressed by `/.vol/<dev>/<ino>` vnode paths and
    `fd`-based operations (`openat`/`fstatat`/`unlinkat`); there is no `O_PATH`;
  - inode identity is the host `(dev, ino)` pair, mapped to stable FUSE nodeids
    through the inode table; case-insensitive APFS names are resolved by the
    host and `lookup` returns the canonical entry;
  - guest-visible ownership is configurable; the default is root (`0:0`)
    (`LinuxSimplifiedFixedOwner` semantics), so host files appear owned by root
    in the guest while permissions are the host modes. `--share-owner UID[:GID]`
    (or `share_owner` in `--config`) reports another uid/gid;
  - extended attributes for a non-`com.apple.*`, non-`security.capability` name
    pass through to the host (`user.*` xattrs work); macOS-internal xattrs are
    filtered;
  - symlinks, `chmod`, `chown`/`setattr`, rename, link, readdir/readdirplus,
    O_APPEND writes and `lseek` are handled by the passthrough backend.
- **Read-only**: `:ro` wraps the backend in `PassthroughFsRo`, which rejects
  mutating operations with `EROFS` and clears `WRITEBACK_CACHE`; `--share ...
  :ro` also omits the path from the Seatbelt writable allow-list, and the guest
  mount is passed `ro` when requested by `flint.mounts=...:ro`.
- **Sandbox**: each share's canonical host path is added to the Seatbelt
  readable allow-list and, unless read-only, to the writable list. No other
  host directory becomes reachable; the VMM still runs under the targeted-deny
  profile.

## Flags and configuration

`flintvm-vmm`:

```
--share TAG=/host/path[:ro]     # repeatable
--share-owner UID[:GID]         # default 0:0
```

`--config file.json` accepts the same values:

```json
{
  "shares": ["work=/host/repo", "assets=/host/assets:ro"],
  "share_owner": "0:0"
}
```

Relative paths in `--config` resolve against the config file's directory;
relative paths on the CLI resolve against the current directory. Tags are
1–36 bytes without `:` or `/` and are exposed to the guest as the mount source.

`flintvmd` / CLI minimally expose the same feature as volumes:

```
flintvm run -v ./repo:/work alpine
flintvm run -v ./repo:/work:ro -v ./assets:/assets:ro alpine
flintvm fork SNAPSHOT --allow-shared-writes
```

`CreateVmRequest.volumes` (`host`, `guest`, `read_only`) is the wire shape;
the daemon canonicalizes/validates host paths, rejects duplicate or relative
guest mount points, assigns deterministic tags `vol0`, `vol1`, … and appends
`flint.mounts=vol0:/work,vol1:/assets:ro` to the kernel cmdline. `flint-agent`
parses `flint.mounts=TAG:/guest/path[:ro][,...]` and mounts each share with
`mount(2)` (`virtiofs`), retrying briefly while the virtio-fs device
probes. The `VmInfo.volumes` / `SnapshotInfo.volumes` fields carry the shares
through stop/start and snapshots; the VMM rebuilds matching `--share` flags on
every start/restore.

## Snapshots and forks

**A VM with shares can be snapshotted.** The device's saved state includes the
share configuration (tag, host path, read-only flag, owner) and the FUSE
server's inode and open-handle tables. On restore the VMM requires a matching
`--share` for every `virtio-fs:<tag>` device record:

- missing share → restore fails with `snapshot contains virtio-fs share ...`;
- different tag, host path or read-only mode → the device's `restore()` rejects
  the snapshot (`share ... != configured ...`).

The guest's existing mount stays usable because inode nodeids and handles are
preserved; open files are reopened by host `(dev, ino)` path with their access
flags, and cached directory streams are restored. Limitation: a file that was
unlinked while open on the host at snapshot time has no path to reopen and the
restore reports an error for that handle (snapshot after closing such files).

**Forks and writable shares.** Forking a snapshot with any read-write share is
refused by default because all clones would concurrently write the same host
directory:

```
error: snapshot vm/base has writable host share (/host/repo -> /work); forked
clones would write the same host directory
  hint: pass --allow-shared-writes to fork anyway, or snapshot with a read-only share
```

`--allow-shared-writes` (`ForkRequest.allow_shared_writes = true`) explicitly
permits it. Read-only shares fork without restriction. Direct `flintvm-vmm
--restore` has no fork switch: the caller must pass the same `--share` flags.

## Tests

- Unit tests (`cargo test -p flint-devices fs::`, macOS): FUSE op handlers on a
  temp dir (`create`/`write`/`read`/`getattr`/`setattr`/`symlink`/`readlink`/
  `mkdir`/`rename`/`readdir`/`statfs`/xattr/unlink), read-only `EROFS`, FUSE
  state export/import, device identity/config/snapshot validation, bad tags.
- E2E (`tests/e2e-virtiofs.sh` on M1): `flintvm run -v` + guest/host mutations,
  read-only share, `git init && git status` in the guest, snapshot/fork
  semantics, and the optional benchmark.

## Benchmarks

`tests/e2e-virtiofs.sh --bench` runs inside a 2-vCPU, 512 MiB Alpine guest
(6.18.67-flint kernel, guest has git) and compares a shared host directory
(`-v HOST:/work`, macOS APFS via virtio-fs) with the guest's own ext4 root disk.
The repo tree is the flintvm worktree at `HEAD` (200 tracked files). Timings are
from the guest; `create10k` is a serial shell loop creating 10,000 2-byte files,
`du` is `du -sk`, sequential write is 3 × 64 MiB `dd conv=fsync`, sequential
read is 5 × 64 MiB `dd iflag=direct` (bypasses the guest page cache), and
`git status --porcelain` is averaged over 20 runs. Host load average was 3.5–5.4
(1-minute) during the final runs.

| Workload | Shared (virtio-fs) | Guest ext4 |
|---|---|---|
| create 10,000 files | 2.0–3.4 s | 80–100 ms |
| `du` of 10k files (5×) | 310–440 ms (40,000 KiB) | 50–60 ms (10,228 KiB) |
| sequential write (64 MiB, fsync) | 1.0–2.0 GiB/s | 0.32–0.42 GiB/s |
| sequential direct read (64 MiB) | 5.3–5.8 GiB/s | 0.54–0.69 GiB/s |
| `git status` (200-file repo, 20× avg) | 7–8.5 ms | 0.5–1.0 ms |

Interpretation: metadata operations pay one synchronous FUSE round trip per
file (`~0.2–0.3 ms` each; the shell loop is serial), so bulk tiny-file creation
is ~25× slower than local ext4, while `git status` (warm metadata) is a few
milliseconds and large sequential I/O runs at 1–2 GiB/s (write+fsync) and
5+ GiB/s (read from host page cache). The host directory's APFS 4 KiB blocks
also make `du` report 40 MB vs 10 MB for ext4's 1 KiB blocks.

During multi-vCPU benchmarking we hit an intermittent `fuse_direct_IO` stall:
`VirtioMmio::notify` read `VIRTQ_AVAIL_F_NO_INTERRUPT` *before* servicing the
queue, so a guest clearing the flag concurrently on the other vCPU could lose
the completion IRQ. Suppression is now checked after `handle_notify` (with a
regression test in `mmio.rs`); 20/20 2-vCPU direct-read rounds passed after the
fix.
