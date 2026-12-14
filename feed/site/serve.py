#!/usr/bin/env python3
"""Serve /srv/feed on :8080 with caching disabled for the feed data."""
import http.server, os

class Handler(http.server.SimpleHTTPRequestHandler):
    def end_headers(self):
        if self.path.split("?")[0] in ("/", "/index.html", "/posts.json"):
            self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *args):
        pass

os.chdir("/srv/feed")
http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
