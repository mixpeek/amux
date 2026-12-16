"""Dictation into any app from the floating bar (owner, 2026-12-12: "make it
as smooth as" Athena's, "across the entire Mac experience").

    desktop/test/dictbar-e2e.py [path/to/Amux.app]

A quiet copy of the app with the bar on (AMUX_DESKTOP_TEST_DICTBAR=1). The
microphone is a spoken file, and the copy records the text it would paste
instead of touching the owner's clipboard and keys. Drives amux://test/dictbar.

Checks: the bar sits docked at the bottom centre of the screen; hovering says
how to dictate; dragging it to the left, right and bottom snaps it to that
edge and remembers it; holding 🌐 dictates the words and letting go has the
text in well under Wispr Flow's 0.6 s median; a quick 🌐 tap dictates nothing;
a click starts a take and a second click ends it; the take is in Dictation
history on the server. With no network (the server stopped) and with the
connection lost mid-take, the words still land, the takes wait on disk, and
once the server is back each reaches history exactly once; a resend of a saved
take is answered with the saved row (owner, 2026-12-12: offline and spotty
networks lose nothing and duplicate nothing). Needs macOS 26 (on-device speech).
"""
import json, os, re, signal, socket, ssl, subprocess, sys, tempfile, time, urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, "..", "..", "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-dictbar-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
SPEECH = os.path.join(TMP, "take.aiff")
OUTBOX = os.path.join(TMP, "outbox")
SAID = "Ship the pricing page today and tell the research worker when it is live."
WISPR_MEDIAN_MS = 600
fails = 0


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True)


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


def log():
    return open(LOG, errors="replace").read() if os.path.exists(LOG) else ""


# `say` run from an Intel python under Rosetta writes an empty file; arm64 first.
if sh("arch", "-arm64", "say", "-o", SPEECH, SAID).returncode != 0:
    sh("say", "-o", SPEECH, SAID)
assert os.path.getsize(SPEECH) > 50000, "say wrote no speech"
WSCTL = os.path.join(TMP, "wsctl")
assert sh("xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")).returncode == 0
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_DASHBOARD_DIR=os.path.join(REPO, "crates", "amux-dashboard", "static"))
SLOG = os.path.join(TMP, "server.log")
server = subprocess.Popen([SERVER], env=_env, stdout=open(SLOG, "w"), stderr=subprocess.STDOUT)


def server_up():
    """The same server (port, home) started again: the connection coming back."""
    global server
    server = subprocess.Popen([SERVER], env=_env, stdout=open(SLOG, "a"), stderr=subprocess.STDOUT)
    for _ in range(120):
        try:
            if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
                return True
        except OSError:
            pass
        time.sleep(0.5)
    return False


def server_down():
    server.terminate()
    try:
        server.wait(10)
    except subprocess.TimeoutExpired:
        server.kill()


_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def api(path):
    return json.load(urllib.request.urlopen(url + path, context=_ctx, timeout=10))


for _ in range(120):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)

json.dump({"connections": [{"name": "localhost", "url": url}], "lastUrl": url, "cleanExit": True,
           "windows": [{"url": url + "/#view=board", "frame": "{{80, 80}, {1200, 800}}"}]}, open(CFG, "w"))
p = subprocess.Popen([BIN], env=dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST,
                                     AMUX_DESKTOP_DICTATION_FILE=SPEECH, AMUX_DESKTOP_TEST_DICTBAR="1",
                                     AMUX_DICTATION_OUTBOX=OUTBOX),
                     stdout=open(LOG, "a"), stderr=subprocess.STDOUT)


def hook(h, wait=0.6):
    sh(WSCTL, "send", str(p.pid), "amux://test/" + h)
    time.sleep(wait)


def js(code, timeout=15):
    out = ST + ".js"
    if os.path.exists(out):
        os.remove(out)
    hook("js-pane?i=0&code=" + urllib.parse.quote(code), 0)
    end = time.time() + timeout
    while time.time() < end and not os.path.exists(out):
        time.sleep(0.05)
    return open(out).read() if os.path.exists(out) else "no answer"



def bar(op=None, wait=0.6, **kw):
    if op:
        hook("dictbar?" + urllib.parse.urlencode(dict(op=op, **kw), quote_via=urllib.parse.quote), wait)
    for _ in range(40):
        if os.path.exists(ST + ".dictbar"):
            try:
                return json.load(open(ST + ".dictbar"))
            except ValueError:
                pass
        time.sleep(0.1)
    return {}


def rect(s):
    x, y, w, h = map(float, re.findall(r"-?[0-9.]+", s))
    return x, y, w, h


def words(s):
    return re.findall(r"[a-z]+", s.lower())


