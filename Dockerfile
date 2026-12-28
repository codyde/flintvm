# The flintvm website, installer and plugin index (site/README.md). Nothing here
# builds flintvm itself.
FROM caddy:2-alpine
COPY site/Caddyfile /etc/caddy/Caddyfile
COPY site/index.html site/favicon.svg site/og.png install.sh /srv/
COPY site/benchmarks/index.html /srv/benchmarks/index.html
COPY site/fleet-preview/index.html /srv/fleet-preview/index.html
COPY site/plugins/index.toml site/plugins/index.toml.minisig /srv/plugins/
COPY site/latest /srv/dist/latest
