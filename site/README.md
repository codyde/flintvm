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
