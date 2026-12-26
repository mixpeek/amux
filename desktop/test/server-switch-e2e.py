#!/usr/bin/env python3
"""Switching servers in the Mac app: the page left behind stays alive, and going back to it loads nothing.

    desktop/test/server-switch-e2e.py [path/to/Amux.app]

Runs one quiet copy of the app (its own config, AMUX_DESKTOP_TEST=1) with two saved servers on two free local ports.
Each page counts how often it was served and holds a mark that only a live page keeps. Checks:
  1. a switch asked for by the page opens the other server in a tab, and the first page is not loaded again;
  2. switching back shows the first tab with its mark, and its server was asked for nothing;
  3. so does a switch that would sign in first (a form to /_door/login) once that server has a tab;
  4. the page left behind is told it stayed, so its "Switching to" note goes.
"""
import http.server, json, os, re, signal, socket, ssl, subprocess, sys, tempfile, threading, time, urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-server-switch-e2e-")
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    fails += 0 if ok else 1


WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
key, crt = os.path.join(TMP, "key.pem"), os.path.join(TMP, "crt.pem")
assert sh("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
          "-addext", "extendedKeyUsage=serverAuth", "-keyout", key, "-out", crt).returncode == 0
served = {}


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        p = self.server.server_address[1]
        page = self.path.split("?")[0] == "/"
        if page:
            served[p] = served.get(p, 0) + 1
        b = (b"<title>s%d</title><body>server<script>window._serverStayed=function(){window.__stayed=(window.__stayed||0)+1}</script>" % p) if page else b'{"status":"ok"}'
        self.send_response(200)
        self.send_header("Content-Type", "text/html" if page else "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    do_POST = do_GET

    def log_message(self, *a):
        pass


def serve():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Page)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(crt, key)
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv.server_address[1]


a, b = serve(), serve()
A, B = f"https://localhost:{a}", f"https://localhost:{b}"
cfg, log, st = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
with open(cfg, "w") as f:
    json.dump({"connections": [{"name": "one", "url": A}, {"name": "two", "url": B}], "lastUrl": A}, f)
app = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=cfg, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=st),
                       stdout=open(log, "a"), stderr=subprocess.STDOUT)


def js(code):
    if os.path.exists(st + ".js"):
        os.remove(st + ".js")
    sh(WSCTL, "send", str(app.pid), "amux://test/js-pane?code=" + urllib.parse.quote(code))
    for _ in range(20):
        if os.path.exists(st + ".js"):
            return open(st + ".js").read().strip()
        time.sleep(0.05)
    return ""


def until(code, want, t):
    end, got = time.time() + t, ""
    while time.time() < end:
        got = js(code)
        if want(got):
            return got
        time.sleep(0.2)
    return got


def said(verdict):
    return re.findall(r"verdict=" + verdict + r"[^\n]*", open(log, errors="replace").read())


try:
    here = "return location.origin + ' ' + (window.__mark || '')"
    got = until(here, lambda s: s.startswith(A), 60)
    check("the first server is up", got.startswith(A), got)
    js("window.__mark = 'kept-a'; return 1")
    js(f"location.href = '{B}/?_sync=e30='; return 1")
    got = until(here, lambda s: s.startswith(B), 20)
    check("a switch shows the other server", got.startswith(B), got)
    check("in a tab of its own", len(said("server_switch_tab_opened")) == 1, said("server_switch"))
    js("window.__mark = 'kept-b'; return 1")
    before = dict(served)
    js(f"location.href = '{A}/?_sync=e30='; return 1")
    got = until(here, lambda s: s.startswith(A), 20)
    check("switching back shows the first page as it was left", got == f"{A} kept-a", got)
    check("and asks its server for nothing", served == before, f"{before} -> {served}")
    check("the page left behind was told that it stayed", js("return String(window.__stayed || 0)") == "1")
    js(f"var f=document.createElement('form');f.method='POST';f.action='{B}/_door/login';document.body.appendChild(f);f.submit();return 1")
    got = until(here, lambda s: s.startswith(B), 20)
    check("a switch that would sign in shows the open tab too", got == f"{B} kept-b" and served == before, f"{got} {served}")
    ms = [int(m) for m in re.findall(r"server_switch_tab_shown[^\n]*ms=(\d+)", open(log, errors="replace").read())]
    check(f"a tab is shown in under 100 ms ({ms})", bool(ms) and max(ms) < 100, ms)
finally:
    app.send_signal(signal.SIGTERM)
    try:
        app.wait(10)
    except subprocess.TimeoutExpired:
        app.kill()

print(f"\n{'PASS' if not fails else 'FAIL'}: server-switch-e2e ({fails} failed) tmp={TMP}")
sys.exit(1 if fails else 0)
