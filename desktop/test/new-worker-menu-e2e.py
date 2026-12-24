#!/usr/bin/env python3
"""File, the Dock menu and the menu bar item each have New Worker > Home Work
(one task)… | Permanent Worker… (owner, 2026-12-24: "I can create a new worker,
and it can be one of 2 types"), and each pick opens the dashboard's own flow.

    desktop/test/new-worker-menu-e2e.py [path/to/Amux.app]

A second copy of the app with its own config, on a private server serving this
checkout's dashboard (the #new= deep link is page side), opens one window on
the Board. Every menu must list both kinds; Permanent Worker… must open the
New worker dialog over the Board, and Home Work (one task)… must open
Home > Work with its box focused.
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-newworker-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
WORK, WORKER = "Home Work (one task)…", "Permanent Worker…"
fails = 0
p = None


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


assert sh("xcrun", "swiftc", "-O", "-o", os.path.join(TMP, "wsctl"), os.path.join(HERE, "wsctl.swift")).returncode == 0
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE
for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


def send(u, settle_s=1.5):
    sh(os.path.join(TMP, "wsctl"), "send", str(p.pid), u)
    time.sleep(settle_s)


def js(code, timeout=15):
    out = ST + ".js"
    if os.path.exists(out):
        os.remove(out)
    send("amux://test/js-pane?i=0&code=%s" % urllib.parse.quote(code), 0)
    end = time.time() + timeout
    while time.time() < end and not os.path.exists(out):
        time.sleep(0.1)
    return open(out).read() if os.path.exists(out) else "no answer"


def wait_js(code, want, secs=15):
    end, r = time.time() + secs, ""
    while time.time() < end:
        r = js(code)
        if r == want:
            return r
        time.sleep(0.5)
    return r


def choose(src, title):
    n = log().count("verdict=new_worker_opened")
    send("amux://test/new-worker-menus?from=%s&choose=%s" % (src, urllib.parse.quote(title)), 0)
    end = time.time() + 10
    while time.time() < end and log().count("verdict=new_worker_opened") <= n:
        time.sleep(0.2)
    return log().split("verdict=new_worker_opened")[-1].split("\n")[0]


WHERE = ("return JSON.stringify({view: document.querySelector('#home-view') && getComputedStyle(document.querySelector('#home-view')).display !== 'none' ? 'home' : 'other',"
         " mode: _home.mode, dialog: !!document.querySelector('#modal-backdrop.open #outcome-text'), focus: (document.activeElement || {}).id || '', hash: location.hash})")
RESET = "if (document.querySelector('#modal-backdrop.open')) _modalClose(false); switchView('board'); return 'ok'"

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True, "launch": "last",
           "windows": [{"url": url + "/#view=board", "frame": "{{60, 60}, {1200, 800}}"}]}, open(CFG, "w"))
try:
    p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST),
                         stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
    end = time.time() + 30
    while time.time() < end and "verdict=windows_restored" not in log():
        time.sleep(0.3)
    check("the page is up", wait_js("return typeof _handleDeeplink === 'function' && typeof openOutcome === 'function' ? 'yes' : 'no'", "yes", 40) == "yes")

    send("amux://test/new-worker-menus")
    for src in ("file", "dock", "status"):
        line = next((l for l in log().splitlines() if f"verdict=test_new_worker_menu source={src} " in l), "")
        check(f"{src} menu has New Worker with both kinds, enabled", f"items={WORK}:1|{WORKER}:1" in line, line[-200:])

    for src in ("file", "dock", "status"):
        js(RESET)
        got = choose(src, WORKER)
        check(f"{src} > {WORKER} is logged", f"kind=worker source={'status_menu' if src == 'status' else src} where=window via=deeplink" in got, got)
        end, r = time.time() + 15, {}
        while time.time() < end:
            r = json.loads(js(WHERE) or "{}")
            if r.get("dialog"):
                break
            time.sleep(0.5)
        check(f"{src} > {WORKER} opens the New worker dialog over the Board", r.get("dialog") is True and "view=board" in r.get("hash", ""), r)

        js(RESET)
        got = choose(src, WORK)
        check(f"{src} > {WORK} is logged", f"kind=work source={'status_menu' if src == 'status' else src} where=window via=deeplink" in got, got)
        end, r = time.time() + 15, {}
        while time.time() < end:
            r = json.loads(js(WHERE) or "{}")
            if r.get("mode") == "work" and r.get("focus"):
                break
            time.sleep(0.5)
        check(f"{src} > {WORK} opens Home > Work with its box focused, and no dialog",
              r.get("view") == "home" and r.get("mode") == "work" and r.get("focus") == "peek-cmd-input" and not r.get("dialog"), r)
finally:
    if p:
        p.send_signal(signal.SIGTERM)
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()
    server.terminate()
    try:
        server.wait(10)
    except subprocess.TimeoutExpired:
        server.kill()

print("PASS" if fails == 0 else f"FAIL ({fails})")
sys.exit(1 if fails else 0)
