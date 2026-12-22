#!/usr/bin/env python3
"""Forwards HTTP to an S3-compatible upstream, sleeping before each request.

usage: python3 -I bench-delay-proxy.py LISTEN_PORT UPSTREAM_HOST:PORT DELAY_MS

Models the round-trip time of a remote bucket for scripts/bench-large-repo.sh
without touching shipped code. Binds 127.0.0.1 only. SigV4 signs the Host
header, so it is forwarded unchanged.
"""
import http.client
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, upstream, delay_ms = int(sys.argv[1]), sys.argv[2], int(sys.argv[3])
host, _, up_port = upstream.partition(":")
HOP = {"connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "proxy-authorization"}


class Proxy(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_any(self):
        time.sleep(delay_ms / 1000)
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else None
        headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
        conn = http.client.HTTPConnection(host, int(up_port), timeout=120)
        conn.request(self.command, self.path, body=body, headers=headers)
        resp = conn.getresponse()
        data = resp.read() if self.command != "HEAD" else b""
        self.send_response(resp.status)
        for k, v in resp.getheaders():
            if k.lower() not in HOP and k.lower() != "content-length":
                self.send_header(k, v)
        self.send_header("Content-Length", resp.getheader("Content-Length") if self.command == "HEAD" else str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        conn.close()

    do_GET = do_PUT = do_POST = do_DELETE = do_HEAD = handle_any

    def log_message(self, *_):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Proxy).serve_forever()
