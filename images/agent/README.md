# flintvm agent image

The built-in coding-agent workspace image. It is built by `flintvm build` from
[`Flintfile`](Flintfile) and registered under the name **`agent`**:

```sh
flintvm build -f images/agent/Flintfile -t agent   # explicit
flintvm run agent                                  # builds on first use, then shells as agent in /work
flintvm workspace create myws --image agent        # builds on first use, then creates a workspace
```

The Flintfile is also compiled into `flintvm` and `flintvmd`: `flintvm run agent` /
`flintvm workspace create --image agent` build it from the bundled copy when
`agent` is not registered yet, stream progress, and reuse the cached image
afterwards (`flintvm build -f images/agent/Flintfile -t agent` reports `cached`
when the recipe hash matches).

## Contents

Ubuntu 24.04 arm64 with:

- git, curl, build-essential, ripgrep, jq, sudo, unzip, tar, xz
- Python 3.12 with pip, and [uv](https://docs.astral.sh/uv/) (`pip install uv`)
- Node 22 + npm (NodeSource `setup_22.x`), pnpm
- Go 1.22 (`golang-go`)
- Docker CLI only (Docker's official static Linux arm64 tarball, `docker 29.10.2`);
  no daemon is installed or started
- coding-agent CLIs installed from npm, names verified against the registry on
  2026-12-14: `@anthropic-ai/claude-code` (2.1.346), `@openai/codex` (0.177.4),
  `opencode-ai` (1.19.6); binaries `claude`, `codex`, `opencode`
- a non-root `agent` user (uid 1001) with passwordless sudo, `/work` owned by
  `agent`, and shell defaults in `/home/agent/.bashrc`

No API keys, tokens or git credentials are baked into the image. Agent CLIs read
their credentials at runtime; secrets are injected per workspace by the CLI
lane's secrets support.

`/etc/flint/{env,cmd.json,workdir,user}` set the image defaults: `WORKDIR /work`,
`USER agent`, `CMD ["/bin/bash"]`, `SHELL=/bin/bash`, and the PATH/uv/go paths.

## Size and build time (M1 Pro)

| | |
|---|---|
| Disk | 12.0 GiB sparse (logical), about **3.0 GB** allocated on APFS |
| Explicit `flintvm build -f images/agent/Flintfile -t agent --no-cache` | **2m10s** |
| First-use build via `flintvm run agent` (includes boot + shell) | **2m44s** |
| Cached rebuild (same recipe hash) | **1 ms** |
| Boot to agent ping / shell | ~0.3–0.7 s |

Verification on the M1 after boot: all versions print (`git 2.43.0`,
`curl 8.5.0`, `ripgrep 14.1.0`, `jq 1.7`, `Python 3.12.3`, `uv 0.13.15`,
`Node v22.24.0`, `pnpm 12.29.0`, `Docker 29.10.2`, `claude 2.1.346`,
`codex-cli 0.177.4`, `opencode 1.19.6`, `go 1.22.2`); `sudo -n true` works as
`agent`; `dpkg --verify` reports zero checksum/owner mismatches (`dpkg --audit`
clean; the only `missing` lines are docs/man/locale stripped by the official
Ubuntu base plus `/var/lib/apt/lists/partial`); a 64 MiB random file written in
`/work` keeps the same sha256 after stop/start; and `git clone
https://github.com/psf/requests.git` followed by `pytest -q tests/test_utils.py`
gives `216 passed, 13 skipped`.