SHOTS = os.environ.get("AMUX_DICTBAR_SHOTS")   # a folder: screenshots of the bar itself


def shot(name, st):
    if not SHOTS:
        return
    x, y, w, h = rect(st.get("frame", "{{0,0},{0,0}}"))
    top = json.loads(sh("osascript", "-l", "JavaScript", "-e", "ObjC.import('AppKit'); $.NSScreen.screens.objectAtIndex(0).frame.size.height").stdout or "0")
    os.makedirs(SHOTS, exist_ok=True)
    sh("/usr/sbin/screencapture", "-x", "-R%d,%d,%d,%d" % (x - 24, top - (y + h) - 24, w + 48, h + 48), os.path.join(SHOTS, name + ".png"))


def wait_text(prev):
    end = time.time() + 15
    while time.time() < end:
        st = bar("state", 0.2)
        if st.get("text") and st.get("text") != prev and not st.get("running"):
            return st
    return bar("state", 0)


try:
    time.sleep(4)
    st = bar("state")
    check("the bar shows at launch", st.get("visible") is True, st)
    vf = json.loads(sh("osascript", "-l", "JavaScript", "-e",
                       "ObjC.import('AppKit'); var f = $.NSScreen.mainScreen.visibleFrame;"
                       " JSON.stringify([f.origin.x, f.origin.y, f.size.width, f.size.height])").stdout or "[0,0,0,0]")
    x, y, w, h = rect(st.get("frame", "{{0,0},{0,0}}"))
    check("docked at the bottom centre", st.get("place") == "bottom" and abs((x + w / 2) - (vf[0] + vf[2] / 2)) < 2 and y - vf[1] < 12,
          (st, vf))
    shot("1-idle", st)
    st = bar("hover", on="1")
    shot("2-hover", st)
    check("hovering says how to dictate", "dictate" in st.get("label", "").lower(), st)
    bar("hover", on="0")
    # Drag to each edge: it snaps there and the place is kept.
    for place, px, py in (("left", vf[0] + 30, vf[1] + vf[3] / 2 + 40), ("right", vf[0] + vf[2] - 30, vf[1] + vf[3] / 2 - 60),
                          ("bottom", vf[0] + vf[2] / 2 + 50, vf[1] + 40)):
        bar("drag", x=px, y=py)
        # The state written with the drag is taken as the 0.14 s snap starts;
        # read the frame again once it has settled.
        st = bar("state", 0.5)
        x, y, w, h = rect(st.get("frame", "{{0,0},{0,0}}"))
        at = {"left": abs(x - vf[0]) < 12 and abs(y + h / 2 - (vf[1] + vf[3] / 2)) < 2,
              "right": abs(x + w - (vf[0] + vf[2])) < 12 and abs(y + h / 2 - (vf[1] + vf[3] / 2)) < 2,
              "bottom": abs(y - vf[1]) < 12 and abs(x + w / 2 - (vf[0] + vf[2] / 2)) < 2}[place]
        if place == "left":
            shot("4-left", st)
            shot("5-left-hover", bar("hover", on="1"))
            bar("hover", on="0")
        check(f"dragged to the {place}, it snaps to that edge", st.get("place") == place and at, st)
    # Hold 🌐 for as long as the sentence takes to say, then let go.
    bar("down", 0)
    time.sleep(0.5)
    st = bar("state", 0)
    shot("3-recording", st)
    check("holding 🌐 shows the recording pill", st.get("shows") == "recording" and st.get("running"), st)
    time.sleep(4.0)
    bar("up", 0)
    st = wait_text("")
    got = words(st.get("text", ""))
    want = words(SAID)
    hit = sum(1 for wd in want if wd in got)
    check("letting go gives the words said", hit >= len(words(SAID)) - 2, st.get("text"))
    ms = st.get("stop_to_text_ms", 99999)
    check(f"text in {ms} ms after letting go (Wispr Flow's median is {WISPR_MEDIAN_MS})", 0 < ms < WISPR_MEDIAN_MS, ms)
    check("the bar is back to idle", st.get("shows") in ("idle", "hover"), st)
    first = st.get("text")
    # A quick tap is not dictation.
    before = log().count("verdict=global_dictation_started")
    st = bar("tap", 0.8)
    check("a quick 🌐 tap dictates nothing", not st.get("running") and log().count("verdict=global_dictation_started") == before, st)
    # Click to start, click to stop.
    st = bar("click", 1.0)
    check("a click starts a take", st.get("running") and st.get("shows") == "recording", st)
    time.sleep(3.5)
    bar("click", 0)
    st = wait_text(None)
    check("a second click ends it with the words", hit >= 1 and len(words(st.get("text", ""))) >= len(want) - 2 and not st.get("running"), st)
    # What a correction in another app teaches (the rules app.js uses too).
    for d, b, a, want in (("ping mix peak about pricing", "ping mix peak about pricing", "ping Mixpeek about pricing", "mix peak->Mixpeek"),
                          ("call ethan", "Hi, call ethan.", "Hi, call the owner.", "ethan->the owner"),
                          ("meet with hours team", "meet with hours team", "meet with ours team", "untaught:hours->ours"),
                          ("send it now", "send it now", "send now", "none"),
                          ("ping mixpeek", "ping mixpeek", "ping Mixpeek's", "untaught:mixpeek->Mixpeek's"),
                          ("ping Mixpeek's deck", "ping Mixpeek's deck", "ping Mixpeek deck", "untaught:Mixpeek's->Mixpeek"),
                          ("we hit 90% today", "we hit 90% today", "we hit 95% today", "untaught:90%->95%"),
                          ("ask gpt four", "ask gpt four", "ask GPT-4", "gpt four->GPT-4")):
        st = bar("fix", 0.4, d=d, b=b, a=a)
        check(f"correcting {b!r} to {a!r} teaches {want}", st.get("text") == want, st.get("text"))
    st = bar("fix", 0.4, b="ship the pricing page today", now="ship the pricing page tomorrow")
    check("a one-word fix is an edit", st.get("text") == "edit", st.get("text"))
    st = bar("fix", 0.4, b="ship the pricing page today", now="I think we should wait on that")
    check("a rewritten sentence ends the watch (Wispr Flow's rewrite guard)", st.get("text") == "rewrite", st.get("text"))
    # The server kept the take.
    hist = []
    for _ in range(20):
        try:
            hist = api("/api/dictation/history?limit=3")
        except OSError:
            hist = []
        hist = hist.get("items", hist) if isinstance(hist, dict) else hist
        if hist:
            break
        time.sleep(0.5)
    check("the take is in Dictation history", bool(hist) and any("pricing" in json.dumps(e).lower() for e in hist), str(hist)[:300])
    # ── No network, and a connection lost mid-take ──
    def history():
        h = api("/api/dictation/history?limit=50")
        return h.get("items", h) if isinstance(h, dict) else h

    def queued():
        return sorted(f for f in os.listdir(OUTBOX) if f.endswith(".json")) if os.path.isdir(OUTBOX) else []

    def take(mid_drop=False):
        done = log().count("verdict=global_dictation_done")
        bar("down", 0)
        time.sleep(1.5)
        if mid_drop:
            server_down()
        time.sleep(2.5)
        bar("up", 0)
        end = time.time() + 15
        while time.time() < end and log().count("verdict=global_dictation_done") == done:
            time.sleep(0.2)
        return bar("state", 0)

    before = len(history())
    server_down()
    st = take()
    check("with no network the words still land at the cursor", len(words(st.get("text", ""))) >= len(words(SAID)) - 2, st.get("text"))
    time.sleep(2)
    check("and the take waits on disk", len(queued()) == 1 and "verdict=global_dictation_save_queued" in log(), queued())
    check("the connection is back", server_up())
    st = take(mid_drop=True)
    check("a connection lost mid-take still gives the words", len(words(st.get("text", ""))) >= len(words(SAID)) - 2, st.get("text"))
    time.sleep(2)
    check("and that take waits on disk too", len(queued()) == 2, queued())
    check("the connection is back again", server_up())
    end = time.time() + 45   # the outbox retries every 30 s
    while time.time() < end and queued():
        time.sleep(1)
    check("once it is back the queue empties", not queued(), queued())
    after = history()
    check("each queued take reached history exactly once", len(after) == before + 2, "%d -> %d" % (before, len(after)))
    saved = re.findall(r"verdict=global_dictation_saved clip=(\w+)", log())
    if saved:
        body = {"text": "resent", "engine": "apple", "dur_ms": 1000, "session": "", "source": "mac_global"}
        req = urllib.request.Request(url + "/api/dictate?clip=" + saved[-1], data=json.dumps(body).encode(),
                                     headers={"Content-Type": "application/json"}, method="POST")
        again = json.load(urllib.request.urlopen(req, context=_ctx, timeout=10))
        check("a resend of a saved take gets the saved row back", again.get("replayed") is True and again.get("text") != "resent", again)
        check("and adds no row", len(history()) == before + 2, len(history()))
    else:
        check("the app logged the saved clip ids", False, log()[-400:])
    for line in log().splitlines():
        if "verdict=global_dictation_started" in line or "verdict=global_dictation_done" in line:
            print("   ", line.strip()[-200:])
finally:
    p.terminate()
    server.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
print("dictbar-e2e:", "PASS" if fails == 0 else f"{fails} FAILED", "log:", LOG)
sys.exit(1 if fails else 0)
