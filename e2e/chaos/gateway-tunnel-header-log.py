#!/usr/bin/env python3
"""A dropped tunnel reply header leaves a log line (A4, vision review of 538630215).

Serves one tunnel reply through _tunnel_serve_public with a stubbed relay and checks stdout carries
verdict=tunnel_reply_header_dropped with the tunnel id, the header name and the reason, and never the
header's value. Control: an allowed header is served with no such line.

Usage: python3 e2e/chaos/gateway-tunnel-header-log.py [path/to/gateway.py]
"""
import contextlib
import email.message
import importlib.util
import io
import os
import sys
import tempfile
from http.server import BaseHTTPRequestHandler

HERE = os.path.dirname(os.path.abspath(__file__))
GW = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "cloud", "gateway", "gateway.py")
scratch = tempfile.mkdtemp(prefix="gw-log-")
for k, v in {
    "CLERK_PUBLISHABLE_KEY": "pk_test_fake", "CLERK_SECRET_KEY": "sk_test_fake",
    "R2_ACCESS_KEY": "fake", "R2_SECRET_KEY": "fake", "CF_ACCOUNT_ID": "fake",
    "COOKIE_SECRET": "0" * 64, "GATEWAY_DB": os.path.join(scratch, "gw.db"),
    "AMUX_CLOUD_DATA": os.path.join(scratch, "users"),
}.items():
    os.environ.setdefault(k, v)
sys.path.insert(0, os.path.dirname(os.path.abspath(GW)))
spec = importlib.util.spec_from_file_location("gateway_log_test", GW)
gw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gw)

TID = "abcdef0123"


class FakeHandler(BaseHTTPRequestHandler):
    def __init__(self):  # noqa: no socket
        self.command, self.request_version = "GET", "HTTP/1.1"
        self.requestline, self.client_address = f"GET /t/{TID}/ HTTP/1.1", ("127.0.0.1", 0)
        self.close_connection, self.headers = True, email.message.Message()
        self.rfile, self.wfile = io.BytesIO(b""), io.BytesIO()

    def log_message(self, *a):
        pass

    def _json(self, obj, status=200):
        self.send_response(status)
        self.end_headers()


def run(headers, own_host):
    gw._tunnel_relay = lambda *a, **kw: (200, dict(headers), b"ok")
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        gw._tunnel_serve_public(FakeHandler(), TID, "/", "", own_host=own_host)
    return out.getvalue()


failed = 0


def check(label, ok):
    global failed
    print(("PASS  " if ok else "FAIL  ") + label)
    failed += 0 if ok else 1


secret = "amux_session=SECRETVALUE123"
log = run({"X-Evil": "a\r\nSet-Cookie: " + secret}, own_host=True)
check("CR/LF value: dropped header is logged with tid, name and reason",
      "verdict=tunnel_reply_header_dropped" in log and f"tid={TID}" in log
      and "'X-Evil'" in log and "why=crlf_or_nul_in_value" in log)
check("the header value never reaches the log", "SECRETVALUE123" not in log and "Set-Cookie" not in log)
log = run({"Set-Cookie": "session=1"}, own_host=False)
check("gateway host: a cookie is logged as not allowed", "why=not_allowed_on_gateway_host" in log)
log = run({"Location": "https://evil.example/"}, own_host=False)
check("gateway host: an off-site Location is logged", "why=offsite_location" in log)
log = run({"Content-Type": "text/html"}, own_host=False)
check("control: an allowed header logs nothing", "tunnel_reply_header_dropped" not in log)
print(f"{failed} failed")
sys.exit(1 if failed else 0)
