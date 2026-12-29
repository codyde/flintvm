# flint website

`index.html` and `benchmarks/index.html` are the production pages. Serve this directory
at the web root with `python3 -m http.server 8000` for local review. No build is required.
`concepts/` is the design archive.

Railway builds the `Dockerfile` in the repository root and deploys every merge to
`main`. `Caddyfile` serves only the files the `Dockerfile` copies:

| Path | Source |
|---|---|
| `/`, `/benchmarks/`, `/fleet-preview/`, images | this directory |
| `/install.sh` | `install.sh` in the repository root |
| `/plugins/index.toml` and `.minisig` | `plugins/`, copied as signed; never edit by hand |
| `/dist/latest` | `latest` |
| `/dist/v<version>/<file>` | redirect to the GitHub release |

The plugin index must be served directly: flintvm refuses redirects for it.

Check `/`, `/benchmarks/`, `/og.png` and `/favicon.svg` at https://flintvm.buildwithcode.io/.
On both pages, **Copy** should put `curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh`
on the clipboard.

Every GitHub release must carry the complete set from `scripts/release.sh`, since
`/dist/v<version>/` points there. See `docs/RELEASING.md`.
