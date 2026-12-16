#!/usr/bin/env python3
"""The app's windows accept a self-signed certificate only from a local host
(security audit, 2026-12-16; owner: "fix the app windows and certificates").

    desktop/test/webkit-trust-e2e.py [path/to/Amux.app]

They used to accept any certificate for the configured server's name too, so
a hostile network that spoofed that name got the owner's session cookies.

Runs a quiet copy of the app (its own config, AMUX_DESKTOP_TEST=1) twice,
each time with one window on this Mac's amux server as its configured server
(lastUrl), whose certificate is self-signed, and reads the page's own
location.origin:
  - https://localhost:<port>: local, so the page loads (the control);
  - https://<this Mac's hostname>:<port>: a server this test starts, whose
    self-signed certificate names that host (a spoofed host: the name
    matches, the issuer is nobody the system trusts). The name is not local,
    so the page never reaches that origin and the app logs
    verdict=tls_untrusted_refused surface=webkit host=<name>. The old rule
    trusted any certificate for the configured server's name, so this case
    reddens on it.

Two layers refuse that page. The app's App Transport Security allows only
local networking, so macOS itself refuses an untrusted certificate on a DNS
name even when the delegate accepts it (measured 2026-12-16: a trust-any
delegate in the bundle still got -1202, while an unbundled binary with the
same delegate reached this test's server). ATS does not cover IP-address
hosts or the standalone menu bar binary, which is why the app's own rule
matters. So "never shows its page" stays green with either layer; the
verdict line is the check that pins the app's rule (mutating the window
handler back to the old rule, or to trust-any, reddens it).
"""
import json, os, signal, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-webkit-trust-e2e-")
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
url = sh("amux", "url").stdout.strip() or "https://localhost:8824"
port = url.rsplit(":", 1)[-1].strip("/")
name = socket.gethostname().lower()
assert not name.endswith(".local"), f"{name} is a local name; this test needs one that is not"


def run(server, want_origin, t=25):
    """Opens one window on `server`; returns (the page's origin, the app log)."""
    d = tempfile.mkdtemp(dir=TMP)
    cfg, log, st = (os.path.join(d, n) for n in ("config.json", "app.log", "state.json"))
    with open(cfg, "w") as f:
        json.dump({"connections": [{"name": "s", "url": server}], "lastUrl": server, "cleanExit": True,
                   "windows": [{"url": f"{server}/#view=sessions", "frame": "{{200, 200}, {900, 600}}"}]}, f)
    p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=cfg, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=st),
                         stdout=open(log, "a"), stderr=subprocess.STDOUT)
    origin = ""
    try:
        end = time.time() + t
        while time.time() < end:
            sh(WSCTL, "send", str(p.pid), "amux://test/js-pane?code=" + "return%20location.origin")
            time.sleep(1)
            if os.path.exists(st + ".js"):
                origin = open(st + ".js").read().strip()
            if origin == want_origin:
                break
    finally:
        p.send_signal(signal.SIGTERM)
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()
    return origin, open(log, errors="replace").read()


def spoofed_server():
    """A TLS server on this Mac's hostname with a self-signed certificate for that name."""
    key, crt = os.path.join(TMP, "key.pem"), os.path.join(TMP, "crt.pem")
    r = sh("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", f"/CN={name}",
           "-addext", f"subjectAltName=DNS:{name}", "-addext", "extendedKeyUsage=serverAuth",
           "-keyout", key, "-out", crt)
    assert r.returncode == 0, r.stderr
    addr = socket.gethostbyname(name)
    code = (
        "import http.server, ssl, sys\n"
        "class H(http.server.BaseHTTPRequestHandler):\n"
        "    def do_GET(self):\n"
        "        b = b'<title>spoofed</title>spoofed'\n"
        "        self.send_response(200); self.send_header('Content-Type', 'text/html')\n"
        "        self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)\n"
        "    def log_message(self, *a): pass\n"
        "s = http.server.HTTPServer((sys.argv[1], 0), H)\n"
        "c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(sys.argv[2], sys.argv[3])\n"
        "s.socket = c.wrap_socket(s.socket, server_side=True)\n"
        "print(s.server_address[1], flush=True); s.serve_forever()\n")
    srv = subprocess.Popen([sys.executable, "-I", "-c", code, addr, crt, key], stdout=subprocess.PIPE, text=True)
    return srv, int(srv.stdout.readline())


print("the app's windows accept a self-signed certificate only from a local host")
srv, sport = spoofed_server()
local, remote = f"https://localhost:{port}", f"https://{name}:{sport}"
origin, log = run(local, local)
check("the localhost window loads the self-signed page (control)", origin == local, f"origin={origin!r}")
check("localhost is never refused", "tls_untrusted_refused surface=webkit" not in log)
origin, log = run(remote, remote)
check(f"the window on {name}, the configured server, never shows its page", origin != remote, f"origin={origin!r}")
check(f"the app's own rule refused it (verdict line)", f"verdict=tls_untrusted_refused surface=webkit host={name}" in log, "no verdict line")
srv.terminate()

print(f"\n{'PASS' if not fails else 'FAIL'}: webkit-trust-e2e ({fails} failed) tmp={TMP}")
sys.exit(1 if fails else 0)
