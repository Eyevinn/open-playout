#!/usr/bin/env python3
"""TEST-ONLY wrapper: runs the real `playout-server run ...` (STANDIN_REAL, default target/debug/playout-server) and adds a
read-only fake control API (GET /status /playlist /version /events, no edits) on HTTP_PORT. It lets the M3 harness exercise
mock + capture + analysis end to end (e.g. S13) before the real control API exists. Not product code.

    E2E_SERVER_CMD="python3 -I tests/e2e/standin_control.py" scripts/e2e-m3.sh S13
"""
import json
import os
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
T0 = time.time()


def main():
    a = sys.argv[1:]
    pl = json.load(open(a[a.index("--playlist") + 1]))

    class H(BaseHTTPRequestHandler):
        def log_message(self, *x): pass

        def do_GET(self):
            routes = {"/status": {"timeline_origin_unix_ns": int(T0 * 1e9), "on_air": None},
                      "/playlist": pl, "/version": {"version": "standin", "features": ["control"]}, "/events": []}
            p = self.path.split("?")[0]
            b = json.dumps(routes.get(p, {})).encode()
            self.send_response(200 if p in routes else 404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            if p == "/playlist":
                self.send_header("ETag", '"1"')
            self.end_headers()
            self.wfile.write(b)

    srv = ThreadingHTTPServer(("127.0.0.1", int(os.environ.get("HTTP_PORT", "8080"))), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    real = os.environ.get("STANDIN_REAL", os.path.join(ROOT, "target", "debug", "playout-server"))
    return subprocess.call([real] + a)


if __name__ == "__main__":
    sys.exit(main())
