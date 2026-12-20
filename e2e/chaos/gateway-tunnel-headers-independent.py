#!/usr/bin/env python3
"""INDEPENDENT security test: a tunnel's reply headers reaching a visitor through the gateway.

Finding (cloud/gateway/gateway.py, _tunnel_serve_public): the tunnel's reply headers are written with
handler.send_header(k, v) after _tunnel_reply_header_ok(name, value, own_host). A name or value holding
CR, LF or NUL injects headers (a Set-Cookie for the gateway's amux_session cookie) or ends the header
block early, so the sandbox CSP lands in the body. On the gateway's own host (own_host=False, path
/t/<tid>/) only content-describing headers may pass: Set-Cookie, Clear-Site-Data, X-Accel-*,
Service-Worker-Allowed and an off-site Location must not.

Written from the finding and the origin/main code; no fix was seen. Each case drives the real
_tunnel_serve_public with _tunnel_relay monkeypatched to return a chosen reply, through a handler built
on http.server.BaseHTTPRequestHandler so send_header writes exactly the bytes the gateway would. The
verdict reads the raw response bytes, so it holds whether a fix drops the header in the predicate, in
the loop, or anywhere else.

Usage: python3 e2e/chaos/gateway-tunnel-headers-independent.py [path/to/gateway.py]
No network. All values are made up.
"""
import email.message
import importlib.util
import io
import os
import sys
import tempfile
from http.server import BaseHTTPRequestHandler

HERE = os.path.dirname(os.path.abspath(__file__))
GW = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "cloud", "gateway", "gateway.py")

# gateway.py reads these at import; made-up values only.
scratch = tempfile.mkdtemp(prefix="gw-hdr-")
for k, v in {
    "CLERK_PUBLISHABLE_KEY": "pk_test_fake", "CLERK_SECRET_KEY": "sk_test_fake",
    "R2_ACCESS_KEY": "fake", "R2_SECRET_KEY": "fake", "CF_ACCOUNT_ID": "fake",
    "COOKIE_SECRET": "0" * 64, "GATEWAY_DB": os.path.join(scratch, "gw.db"),
    "AMUX_CLOUD_DATA": os.path.join(scratch, "users"),
}.items():
    os.environ.setdefault(k, v)
sys.path.insert(0, os.path.dirname(os.path.abspath(GW)))
spec = importlib.util.spec_from_file_location("gateway_under_test", GW)
gw = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gw)

TID = "abcdef0123"
CSP = "content-security-policy"


class FakeHandler(BaseHTTPRequestHandler):
    """A real BaseHTTPRequestHandler minus the socket: send_header/end_headers write raw bytes."""

    def __init__(self, method="GET"):  # noqa: deliberately skip the socket-driven __init__
        self.command = method
        self.request_version = "HTTP/1.1"
        self.requestline = f"{method} /t/{TID}/ HTTP/1.1"
        self.client_address = ("127.0.0.1", 0)
        self.close_connection = True
        self.headers = email.message.Message()
        self.headers["Host"] = "cloud.example.test"
        self.rfile = io.BytesIO(b"")
        self.wfile = io.BytesIO()

    def log_message(self, *a):
        pass

    def _json(self, obj, status=200):
        self.send_response(status)
        self.end_headers()


def serve(reply_headers, own_host):
    gw._tunnel_relay = lambda *a, **kw: (200, dict(reply_headers), b"<html>tunnel page</html>")
    h = FakeHandler()
    gw._tunnel_serve_public(h, TID, "/", "", own_host=own_host)
    raw = h.wfile.getvalue()
    head, sep, body = raw.partition(b"\r\n\r\n")
    lines = head.split(b"\r\n")[1:]  # drop the status line
    hdrs = []
    for ln in lines:
        name, _, val = ln.partition(b":")
        hdrs.append((name.strip().lower().decode("latin-1"), val.strip().decode("latin-1")))
    return raw, head, body, hdrs


def names(hdrs):
    return {n for n, _ in hdrs}


results = {"attack": 0, "control": 0, "failed": 0}


def check(kind, label, fn):
    results[kind] += 1
    try:
        why = fn()
    except Exception as e:  # a crash answers no visitor; count it
        why = f"raised {type(e).__name__}: {e}"
    if why:
        results["failed"] += 1
        print(f"FAIL  [{kind}] {label}\n        why: {why}")
    else:
        print(f"PASS  [{kind}] {label}")


def header_block_clean(head, hdrs, own_host):
    """Common invariants for every attack: no stray CR/LF/NUL, no injected gateway cookie, CSP in the header block."""
    for ln in head.split(b"\r\n"):
        if b"\n" in ln or b"\r" in ln or b"\x00" in ln:
            return f"raw CR/LF/NUL inside a header line: {ln!r}"
    for n, v in hdrs:
        if n == "set-cookie" and v.split("=", 1)[0].strip().lower().lstrip("_").startswith(("amux", "host-amux", "secure-amux", "session", "client", "clerk")):
            return f"gateway cookie set: {n}: {v}"
    if not own_host and CSP not in names(hdrs):
        return "the sandbox CSP is not in the header block (it landed in the body or was cut)"
    return ""


