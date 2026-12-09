#!/usr/bin/env python3
"""Zoom and Reset in the Settings window reach every tab of the amux window
Settings belongs to (Ethan, 2026-12-09: "when I change zoom/reset it should
change it for all tabs for that window. Test it e2e with different tab zoom
then reset via settings in that window").

    desktop/test/settings-zoom-window-e2e.py [path/to/Amux.app]

A copy of the app (its own config, AMUX_DESKTOP_TEST=1) on a private server
serving this checkout's dashboard opens window A with two tabs and window B
with one. The tabs start at different levels; the Settings window's own
+, − and Reset buttons are clicked in its page, and every tab's dashboard
zoom level is read back (amux://test/zoom-levels).
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.request
from urllib.parse import quote

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-settings-zoom-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


assert sh("xcrun", "swiftc", "-O", "-o", os.path.join(TMP, "wsctl"), os.path.join(HERE, "wsctl.swift")).returncode == 0
# A private server serving this checkout's dashboard (the page side of the change).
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

# Window A: Sessions and Board as two tabs. Window B: Calendar alone.
with open(CFG, "w") as f:
    json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
               "windows": [{"url": f"{url}/#view=sessions", "frame": "{{100, 200}, {800, 600}}", "tabGroup": 1},
                           {"url": f"{url}/#view=board", "frame": "{{100, 200}, {800, 600}}", "tabGroup": 1, "selected": True},
                           {"url": f"{url}/#view=calendar", "frame": "{{950, 200}, {800, 600}}", "tabGroup": 2, "selected": True}]}, f)
p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST),
                     stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


end = time.time() + 30
while time.time() < end and "verdict=windows_restored" not in log():
    time.sleep(0.3)


def send(u, settle=0.5):
    sh(os.path.join(TMP, "wsctl"), "send", str(p.pid), "amux://test/" + u)
    time.sleep(settle)


def levels():
    f = ST + ".zoom"
    before = os.path.getmtime(f) if os.path.exists(f) else 0
    send("zoom-levels", 0)
    end = time.time() + 5
    while time.time() < end and (not os.path.exists(f) or os.path.getmtime(f) == before):
        time.sleep(0.05)
    z = json.load(open(f))
    # {view: (level, window)} plus the Settings window's own level.
    z["by"] = {v: (lv, w) for v, lv, w in zip(z.get("views", []), z["levels"], z.get("windows", []))}
    return z


def until(cond, t=20):
    end = time.time() + t
    while time.time() < end:
        z = levels()
        if cond(z):
            return z
        time.sleep(0.4)
    return levels()


def lv(z, view):
    return z["by"].get("#view=" + view, (None, None))[0]


def at(sessions, board, calendar):
    return lambda z: (lv(z, "sessions"), lv(z, "board"), lv(z, "calendar")) == (sessions, board, calendar)


def show(z):
    return f"sessions={lv(z, 'sessions')} board={lv(z, 'board')} calendar={lv(z, 'calendar')} settings={z.get('settings')} all={z['all']}"


def settings_click(btn):
    send("js-pane?in=settings&code=" + quote(f"document.getElementById('{btn}').click(); return _zoomLevel"))


def set_levels(sessions, board, calendar):
    for v, n in (("sessions", sessions), ("board", board), ("calendar", calendar)):
        send(f"zoom-set?view={quote('view=' + v)}&level={n}", 0.2)
    return until(at(sessions, board, calendar))


try:
    z = until(lambda z: all(lv(z, v) and lv(z, v) > 0 for v in ("sessions", "board", "calendar")), 45)
    check("three dashboard tabs are up", all(lv(z, v) and lv(z, v) > 0 for v in ("sessions", "board", "calendar")), show(z))
    wa, wb = z["by"]["#view=sessions"][1], z["by"]["#view=calendar"][1]
    check("Sessions and Board are tabs of one window, Calendar another",
          z["by"]["#view=board"][1] == wa and wa != wb, json.dumps(z["by"]))

    print("Zoom All Windows off: Settings zooms the tabs of its window and no other")
    send("zoom?op=all")
    z = set_levels(130, 80, 110)
    check("the option reads off", z["all"] is False, show(z))
    check("tabs start at different levels", at(130, 80, 110)(z), show(z))
    # Window A in front with Board showing: the window Settings belongs to.
    send("select-view?view=" + quote("view=board"))
    send("settings-click?in=page&id=open-only", 1)
    z = until(lambda z: z.get("settings") == 80)
    check("Settings opens at the level of the tab its window shows (80%)", z.get("settings") == 80, show(z))
    check("the app logged the sync", "verdict=settings_zoom_synced measured=1 level=80 changed=1 view=#view=board" in log(), log()[-600:])
    settings_click("zoom-in-btn")
    z = until(at(85, 85, 110))
    check("Settings +: both tabs of window A at 85%, window B left at 110%", at(85, 85, 110)(z), show(z))
    check("the app logged the window zoom with its tab count",
          "verdict=settings_zoom_window level=85 reset=0 measured=1 n_considered=2 tabs=2 reached=2" in log(), log()[-600:])
    settings_click("zoom-out-btn"); settings_click("zoom-out-btn")
    z = until(at(75, 75, 110))
    check("Settings − twice: both tabs of window A at 75%, window B left at 110%", at(75, 75, 110)(z), show(z))

    print("Reset from Settings puts every tab back, in this window and the other")
    set_levels(130, 60, 110)
    settings_click("zoom-reset-btn")
    z = until(at(100, 100, 100))
    check("Settings Reset: every tab at 100%", at(100, 100, 100)(z), show(z))
    check("the app logged the reset reaching window A's two tabs",
          "verdict=settings_zoom_window level=100 reset=1 measured=1 n_considered=2 tabs=2 reached=2" in log(), log()[-600:])
    check("and the other window", "reset=1 source=settings" in log(), log()[-600:])

    print("Zoom All Windows on: Settings + reaches every window")
    send("zoom?op=all")
    z = set_levels(120, 90, 70)
    check("the option reads on", z["all"] is True, show(z))
    send("js-pane?in=settings&code=" + quote("_zoomLevel = 120; _applyZoom(); return 1"))
    settings_click("zoom-in-btn")
    z = until(at(130, 130, 130))
    check("Settings + with the option on: every tab at 130%", at(130, 130, 130)(z), show(z))
    check("the app logged other_windows=1", "level=130 reset=0 measured=1 n_considered=2 tabs=2 reached=2 dashboard=2 page_zoom=0 waiting=0 other_windows=1" in log(), log()[-600:])
    settings_click("zoom-reset-btn")
    z = until(at(100, 100, 100))
    check("Settings Reset: every tab back at 100%", at(100, 100, 100)(z), show(z))
finally:
    p.send_signal(signal.SIGTERM)
    server.send_signal(signal.SIGTERM)
    for proc in (p, server):
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            proc.kill()

print(f"\n{'PASS' if not fails else 'FAIL'}: settings-zoom-window-e2e ({fails} failed) log={LOG}")
sys.exit(1 if fails else 0)
