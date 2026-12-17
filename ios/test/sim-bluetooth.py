#!/usr/bin/env python3
"""A Bluetooth stream from the iPhone app, in the iOS simulator, into the file
workers read (owner, 2026-12-17: "Ideally the stream just goes into a file and
amux reads it in real time").

    ios/test/sim-bluetooth.py --app <AmuxApp.app> --device <udid> [--server <amux-server binary>]

THE SIMULATOR HAS NO BLUETOOTH RADIO. The device is the bridge's simulated one,
so this proves everything after Core Bluetooth (the page, the bridge, the posts,
the file) and nothing about a real sensor or a real phone. Build the Debug app
for the simulator first, as sim-dictation-offline.py does.
"""
import argparse, json, os, plistlib, shutil, socket, ssl, statistics, subprocess, sys, tempfile, threading, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
BUNDLE = "com.EthanSteininger.nextup"
ap = argparse.ArgumentParser()
ap.add_argument("--server", default=os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs"))
ap.add_argument("--device", required=True)
ap.add_argument("--app", required=True)
ap.add_argument("--shot", default="")
args = ap.parse_args()
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
fails = 0


def sim(*a):
    return subprocess.run(("xcrun", "simctl") + a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("ok   " if ok else "FAIL ") + label + ("" if ok else "  " + str(detail)[:400]), flush=True)
    fails += 0 if ok else 1


def until(f, t):
    end = time.time() + t
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(0.4)
    return f()


sim("boot", args.device); sim("bootstatus", args.device)
sim("terminate", args.device, BUNDLE)
assert sim("install", args.device, args.app).returncode == 0, "install failed"
data = sim("get_app_container", args.device, BUNDLE, "data").stdout.strip()
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
URL = "https://127.0.0.1:%d" % PORT
HOME = tempfile.mkdtemp(prefix="sim-bluetooth-", dir=os.path.expanduser("~/.amux/tmp"))
ENV = dict({k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")},
           AMUX_HOME=HOME, AMUX_RS_PORT=str(PORT), AMUX_HOME_DEFAULT="fleet", AMUX_NO_SELF_ADOPT="1", AMUX_ISOLATED="1",
           AMUX_VAULT_KEYSTORE="file", CLAUDE_CONFIG_DIR=os.path.join(HOME, "claude-config"),
           AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([args.server], env=ENV, stdout=open(os.path.join(HOME, "server.log"), "a"), stderr=subprocess.STDOUT)


def healthy():
    try:
        return urllib.request.urlopen(URL + "/health", context=ctx, timeout=2).status == 200
    except OSError:
        return False


T = os.path.join(data, "Documents", "simtest")


def js(body, wait=30):
    """Runs `body` in the app's page (SimTestHarness.swift); the JSON it returns."""
    os.makedirs(T, exist_ok=True)
    out = os.path.join(T, "out.json")
    if os.path.exists(out):
        os.remove(out)
    with open(os.path.join(T, "cmd.js.tmp"), "w") as f:
        f.write(body)
    os.replace(os.path.join(T, "cmd.js.tmp"), os.path.join(T, "cmd.js"))
    if not until(lambda: os.path.exists(out), wait):
        return {"error": "no answer from the app"}
    v = json.load(open(out)).get("value")
    try:
        return json.loads(v) if isinstance(v, str) else v
    except ValueError:
        return v


tail = None
try:
    assert until(healthy, 120), "the server did not start: " + HOME
    got = []
    tail = subprocess.Popen(["tail", "-n", "+1", "-F", os.path.join(HOME, "bluetooth", "live.jsonl")],
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    threading.Thread(target=lambda: [got.append((time.time(), l)) for l in tail.stdout], daemon=True).start()
    plist = os.path.join(data, "Library", "Preferences", "group.com.EthanSteininger.nextup.plist")
    os.makedirs(os.path.dirname(plist), exist_ok=True)
    p = plistlib.load(open(plist, "rb")) if os.path.exists(plist) else {}
    p.update(serverURL=URL + "/", savedServers=json.dumps([{"name": "sim test", "url": URL}]).encode(), didMigrateToAppGroup=True)
    plistlib.dump(p, open(plist, "wb"))
    sim("launch", args.device, BUNDLE)
    ready = until(lambda: js("if (typeof _btInit !== 'function') return 'null'; localStorage.setItem('amux_walkthrough_done','1'); "
                             "switchView('bluetooth'); return JSON.stringify(_btTransport())") == "ios", 60)
    check("the iPhone app's page drives the phone's own radio bridge", ready)
    js("_btAdd(); return '1'")
    dev = until(lambda: js("const d = Object.values(_bt.devices)[0]; return JSON.stringify(d ? d.id : '')"), 15)
    check("the simulated device is listed", bool(dev), js("return JSON.stringify(_bt.status)"))
    js("_btStreamSystem(%s, 'Simulated sensor'); return '1'" % json.dumps(dev))
    check("a separate process reads its values from the file as they come", until(lambda: len(got) >= 8, 30), "%d lines" % len(got))
    rows = [(at, json.loads(l)) for at, l in list(got)]
    check("each line names the phone as its source", bool(rows) and all(r["source"].startswith("iphone-") for _, r in rows), rows[:1])
    check("both of its characteristics stream", {r.get("characteristic_name") for _, r in rows} == {"Heart Rate Measurement", "Battery Level"})
    lat = [(at - r["ts"]) * 1000 for at, r in rows]
    if lat:
        print("     latency, reading to line read by the other process: median %.1f ms, max %.1f ms over %d"
              % (statistics.median(lat), max(lat), len(lat)))
    if args.shot:
        sim("io", args.device, "screenshot", args.shot)
    js("_btDisconnect(%s); return '1'" % json.dumps(dev))
finally:
    if tail:
        tail.kill()
    sim("terminate", args.device, BUNDLE)
    server.terminate()
    try:
        server.wait(15)
    except subprocess.TimeoutExpired:
        server.kill()
if fails == 0:
    shutil.rmtree(HOME, ignore_errors=True)
print("PASS" if fails == 0 else "FAIL (%d); server home %s" % (fails, HOME))
sys.exit(1 if fails else 0)
