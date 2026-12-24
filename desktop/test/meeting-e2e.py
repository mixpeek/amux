#!/usr/bin/env python3
"""Calls: the pill asks, records, films, and stops with the call (MSG-160399),
on the real built app and a private server.

    desktop/test/meeting-e2e.py [path/to/Amux.app]

Real: the once-a-second check, the rules (desktop/amux-meeting-core.swift),
the pill's faces and buttons, the recorder, the settings, the filed file.

Stand-ins: which apps are on the microphone (`op=mic_apps`), the windows on
screen, the sound (tones) and the picture (a drawn clock). The pill is drawn
but never shown: a test copy keeps it transparent. So NOT covered: macOS's own
list of apps on the microphone, real windows and their thumbnails.
"""
import os, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = open(os.path.join(HERE, "recorder-e2e.py")).read()
# The private server, the app and its test hook are recorder-e2e.py's own.
ns = {"__file__": os.path.join(HERE, "recorder-e2e.py"), "__name__": "recorder_e2e"}
exec(compile(SRC.split("\nserver = start_server()\n")[0], "recorder-e2e.py", "exec"), ns)
App, check, log = ns["App"], ns["check"], ns["log"]


def wait(a, want, timeout=15):
    """The state once `want` holds, or the last one."""
    end = time.time() + timeout
    while True:
        st = a.rec("op=state")
        if want(st) or time.time() > end:
            return st
        time.sleep(0.3)


face = lambda st: (st.get("pill") or {}).get("face")
press = lambda a, b: a.rec("op=press&button=" + b.replace(" ", "%20"))
zoom = lambda a, on: a.rec("op=mic_apps&apps=" + ("us.zoom.xos" if on else ""))


def picture(name):
    out = os.environ.get("AMUX_PILL_PNG")
    if out:
        ns["subprocess"].run(["cp", ns["STATE"] + ".pill.png", os.path.join(out, name + ".png")])


