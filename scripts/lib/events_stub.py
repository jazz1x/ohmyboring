#!/usr/bin/env python3
"""Serve a shaped /events on 127.0.0.1 so a doctor probe can be tested against known counts.

Usage: events_stub.py <ok_n> <failed_n> <dead_n> <port>   (answers per the ?status= query)
       events_stub.py down <port>                          (answers 500 to everything)
"""

import http.server
import json
import sys
import urllib.parse


def main():
    if sys.argv[1] == "down":
        counts, port = None, int(sys.argv[2])
    else:
        counts = {"ok": int(sys.argv[1]), "failed": int(sys.argv[2]), "dead": int(sys.argv[3])}
        port = int(sys.argv[4])

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802 — http.server's spelling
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

    http.server.HTTPServer(("127.0.0.1", port), Handler).serve_forever()


if __name__ == "__main__":
    main()
