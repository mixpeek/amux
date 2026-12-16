"""The Mac app runs a model for the amux API (owner, 2026-12-15: "test whatever
the smallest little classifier ... on my Mac client").

    desktop/test/models-runner-e2e.py [path/to/Amux.app]

A quiet test copy of the app opens this checkout's dashboard on a private
server. Its window registers as a model runner of kind "mac"; the test then
calls POST /api/inference/run {target: "mac"} and the classification runs
inside the app's WebKit page (transformers.js, real weights downloaded from
Hugging Face on first use). Pass when the answer comes back through the server
with the expected label from both the zero-shot and the sentiment model.
"""
import json, os, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-models-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
fails = 0


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def call(path, body=None, timeout=240):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url + path, data=data, headers={"Content-Type": "application/json"}, method="POST" if data else "GET")
    try:
        with urllib.request.urlopen(req, context=_ctx, timeout=timeout) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        return json.load(e)


for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=models", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST),
                     stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
try:
    mac = None
    end = time.time() + 90
    while time.time() < end and not mac:
        t = call("/api/inference/targets")
        mac = next((x for x in t.get("targets", []) if x.get("kind") == "mac" and x.get("available")), None)
        time.sleep(1)
    check("the Mac app's window registered as a model runner", bool(mac), json.dumps(t)[:400])
    if mac:
        r = call("/api/inference/run", {"target": "mac", "task": "classify",
                                        "input": "The van heater died at 2am and I froze all night.",
                                        "labels": ["positive", "negative"]})
        check("zero-shot classification ran in the Mac app", r.get("ok") and r.get("kind") == "mac", json.dumps(r)[:400])
        check("and labelled the text negative", (r.get("output") or {}).get("label") == "negative", json.dumps(r)[:400])
        print("   ", json.dumps({k: r.get(k) for k in ("target", "model", "latency_ms", "output")}))
        r2 = call("/api/inference/run", {"target": "mac", "task": "classify", "model": "Xenova/distilbert-base-uncased-finetuned-sst-2-english",
                                         "input": "What a great day on the mountain.", "labels": ["x", "y"]})
        check("sentiment model ran in the Mac app", (r2.get("output") or {}).get("label") == "POSITIVE", json.dumps(r2)[:400])
        print("   ", json.dumps({k: r2.get(k) for k in ("target", "model", "latency_ms", "output")}))
finally:
    p.send_signal(signal.SIGTERM)
    server.send_signal(signal.SIGTERM)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
print("PASS" if fails == 0 else f"FAIL ({fails})")
sys.exit(1 if fails else 0)
