#!/usr/bin/env python3
"""Serve the flint website (/srv/site) on :8081.

HTML, install.sh and dist/latest are never cached, so a release switch is
visible immediately; versioned tarballs are immutable and cache for a day.
"""
import http.server, os

NO_CACHE = ("/", "/index.html", "/benchmarks/", "/benchmarks/index.html", "/install.sh", "/dist/latest")


class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map = {**http.server.SimpleHTTPRequestHandler.extensions_map, ".sh": "text/plain; charset=utf-8"}

    def end_headers(self):
        path = self.path.split("?")[0]
        if path in NO_CACHE or path.endswith(".html"):
            self.send_header("Cache-Control", "no-store")
        elif path.startswith("/dist/v"):
            self.send_header("Cache-Control", "public, max-age=86400, immutable")
        super().end_headers()

    def log_message(self, *args):
        pass


os.chdir("/srv/site")
http.server.ThreadingHTTPServer(("0.0.0.0", 8081), Handler).serve_forever()
