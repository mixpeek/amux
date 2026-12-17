#!/usr/bin/env python3
"""The Mac app streams a Bluetooth device into the file workers read (owner,
2026-12-17: "Ideally the stream just goes into a file and amux reads it in real
time").

    desktop/test/bluetooth-e2e.py [path/to/Amux.app]
    desktop/test/bluetooth-e2e.py [path/to/Amux.app] --real "<device name>" [--held]

A quiet test copy opens this checkout's Bluetooth tab on a private server, and a
SEPARATE process, `tail -F`, follows bluetooth/live.jsonl from before the first
reading. By default the device is the bridge's simulated one
(AMUX_DESKTOP_BT_SIM=1); everything after the radio is the shipping path. The
server is killed (SIGKILL) and started again in the middle of the stream: the
reader must carry on, with every line whole and none twice.

--real uses this Mac's radio and the named device, and only ever reads: it
switches on what the device sends by itself, then reads each readable standard
value a few times. --held expects the device to be connected to this Mac already
(by the system or another app) and never scans: it must be on the list and stream
from there. The process that starts it must be allowed to use Bluetooth
(System Settings > Privacy & Security > Bluetooth).
"""
import json, os, signal, socket, ssl, statistics, subprocess, sys, tempfile, threading, time, urllib.request
from urllib.parse import quote

HERE = os.path.dirname(os.path.abspath(__file__))
args = sys.argv[1:]
REAL = None
if "--real" in args:
    i = args.index("--real"); REAL = args[i + 1]; del args[i:i + 2]
HELD = "--held" in args
args = [a for a in args if a != "--held"]
APP = args[0] if args else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-bt-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
SIM = "5A5A5A5A-0000-4000-8000-00000000BEEF"
fails = 0


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    fails += 0 if ok else 1


_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
FILE = os.path.join(SHOME, "bluetooth", "live.jsonl")
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def start_server():
    s = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(240):
        try:
            if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
                return s
        except OSError:
            pass
        time.sleep(0.25)
    raise SystemExit("the private server did not start: " + TMP)


def until(f, t):
    end = time.time() + t
    while time.time() < end:
        v = f()
        if v:
            return v
        time.sleep(0.3)
    return f()


subprocess.run(["xcrun", "swiftc", "-O", "-o", os.path.join(TMP, "wsctl"), os.path.join(HERE, "wsctl.swift")], check=True, capture_output=True)
server = start_server()
check("the file is there before any reading", os.path.exists(FILE) and os.path.getsize(FILE) == 0)

got = []   # (arrival, line) as a process that is not amux sees them
tail = subprocess.Popen(["tail", "-n", "+1", "-F", FILE], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
threading.Thread(target=lambda: [got.append((time.time(), l)) for l in tail.stdout], daemon=True).start()

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=bluetooth", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
env = dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST)
if not REAL:
    env["AMUX_DESKTOP_BT_SIM"] = "1"
