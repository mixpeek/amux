"""Dictation in any app, cleaned before it is pasted (Athena research items 1,
2 and 5, the Mac half; the server half is api/dictation_clean.rs).

    AMUX_E2E_SERVER_BIN=<server with /api/dictation/clean> desktop/test/dictbar-clean-e2e.py [path/to/Amux.app]

A quiet copy of the app with the bar on, against a private server. The
microphone is a spoken file and a file stands in for the app in front
(AMUX_DESKTOP_TEST_CONTEXT): a test copy never reads the owner's apps.

Checks: the words go to /api/dictation/clean before the paste, and a snippet
the server expands is in the pasted text, so cleanup ran first; history keeps
what was pasted and what was heard; only the context kinds Dictation settings
allow are sent (app and window title by default; the text around the cursor
once switched on), and the log carries sizes and a hash, never the text; the
language setting reaches the recognizer; with the final pass on, the take waits
for the server's second hearing; with the server gone, the words still land at
once; words are not typed into an app switched to during the wait; an app killed
during cleanup gets the take back at the next launch. Needs macOS 26 (on-device speech).
"""
import json, os, re, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-dictbar-clean-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
SPEECH, CTX = os.path.join(TMP, "take.aiff"), os.path.join(TMP, "context.json")
SAID = "Please send the draft to the design worker today."
SECRET = "the quarterly numbers are private"
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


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
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE", "AMUX_SESSION", "AMUX_WORKER")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
SLOG = os.path.join(TMP, "server.log")
server = subprocess.Popen([SERVER], env=_env, stdout=open(SLOG, "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def call(path, body=None, method=None):
    req = urllib.request.Request(url + path, data=None if body is None else json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json"}, method=method or ("POST" if body is not None else "GET"))
    return json.load(urllib.request.urlopen(req, context=_ctx, timeout=15))


for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)
try:
    probe = call("/api/dictation/clean", {"text": "hello there", "budget_ms": 0})
except Exception as e:  # an older server: this test has nothing to drive
    probe = {"error": str(e)}
if "text" not in probe:
    print("dictbar-clean-e2e: the server has no /api/dictation/clean (set AMUX_E2E_SERVER_BIN):", probe)
    server.terminate()
    sys.exit(2)

call("/api/dictation/settings", {"snippets": [{"trigger": "design worker", "text": "Design-Worker-X"}]}, "PUT")
json.dump({"app": "Notes", "bundle_id": "com.apple.Notes", "window_title": "Launch plan", "url": "https://example.com/doc?token=abc",
           "document": "plan.txt", "before": "Status: " + SECRET + ". ", "after": " Thanks", "selection": ""}, open(CTX, "w"))
json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=board", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
APPENV = dict(_env, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_DICTATION_FILE=SPEECH,
              AMUX_DESKTOP_TEST_DICTBAR="1", AMUX_DICTATION_OUTBOX=os.path.join(TMP, "outbox"), AMUX_DESKTOP_TEST_CONTEXT=CTX,
              AMUX_DICTATION_FINAL_PASS_WAIT_S="30")
p = subprocess.Popen([BIN], env=APPENV, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def hook(h, wait=0.6):
    sh(WSCTL, "send", str(p.pid), "amux://test/" + h)
    time.sleep(wait)


def bar(op=None, wait=0.6, **kw):
    if op:
        if os.path.exists(ST + ".dictbar"):
            os.remove(ST + ".dictbar")
        hook("dictbar?" + urllib.parse.urlencode(dict(op=op, **kw)), wait)
    for _ in range(40):
        try:
            return json.load(open(ST + ".dictbar"))
        except (OSError, ValueError):
            time.sleep(0.1)
    return {}


def take(seconds=3.5, timeout=40):
    done = log().count("verdict=global_dictation_done")
    bar("down", 0)
    time.sleep(seconds)
    bar("up", 0)
    end = time.time() + timeout
    while time.time() < end and log().count("verdict=global_dictation_done") == done:
        time.sleep(0.2)
    time.sleep(0.5)
    return bar("state", 0.1), [l for l in log().splitlines() if "verdict=global_dictation_done" in l][-1:] or [""]


def last(verdict):
    found = [l for l in log().splitlines() if "verdict=" + verdict in l]
    return found[-1] if found else ""


def stored():
    end = time.time() + 15
    while time.time() < end:
        items = call("/api/dictation/history?limit=1").get("items") or []
        if items:
            return items[0]
        time.sleep(0.5)
    return {}


try:
    time.sleep(6)
    bar("dict", 1.5)   # reads the server's settings now, as after a take
    st, done = take()
    check("the words are pasted cleaned: the server's snippet is in them", "Design-Worker-X" in st.get("text", ""), st.get("text"))
    check("cleanup ran before the paste and said how", re.search(r"cleaned=(rules|model)", done[0]) is not None, done)
    ms = st.get("stop_to_text_ms", 99999)
    # The model gets 800 ms (AMUX_DICTATION_CLEAN_BUDGET_MS); the bar waits 400 ms more at most.
    check(f"text in {ms} ms after letting go with cleanup (under 1.3 s)", 0 < ms < 1300, ms)
    row = stored()
    check("history keeps what was pasted and what was heard", row.get("text") == st.get("text") and "design worker" in (row.get("raw_text") or "").lower(), row)
    cap = last("dictation_context_captured")
    check("by default only the app and window title are sent", "kinds=app,bundle_id,window_title " in cap, cap)
    check("the log has sizes and a hash, never the text", "bytes=" in cap and "hash=" in cap and "Launch plan" not in log() and "quarterly" not in log(), cap)
    check("the server used them", "context_used=app,window_title" in last("global_dictation_cleaned"), last("global_dictation_cleaned"))

    call("/api/dictation/settings", {"context_kinds": {"surrounding": True}}, "PUT")
    bar("dict", 1.5)
    check("a settings change reaches the Mac", "verdict=dictation_server_settings" in log() and "surrounding" in last("dictation_server_settings"), last("dictation_server_settings"))
    take()
    cap = last("dictation_context_captured")
    check("with the text around the cursor allowed, it is sent", "kinds=after,app,before,bundle_id,window_title " in cap, cap)
    check("the URL and document stay home while their switches are off", "url" not in cap.split("kinds=")[1].split(" ")[0] and "document" not in cap, cap)
    check("and the private text is still never logged", SECRET not in log(), "")

    call("/api/dictation/settings", {"language": "en-US"}, "PUT")
    bar("dict", 1.5)
    take()
    check("the language setting reaches the recognizer", re.search(r"verdict=dictation_language locale=en_US setting=en-US why=setting", log()) is not None,
          [l for l in log().splitlines() if "dictation_language" in l][-3:])

    call("/api/dictation/settings", {"final_pass": "always"}, "PUT")
    bar("dict", 1.5)
    st, done = take(timeout=45)
    check("with the final pass on, the take waits for the server's second hearing", re.search(r"cleaned=final_pass(_failed)? ", done[0]) is not None, done)
    check("and the words still go in", "Design-Worker-X" in st.get("text", "") or "design" in st.get("text", "").lower(), st.get("text"))
    call("/api/dictation/settings", {"final_pass": "off"}, "PUT")
    bar("dict", 1.5)

    # A test copy never pastes, so what counts is whether it was asked to.
    asks = bar("state").get("paste_asks", -9)
    st, done = take()
    check("a take in the same app asks for one paste", st.get("paste_asks") == asks + 1, (asks, st.get("paste_asks")))
    bar("moved", on="1")
    st, done = take()
    check("switched to another app while the server worked, no paste is asked for", st.get("paste_asks") == asks + 1 and "moved=1" in done[0]
          and "moved to another app" in st.get("label", ""), (asks, st.get("paste_asks"), done, st.get("label")))
    check("and the words wait on paste-last", "Design-Worker-X" in st.get("text", ""), st.get("text"))
    bar("moved", on="0")

    # The app dies while the server is cleaning the take up: its audio is still on disk.
    takes = os.path.join(TMP, "outbox-takes")
    held = lambda: {f for f in os.listdir(takes) if f.endswith(".m4a")} if os.path.isdir(takes) else set()
    check("a take that landed leaves no audio behind", held() == set(), held())
    server.send_signal(signal.SIGSTOP)
    bar("down", 0)
    time.sleep(3.5)
    speaking = held()
    bar("up", 0)
    end = time.time() + 5
    while time.time() < end and not held() - speaking:
        time.sleep(0.02)
    kept = held() - speaking
    p.kill(); p.wait(5)
    server.send_signal(signal.SIGCONT)
    check("the take's audio is on disk while it is cleaned up", len(kept) == 1, kept)
    for f in held():
        os.utime(os.path.join(takes, f), (time.time() - 120,) * 2)   # recovery skips files under a minute old
    p = subprocess.Popen([BIN], env=APPENV, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
    end = time.time() + 20
    while time.time() < end and not last("dictation_interrupted_take_recovered"):
        time.sleep(0.2)
    check("an app killed during cleanup gets the take back at the next launch", last("dictation_interrupted_take_recovered") != "" and held() == set(), held())
    time.sleep(6)
    bar("dict", 1.5)

    server.terminate(); server.wait(10)
    st, done = take()
    check("with the server gone the words land at once, as heard", "cleaned=raw" in done[0] and "design" in st.get("text", "").lower(), done)
    ms = st.get("stop_to_text_ms", 99999)
    check(f"in {ms} ms", 0 < ms < 1000, ms)
    for line in log().splitlines():
        if re.search(r"verdict=(global_dictation_done|global_dictation_cleaned|dictation_context_captured|dictation_language|dictation_server_settings)", line):
            print("   ", line.strip()[-200:])
finally:
    p.terminate()
    server.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
print("dictbar-clean-e2e:", "PASS" if fails == 0 else f"{fails} FAILED", "log:", LOG)
sys.exit(1 if fails else 0)
