# Plugin fixtures

Test data for `crates/flintvm-plugin` and `flintvm plugin`. Only public
material is committed: **no private keys, signatures or certificates.**

| Path | What it is |
|---|---|
| `hello-agent/plugin.toml` | A minimal, unrelated plugin: one LaunchAgent serving a loopback status page. Proves a second publisher needs no core changes. |
| `hatchway/plugin.toml` | A plugin shaped like the design's hatchway example: four host programs, a guest image, login, Keychain items, a scoped flintvmd client and remote config. Fake publisher (`example.hatchway`), fake `.example` URLs. |
| `index.toml` | A short-name index. |
| `hello-agent/artifacts/`, `hatchway/releases/` | Fake programs: a minimal arm64 Mach-O header plus a line of text (never executed), and a 2 KiB file with the ext4 superblock magic. |

Keys appear as `FIXTURE:<name>` placeholders (`hello-publisher`,
`hatchway-publisher`, `fixture-index`). At test time
`flintvm_plugin::fixtures::World::prepare` copies this directory to a
temporary directory, generates those Ed25519 minisign keys and a throwaway
TLS CA and leaf (for `localhost`, `127.0.0.1`, `hello.example`,
`hatchway.example` and `index.example`), substitutes the public keys, and
signs both manifests and the index. Secret keys stay in memory; only
`keys/<name>.pub` and `tls/ca.pem` are written, and the directory is removed
afterwards.

Serve them by hand (exits after the timeout):

```sh
scripts/plugin-serve.sh --timeout 300
# paste the printed exports, then for example:
flintvm plugin install hello-agent --plan
```

After changing an artifact, update its `sha256` in the manifest:

```sh
scripts/plugin-sign.sh hash tests/fixtures/plugins/hatchway/releases/1.2.0/vmlink
```
