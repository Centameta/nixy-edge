"""Serve the built mobile PWA with fixture API responses, for check-mobile-ui.sh.

Usage: serve-mobile-fixture.py <dist directory> <fixture directory>
Picks a free loopback port and prints the address once it is listening.
"""

import http.server
import pathlib
import sys

DIST, FIXTURES = sys.argv[1], pathlib.Path(sys.argv[2])
API = {
    "/api/readings": ("readings.json", {"x-local-status": "live"}),
    "/api/status": ("status.json", {}),
    "/api/config": ("config.json", {}),
    "/api/ota": ("ota.json", {}),
}


class Handler(http.server.SimpleHTTPRequestHandler):
    """Built files, plus the `/api/*` responses from the fixture directory."""

    def __init__(self, *args):
        super().__init__(*args, directory=DIST)

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path not in API:
            return super().do_GET()
        filename, headers = API[path]
        body = (FIXTURES / filename).read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(f"127.0.0.1:{server.server_port}", flush=True)
server.serve_forever()
