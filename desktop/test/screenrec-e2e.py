#!/usr/bin/env python3
"""Screen recording on the Mac, end to end (owner, 2026-12-10).

Records with the Mac app's engine (desktop/amux-screenrec-core.swift, driven
by screenrec-harness.swift) and checks what lands in the configured folder of
a private server built from this checkout:

  window   a window the harness opens off screen and animates, with a quiet
           440 Hz tone played through the Mac's output (afplay), which is how
           the other side of a call reaches the recorder
  region   a 640x360 region at the top left of the main display
  display  the whole main display

Each file is checked with ffprobe (duration, the video stream's size, an audio
stream) and the window take's audio must be audible (volumedetect). Each must
be listed by GET /api/recordings with media=video and its source.

THE REGION AND DISPLAY TAKES RECORD THIS MAC'S REAL SCREEN. They exist only in
a temp folder and are deleted at the end; no frame of them is saved. Needs the
Screen Recording permission for the process running this (the terminal or amux),
and AMUX_E2E_SERVER_BIN pointing at a server built from this checkout (one from
before screen recording refuses video uploads). The microphone is not recorded
(--mic is off) so the test never records the room.

  python3 desktop/test/screenrec-e2e.py [--keep] [--only window,region,display]
"""
import json, os, shutil, socket, ssl, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
KEEP = "--keep" in sys.argv
ONLY = (sys.argv[sys.argv.index("--only") + 1].split(",") if "--only" in sys.argv else ["window", "region", "display"])
TMP = tempfile.mkdtemp(prefix="amux-screenrec-e2e-")
fails = 0


def check(ok, label, detail=""):
    global fails
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


HARNESS = os.path.join(TMP, "screenrec-harness")
r = subprocess.run(["xcrun", "swiftc", "-O", "-parse-as-library", "-target", "arm64-apple-macos13.0" if os.uname().machine == "arm64" else "x86_64-apple-macos13.0",
                    os.path.join(REPO, "desktop", "amux-recorder-core.swift"), os.path.join(REPO, "desktop", "amux-livescribe-core.swift"), os.path.join(REPO, "desktop", "amux-livesound-core.swift"), os.path.join(REPO, "desktop", "amux-screenrec-core.swift"),
                    os.path.join(REPO, "desktop", "amux-webcookies.swift"),
                    os.path.join(HERE, "screenrec-harness.swift"), "-o", HARNESS], capture_output=True, text=True)
if r.returncode != 0:
    print(r.stderr[-3000:])
    sys.exit("harness did not compile")

SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
_s = socket.socket(); _s.bind(("127.0.0.1", 0)); PORT = _s.getsockname()[1]; _s.close()
url = f"https://localhost:{PORT}"
SHOME = os.path.join(TMP, "home"); os.makedirs(os.path.join(SHOME, "tmux"))
FOLDER = os.path.join(TMP, "Recordings")
_env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE") and not k.startswith("AMUX_")}
_env.update(AMUX_HOME=SHOME, AMUX_RS_PORT=str(PORT), AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", TMUX_TMPDIR=os.path.join(SHOME, "tmux"),
            AMUX_RECORDINGS_DIR=FOLDER)
server = subprocess.Popen([SERVER], env=_env, stdout=open(os.path.join(TMP, "server.log"), "w"), stderr=subprocess.STDOUT)
_ctx = ssl.create_default_context(); _ctx.check_hostname, _ctx.verify_mode = False, ssl.CERT_NONE


def get(path):
    return json.loads(urllib.request.urlopen(url + path, context=_ctx, timeout=10).read())


for _ in range(240):
    try:
        if urllib.request.urlopen(url + "/health", context=_ctx, timeout=2).status == 200:
            break
    except OSError:
        pass
    time.sleep(0.5)
else:
    server.kill()
    sys.exit("private server did not start: " + open(os.path.join(TMP, "server.log")).read()[-2000:])

cfg = get("/api/recordings/config")
check(cfg.get("dir") == FOLDER and cfg.get("dir_source") == "env", "the configured folder is AMUX_RECORDINGS_DIR", cfg)


def probe(path):
    out = subprocess.run(["ffprobe", "-v", "error", "-show_streams", "-show_format", "-of", "json", path], capture_output=True, text=True)
    return json.loads(out.stdout) if out.returncode == 0 else None


