"""Serve the built dashboard with fixture API responses, for check-dashboard.sh.

Usage: serve-dashboard-fixture.py <dist directory> <fixture directory>
Picks a free loopback port and prints the address once it is listening.
"""

import http.server
import pathlib
import sys

DIST, FIXTURES = sys.argv[1], pathlib.Path(sys.argv[2])


class Handler(http.server.SimpleHTTPRequestHandler):
    """Built files, plus `/readings` and `/faults` from the fixture directory."""

    def __init__(self, *args):
        super().__init__(*args, directory=DIST)

    def do_GET(self):
        if self.path not in ("/readings", "/faults"):
            return super().do_GET()
        body = (FIXTURES / f"{self.path[1:]}.json").read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("x-telemetry-status", "live")
        self.end_headers()
        self.wfile.write(body)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(f"127.0.0.1:{server.server_port}", flush=True)
server.serve_forever()
