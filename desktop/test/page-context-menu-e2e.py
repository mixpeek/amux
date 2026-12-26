#!/usr/bin/env python3
"""The dashboard's right-click menu as a macOS menu, and what its items do
(owner, 2026-12-25: "I want to be able to right click and use the native amux
functions for everything").

    desktop/test/page-context-menu-e2e.py [path/to/Amux.app]

Real: a private amux server serving this checkout's dashboard; the page's own
contextmenu handling; the items it sends over amuxMenu; the NSMenu built from
them; the item's action, the page's answer, the tab, window and pane opened.

Simulated: the click on the item (amux://test/page-menu), because a real menu
waits for a mouse. The clipboard is the test copy's own, and "Open in Default
Browser" is logged, not opened. Drawing the menu at the pointer is not covered.
"""
import functools, json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(REPO, "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
TMP = tempfile.mkdtemp(prefix="amux-pagemenu-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
fails = 0
print = functools.partial(print, flush=True)


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
URL = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE
for _ in range(120):
    try:
        if urllib.request.urlopen(url := URL + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)


APPS = []


class App:
    def __init__(self):
        APPS.append(self)
        if os.path.exists(ST):
            os.remove(ST)   # the last copy's state is not this one's
        json.dump({"connections": [{"name": "localhost", "url": URL}], "lastUrl": URL, "cleanExit": True,
                   "windows": [{"url": URL + "/#view=board", "frame": "{{80, 80}, {1300, 820}}"}]}, open(CFG, "w"))
        self.p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST),
                                  stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
        # A Mac under heavy load (load average 150 to 300 while this was written)
        # takes minutes to show the dashboard; wait, and say so if it never does.
        end, ready = time.time() + 300, False
        while time.time() < end and not ready:
            ready = self.js("return String(typeof _handleDeeplink)") == "function"
            time.sleep(0 if ready else 1)
        if not ready:
            print("  FAIL the test copy's dashboard never loaded (host too slow?); nothing below is a verdict")

    def hook(self, h, wait=0.6):
        sh(WSCTL, "send", str(self.p.pid), "amux://test/" + h)
        time.sleep(wait)

    def js(self, code, timeout=90, i=0):
        out = ST + ".js"
        if os.path.exists(out):
            os.remove(out)
        self.hook("js-pane?i=%d&code=" % i + urllib.parse.quote(code), 0)
        end = time.time() + timeout
        while time.time() < end and not os.path.exists(out):
            time.sleep(0.1)
        return open(out).read() if os.path.exists(out) else "no answer"

    def state(self):
        before = os.path.getmtime(ST) if os.path.exists(ST) else 0
        self.hook("state", 0)
        end = time.time() + 90   # a loaded Mac answers slowly
        while time.time() < end and (not os.path.exists(ST) or os.path.getmtime(ST) == before):
            time.sleep(0.05)
        return json.load(open(ST))["windows"]

    def right_click(self, html, choose=None, select=False):
        """A contextmenu on `html`'s first element, then one item chosen (or the menu closed)."""
        n = log().count("verdict=page_menu_shown ")
        r = self.js("document.getElementById('pm-e2e')?.remove(); getSelection().removeAllRanges(); document.activeElement?.blur();"
                    "const d = document.createElement('div'); d.id = 'pm-e2e'; d.innerHTML = %s;" % json.dumps(html) +
                    " d.style.cssText = 'position:fixed;top:200px;left:200px;z-index:99999'; document.body.appendChild(d); const a = d.firstElementChild;" +
                    (" const s = document.createRange(); s.selectNodeContents(a); getSelection().addRange(s);" if select else "") +
                    " const b = a.getBoundingClientRect();"
                    " return a.dispatchEvent(new MouseEvent('contextmenu', {bubbles: true, cancelable: true, composed: true, button: 2, clientX: b.left + 4, clientY: b.top + 4})) ? 'system' : 'amux'")
        if r != "amux":
            return r, []
        end = time.time() + 10
        while time.time() < end and log().count("verdict=page_menu_shown ") == n:
            time.sleep(0.1)
        line = [l for l in log().splitlines() if "verdict=page_menu_shown " in l]
        self.hook("page-menu" + ("?choose=" + urllib.parse.quote(choose) if choose else ""), 0.4)
        return r, (line[-1].split("items=", 1)[1].split("|") if line else [])

    def quit(self):
        self.p.send_signal(signal.SIGTERM)
        try:
            self.p.wait(10)
        except subprocess.TimeoutExpired:
            self.p.kill()


def wait_for(app, pred, timeout=90):
    end, st = time.time() + timeout, []
    while time.time() < end:
        st = app.state()
        if pred(st):
            return True, st
        time.sleep(0.5)
    return False, st


def saved(w):
    return w.get("saved", "") + " " + w.get("view", "")


DOC = "https://docs.example.com/document/d/1Ea19/edit"
OUT = '<a href="%s">the term sheet</a>' % DOC
BOARD = '<a href="/#view=crm">contacts</a>'
try:
    app = App()
    r, items = app.right_click(OUT, "Copy Link")
    check("a web link: amux's items, as a macOS menu", items == ["Open in amux Browser", "Open in New Tab", "Open in Default Browser", "-", "Copy Link"], (r, items))
    ok, _ = wait_for(app, lambda s: any(w.get("clipboard") == DOC for w in s), 20)
    check("Copy Link puts the address on the clipboard", ok, app.state())
    app.right_click(OUT, "Open in Default Browser")
    check("Open in Default Browser leaves amux", "verdict=page_menu_external opened=1 host=docs.example.com" in log(), log()[-400:])
    r, items = app.right_click("<span>half is earned</span>", "Copy", select=True)
    check("selected text: amux's items", items[:3] == ["Copy", "Look Up", "Read Aloud"] and items[-1] == "Search with Google", (r, items))
    ok, _ = wait_for(app, lambda s: any(w.get("clipboard") == "half is earned" for w in s), 20)
    check("Copy copies the text", ok)
    check("a text box keeps the system menu", app.right_click("<textarea>draft</textarea>")[0] == "system")
    r, items = app.right_click(BOARD)
    check("a link to this amux: open, tab, window, split, outside, copy",
          items == ["Open", "Open in New Tab", "Open in New Window", "Open in Split Pane", "Open in Default Browser", "-", "Copy Link"], (r, items))
    # Home shows a worker in a frame of the same dashboard: its menu is answered in that frame.
    n = log().count("verdict=page_menu_shown ")
    app.js("const f = document.createElement('iframe'); f.id = 'pm-frame'; f.src = '/health'; document.body.appendChild(f);"
           " f.onload = () => { const w = f.contentWindow; w._ctxMenuPicked = (t, i, d) => { window.__framePick = [t, i, d].join(); };"
           " w.webkit.messageHandlers.amuxMenu.postMessage({token: 'fr1', items: [{i: 0, key: 'x', title: 'From a Frame'}]}); }; return 'ok'")
    end = time.time() + 20
    while time.time() < end and log().count("verdict=page_menu_shown ") == n:
        time.sleep(0.2)
    app.hook("page-menu?choose=" + urllib.parse.quote("From a Frame"))
    check("a frame of the dashboard gets its menu, and its answer", app.js("return String(window.__framePick)") == "fr1,0,false", log()[-300:])
    check("closing the menu runs nothing", app.js("return String(_ctxPending)") == "null")

    before = app.state()
    app.right_click(BOARD, "Open in New Tab")
    ok, st = wait_for(app, lambda s: any("view=crm" in saved(w) for w in s) and max(w["tabs"] for w in s) == before[0]["tabs"] + 1)
    check("Open in New Tab: one more tab in the same window, on the link", ok, (before, st))
    app.quit()

    app = App()
    before = app.state()
    app.right_click(BOARD, "Open in New Window")
    ok, st = wait_for(app, lambda s: len(s) == len(before) + 1 and all(w["tabs"] == 1 for w in s))
    check("Open in New Window: one more window", ok, (before, st))
    app.quit()

    app = App()
    app.right_click(BOARD, "Open in Split Pane")
    ok, st = wait_for(app, lambda s: any(len(w.get("pane_views") or []) == 2 for w in s))
    check("Open in Split Pane: the window splits", ok, st)
    app.quit()
finally:
    for a in APPS:
        if a.p.poll() is None:
            a.quit()
    server.terminate()
print("PASS: page-context-menu, all checks passed" if fails == 0 else f"page-context-menu: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
