# flint website

`index.html` and `benchmarks/index.html` are the production pages. Serve this directory
at the web root with `python3 -m http.server 8000` for local review. No build is required.
`concepts/` is the design archive.

From `site/`, publish only these four files:

```sh
hatchway cp favicon.svg flint-feed:/srv/site/favicon.svg
hatchway cp og.png flint-feed:/srv/site/og.png
hatchway cp benchmarks/index.html flint-feed:/srv/site/benchmarks/index.html
hatchway cp index.html flint-feed:/srv/site/index.html
```

Check `/`, `/benchmarks/`, `/og.png` and `/favicon.svg` at https://flint.hatchway.run/.
On both pages, **Copy** should put `curl -fsSL https://flint.hatchway.run/install.sh | sh`
on the clipboard. The release process owns `/install.sh` and `/dist/`; do not sync the
whole directory.

`/dist/v<version>/` must carry the complete release set from `scripts/release.sh`:
the binary tarball + `.sha256`, the kernel GPL source bundle
(`flint-kernel-<kernel>-source.tar.xz`) and metadata bundle
(`flint-kernel-<kernel>-source-metadata.tar.xz`) with their `.sha256` files, the
e2fsprogs source tarball + `.sha256` + `e2fsprogs-NOTICE`, `RELEASE_NOTES.md`
(linking all corresponding-source files), and `install.sh`. See
`docs/RELEASING.md`.