app = subprocess.Popen([BIN], env=env, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def js(code):
    out = ST + ".js"
    if os.path.exists(out):
        os.remove(out)
    subprocess.run([os.path.join(TMP, "wsctl"), "send", str(app.pid), "amux://test/js-pane?code=" + quote(code, safe="")], capture_output=True)
    until(lambda: os.path.exists(out), 6)
    try:
        return json.loads(open(out).read())
    except (OSError, ValueError):
        return open(out).read() if os.path.exists(out) else None


def rows():
    out = []
    for at, l in list(got):
        try:
            out.append((at, json.loads(l)))
        except ValueError:
            if l.strip():
                out.append((at, None))
    return out


try:
    ready = until(lambda: js("return JSON.stringify(typeof _btTransport === 'function' && activeView === 'bluetooth' && _btTransport())") == "mac", 60)
    check("the Mac app's page drives the app's own radio", ready, open(LOG, errors="replace").read()[-500:])
    want = REAL or "Simulated sensor"
    if not HELD:
        js("_btAdd(); return '1'")
    where = "_bt.macConnected || []" if HELD else "Object.values(_bt.devices)"
    dev = until(lambda: js("const d = (" + where + ").find(d => d.name === " + json.dumps(want) + "); return JSON.stringify(d ? d.id : '')"), 25)
    check(f"{want!r} is " + ("listed as connected, with no scan" if HELD else "found by the scan"), bool(dev), js("return JSON.stringify({status: _bt.status, seen: Object.keys(_bt.devices).length})"))
    if not dev:
        raise SystemExit(1)
    js(f"_btStreamSystem({json.dumps(dev)}, {json.dumps(want)}); return '1'")
    st = until(lambda: js(f"return JSON.stringify(_bt.devices[{json.dumps(dev)}]?.state || '')") == "connected", 30)
    check("it connects", st, js("return JSON.stringify(_bt.status)"))
    time.sleep(3)
    chars = js(f"return JSON.stringify((_bt.devices[{json.dumps(dev)}].services || []).flatMap(s => s.chars.map(c => [c.nservice, c.nuuid, c.props.join('+'), c.streaming])))") or []
    print("   characteristics (service, characteristic, properties, streaming):")
    for c in chars:
        print("     ", *c)
    check("one press switched on what the device sends by itself", any(c[3] for c in chars), str(chars))
    if REAL:
        # Standard values only (a 4-digit id); never a write, never Apple's own services.
        readable = [c for c in chars if "read" in c[2] and len(c[1]) == 4 and c[1] not in ("2A25",)]
        for _ in range(10):
            for c in readable:
                js(f"_btNative({{op: 'read', id: {json.dumps(dev)}, service: {json.dumps(c[0])}, characteristic: {json.dumps(c[1])}}}); return '1'")
    n = 5
    check(f"a separate process read {n} or more readings from the file as they came", until(lambda: len(rows()) >= n, 25), str(len(rows())) + " " + str(js("return JSON.stringify(_bt.status)")))
    before = len(rows())

    os.kill(server.pid, signal.SIGKILL); server.wait()
    time.sleep(2)
    server = start_server()
    if REAL:
        for _ in range(3):
            for c in readable:
                js(f"_btNative({{op: 'read', id: {json.dumps(dev)}, service: {json.dumps(c[0])}, characteristic: {json.dumps(c[1])}}}); return '1'")
    check("the stream carries on after the server is killed and restarted", until(lambda: len(rows()) >= before + 3, 40), f"{before} then {len(rows())}")

    r = rows()
    check("every line the reader got is one whole reading", bool(r) and all(v for _, v in r), str([l for _, l in got][-3:]))
    r = [(at, v) for at, v in r if v]
    keys = [(v["device"], v["characteristic"], v["ts"]) for _, v in r]
    check("none came twice", bool(keys) and len(keys) == len(set(keys)), f"{len(keys)} lines, {len(set(keys))} distinct")
    check("the app names itself as the source", {v["source"] for _, v in r} == {"mac"}, str({v["source"] for _, v in r}))
    lat = sorted((at - v["ts"]) * 1000 for at, v in r)
    if lat:
        print(f"    latency, device reading to line read by the other process: median {statistics.median(lat):.1f} ms, "
              f"p95 {lat[int(len(lat) * .95) - 1]:.1f} ms, max {lat[-1]:.1f} ms over {len(lat)} readings")
        print("    last line:", got[-1][1].strip())
    js(f"_btDisconnect({json.dumps(dev)}); return '1'")
    if not REAL:
        time.sleep(2); quiet = len(got); time.sleep(3)
        check("Disconnect ends the stream", len(got) == quiet, f"{quiet} then {len(got)}")
finally:
    tail.kill()
    for q in (app, server):
        q.send_signal(signal.SIGTERM)
        try:
            q.wait(10)
        except subprocess.TimeoutExpired:
            q.kill()
print("PASS" if fails == 0 else f"FAIL ({fails}); logs in {TMP}")
sys.exit(1 if fails else 0)
