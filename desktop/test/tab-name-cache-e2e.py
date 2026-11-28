#!/usr/bin/env python3
"""A tab that has not loaded yet shows the name its page had last, not "amux"
(owner, 2026-11-28: tabs "get stuck" reading amux "and then when I open it, it
changes").

    desktop/test/tab-name-cache-e2e.py [path/to/Amux.app]

Run 1: a quiet copy opens Board with Calendar behind it, both loaded. The name
Calendar gives itself is written to the tab-name cache beside the config.
Run 2: the same tabs plus five more, saved with no titles, restore with tabs
behind the shown one waiting to load. Each waiting tab reads its cached name,
and Calendar, once shown, takes its page's own name again.
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-tabname-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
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


def pages():
    before = os.path.getmtime(ST) if os.path.exists(ST) else 0
    sh(os.path.join(TMP, "wsctl"), "send", str(p.pid), "amux://test/state")
    end = time.time() + 5
    while time.time() < end and (not os.path.exists(ST) or os.path.getmtime(ST) == before):
        time.sleep(0.05)
    out = {}
    for pg in json.load(open(ST)).get("pages", []):
        name = (pg.get("saved") or "").rsplit("#view=", 1)[-1]
        out[name] = pg
    return out


NAMES = os.path.join(TMP, "config-tab-names.json")
frame = "{{60, 60}, {1100, 760}}"


def start(windows, **extra):
    global p
    if os.path.exists(LOG):
        os.remove(LOG)
    json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True, "launch": "last",
               "windows": windows}, open(CFG, "w"))
    env = dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST, AMUX_HOME=SHOME, **extra)
    p = subprocess.Popen([BIN], env=env, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
    end = time.time() + 40
    while time.time() < end and "verdict=windows_restored" not in log():
        time.sleep(0.1)


def stop():
    if p and p.poll() is None:
        p.send_signal(signal.SIGTERM)
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            p.kill()


def tab(view, selected=False):
    return {"url": url + "/#view=" + view, "frame": frame, "tabGroup": 1, "selected": selected}


def cached():
    try:
        return json.load(open(NAMES))
    except (OSError, ValueError):
        return {}


try:
    start([tab("board", True), tab("calendar")], AMUX_DESKTOP_DEFER_TABS="0")
    end = time.time() + 30
    while time.time() < end and not any(k.endswith("#view=calendar") for k in cached()):
        time.sleep(0.5)
    learned = {k: v["name"] for k, v in cached().items()}
    cal = next((v for k, v in learned.items() if k.endswith("#view=calendar")), "")
    check("a loaded page's name is cached by its link", cal not in ("", "amux"), learned)
    check("and never as plain amux", "amux" not in learned.values(), learned)
    stop()

    behind = ["calendar", "scheduler", "notes", "crm", "files", "messages"]
    seeded = {url + "/#view=" + v: {"name": "Seeded " + v, "at": time.time()} for v in behind}
    json.dump(seeded, open(NAMES, "w"))
    start([tab("board", True)] + [tab(v) for v in behind])
    pg = pages()
    waiting = {v: pg.get(v, {}) for v in behind if pg.get(v, {}).get("waiting")}
    check("tabs behind the shown one wait to load", len(waiting) >= 1, {v: pg.get(v) for v in behind})
    for v, d in waiting.items():
        check(f"waiting {v} reads its cached name", d.get("title") == "Seeded " + v, d)
    check("using the cache is logged", "verdict=tab_name_from_cache waiting=1" in log(), log()[-600:])

    send("amux://test/select-view?view=view%3Dcalendar", 4)
    c = pages().get("calendar", {})
    check("shown, Calendar takes its page's own name", c.get("waiting") is False and c.get("title") not in ("", "amux", "Seeded calendar"), c)
finally:
    stop()
    server.terminate()
print("PASS: tab-name-cache, all checks passed" if fails == 0 else f"tab-name-cache: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
