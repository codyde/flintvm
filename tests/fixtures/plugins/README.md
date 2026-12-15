# Plugin fixtures

Test data for `crates/flintvm-plugin` and `flintvm plugin`. Only public
material is committed: **no private keys, signatures or certificates.**

| Path | What it is |
|---|---|
| `hello-agent/plugin.toml` | A minimal, unrelated fake publisher (`hello.example`): one LaunchAgent serving a loopback status page, a device login and one brokered token. Proves a second publisher needs no core changes. |
| `hatchway/plugin.toml` | A plugin shaped like the design's hatchway example: four host programs, a guest image, login, Keychain items, a scoped flintvmd client and remote config. Fake publisher (`example.hatchway`), fake `.example` URLs. Planned, never run. |
| `index.toml` | A short-name index. |
| `hello-agent/artifacts/`, `hatchway/releases/` | Fake programs: a minimal arm64 Mach-O header plus a line of text (never executed), and a 2 KiB file with the ext4 superblock magic. |

Placeholders filled in at test time by
`flintvm_plugin::fixtures::World::prepare[_with]`, which copies this
directory to a temporary directory first:

| Placeholder | Becomes |
|---|---|
| `FIXTURE:<key>` (`hello-publisher`, `hatchway-publisher`, `fixture-index`) | a freshly generated Ed25519 minisign public key; the matching secret key stays in memory and signs the manifests and the index |
| `FIXTURE:sha256(<path>)`, `FIXTURE:size(<path>)` | the digest and size of that fixture file |
| `FIXTURE:test-tls` | `ca=<throwaway CA>;resolve=<host:443=127.0.0.1:port>,…`, the hello-agent program's (test-only) way to reach the loopback server |

`World` also generates a throwaway TLS CA and leaf (for `localhost`,
`127.0.0.1`, `hello.example`, `hatchway.example` and `index.example`),
serves the copy over loopback HTTPS, and mounts a mock device-login server
for `hello.example` (`/device/start|poll|enrol|revoke|state`) that counts
browser approvals and remote records. `prepare_with(dir, Some(bin))`
replaces the fake hello-agent artifact with a runnable program: the
`hello-agent` example, or any binary that dispatches to
`fixtures::hello_agent::run` (the lifecycle tests use themselves). Only
`keys/<name>.pub` and `tls/ca.pem` are written, and the directory is
removed afterwards.

Serve them by hand, with a runnable hello-agent (exits after the timeout):

```sh
scripts/plugin-serve.sh --timeout 300
# paste the printed exports, then for example:
flintvm plugin install https://hello.example/hello-agent/plugin.toml --publisher-key <printed .pub path> --plan
```

After changing a fake artifact of the hatchway fixture, update its `sha256`:

```sh
scripts/plugin-sign.sh hash tests/fixtures/plugins/hatchway/releases/1.2.0/vmlink
```
