#!/usr/bin/env python3
"""Right-click on a link opens it in a new tab, a new window or a split, inside
amux (owner, 2026-12-24: "Right click links should let me open in a new
tab/window in amux or Split View").

    desktop/test/link-context-menu-e2e.py [path/to/Amux.app]

Real: a private amux server serving this checkout's dashboard; a link put on
the page and the page's own contextmenu event, so the app learns the href over
the amuxLinkMenu bridge as a right-click does; the web view's willOpenMenu; the
tab, window and pane the chosen item opens, read from the app's state.

Simulated: the menu itself (amux://test/link-menu builds the items WebKit gives
a link and passes them through willOpenMenu), because macOS refuses this agent
synthetic mouse events and a real menu would wait for a click.
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(REPO, "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
TMP = tempfile.mkdtemp(prefix="amux-linkmenu-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
OURS = ["Open Link in New Tab", "Open Link in New Window", "Open Link in Split View"]
fails = 0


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

    def right_click(self, href, choose=None):
        """The page's contextmenu on a link to `href` (or on no link), then the menu."""
        r = self.js("document.getElementById('lm-e2e')?.remove();"
                    "const a = document.createElement(%s); a.id = 'lm-e2e'; a.textContent = 'the link';" % json.dumps("a" if href else "div") +
                    (" a.href = %s;" % json.dumps(href) if href else "") +
                    " a.style.cssText = 'position:fixed;top:200px;left:200px;z-index:99999'; document.body.appendChild(a);"
                    " a.dispatchEvent(new MouseEvent('contextmenu', {bubbles: true, cancelable: true, composed: true, button: 2, clientX: 210, clientY: 205}));"
                    " return 'ok'")
        time.sleep(0.3)
        n = log().count("verdict=test_link_menu ")
        self.hook("link-menu" + ("?choose=" + urllib.parse.quote(choose) if choose else ""), 0.3)
        end = time.time() + 5
        while time.time() < end and log().count("verdict=test_link_menu ") == n:
            time.sleep(0.1)
        line = [l for l in log().splitlines() if "verdict=test_link_menu " in l]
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


try:
    # ── The menu: our three on an amux link, WebKit's own on anything else ──
    app = App()
    r, items = app.right_click(URL + "/#view=crm")
    check("the page took the right-click", r == "ok", r)
    check("an amux link: the three items at the top", items[:3] == OURS and items[3:4] == ["-"], items)
    check("WebKit's Open Link in New Window is gone, Copy Link and the rest stay",
          items.count("Open Link in New Window") == 1 and "Copy Link" in items and "Open Link" in items and "Download Linked File" in items, items)
    check("a relative amux link (a file link) gets them too", app.right_click("/f/" + urllib.parse.quote(TMP))[1][:3] == OURS)
    _, items = app.right_click("https://example.com/somewhere")
    check("an outside link keeps WebKit's menu (it opens in the browser)", not any(t in items for t in OURS[::2]) and "Open Link in New Window" in items, items)
    check("and says why", "verdict=link_menu_external host=example.com" in log(), log()[-400:])
    _, items = app.right_click(None)
    check("a right-click on no link after a link adds nothing", not any(t in items for t in OURS[::2]), items)

    # ── New Tab ──
    before = app.state()
    check("the page took the right-click", app.right_click(URL + "/#view=crm", "Open Link in New Tab")[0] == "ok")
    ok, st = wait_for(app, lambda s: len(s) >= 1 and any("view=crm" in saved(w) for w in s) and max(w["tabs"] for w in s) == before[0]["tabs"] + 1)
    check("Open Link in New Tab: one more tab in the same window, on the link", ok and len({w["number"] for w in st if w.get("selected")}) == 1, (before, st))
    app.quit()

    # ── New Window ──
    app = App()
    before = app.state()
    check("the page took the right-click", app.right_click(URL + "/#view=crm", "Open Link in New Window")[0] == "ok")
    ok, st = wait_for(app, lambda s: len(s) == len(before) + 1 and any("view=crm" in saved(w) and w["tabs"] == 1 for w in s))
    check("Open Link in New Window: one more window, on the link, the first keeps its one tab", ok and all(w["tabs"] == 1 for w in st), (before, st))
    app.quit()

    # ── Split View ──
    app = App()
    check("the page took the right-click", app.right_click(URL + "/#view=files", "Open Link in Split View")[0] == "ok")
    ok, st = wait_for(app, lambda s: any(len(w.get("pane_views") or []) == 2 for w in s))
    # The new pane's address, read from its page (its view hash can take minutes on a loaded Mac).
    # The new pane's address and view, polled: on a loaded Mac the load commits late
    # (about:blank until then) and the dashboard can boot before its hash settles.
    href, end = "", time.time() + 240
    while ok and time.time() < end:
        href = app.js("return location.href", i=1) + " " + next((w["pane_views"][1] or "" for w in app.state() if len(w.get("pane_views") or []) == 2), "")
        if "view=files" in href:
            break
        time.sleep(3)
    check("Open Link in Split View: the window splits, the new pane on the link", ok and "view=files" in href, (href, st))
    check("every choice is logged with its mode", all(f"verdict=link_menu_opened mode={m}" in log() for m in ("tab", "window", "split")), log()[-600:])
    app.quit()
finally:
    for a in APPS:
        if a.p.poll() is None:
            a.quit()
    server.terminate()
print("PASS: link-context-menu, all checks passed" if fails == 0 else f"link-context-menu: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