def mean_db(path, stream):
    out = subprocess.run(["ffmpeg", "-hide_banner", "-nostats", "-i", path, "-map", f"0:{stream}", "-af", "volumedetect", "-f", "null", "-"],
                         capture_output=True, text=True)
    for line in out.stderr.splitlines():
        if "mean_volume:" in line:
            return float(line.split("mean_volume:")[1].split("dB")[0])
    return None


takes = {
    "window": ["--mode", "window", "--tone"],
    "region": ["--mode", "region", "--rect", "0,0,640,360"],
    "display": ["--mode", "display"],
}
results = {}
for name in ONLY:
    print(f"-- {name}")
    spool = os.path.join(TMP, "spool-" + name)
    out = subprocess.run([HARNESS, *takes[name], "--seconds", "10", "--server", url],
                         env=dict(os.environ, AMUX_SCREENREC_SPOOL=spool), capture_output=True, text=True, timeout=180)
    lines = [l for l in out.stdout.splitlines() if l.startswith("{")]
    st = json.loads(lines[-1]) if lines else {}
    verdicts = [l.split("verdict=")[1].split()[0] for l in out.stderr.splitlines() if "verdict=" in l]
    check(out.returncode == 0 and st.get("last_saved"), f"{name}: recorded and uploaded", (out.returncode, st, out.stderr[-1500:]))
    check(verdicts[:3] == ["screen_recording_started", "screen_recording_stopped", "screen_recording_shipped"], f"{name}: verdicts", verdicts)
    saved = st.get("last_saved") or {}
    path = saved.get("path", "")
    check(os.path.dirname(path) == FOLDER and os.path.isfile(path), f"{name}: the file is in the configured folder", path)
    check(not os.listdir(spool) if os.path.isdir(spool) else True, f"{name}: the spool copy is gone after the upload", os.listdir(spool) if os.path.isdir(spool) else "")
    p = probe(path) if os.path.isfile(path) else None
    if not p:
        check(False, f"{name}: ffprobe reads it", path)
        continue
    vs = [s for s in p["streams"] if s["codec_type"] == "video"]
    aus = [s for s in p["streams"] if s["codec_type"] == "audio"]
    dur = float(p["format"].get("duration", 0))
    check(9 <= dur <= 13, f"{name}: about 10 s long", dur)
    check(len(vs) == 1 and vs[0]["codec_name"] == "h264", f"{name}: one H.264 video stream", vs)
    check(len(aus) >= 1 and aus[0]["codec_name"] == "aac", f"{name}: an AAC audio stream (the Mac's sound)", aus)
    if name == "region":
        check(vs and vs[0]["width"] in (640, 1280) and vs[0]["height"] in (360, 720), "region: the video is the region's size", vs and (vs[0]["width"], vs[0]["height"]))
    db = mean_db(path, aus[0]["index"]) if aus else None
    if name == "window":
        check(db is not None and db > -50, "window: the tone through system audio is audible", db)
    listed = [x for x in get("/api/recordings")["recordings"] if x.get("id") == st.get("id")]
    check(len(listed) == 1 and listed[0].get("media") == "video" and listed[0].get("source") == "mac-" + name,
          f"{name}: listed in the Record tab's list with media=video source=mac-{name}", listed)
    results[name] = {"file": os.path.basename(path), "duration_s": dur, "bytes": os.path.getsize(path),
                     "video": vs and f"{vs[0]['codec_name']} {vs[0]['width']}x{vs[0]['height']} {vs[0].get('nb_frames', '?')} frames",
                     "audio": aus and f"{aus[0]['codec_name']} {aus[0].get('sample_rate')} Hz {aus[0].get('channels')} ch",
                     "mean_volume_db": db}

log = open(os.path.join(TMP, "server.log"), errors="replace").read()
for name in results:
    saved_lines = [l for l in log.splitlines() if "screen_recording_saved" in l and f"mac-{name}" in l]
    check(len(saved_lines) >= 1, f"{name}: the server logged screen_recording_saved for mac-{name}", "")
check("screen_recording_started" in log, "the server logged the app's started event", "")
print(json.dumps(results, indent=2))
server.terminate()
if KEEP:
    print("kept", TMP)
else:
    shutil.rmtree(TMP, ignore_errors=True)
print("PASS" if fails == 0 else f"FAIL ({fails})")
sys.exit(1 if fails else 0)
