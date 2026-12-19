#!/usr/bin/env python3
"""Serve a shaped /events on 127.0.0.1 so a doctor probe can be tested against known counts.

Usage: events_stub.py <ok_n> <failed_n> <dead_n> <port_file>   (answers per the ?status= query)
       events_stub.py down <port_file>                          (answers 500 to everything)
       events_stub.py wrong <port_file>                         (answers 200 with JSON that has no entries list)

The stub binds port 0 and writes the port the kernel gave it to <port_file> (see stub_port.sh), so
two suites running at once never fight over a number.
"""

import http.server
import json
import os
import sys
import urllib.parse


def publish_port(port_file, port):
    """Write the port atomically: a reader that sees the file sees the whole number."""
    tmp = port_file + ".tmp"
    with open(tmp, "w") as f:
        f.write(f"{port}\n")
    os.replace(tmp, port_file)


def main():
    if sys.argv[1] in ("down", "wrong"):
        counts, port_file = None, sys.argv[2]
    else:
        counts = {"ok": int(sys.argv[1]), "failed": int(sys.argv[2]), "dead": int(sys.argv[3])}
        port_file = sys.argv[4]

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802 — http.server's spelling
            if counts is None and sys.argv[1] == "wrong":
                body = json.dumps({"rows": []}).encode()
                self.send_response(200)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if counts is None:
                self.send_response(500)
                self.end_headers()
                return
            status = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query).get("status", [""])[0]
            rows = [{"event": "ingest_queue", "status": status}] * counts.get(status, 0)
            body = json.dumps({"entries": rows, "maybe_truncated": False}).encode()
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
