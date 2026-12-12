#!/usr/bin/env python3
"""Dictation in the iPhone app, in the iOS simulator, through a lost and
restored connection (owner, 2026-12-12: "test it yourself on iphone"; offline
and spotty networks lose nothing and duplicate nothing; on a phone the mic is
let go when a take ends, as Wispr Flow does).

    ios/test/sim-dictation-offline.py [--server <amux-server binary>] [--device <udid>]

Builds the Debug app for the simulator, installs it, points it at a throwaway
server on this checkout's dashboard, and drives the real WKWebView page through
SimTestHarness.swift (Debug simulator builds only). "Offline" is the server
stopped: the phone cannot reach it, as on a train.

Checks:
  A. a take ends with the mic let go and the app's audio session released
  B. a take with the server unreachable waits on the phone and is sent once
     when it is back
  C. a take cut off by the connection mid-way is kept whole and sent once
  D. a resend after a lost answer gets the saved take back, with no new row
  E. a take cut off by a reload is recovered and sent once
"""
import argparse, json, os, shutil, ssl, socket, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
BUNDLE = "com.EthanSteininger.nextup"
ap = argparse.ArgumentParser()
ap.add_argument("--server", default=os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs"))
ap.add_argument("--device", default=os.environ.get("AMUX_SIM_DEVICE", ""))
ap.add_argument("--no-build", action="store_true")
args = ap.parse_args()
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
fails = 0


def sh(*a, **kw):
    return subprocess.run(a, capture_output=True, text=True, **kw)


def check(label, ok, detail=""):
    global fails
    print(("ok   " if ok else "FAIL ") + label + ("" if ok else "  " + str(detail)[:300]), flush=True)
    fails += 0 if ok else 1


# ── The simulator and the app ──
dev = args.device
if not dev:
    for line in sh("xcrun", "simctl", "list", "devices", "available").stdout.splitlines():
        if "iPhone" in line and "(" in line:
            dev = line.split("(")[1].split(")")[0]
            if "Booted" in line:
                break
assert dev, "no iPhone simulator"
sh("xcrun", "simctl", "boot", dev)
derived = os.path.join(tempfile.gettempdir(), "amux-sim-dictation-dd")
app = os.path.join(derived, "Build", "Products", "Debug-iphonesimulator", "AmuxApp.app")
if not args.no_build:
    assert sh("xcodegen", "generate", "-q", cwd=os.path.join(REPO, "ios")).returncode == 0, "xcodegen failed"
    r = sh("xcodebuild", "-project", "AmuxApp.xcodeproj", "-scheme", "AmuxApp", "-sdk", "iphonesimulator",
           "-destination", "id=" + dev, "-derivedDataPath", derived, "CODE_SIGNING_ALLOWED=NO", "build", cwd=os.path.join(REPO, "ios"))
    assert r.returncode == 0, r.stdout[-2000:]
sh("xcrun", "simctl", "terminate", dev, BUNDLE)
assert sh("xcrun", "simctl", "install", dev, app).returncode == 0, "install failed"
sh("xcrun", "simctl", "privacy", dev, "grant", "microphone", BUNDLE)
data = sh("xcrun", "simctl", "get_app_container", dev, BUNDLE, "data").stdout.strip()

# ── The server: a home outside temp, so it can be stopped and started ──
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
URL = "https://127.0.0.1:%d" % PORT
HOME = tempfile.mkdtemp(prefix="sim-dictation-", dir=os.path.expanduser("~/.amux/tmp"))
SLOG = os.path.join(HOME, "server.log")
ENV = dict({k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")},
           AMUX_HOME=HOME, AMUX_RS_PORT=str(PORT), AMUX_HOME_DEFAULT="fleet", AMUX_NO_SELF_ADOPT="1", AMUX_ISOLATED="1",
           AMUX_VAULT_KEYSTORE="file", CLAUDE_CONFIG_DIR=os.path.join(HOME, "claude-config"), AMUX_CRM_MX_CHECK="0",
           AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = None


def up():
    global server
    server = subprocess.Popen([args.server], env=ENV, stdout=open(SLOG, "a"), stderr=subprocess.STDOUT)
    for _ in range(240):
        try:
            if urllib.request.urlopen(URL + "/health", context=ctx, timeout=2).status == 200:
                return True
        except OSError:
            pass
        time.sleep(0.5)
    return False


def down():
    server.terminate()
    try:
        server.wait(15)
    except subprocess.TimeoutExpired:
        server.kill()


def history():
    d = json.load(urllib.request.urlopen(URL + "/api/dictation/history?limit=200", context=ctx, timeout=10))
    return d.get("items", [])


# The app's saved server, then launch.
plist = os.path.join(data, "Library", "Preferences", "group.com.EthanSteininger.nextup.plist")
os.makedirs(os.path.dirname(plist), exist_ok=True)
import plistlib
p = plistlib.load(open(plist, "rb")) if os.path.exists(plist) else {}
p.update(serverURL=URL + "/", savedServers=json.dumps([{"name": "sim test", "url": URL}]).encode(), didMigrateToAppGroup=True)
plistlib.dump(p, open(plist, "wb"))
assert up(), "the server did not start: " + SLOG
sh("xcrun", "simctl", "launch", dev, BUNDLE)
T = os.path.join(data, "Documents", "simtest")


def js(body, wait=60):
    """Runs `body` in the app's page (SimTestHarness.swift); the JSON it returns."""
    os.makedirs(T, exist_ok=True)
    out = os.path.join(T, "out.json")
    if os.path.exists(out):
        os.remove(out)
    with open(os.path.join(T, "cmd.js.tmp"), "w") as f:
        f.write(body)
    os.replace(os.path.join(T, "cmd.js.tmp"), os.path.join(T, "cmd.js"))
    end = time.time() + wait
    while time.time() < end:
        if os.path.exists(out):
            d = json.load(open(out))
            v = d.get("value")
            try:
                return json.loads(v) if isinstance(v, str) else v
            except ValueError:
                return v
        time.sleep(0.3)
    return {"error": "no answer from the app"}


def outbox():
    return js('const q = await _dictOutbox(); return JSON.stringify(q.map(x => ({id: x.id, state: x.state, rec: !!x.recovered})));') or []


def wait(cond, secs):
    end = time.time() + secs
    while time.time() < end:
        v = cond()
        if v:
            return v
        time.sleep(1)
    return cond()


def all_done():
    o = outbox()
    return o if isinstance(o, list) and o and all(x["state"] == "done" for x in o) else None


try:
    ready = wait(lambda: js('return JSON.stringify(typeof _dictOutbox === "function" && /AmuxApp/.test(navigator.userAgent));', 5) is True, 90)
    check("the app shows this checkout's dashboard", ready)
    js('await _idb.set("dict_pending", []); await _dictPendingBadge(); return "1";')
    base = len(history())

    # A. The mic is let go when a take ends.
    r = js('''window.__b = []; const ob = _dictBeacon; _dictBeacon = function(v, x){ window.__b.push([v, x]); return ob(v, x); };
await _dictStartRec(); await new Promise(r => setTimeout(r, 3000));
const live = !!(eval("_dictStream") && eval("_dictStream").active);
_dictStopRec(); await new Promise(r => setTimeout(r, 2500));
const rel = window.__b.find(b => b[0] === "dict_mic_released");
return JSON.stringify({ live, after: !!eval("_dictStream"), released: rel ? rel[1] : null });''')
    check("A: the mic is live while recording", isinstance(r, dict) and r.get("live"), r)
    check("A: and let go the moment the take ends", isinstance(r, dict) and r.get("after") is False, r)
    check("A: the app ends its audio session so other audio resumes", isinstance(r, dict) and (r.get("released") or {}).get("session") == "released", r)
    wait(all_done, 60)
    base = len(history())
    js('await _idb.set("dict_pending", []); return "1";')

    # B. No server, then the server back.
    down()
    check("B: the page sees the server is gone", wait(lambda: js('return JSON.stringify(eval("online") === false);') is True, 90))
    js('await _dictStartRec(); await new Promise(r => setTimeout(r, 3000)); _dictStopRec(); await new Promise(r => setTimeout(r, 1500)); return "1";')
    q = outbox()
    check("B: the take waits on the phone, not sent", [x.get("state") for x in q] == ["offline"], q)
    check("B: the server is back", up())
    check("B: the take is sent and done", wait(all_done, 120), outbox())
    check("B: it reached history exactly once", len(history()) == base + 1, len(history()) - base)

    # C. The connection lost mid-take.
    js('await _idb.set("dict_pending", []); return "1";')
    js('_dictStartRec(); return "1";')
    time.sleep(2)
    down()
    time.sleep(2)
    js('_dictStopRec(); await new Promise(r => setTimeout(r, 2000)); return "1";')
    q = outbox()
    check("C: a take cut off mid-way is kept on the phone", len(q) == 1 and q[0]["state"] in ("offline", "failed", "pending"), q)
    check("C: the server is back", up())
    check("C: the take is sent and done", wait(all_done, 150), outbox())
    check("C: it reached history exactly once", len(history()) == base + 2, len(history()) - base)

    # D. The answer was lost: the same clip is sent again.
    r = js('''const q = await _dictOutbox(); const id = q[0].id;
await _dictOutboxPatch(id, { state: "failed", attempts: 1, last: 0, error: "the answer was lost" });
return JSON.stringify({ t: await _dictTrySend(id, false) });''')
    check("D: the resend answers with the saved text", isinstance(r, dict) and r.get("t") is not None, r)
    check("D: and adds no history row", len(history()) == base + 2, len(history()) - base)
    check("D: the server says it replayed the clip", "dictation_clip_replayed" in open(SLOG, errors="replace").read())

    # E. A reload mid-take.
    js('await _idb.set("dict_pending", []); return "1";')
    js('_dictStartRec(); await new Promise(r => setTimeout(r, 3000)); setTimeout(() => location.reload(), 50); return "1";')
    time.sleep(12)
    q = wait(all_done, 120)
    check("E: a take cut off by a reload is recovered and sent", q and len(q) == 1 and q[0]["rec"], outbox())
    check("E: exactly once", len(history()) == base + 3, len(history()) - base)
finally:
    sh("xcrun", "simctl", "terminate", dev, BUNDLE)
    if server and server.poll() is None:
        down()
print("sim-dictation-offline:", "PASS" if not fails else "%d FAILED" % fails, "server log:", SLOG)
sys.exit(1 if fails else 0)
