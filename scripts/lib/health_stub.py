#!/usr/bin/env python3
"""Serve one fixed body on 127.0.0.1 so a gate can be tested against a shaped /health.

Extracted from test_drudge_health_readiness.sh when a second suite needed the same stub. Two
copies of a test fixture drift the way two copies of anything else do, and a drifted fixture
fails in the direction that looks like a pass.

Usage: health_stub.py '<json body>' <port_file>

The stub binds port 0 and writes the port the kernel gave it to <port_file> (see stub_port.sh), so
two suites running at once never fight over a number.
"""

import http.server
import os
import sys


def publish_port(port_file, port):
    """Write the port atomically: a reader that sees the file sees the whole number."""
    tmp = port_file + ".tmp"
    with open(tmp, "w") as f:
        f.write(f"{port}\n")
    os.replace(tmp, port_file)


def main():
    if len(sys.argv) != 3:
        sys.exit("usage: health_stub.py '<body>' <port_file>")
    body, port_file = sys.argv[1].encode(), sys.argv[2]

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802 — http.server's spelling
            self.send_response(200)
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    publish_port(port_file, server.server_address[1])
    server.serve_forever()


if __name__ == "__main__":
    main()
