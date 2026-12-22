#!/usr/bin/env python3
"""The screen recording's camera bubble, without a camera or a recording
(research/athena-vs-amux-2026-12-20.md item 12):

- it opens in the bottom-right corner of what is recorded (the region when
  there is one), round, and capturable, since it is meant to be in the video
- a one-window recording gets no bubble
- closing it stops the camera, and it says so in the log

A quiet test copy opens the bubble with a still stand-in for the camera
(amux://test/screenrec?op=bubble), so nothing films the room or the screen.

    desktop/test/camera-bubble-e2e.py [path/to/Amux.app]
"""
import json, os, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
APP = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "Amux.app")
BIN = os.path.join(APP, "Contents", "MacOS", "amux")
TMP = tempfile.mkdtemp(prefix="amux-camera-bubble-e2e-")
CFG, LOG, ST = (os.path.join(TMP, n) for n in ("config.json", "app.log", "state.json"))
WSCTL = os.path.join(TMP, "wsctl")
fails = 0


def check(label, ok, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {str(detail)[:500]}"))
    fails += 0 if ok else 1


def read(p):
    try:
        return open(p, errors="replace").read()
    except FileNotFoundError:
        return ""


def wait(pred, secs=15):
    end = time.time() + secs
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(0.2)
    return pred()


def hook(pid, query):
    out = ST + ".screenrec.json"
    before = os.path.getmtime(out) if os.path.exists(out) else 0
    subprocess.run([WSCTL, "send", str(pid), "amux://test/screenrec?" + query], capture_output=True)
    wait(lambda: os.path.exists(out) and os.path.getmtime(out) != before, 8)
    return json.load(open(out)) if os.path.exists(out) else {}


def rect(s):  # "{{x, y}, {w, h}}"
    return [float(x) for x in s.replace("{", "").replace("}", "").split(",")]


assert subprocess.run(["xcrun", "swiftc", "-O", "-o", WSCTL, os.path.join(HERE, "wsctl.swift")]).returncode == 0
s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
url = f"https://localhost:{port}"   # nothing listens: the bubble needs no server
json.dump({"connections": [{"name": "e2e", "url": url}], "lastUrl": url, "cleanExit": True, "launch": "last", "windows": []},
          open(CFG, "w"))
env = dict(os.environ, AMUX_DESKTOP_CONFIG=CFG, AMUX_DESKTOP_TEST="1", AMUX_DESKTOP_TEST_STATE=ST,
           AMUX_HOME=os.path.join(TMP, "home"), AMUX_SCREENREC_SPOOL=os.path.join(TMP, "spool"))
ap = subprocess.Popen([BIN], env=env, stdout=open(LOG, "a"), stderr=subprocess.STDOUT)
try:
    time.sleep(3)
    check("the test copy is up", ap.poll() is None, read(LOG)[-300:])
    st = hook(ap.pid, "op=bubble&mode=display")
    b = st.get("bubble", {})
    check("a display recording's bubble opens", b.get("open") is True and st.get("bubble_window", 0) > 0, st)
    check("  round, and capturable (it is meant to be in the video)", b.get("round") and b.get("capturable"), b)
    check("  with the stand-in, never the camera", b.get("stand_in") is True and b.get("camera_running") is False, b)
    st = hook(ap.pid, "op=bubble&mode=region&rect=100,100,600,400")
    f = rect(st.get("bubble", {}).get("frame", "{{0,0},{0,0}}"))
    check("a region's bubble sits inside the region, bottom right",
          f[2] > 0 and f[2] <= 400 / 3 + 1 and f[0] + f[2] <= 100 + 600 and f[0] >= 100, f)
    st = hook(ap.pid, "op=bubble&mode=window")
    check("a one-window recording gets no bubble", st.get("bubble", {}).get("open") is False and st.get("bubble_window") == 0, st)
    check("  and says why", "verdict=camera_bubble_skipped reason=window_mode" in read(LOG), read(LOG)[-400:])
    hook(ap.pid, "op=bubble&mode=display")
    st = hook(ap.pid, "op=bubble_close")
    check("closing it closes the window and the camera", st.get("bubble", {}).get("open") is False
          and st.get("bubble", {}).get("camera_running") is False, st)
    check("  and logs it", "verdict=camera_bubble_closed why=test" in read(LOG), read(LOG)[-400:])
finally:
    ap.terminate()
    try:
        ap.wait(5)
    except subprocess.TimeoutExpired:
        ap.kill()
print(("PASS" if not fails else f"FAIL ({fails})") + " camera-bubble-e2e")
sys.exit(1 if fails else 0)
