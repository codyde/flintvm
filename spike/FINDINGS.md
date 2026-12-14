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
| Save/restore | **fails** with "permission denied" — see below |

## Save/restore blocker (open)

`saveMachineStateToURL` fails with "permission denied". The unified log shows the
VZ XPC service generating a Secure Enclave key for the save file and failing with
`errSecInteractionNotAllowed`. At the time the console session was logged in but
the screen was locked (`CGSSessionScreenIsLocked = true`).

Hypothesis: VZ save files are encrypted with a key that can only be created (and
probably used) while the user session is unlocked. If true, VZ snapshots are not
usable on a headless or locked Mac, which affects fork/nap/checkpoint design.
Next: repeat with the screen unlocked, then test restore after re-locking.

## Gotchas

- `~/.cargo/bin/cargo` on the M1 is a broken rustup shim; put
  `~/.rustup/toolchains/stable-aarch64-apple-darwin/bin` first on PATH.
- aarch64-musl links with `rust-lld` + `link-self-contained=yes`; no C cross toolchain needed.
- VZ needs absolute file URLs, including for a save file that does not exist yet.
- In zsh, `log` is a builtin; use `/usr/bin/log`.
- `sudo` needs a password on the M1, so `pmset` cannot be changed; sleep is already 0 on AC.
