#!/usr/bin/env python3
"""Serve /srv/feed on :8080 with caching disabled for the feed data."""
import http.server, os

class Handler(http.server.SimpleHTTPRequestHandler):
    def send_head(self):
        # Backups, writer locks and staging files are not public feed data.
        name = os.path.basename(os.path.realpath(self.translate_path(self.path)))
        if name.startswith("posts.json."):
            self.send_error(404)
            return None
        return super().send_head()

    def end_headers(self):
        if self.path.split("?")[0] in ("/", "/index.html", "/posts.json"):
            self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *args):
        pass

os.chdir("/srv/feed")
http.server.ThreadingHTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
