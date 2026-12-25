#!/usr/bin/env python3
"""A Mac with no amux server: what the app shows, and what happens when one starts.

    desktop/test/first-launch-e2e.py [path/to/Amux.app]

A person who installs the app first has no server. The window used to stay empty for a
minute (30 silent retries), then show an address box with nothing about where a server
comes from. Runs one quiet copy of the app (its own config, AMUX_DESKTOP_TEST=1) pointed at
a free local port, and checks:
  1. within 45 s (the app itself can take 20 on a busy Mac) the connect page is up, says no server is running and shows the installer
     command, and the address field has the page's own style (it was type=url under a
     type=text rule, so it drew as a bare white box);
  2. when a server starts answering on that port, the window opens it with nobody touching it.
"""
import http.server, json, os, signal, socket, ssl, subprocess, sys, tempfile, threading, time, urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-first-launch-e2e-")
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    fails += 0 if ok else 1


WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
server = f"https://localhost:{port}"
cfg, log, st = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
with open(cfg, "w") as f:
    json.dump({"connections": [{"name": "localhost", "url": server}], "lastUrl": server}, f)
app = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=cfg, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=st),
                       stdout=open(log, "a"), stderr=subprocess.STDOUT)


def js(code):
    if os.path.exists(st + ".js"):
        os.remove(st + ".js")
    sh(WSCTL, "send", str(app.pid), "amux://test/js-pane?code=" + urllib.parse.quote(code))
    for _ in range(10):
        if os.path.exists(st + ".js"):
            return open(st + ".js").read().strip()
        time.sleep(0.1)
    return ""


def until(code, want, t):
    end, got = time.time() + t, ""
    while time.time() < end:
        got = js(code)
        if want(got):
            return got
        time.sleep(0.5)
    return got


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        b = b'{"status":"ok"}' if self.path == "/health" else b"<title>up</title><p id=up>dashboard</p>"
        self.send_response(200)
        self.send_header("Content-Type", "application/json" if self.path == "/health" else "text/html")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def log_message(self, *a):
        pass


try:
    t0 = time.time()
    text = until("return document.body ? document.body.innerText : ''", lambda s: "install.sh" in s, 45)
    check(f"the connect page is up without a server ({time.time() - t0:.0f} s)", "install.sh" in text, repr(text[:200]))
    check("it says no server is running", "No amux server is running on this Mac yet" in text, repr(text[:200]))
    bg = js("return getComputedStyle(document.getElementById('url')).backgroundColor")
    check("the address field has the page's style", bg == "rgb(47, 50, 55)", bg)
    fits = js("return String(document.documentElement.scrollWidth <= innerWidth)")
    check("nothing runs off the side", fits == "true", fits)

    key, crt = os.path.join(TMP, "key.pem"), os.path.join(TMP, "crt.pem")
    r = sh("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=localhost",
           "-addext", "subjectAltName=DNS:localhost", "-addext", "extendedKeyUsage=serverAuth", "-keyout", key, "-out", crt)
    assert r.returncode == 0, r.stderr
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), Page)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(crt, key)
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    got = until("return location.origin + ' ' + !!document.getElementById('up')", lambda s: s == f"{server} true", 40)
    check("the window opens the server by itself once it answers", got == f"{server} true", got)
    said = open(log, errors="replace").read()
    check("the log says it waited and the server arrived", "verdict=server_awaited" in said and "verdict=server_arrived" in said)
finally:
    app.send_signal(signal.SIGTERM)
    try:
        app.wait(10)
    except subprocess.TimeoutExpired:
        app.kill()

print(f"\n{'PASS' if not fails else 'FAIL'}: first-launch-e2e ({fails} failed) tmp={TMP}")
sys.exit(1 if fails else 0)
