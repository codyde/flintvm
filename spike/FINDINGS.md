# flint spike 1: Virtualization.framework from Rust

Testbed: M1 Pro, 8 cores, 16 GiB, macOS 27.2.1 (26B131), SIP on, reached over Rex.
Code: `flint-init/` (static aarch64-musl PID 1, vsock port 1024) and `flint-spike/`
(objc2-virtualization 0.3 host, ad-hoc signed with `com.apple.security.virtualization`).
Guest kernel: Firecracker CI `v1.15/aarch64/vmlinux-6.1.155` (uncompressed Image;
PCI, virtio-pci, vsock, virtio console, balloon built in). Initramfs: 238 KB.

## Results (2026-12-14)

| Measurement | Result |
|---|---|
| Boot to first host→guest vsock reply, 2 vCPU / 512 MiB | 315 ms first run; guest uptime at reply 155 ms |
| 25 boot→ping→stop cycles | p50 287 ms, p95 295 ms, max 297 ms |
| `VZVirtualMachine` create | ~18 ms |
| `start` completion | ~130 ms |
| `stop` | ~1.4 ms |
| Host-initiated vsock connect | works; dup'd fd used as a plain stream |
| Save, 512 MiB / 2 GiB guest | 250 ms / 0.9–1.1 s; files 11 MiB / 22 MiB (touched pages only) |
| Restore → resume → guest reply, 512 MiB | 205–226 ms (resume ~0.2 ms, agent reply <1 ms) |
| Restore → resume → guest reply, 2 GiB | 378–430 ms |
| Pause | ~0.3 ms |
| Restore requires | the saved `VZGenericMachineIdentifier`; a fresh platform config fails with "invalid argument" |

## Save/restore depends on the screen lock

VZ encrypts save files with a Secure Enclave key (unified log: `SecKeyCreateRandomKey`
in `com.apple.Virtualization.VirtualMachine`). Observed on 2026-12-14:

| Screen state | Cold boot | Save | Restore |
|---|---|---|---|
| Locked for a long time, before any save this session | works | **fails** "permission denied" (`errSecInteractionNotAllowed`) | n/a |
| Unlocked | works | works | works |
| Locked a few seconds earlier | works | works | works (probably a grace period) |
| Locked several minutes | works | works | **fails** "permission denied", single or parallel |

So restoring a VZ snapshot needs an unlocked console session. A headless runner
can only rely on VZ restore if the Mac is set up with auto-login and no screen
lock, which is a security trade-off for a dedicated host and not acceptable on
a laptop. Pause/resume (no file) is unaffected and takes well under 1 ms.

Untested: behaviour after a reboot with auto-login; restoring into a cloned disk;
concurrent restores while unlocked (the parallel run happened while locked).

## Gotchas

- `~/.cargo/bin/cargo` on the M1 is a broken rustup shim; put
  `~/.rustup/toolchains/stable-aarch64-apple-darwin/bin` first on PATH.
- aarch64-musl links with `rust-lld` + `link-self-contained=yes`; no C cross toolchain needed.
- VZ needs absolute file URLs, including for a save file that does not exist yet.
- In zsh, `log` is a builtin; use `/usr/bin/log`.
- `sudo` needs a password on the M1, so `pmset` cannot be changed; sleep is already 0 on AC.

# Spike 1b: our own snapshots on Hypervisor.framework (no VZ)

`hvf-probe/probe.c`: in-kernel GIC (`hv_gic_create`, macOS 15+), a five-instruction
EL1 guest that increments a counter and HVCs. Save = vCPU GPRs/SIMD/25 EL1 sys regs/
vtimer offset (1008 B) + `hv_gic_state_get_data` (126 KB) + raw guest memory.
Restore = new process, `mmap(MAP_PRIVATE)` of the memory file, `hv_vm_map`, load
vCPU state, `hv_gic_set_state`, run. All runs below with the **screen locked**.

| Measurement | Result |
|---|---|
| Restore, 512 MiB guest, new process → first guest exit | 5–7 ms (+0.5 ms to run 500 iterations) |
| Restore, 2 GiB guest | 13–20 ms |
| Concurrent restores of one 512 MiB snapshot | 8 in 20 ms, 32 in 34 ms, 64 in 50 ms, 0 failures |
| 32 concurrent restores of a 2 GiB snapshot | 33 ms, 0 failures |
| 32 live 2 GiB clones | ~2.9 MB phys_footprint each; host free + page cache moved ~330 MB total |
| Correctness | counter continues from the saved value; memory file unchanged (copy-on-write) |
| Save, 2 GiB fully written | 2.8 s (naive full write; no dirty tracking) |

Conclusion: the primitives for Firecracker-style lazy, copy-on-write snapshots
exist in public Hypervisor.framework API on an M1 and do not involve the Secure
Enclave. Not yet shown: a real Linux guest (virtio devices, timers, PSCI,
multiple vCPUs) round-tripping through this format.

Gotcha: macOS `write()` returns EINVAL for a single write of 2 GiB or more.
