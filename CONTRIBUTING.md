# Contributing to flintvm

Thanks for helping. flintvm is an Apache-2.0 Rust microVM runtime for Apple
silicon; the most useful contributions are bug reports with a console log, DX
fixes, and tests that run without special hardware.

## Developer Certificate of Origin (DCO)

Every commit must be signed off. This certifies that you wrote the change or
have the right to submit it under the project's license (the Apache-2.0
Developer Certificate of Origin, <https://developercertificate.org/>):

```
git commit -s -m "vmm: keep the vsock muxer alive across pause"
```

The sign-off adds:

```
Signed-off-by: Your Name <you@example.com>
```

Use your real name and an email you can receive mail at. By signing off you
agree to the DCO for that contribution. There is no CLA.

## Before you start

- Read [PLAN.md](docs/PLAN.md), [PROTOCOL.md](docs/PROTOCOL.md) and
  [architecture.md](docs/architecture.md). The protocol is a contract: additive
  changes are fine, renames and removals need discussion first.
- For a larger change, open an issue describing the problem and the shape of the
  fix before writing a lot of code.
- Keep changes small and reviewable. One concern per PR, please; do not
  reformat unrelated files.

## Build

Requirements: Rust stable (edition 2024), macOS 15+ on Apple silicon for the
VMM, and Xcode Command Line Tools. Linux is fine for the pure-Rust crates and
the guest agent tests.

```sh
# host binaries
cargo build --workspace

# guest agent (static, aarch64-musl)
rustup target add aarch64-unknown-linux-musl
cargo build --manifest-path crates/flint-agent/Cargo.toml \
  --release --target aarch64-unknown-linux-musl

# a guest kernel (pinned config; Linux build host)
images/kernel/build.sh
```

`flintvm-vmm` must be signed after every build to use Hypervisor.framework:

```sh
codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
```

## Test

```sh
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test -p flint-api -p flint-client -p flintd -p flint
cargo test --manifest-path crates/flint-agent/Cargo.toml
```

The daemon and CLI tests use an in-process fake VMM (`FLINTVM_FAKE_VMM=1`), so
they run on any host. Tests that need HVF are gated behind a self-hosted macOS
runner (labels `self-hosted, macOS, ARM64, hvf`); GitHub's hosted macOS runners
are VMs without nested virtualization.

For a real end-to-end boot on your own Mac:

```sh
crates/flint-agent/scripts/e2e.sh
```

It builds a rootfs with the agent, boots it with `flintvm-vmm`, and exercises
exec, PTY, files and the sync op. Set `FLINTVM_ASSETS` if your kernel and Alpine
rootfs are not under `~/flint/assets`, and `FLINTVM_VMM` to test a specific build.

**If you touch the VMM, snapshot format, vsock bridge or agent protocol, say
what you ran on real hardware in the PR.** We merge on evidence, not vibes.

## Style

- `rustfmt` and `clippy` are the baseline; new code should not add warnings.
- Errors are part of the product. A user-facing error says what failed and what
  to do next (`CliError::hint`, `DaemonError::with_hint`); tests should cover
  the message where it matters.
- Every new command or flag gets `--help` text, a `--json` shape if it is a read
  command, and a docs example.
- Comments explain *why*, especially around HVF quirks, snapshot invariants and
  memory ordering. Cite the Apple/Firecracker/Linux behaviour you are relying
  on.
- Keep attribution headers in files derived from ignition/libkrun and update
  `NOTICE` when you import new code.

## Commit messages

Short imperative subject with an area prefix, then a body explaining the change
and the evidence:

```
vmm: retry the vsock handshake after restore

The guest listener can take a few milliseconds to accept after the GIC is
restored. Retry CONNECT for up to 250 ms instead of closing the connection.

Tested on M1 Pro: 200 restores, zero failed execs (was 6/200).
```

## Pull requests

- Include a test for behaviour changes, or explain why one is impossible.
- Run the commands above and paste the relevant output.
- Update docs when the user-visible surface changes (`README.md`, `docs/`,
  `--help`).
- Expect review on error messages and defaults; they are the product.

## Release process

Maintainers tag `vX.Y.Z`; the release workflow builds the kernel on Linux, then
the tarball on macOS arm64, signs `flintvm-vmm`, verifies the signature and
checksum, and attaches both to the GitHub release. The Homebrew formula lives in
`packaging/homebrew/flintvm.rb` (tap `codyde/homebrew-flint`). See
`scripts/release.sh` and `install.sh` for the exact layout.

## Reporting security issues

Do not open a public issue. See [SECURITY.md](SECURITY.md).

## Code of conduct

Participation is covered by [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

By contributing, you agree that your contribution is licensed under the Apache
License 2.0, without additional terms. See [LICENSE](LICENSE).
