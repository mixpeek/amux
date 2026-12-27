#!/usr/bin/env python3
"""The Mac app answers the page's location requests, and asks for every
permission on its first launch (owner, 2026-12-26: "Could not get your location:
User denied Geolocation ... make sure all permissions are requested on install").

    desktop/test/location-e2e.py [path/to/Amux.app]

A quiet copy of the app on a private server serving this checkout's dashboard.
macOS's answer comes from a file and the position from an environment variable,
so nobody's location is read or asked for. What this does not cover: macOS's own
question, and a fix from Core Location itself.
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
APP = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else os.path.join(REPO, "Amux.app"))
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
TMP = tempfile.mkdtemp(prefix="amux-geo-e2e-")
CFG, LOG, ST, PERMS = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json", "perms.json"))
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


def wait(f, s=60):
    end = time.time() + s
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(0.2)
    return f()


def hook(h):
    sh(WSCTL, "send", str(p.pid), "amux://test/" + h)


def js(code, s=60):
    out = ST + ".js"
    if os.path.exists(out):
        os.remove(out)
    hook("js-pane?i=0&code=" + urllib.parse.quote(code))
    return open(out).read() if wait(lambda: os.path.exists(out), s) else "no answer"


def macos_says(**kw):
    d = json.load(open(PERMS)); d.update(kw)
    json.dump(d, open(PERMS + ".n", "w")); os.replace(PERMS + ".n", PERMS)


def switch(on):
    hook("settings-action?" + urllib.parse.urlencode({"action": "permission", "name": "location", "value": "1" if on else "0"}))


GET = ("return await new Promise(r => navigator.geolocation.getCurrentPosition("
       "p => r('at ' + p.coords.latitude + ',' + p.coords.longitude + ' within ' + p.coords.accuracy),"
       "e => r('error ' + e.code + ' ' + e.message), {timeout: 20000}))")
STATE = "return (await navigator.permissions.query({name: 'geolocation'})).state"

WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
s = socket.socket(); s.bind(("127.0.0.1", 0)); PORT = s.getsockname()[1]; s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
           AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([SERVER], env=env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
ctx = ssl.create_default_context(); ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE


def up():
    try:
        return urllib.request.urlopen(url + "/health", context=ctx, timeout=2).status == 200
    except OSError:
        return False


p = None


def launch():
    global p
    p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_HOME=os.path.join(TMP, "apphome"), AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1",
                                         AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_TEST_PERMISSIONS=PERMS, AMUX_DESKTOP_TEST_TCCUTIL="/usr/bin/false",
                                         AMUX_DESKTOP_TEST_LOCATION="40.7128,-74.006,12", AMUX_DESKTOP_TEST_PERMISSION_SETUP="1"),
                         stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def quit_app():
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(20)
    except subprocess.TimeoutExpired:
        p.kill(); p.wait()


try:
    assert wait(up, 120), "the private server did not start"
    json.dump({"accessibility": "off", "screen": "on", "fulldisk": "off", "microphone": "not set up", "camera": "off", "location": "not set up",
               "bluetooth": "not set up", "automation": "unknown", "notifications": "on"}, open(PERMS, "w"))
    json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True, "computerUse": False,
               "windows": [{"url": url + "/#view=board", "frame": "{{80, 80}, {1100, 760}}"}]}, open(CFG, "w"))
    launch()
    wait(lambda: "verdict=permission_setup_done" in log(), 90)
    steps = [l.split("id=")[1].split()[0] for l in log().splitlines() if "verdict=permission_setup_step" in l]
    check("the first launch asks for each permission nobody answered, one at a time",
          steps == ["location", "microphone", "bluetooth", "automation", "accessibility", "fulldisk"], steps or log()[-600:])

    # The app shows a blank page of its own until the server's arrives, minutes later on a busy Mac.
    ready = wait(lambda: js("return location.origin + ' ' + typeof showToast", 10) == url + " function", 300)
    check("the dashboard loaded", ready, log()[-400:])
    check("the page sees that nobody has answered yet", js(STATE) == "prompt", js(STATE))
    js("window.__got = ''; navigator.geolocation.getCurrentPosition(p => __got = 'at ' + p.coords.latitude, e => __got = 'error ' + e.code); return 1")
    check("a request before the answer waits, and asks macOS", wait(lambda: "verdict=geo_asked" in log(), 10) and js("return __got || 'waiting'") == "waiting")
    macos_says(location="on")
    hook("state")
    check("and is answered once macOS says yes", wait(lambda: (hook("state"), js("return __got || ''") == "at 40.7128")[1], 40), js("return __got"))
    got = js(GET)
    check("the page gets this Mac's location", got == "at 40.7128,-74.006 within 12", got)
    check("and reads the permission as granted", js(STATE) == "granted")
    got = js("return await new Promise(r => { const f = document.createElement('iframe'); f.src = '/health'; f.onload = () => "
             "f.contentWindow.navigator.geolocation.getCurrentPosition(p => r('at ' + p.coords.latitude), e => r('error ' + e.message)); document.body.append(f); })")
    check("so does a page inside the page", got == "at 40.7128", got)
    got = js("return await new Promise(r => { let n = 0; const w = navigator.geolocation.watchPosition(() => { n++; navigator.geolocation.clearWatch(w); "
             "setTimeout(() => r('fixes ' + n), 500); }, e => r('error ' + e.message)); })")
    check("watching works and stops", got == "fixes 1", got)

    switch(False)
    wait(lambda: js(STATE) == "denied", 20)
    got = js(GET)
    check("switched off, the page is refused and told where the switch is", got.startswith("error 1 Location is off for ") and "This Mac > Permissions" in got, got)
    switch(True)
    check("switched on, it works again", wait(lambda: js(GET).startswith("at "), 20))

    n = len(steps)
    quit_app()
    macos_says(microphone="not set up")
    seen = len(log())
    launch()
    wait(lambda: "verdict=windows_restored" in log()[seen:], 60)
    time.sleep(3)
    check("the second launch asks for nothing", "permission_setup_step" not in log()[seen:], log()[seen:][-500:])
finally:
    if p:
        quit_app()
    server.terminate()
    try:
        server.wait(10)
    except subprocess.TimeoutExpired:
        server.kill()
print("PASS: location, all checks passed" if fails == 0 else f"location: {fails} check(s) FAILED (log {LOG})")
sys.exit(1 if fails else 0)