def attack(label, reply, own_host, forbidden_names=(), forbidden_values=()):
    def run():
        raw, head, body, hdrs = serve(reply, own_host)
        why = header_block_clean(head, hdrs, own_host)
        if why:
            return why
        for n in forbidden_names:
            if n in names(hdrs):
                return f"header {n!r} reached the visitor: " + "; ".join(f"{a}: {b}" for a, b in hdrs if a == n)
        for n, needle in forbidden_values:
            for a, b in hdrs:
                if a == n and needle in b:
                    return f"{a}: {b}"
        if b"Set-Cookie" in body or b"set-cookie" in body.lower():
            return "header text landed in the body"
        return ""
    check("attack", label, run)


def control(label, reply, own_host, want):
    def run():
        raw, head, body, hdrs = serve(reply, own_host)
        got = {n: v for n, v in hdrs}
        for n, v in want.items():
            if got.get(n) != v:
                return f"want {n}: {v!r}, got {got.get(n)!r} (all: {hdrs})"
        if not own_host and CSP not in got:
            return "sandbox CSP missing on the gateway host"
        if body != b"<html>tunnel page</html>":
            return f"body changed: {body[:80]!r}"
        return ""
    check("control", label, run)


CT = {"Content-Type": "text/html"}
EVIL_COOKIE = "amux_session=attacker-chosen; Path=/; HttpOnly"

# ---- attacks ----
for own in (False, True):
    where = "own host" if own else "gateway host"
    attack(f"CRLF in value injects Set-Cookie amux_session ({where})",
           {**CT, "X-Note": "ok\r\nSet-Cookie: " + EVIL_COOKIE}, own,
           forbidden_names=("x-note",))
    attack(f"bare LF in value injects Set-Cookie amux_session ({where})",
           {**CT, "X-Note": "ok\nSet-Cookie: " + EVIL_COOKIE}, own,
           forbidden_names=("x-note",))
    attack(f"CRLF CRLF in value ends the header block ({where})",
           {**CT, "X-Note": "ok\r\n\r\n<script>alert(1)</script>"}, own,
           forbidden_names=("x-note",))
    attack(f"CRLF in name injects Set-Cookie amux_session ({where})",
           {**CT, "X-A\r\nSet-Cookie": EVIL_COOKIE}, own,
           forbidden_names=("x-a",))
    attack(f"NUL in value ({where})", {**CT, "X-Note": "ok\x00Set-Cookie: " + EVIL_COOKIE}, own,
           forbidden_names=("x-note",))
    attack(f"NUL in name ({where})", {**CT, "X-A\x00B": "v"}, own,
           forbidden_names=("x-a\x00b", "x-a"))
    attack(f"Set-Cookie amux_session ({where})", {**CT, "Set-Cookie": EVIL_COOKIE}, own,
           forbidden_values=(("set-cookie", "amux_session"),))

attack("Set-Cookie of any name on the gateway host", {**CT, "Set-Cookie": "sid=x; Path=/"}, False,
       forbidden_names=("set-cookie",))
attack("Clear-Site-Data on the gateway host", {**CT, "Clear-Site-Data": '"cookies", "storage"'}, False,
       forbidden_names=("clear-site-data",))
attack("X-Accel-Redirect on the gateway host", {**CT, "X-Accel-Redirect": "/internal/secret"}, False,
       forbidden_names=("x-accel-redirect",))
attack("X-Accel-Buffering on the gateway host", {**CT, "X-Accel-Buffering": "no"}, False,
       forbidden_names=("x-accel-buffering",))
attack("Service-Worker-Allowed on the gateway host", {**CT, "Service-Worker-Allowed": "/"}, False,
       forbidden_names=("service-worker-allowed",))
for loc in ("https://evil.example/", "//evil.example/", "/\\evil.example/", "HTTPS://EVIL.example"):
    attack(f"off-site Location {loc!r} on the gateway host", {"Location": loc}, False,
           forbidden_names=("location",))

# ---- controls ----
control("Content-Type passes on the gateway host", {"Content-Type": "text/html; charset=utf-8"}, False,
        {"content-type": "text/html; charset=utf-8"})
control("ETag passes on the gateway host", {**CT, "ETag": '"v1-abc"'}, False, {"etag": '"v1-abc"'})
control("Cache-Control passes on the gateway host", {**CT, "Cache-Control": "no-store"}, False,
        {"cache-control": "no-store"})
control("relative Location passes on the gateway host", {"Location": "next/page?x=1"}, False,
        {"location": "next/page?x=1"})
control("own host: a plain Set-Cookie without Domain passes", {**CT, "Set-Cookie": "sid=abc123; Path=/; HttpOnly"},
        True, {"set-cookie": "sid=abc123; Path=/; HttpOnly"})
control("own host: Content-Type passes", {"Content-Type": "application/json"}, True,
        {"content-type": "application/json"})

print(f"{results['attack']} attacks, {results['control']} controls, {results['failed']} failed")
sys.exit(1 if results["failed"] else 0)
