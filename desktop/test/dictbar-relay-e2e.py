"""Dictation into any app on a Mac with no on-device recognizer (below macOS 26).

    desktop/test/dictbar-relay-e2e.py [path/to/Amux.app]

The app takes that path on any Mac with AMUX_DESKTOP_TEST_DICT_RELAY=1: it
records the take and the server hears it. A stand-in server answers, so no
speech engine is needed. A quiet test copy: its own config, no paste, no keys.

Checks: the bar is there; a held take and a click take look different (the
click one has its own cancel and finish); the pill turns while the server
listens; the server's words arrive; a click on the X throws a take away; a
silent take is never sent; a take spoken with no server waits on disk and is
sent once when it is back. AMUX_DICTBAR_SHOTS=<folder> saves pictures.
"""
import http.server, json, os, socket, struct, subprocess, sys, tempfile, threading, time, urllib.parse, wave

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-dictrelay-")
CFG, LOG, ST, OUTBOX = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json", "outbox"))
SHOTS = os.environ.get("AMUX_DICTBAR_SHOTS")
SAID = "Ship the pricing page today."
fails, posts, up = 0, [], True


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    fails += 0 if ok else 1


def tone(path, amp):
    with wave.open(path, "w") as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000)
        w.writeframes(b"".join(struct.pack("<h", int(amp * (1 if (i // 40) % 2 else -1))) for i in range(32000)))
    return path


SPEECH, SILENCE = tone(os.path.join(TMP, "speech.wav"), 6000), tone(os.path.join(TMP, "silence.wav"), 2)


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def answer(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        self.answer(200, [] if "/dict" in self.path else {"status": "ok"})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        if not self.path.startswith("/api/dictate"):
            return self.answer(200, {})
        if not up:
            return self.answer(503, {"error": "down"})
        posts.append((urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query).get("clip", [""])[0], body))
        time.sleep(2)
        self.answer(200, {"id": len(posts), "text": SAID, "words": 5, "engine": "stand-in"})


srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
threading.Thread(target=srv.serve_forever, daemon=True).start()
url = f"http://localhost:{srv.server_address[1]}"
WSCTL = os.path.join(TMP, "wsctl")
subprocess.run(["xcrun", "swiftc", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")], check=True)
json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True}, open(CFG, "w"))
p = None


def launch(audio):
    global p
    if p:
        p.terminate(); p.wait(15)
    if os.path.exists(ST + ".dictbar"):
        os.remove(ST + ".dictbar")
    p = subprocess.Popen([BIN], stdout=open(LOG, "a"), stderr=subprocess.STDOUT, env=dict(
        os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST, AMUX_DESKTOP_DICTATION_FILE=audio,
        AMUX_DESKTOP_TEST_DICTBAR="1", AMUX_DICTATION_OUTBOX=OUTBOX, AMUX_DESKTOP_TEST_DICT_RELAY="1"))
    end = time.time() + 60
    while time.time() < end and not bar("state", 0.5):
        pass


def bar(op, wait=0.5, **kw):
    if os.path.exists(ST + ".dictbar"):
        os.remove(ST + ".dictbar")
    subprocess.run([WSCTL, "send", str(p.pid), "amux://test/dictbar?" + urllib.parse.urlencode(dict(op=op, **kw), quote_via=urllib.parse.quote)], capture_output=True)
    time.sleep(wait)
    for _ in range(20):
        try:
            return json.load(open(ST + ".dictbar"))
        except (OSError, ValueError):
            time.sleep(0.1)
    return {}


def until(ok, s=20):
    end = time.time() + s
    st = {}
    while time.time() < end:
        st = bar("state", 0.2)
        if st and ok(st):
            break
    return st


def shot(name):
    if SHOTS:
        os.makedirs(SHOTS, exist_ok=True)
        bar("picture", path=os.path.join(SHOTS, name + ".png"))


def width(st):
    return float(st["frame"].strip("{}").replace("}", "").replace("{", "").split(",")[2])


try:
    launch(SPEECH)
    st = bar("dock", place="bottom")
    check("the bar is there with no on-device recognizer", st.get("visible") is True, st)
    shot("idle")
    bar("hover", on=1); shot("hover"); bar("hover", on=0)

    # A press is a hold only once it is too long for the first half of a double tap.
    bar("down", 0.3)
    st = until(lambda s: s.get("shows") == "recording", 8)
    check("holding the key records", st.get("running") and st.get("shows") == "recording", st)
    held = width(st)
    shot("held")
    st = bar("up", 0.4)
    check("the pill turns while the server listens", st.get("shows") == "finishing", st)
    shot("finishing")
    st = until(lambda s: s.get("text") == SAID)
    check("the server's words arrive", st.get("text") == SAID, st)
    check("and the bar rests again", until(lambda s: s.get("shows") in ("idle", "hover"), 5).get("shows") in ("idle", "hover"), st)
    check("the server was sent sound and no words", len(posts) == 1 and posts[0][1].get("audio") and "text" not in posts[0][1], [list(b) for _, b in posts])

    st = bar("click", 1.0)
    check("a click take shows its own cancel and finish", st.get("shows") == "recording" and width(st) > held, (st, held))
    shot("handsfree")
    st = bar("esc", 0.8)
    check("cancelled: nothing is sent, Undo is offered", len(posts) == 1 and "undo" in st.get("label", "").lower(), (len(posts), st))
    shot("cancelled")

    launch(SILENCE)
    bar("click", 1.0); st = bar("click", 0.8)
    check("a silent take is never sent", len(posts) == 1 and "Heard nothing" in st.get("label", ""), (len(posts), st))

    launch(SPEECH)
    up = False
    bar("click", 1.0); bar("click", 0.5)
    st = until(lambda s: "Saved" in s.get("label", ""), 10)
    waiting = [f for f in os.listdir(OUTBOX) if f.endswith(".json")]
    check("with no server the take is kept on disk", "Saved" in st.get("label", "") and len(waiting) == 1, (st, waiting))
    up = True
    end = time.time() + 50
    while time.time() < end and any(f.endswith(".json") for f in os.listdir(OUTBOX)):
        time.sleep(1)
    check("and sent once when it is back", len(posts) == 2 and not any(f.endswith(".json") for f in os.listdir(OUTBOX)), len(posts))
finally:
    if p:
        p.terminate()
    srv.shutdown()
print("PASS" if not fails else f"{fails} failed; log {LOG}")
sys.exit(1 if fails else 0)
