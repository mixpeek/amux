#!/usr/bin/env python3
"""Window > Workspaces and Window > Connection, and the Dock menu's copies (owner,
2026-12-23: "In the Mac amux menu -> window and right clicking the icon in dock I
want to be able to change workspaces, and connect to different connections that
are saved").

    desktop/test/switch-menu-e2e.py [path/to/Amux.app]

A quiet copy of the app with its own config: two saved servers that answer (tiny
local HTTP servers), one on a closed port, and two saved workspaces. Checks: both
menus list what is saved with the current one checked; the dead server is greyed
out with a reason; choosing a server from the Dock loads it and is logged with
its source; choosing a workspace from the Window menu opens it; a connection and
a workspace added to the config while the app runs appear without a restart.
Nothing reaches the owner's screen, server or config.
"""
import http.server, json, os, signal, socket, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-switch-menu-e2e-")
CFG, LOG = os.path.join(TMP, "config.json"), os.path.join(TMP, "app.log")
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


hits = {}


def serve(name):
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            hits.setdefault(name, []).append(self.path)
            body = f"<title>{name}</title>{name}".encode()
            self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers(); self.wfile.write(body)

        def log_message(self, *a):
            pass
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{srv.server_address[1]}"


A, C = serve("alpha-server"), serve("charlie-server")
DEAD = f"http://127.0.0.1:{free_port()}"
WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0


def win(u):
    return {"url": u, "frame": "{{80, 80}, {900, 600}}"}


json.dump({"connections": [{"name": "Alpha box", "url": A}, {"name": "Charlie box", "url": C}, {"name": "Dead box", "url": DEAD}],
           "lastUrl": A, "cleanExit": True, "windows": [win(A + "/#start")], "activeWorkspace": "Morning",
           "layouts": [{"name": "Morning", "windows": [win(A + "/#morning")], "savedAt": 1},
                       {"name": "Review", "windows": [win(A + "/#review")], "savedAt": 2}]}, open(CFG, "w"))
p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1"),
                     stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def menus(frm="window", choose=None, wait=8):
    """The two menus' rows as [(title, checked, enabled)], after the probe answers."""
    n = log().count("verdict=test_switch_menu ")
    h = "switch-menus?from=" + frm + ("&choose=" + choose.replace(" ", "%20") if choose else "")
    sh(WSCTL, "send", str(p.pid), "amux://test/" + h)
    end = time.time() + wait
    while time.time() < end and log().count("verdict=test_switch_menu ") < n + 2:
        time.sleep(0.2)
    out = {}
    for line in log().splitlines():
        if "verdict=test_switch_menu " in line:
            m = line.split("menu=")[1].split(" items=")
            out[m[0]] = [tuple(r.rsplit(":", 2)) for r in m[1].split("|")] if len(m) > 1 and m[1] else []
    return out


try:
    end = time.time() + 30
    while time.time() < end and "alpha-server" not in hits:
        time.sleep(0.3)
    check("the test copy loads its first saved server", "alpha-server" in hits, hits)

    m = menus("window")
    conn = {t: (c, e) for t, c, e in m.get("connection", [])}
    ws = {t: (c, e) for t, c, e in m.get("workspaces", [])}
    check("Window > Connection lists every saved server, the current one checked",
          conn.get("Alpha box") == ("1", "1") and conn.get("Charlie box") == ("0", "1"), m.get("connection"))
    check("a server that does not answer is greyed out with the reason",
          conn.get("Dead box (refused)") == ("0", "0"), m.get("connection"))
    check("and Manage Connections… opens where they are edited", "Manage Connections…" in conn, m.get("connection"))
    check("Window > Workspaces lists every workspace, the open one checked",
          ws.get("Morning") == ("1", "1") and ws.get("Review") == ("0", "1"), m.get("workspaces"))
    check("the probe is logged with its count", "verdict=connections_probed measured=1 n_probed=3 unreachable=1" in log(), log()[-400:])

    d = menus("dock")
    check("the Dock menu has the same Connection rows", d.get("connection") == m.get("connection"), (d.get("connection"), m.get("connection")))
    check("and the same Workspaces rows", d.get("workspaces") == m.get("workspaces"), (d.get("workspaces"), m.get("workspaces")))

    menus("dock", choose="Charlie box")
    end = time.time() + 15
    while time.time() < end and "charlie-server" not in hits:
        time.sleep(0.3)
    check("choosing a server in the Dock menu loads it", "charlie-server" in hits, hits)
    check("and logs the switch with its source and target", f"verdict=connection_switch source=dock target={C}" in log(), log()[-400:])
    conn = {t: (c, e) for t, c, e in menus("window").get("connection", [])}
    check("the Window menu then checks the new server", conn.get("Charlie box") == ("1", "1") and conn.get("Alpha box") == ("0", "1"), conn)

    menus("window", choose="Review")
    time.sleep(2)
    check("choosing a workspace in the Window menu opens it", "verdict=layout_opened name=Review" in log(), log()[-400:])
    check("and logs the switch with its source", "verdict=workspace_switch source=window_menu target=Review from=Morning" in log(), log()[-400:])
    ws = {t: (c, e) for t, c, e in menus("dock").get("workspaces", [])}
    check("the Dock menu then checks the new workspace", ws.get("Review") == ("1", "1") and ws.get("Morning") == ("0", "1"), ws)

    cfg = json.load(open(CFG))
    cfg["connections"].append({"name": "Late box", "url": A.replace("127.0.0.1", "localhost")})
    cfg["layouts"].append({"name": "Evening", "windows": [win(A + "/#evening")], "savedAt": 3})
    json.dump(cfg, open(CFG, "w"))
    m = menus("window")
    check("a connection saved while the app runs appears without a restart", any(t == "Late box" for t, _, _ in m.get("connection", [])), m.get("connection"))
    check("and so does a workspace", any(t == "Evening" for t, _, _ in m.get("workspaces", [])), m.get("workspaces"))
finally:
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
print("PASS: switch-menu, all checks passed" if fails == 0 else f"switch-menu: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
