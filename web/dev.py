#!/usr/bin/env python3
"""Development only: serves web/index.html from disk on 127.0.0.1:7281 and
forwards /api/* and /cert to a running backend (default port 7280), events
streamed. Edit the page, reload the browser; no Rust rebuild.

    python3 web/dev.py web/index.html 7280
"""
import http.server, http.client, sys, socketserver
PAGE, BACK = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 7280
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def _fwd(self):
        if self.path.startswith("/__app/"):  # the app's own commands (#/tray): no navigation here
            self.send_response(204); self.send_header("Content-Length", "0"); self.end_headers(); return
        if not self.path.startswith("/api/") and not self.path.startswith("/cert"):
            body = open(PAGE, "rb").read()
            self.send_response(200); self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body))); self.send_header("Cache-Control", "no-store"); self.end_headers()
            self.wfile.write(body); return
        n = int(self.headers.get("Content-Length") or 0)
        data = self.rfile.read(n) if n else None
        hdr = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "origin", "referer", "connection", "accept-encoding")}
        hdr["Host"] = f"127.0.0.1:{BACK}"
        c = http.client.HTTPConnection("127.0.0.1", BACK, timeout=3600)
        try:
            c.request(self.command, self.path, body=data, headers=hdr)
            r = c.getresponse()
        except Exception as e:
            self.send_response(502); self.send_header("Content-Length", "0"); self.end_headers(); return
        self.send_response(r.status)
        sse = "event-stream" in (r.getheader("Content-Type") or "")
        for k, v in r.getheaders():
            if k.lower() in ("transfer-encoding", "connection", "content-length"): continue
            self.send_header(k, v)
        if sse:
            self.send_header("Connection", "close"); self.end_headers()
            try:
                while True:
                    chunk = r.read1(65536)
                    if not chunk: break
                    self.wfile.write(chunk); self.wfile.flush()
            except Exception: pass
            self.close_connection = True
        else:
            body = r.read(); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = do_DELETE = do_PUT = _fwd
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads = True
S(("127.0.0.1", 7281), H).serve_forever()
