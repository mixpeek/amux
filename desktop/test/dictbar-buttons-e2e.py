#!/usr/bin/env python3
"""The bar's three buttons (owner, 2026-12-24: add what Athena's dictation widget
has "but add another. Do start notetaker, dictation and record screen").

    desktop/test/dictbar-buttons-e2e.py [path/to/Amux.app] [--pictures DIR]

dictation-e2e.py's quiet copy and private server. The recordings hear tones and
film a drawn clock (desktopTestMode), so nothing records the room or the screen;
ScreenCaptureKit itself is therefore not covered here.

Checks: under the pointer the bar shows three buttons, each named; a click made
before they are seen dictates; Notetaker starts and stops the recorder; Record
Screen starts one with a picture and stops all of it; pressed during a
notetaker it adds the picture to the same recording and stopping it leaves the
sound; a double click does not stop what it started; the buttons hold docked
at a side; a drag from a button moves the bar and records nothing.
"""
import os, sys, tempfile

PICS = ""
if "--pictures" in sys.argv:
    i = sys.argv.index("--pictures")
    PICS = sys.argv[i + 1]
    del sys.argv[i:i + 2]
    os.makedirs(PICS, exist_ok=True)
os.environ["AMUX_DESKTOP_TEST_DICTBAR"] = "1"
os.environ["AMUX_DICTATION_OUTBOX"] = tempfile.mkdtemp(prefix="amux-dictbar-outbox-")
os.environ["AMUX_RECORDER_SPOOL"] = tempfile.mkdtemp(prefix="amux-dictbar-spool-")
_base = os.path.join(os.path.dirname(os.path.abspath(__file__)), "dictation-e2e.py")
_setup, _cut, _ = open(_base).read().partition("\ntry:\n    end = time.time() + 60")
assert _cut, "dictation-e2e.py's setup moved"
exec(compile(_setup, _base, "exec"))


def bar(op):
    f = ST + ".dictbar"
    if os.path.exists(f):
        os.remove(f)
    hook("dictbar?op=" + op, 0)
    end = time.time() + 45
    while time.time() < end:
        try:
            return json.load(open(f))
        except (OSError, ValueError):   # not there yet, or half written
            time.sleep(0.05)
    raise SystemExit(f"FAIL: the bar gave no state for {op} in 45 s (log {LOG})")


def until(want, s=15):
    """The bar's state once `want` holds, or as it is after `s` seconds."""
    end = time.time() + s
    while True:
        st = bar("state")
        if want(st) or time.time() > end:
            return st
        time.sleep(0.2)


def settled():
    """"Cancelled, click to undo" covers the buttons while it shows."""
    return until(lambda s: not s["running"] and s["shows"] in ("idle", "hover"))


def press(b, times=1):
    settled()
    time.sleep(0.8)     # a person's next press, not a double click
    return bar(f"button&b={b}&times={times}")


def picture(name):
    if PICS:
        bar("picture&path=" + urllib.parse.quote(os.path.join(PICS, name + ".png")))


try:
    end = time.time() + 60
    while time.time() < end and "verdict=global_dictation_ready" not in log():
        time.sleep(0.5)
    bar("dock&place=bottom")

    st = bar("over&b=dictate")
    check("three buttons: Notetaker, Dictate, Record Screen", [b[0] for b in st["buttons"]] == ["notes", "dictate", "screen"], st)
    check("Dictate is named first", st["label"].startswith("Dictate"), st["label"])
    wide = st["frame"]
    picture("1-dictate")
    st = bar("over&b=notes")
    check("the notetaker is named", st["label"] == "Start Notetaker", st)
    picture("2-notetaker")
    st = bar("over&b=screen")
    check("the screen is named", st["label"] == "Record Screen", st)
    check("the bar keeps still from button to button", st["frame"] == wide, (wide, st["frame"]))
    picture("3-screen")

    st = bar("quick")
    check("a click before the buttons are seen dictates", st["running"] and not st["recording"], st)
    bar("esc")

    # The notetaker, with the screen added and taken away.
    press("notes")
    st = until(lambda s: s["recording"])
    check("Start Notetaker records, with no picture", st["recording"] and not st["filming"], st)
    check("its button now stops it", st["notes"] == {"label": "Stop Notetaker", "on": True} and st["screen"] == {"label": "Add Screen", "on": False}, st)
    first = st["recording_id"]
    bar("over&b=notes")
    picture("4-notetaker-on")
    bar("hover&on=0")
    time.sleep(0.4)
    picture("5-resting-while-recording")
    press("screen")
    st = until(lambda s: s["filming"])
    check("Add Screen films into the same recording", st["filming"] and st["recording_id"] == first, st)
    check("and can be stopped alone", st["screen"] == {"label": "Stop Filming", "on": True}, st)
    press("screen")
    st = until(lambda s: not s["filming"])
    check("Stop Filming leaves the sound", st["recording"] and not st["filming"] and st["recording_id"] == first, st)
    press("notes")
    st = until(lambda s: not s["recording"])
    check("Stop Notetaker ends it", not st["recording"] and st["notes"]["label"] == "Start Notetaker", st)

    # The screen on its own.
    press("screen", times=2)
    st = until(lambda s: s["filming"])
    check("Record Screen records with a picture, and a double click does not stop it", st["recording"] and st["filming"] and st["recording_id"] != first, st)
    check("either recording button stops it", st["notes"]["label"] == st["screen"]["label"] == "Stop Recording", st)
    bar("over&b=screen")
    picture("6-screen-on")
    press("screen")
    st = until(lambda s: not s["recording"])
    check("Stop Recording ends all of it", not st["recording"] and not st["filming"] and st["screen"]["label"] == "Record Screen", st)

    # Dictate still dictates, from its own button.
    st = press("dictate")
    check("Dictate dictates", st["running"] and st["shows"] == "recording" and not st["recording"], st)
    bar("esc")
    settled()

    # Docked at each side, upright.
    for side in ("left", "right"):
        bar("dock&place=" + side)
        st = bar("over&b=notes")
        check(f"docked {side}: three buttons, the notetaker named", len(st["buttons"]) == 3 and st["label"] == "Start Notetaker", st)
        picture("7-" + side)
    bar("dock&place=bottom")

    bar("over&b=notes")
    st = bar("drag&x=700&y=500")
    check("a drag moves the bar and records nothing", st["place"] == "free" and not st["recording"] and not st["running"], st)
    bar("over&b=screen")
    picture("8-free")
    bar("dock&place=bottom")
    acts = re.findall(r"verdict=dictation_bar_record act=(\w+) ok=(\d)", log())
    check("every press is in the log", acts == [(a, "1") for a in ("startNotes", "addScreen", "dropScreen", "stop", "startScreen", "stop")], acts)
finally:
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill()
    server.terminate()
print("PASS: the bar's buttons, all checks passed" if fails == 0 else f"the bar's buttons: {fails} check(s) FAILED (log {LOG}, server {SLOG})")
sys.exit(1 if fails else 0)
