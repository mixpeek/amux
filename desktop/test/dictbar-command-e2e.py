"""Command mode in the dictation bar (Wispr Flow's): hold ⌃ with the dictation
key over selected text, say an instruction, and the answer replaces the selection.

    AMUX_E2E_SERVER_BIN=<server with /api/dictation/command> desktop/test/dictbar-command-e2e.py [path/to/Amux.app]

A quiet copy of the app with the bar on, against a private server whose Gemini
calls go to a local stand-in (no billed API). The microphone is a spoken file;
`amux://test/dictbar?op=command&selection=...` stands in for ⌃ and the selected
text, since a test copy never reads the owner's apps.

Checks: the instruction and the selection reach the model, and the model's
answer is what the bar pastes (once); when the model fails nothing is pasted, so
the selection is never replaced by the instruction; with command mode off the
same take is ordinary dictation again. Needs macOS 26 (on-device speech).
"""
import http.server, json, os, socket, ssl, subprocess, sys, tempfile, threading, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-dictbar-command-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
SPEECH = os.path.join(TMP, "take.aiff")
SAID = "Make this shorter please."
SELECTION = "The quarterly report is long, and it repeats the same point about revenue three times over."
ANSWER = "The quarterly report repeats its revenue point."
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


def last(verdict):
    found = [l for l in log().splitlines() if "verdict=" + verdict in l]
    return found[-1] if found else ""


# The model stand-in: answers generateContent with ANSWER, or 500 while `fail` is set.
seen, mode = [], {"fail": False}


class Stub(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        seen.append({"path": self.path, "body": json.loads(body or b"{}")})
        if mode["fail"]:
            out, code = {"error": {"message": "stand-in down"}}, 500
        else:
            out, code = {"candidates": [{"content": {"parts": [{"text": json.dumps({"text": ANSWER})}]}}]}, 200
        data = json.dumps(out).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


stub = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Stub)
threading.Thread(target=stub.serve_forever, daemon=True).start()

if sh("arch", "-arm64", "say", "-o", SPEECH, SAID).returncode != 0:
    sh("say", "-o", SPEECH, SAID)
assert os.path.getsize(SPEECH) > 20000, "say wrote no speech"
WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_drop = ("TMUX", "TMUX_PANE", "AMUX_SESSION", "AMUX_WORKER", "ANTHROPIC_API_KEY", "AMUX_HELPER_MODEL")
_env = {k: v for k, v in os.environ.items() if k not in _drop}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"),
            GOOGLE_API_KEY="test-key", AMUX_GEMINI_BASE=f"http://127.0.0.1:{stub.server_address[1]}")
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def call(path, body=None):
    req = urllib.request.Request(url + path, data=None if body is None else json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json"}, method="POST" if body is not None else "GET")
    try:
        return json.load(urllib.request.urlopen(req, context=_ctx, timeout=15))
    except urllib.error.HTTPError as e:
        return json.load(e)


for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)
probe = call("/api/dictation/command", {"instruction": "x", "selection": ""})
if "selection required" not in str(probe.get("error", "")):
    print("dictbar-command-e2e: the server has no /api/dictation/command (set AMUX_E2E_SERVER_BIN):", probe)
    server.terminate()
    sys.exit(2)

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=board", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
APPENV = dict(_env, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_DICTATION_FILE=SPEECH,
              AMUX_DESKTOP_TEST_DICTBAR="1", AMUX_DICTATION_OUTBOX=os.path.join(TMP, "outbox"))
p = subprocess.Popen([BIN], env=APPENV, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def bar(op=None, wait=0.6, **kw):
    if op:
        if os.path.exists(ST + ".dictbar"):
            os.remove(ST + ".dictbar")
        sh(WSCTL, "send", str(p.pid), "amux://test/dictbar?" + urllib.parse.urlencode(dict(op=op, **kw), quote_via=urllib.parse.quote))
        time.sleep(wait)
    for _ in range(40):
        try:
            return json.load(open(ST + ".dictbar"))
        except (OSError, ValueError):
            time.sleep(0.1)
    return {}


def take(until, seconds=3.5, timeout=40):
    n = len([l for l in log().splitlines() if any("verdict=" + u in l for u in until)])
    bar("down", 0)
    time.sleep(seconds)
    bar("up", 0)
    end = time.time() + timeout
    while time.time() < end and len([l for l in log().splitlines() if any("verdict=" + u in l for u in until)]) == n:
        time.sleep(0.2)
    time.sleep(0.6)
    return bar("state", 0.1)


try:
    time.sleep(6)
    asks = bar("state").get("paste_asks", -9)
    bar("command", selection=SELECTION)
    st = take(["dictation_command_done", "dictation_command_failed"])
    check("a take over a selection with ⌃ starts command mode", f"selection_chars={len(SELECTION)}" in last("dictation_command_mode"), last("dictation_command_mode"))
    asked = [s for s in seen if ":generateContent" in s["path"]]
    prompt = asked[-1]["body"]["contents"][0]["parts"][0]["text"] if asked else ""
    check("the instruction and the selection reach the model", "Instruction:" in prompt and "shorter" in prompt.lower() and SELECTION in prompt, prompt[-400:])
    # A test copy never pastes, so what counts is that it asked to, once (as in dictbar-clean-e2e.py).
    check("the model's answer is pasted over the selection, once", st.get("text") == ANSWER and st.get("paste_asks") == asks + 1
          and "moved=0" in last("dictation_command_done"), (st.get("text"), asks, st.get("paste_asks"), last("dictation_command_done")))
    check("and it is not typed as dictation", "global_dictation_done" not in log(), last("global_dictation_done"))

    mode["fail"] = True
    asks = st.get("paste_asks", -9)
    bar("command", selection=SELECTION)
    st = take(["dictation_command_done", "dictation_command_failed"])
    check("when the model fails nothing is pasted, so the selection stays", st.get("paste_asks") == asks and last("dictation_command_failed") != ""
          and "unchanged" in st.get("label", ""), (asks, st.get("paste_asks"), last("dictation_command_failed"), st.get("label")))
    mode["fail"] = False

    bar("command", on="0")
    st = take(["global_dictation_done"])
    check("with command mode off the take is dictation again", last("global_dictation_done") != "" and "shorter" in st.get("text", "").lower(), (st.get("text"), last("global_dictation_done")))
    for line in log().splitlines():
        if "verdict=dictation_command" in line or "verdict=global_dictation_done" in line:
            print("   ", line.strip()[-200:])
finally:
    p.terminate()
    server.terminate()
    stub.shutdown()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
print("dictbar-command-e2e:", "PASS" if fails == 0 else f"{fails} FAILED", "log:", LOG)
sys.exit(1 if fails else 0)