server = ns["start_server"]()
a = None
try:
    a = App()
    a.rec("op=meeting&mode=off&system=1")
    zoom(a, True)
    time.sleep(5)
    st = a.rec("op=state")
    check("off: a call asks nothing", face(st) == "none", st.get("pill"))
    zoom(a, False)
    a.rec("op=meeting&mode=ask&system=1")
    time.sleep(1.5)
    t0 = time.time()
    zoom(a, True)
    st = wait(a, lambda s: face(s) == "ask")
    took = time.time() - t0
    check(f"a call is asked about after about 3 s ({took:.1f} s)", face(st) == "ask" and 2 <= took < 7 and "Record it?" in st["pill"]["text"], st.get("pill"))
    check("asking records nothing", st.get("state") == "idle", st)
    picture("ask")

    print("record with video")
    st = press(a, "With video")
    check("the sound starts at once, and Zoom's window needs no question", st.get("state") == "recording" and face(st) == "recording", st)
    rid = st.get("id", "")
    st = wait(a, lambda s: (s.get("video") or {}).get("state") == "live")
    check("the picture joins the same recording", st.get("video", {}).get("state") == "live" and st.get("id") == rid, st.get("video"))
    picture("recording")
    st = press(a, "Stop video")
    check("Stop video keeps the sound going", wait(a, lambda s: s["video"]["state"] == "off")["state"] == "recording", st)
    press(a, "Pause")
    st = a.rec("op=state")
    check("the pill pauses", st.get("state") == "paused" and "Resume" in st["pill"]["buttons"], st.get("pill"))
    press(a, "Resume")
    time.sleep(8)

    print("the call ends")
    t0 = time.time()
    zoom(a, False)
    st = wait(a, lambda s: face(s) == "ending", 25)
    took = time.time() - t0
    check(f"a countdown starts after about 15 s, still recording ({took:.1f} s)", face(st) == "ending" and 13 < took < 21 and st.get("state") == "recording", st.get("pill"))
    picture("ending")
    st = press(a, "Keep recording")
    time.sleep(12)
    st = a.rec("op=state")
    check("Keep recording keeps it, past the countdown", st.get("state") == "recording" and face(st) == "recording" and st.get("id") == rid, st)
    zoom(a, True)
    time.sleep(3)
    zoom(a, False)
    st = wait(a, lambda s: s.get("state") == "idle", 40)
    check("the next end of the call stops it, once", st.get("state") == "idle" and log().count("verdict=meeting_auto_stopped") == 1, st.get("pill"))
    check("and says so", face(st) == "note" and "saved" in st["pill"]["text"], st.get("pill"))
    sc = ns["wait_filed"](rid, 90)
    check("it is filed", sc is not None, log()[-1500:])

    print("started by hand, during a call")
    a.rec("op=meeting&mode=off&system=1")
    zoom(a, True)
    st = a.rec("op=start&sources=tone,tone2")
    check("the pill shows it", face(a.rec("op=state")) == "recording", st.get("pill"))
    time.sleep(3)
    zoom(a, False)
    st = wait(a, lambda s: s.get("state") == "idle", 40)
    check("it stops with the call too", st.get("state") == "idle" and log().count("verdict=meeting_auto_stopped") == 2, st)

    print("recorded by itself")
    for film in ("1", "0"):
        a.rec("op=meeting&mode=off")
        zoom(a, False)
        time.sleep(2)
        a.rec("op=meeting&mode=auto&system=1&film=" + film)
        time.sleep(2)      # off, nothing is watched: it must first see that the last call left
        zoom(a, True)
        st = wait(a, lambda s: s.get("state") == "recording", 15)
        check(f"film={film}: the call is recorded with no question", st.get("state") == "recording" and face(st) != "ask", st)
        if film == "1":
            st = wait(a, lambda s: (s.get("video") or {}).get("state") == "live")
            check("and Zoom's window is filmed", (st.get("video") or {}).get("state") == "live", st.get("video"))
        else:
            time.sleep(4)
            st = a.rec("op=state")
            check("and only its sound, once filming is turned off", (st.get("video") or {}).get("state", "off") == "off", st.get("video"))
        a.rec("op=stop")
        wait(a, lambda s: s.get("state") == "idle", 20)
    a.rec("op=meeting&mode=off&system=1&film=1")
    zoom(a, False)
    time.sleep(2)

    print("no call: never stopped")
    a.rec("op=start&sources=tone")
    zoom(a, True)      # nothing: a call inside the first seconds is this recording's call
    zoom(a, False)
    a.rec("op=stop")
    a.rec("op=start&sources=tone")
    time.sleep(28)
    st = a.rec("op=state")
    check("a recording with no call in it goes on", st.get("state") == "recording" and face(st) == "recording", st)
    a.rec("op=stop")

    print("which window, and never for this app")
    a.rec("op=meeting&mode=ask&system=0")
    a.rec("op=mic_apps&apps=com.google.Chrome.helper")
    st = wait(a, lambda s: face(s) == "ask", 20)
    st = press(a, "With video")
    check("two browser windows and no call in a title: it asks, and is already recording", st.get("state") == "recording" and face(st) == "choose"
          and "Only the sound" in st["pill"]["buttons"] and len(st["pill"]["buttons"]) == 4, st.get("pill"))
    picture("choose")
    st = press(a, "Only the sound")
    check("Only the sound films nothing, and says whose sound it is", (st.get("video") or {}).get("state", "off") == "off" and "Only your side" in st["pill"]["text"], st.get("pill"))
    a.rec("op=stop")
    a.rec("op=mic_apps&apps=")
    time.sleep(2)
    a.rec("op=mic_apps&apps=com.google.Chrome")
    st = wait(a, lambda s: face(s) == "ask", 20)
    st = press(a, "Never for this app")
    check("the app is on the never list", st.get("muted") == ["com.google.Chrome"], st.get("muted"))
    a.rec("op=mic_apps&apps=")
    time.sleep(2)
    a.rec("op=mic_apps&apps=com.google.Chrome")
    time.sleep(14)
    check("and is not asked about again", log().count("verdict=meeting_asked") == 3, log().count("verdict=meeting_asked"))
finally:
    if a:
        a.rec("op=meeting&mode=ask&system=0")
        a.stop()
    ns["stop_server"](server)
fails = ns["fails"]
print("PASS" if not fails else f"FAIL ({fails}) logs in {ns['TMP']}")
sys.exit(1 if fails else 0)
