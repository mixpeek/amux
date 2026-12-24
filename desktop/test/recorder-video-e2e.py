#!/usr/bin/env python3
"""A meeting recording with its picture, end to end (MSG-160399).

    desktop/test/recorder-video-e2e.py [--only sync,midway,...] [--keep]

Real: the app's recorder core (desktop/amux-recorder-core.swift and
amux-recorder-video.swift, compiled into recorder-video-harness.swift), the
encoder, the pieces, the manifest, crash recovery, both upload lanes, a
private server's session API and its joining with ffmpeg, the filed file.

Stand-ins, always: the picture is a drawn clock (each frame spells the
wall-clock ms it was made at) and the sound is a beep on every wall-clock
second. No microphone, no screen and no window is read, and nothing is played.
ScreenCaptureKit itself (ScreenVideoSource) is therefore NOT covered here.

Both clocks are the same clock, so the filed file says how far its sound and
picture are apart: that is measured at the start, middle and end.

AMUX_E2E_SERVER_BIN: a server with video sessions. AMUX_E2E_OLD_SERVER_BIN: one
from before them, for the `old` case (skipped without it).
"""
import array, glob, http.server, json, os, secrets, shutil, signal, socket, ssl, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
DESK = os.path.dirname(HERE)
SERVER = os.environ.get("AMUX_E2E_SERVER_BIN") or os.path.expanduser("~/.local/bin/amux-server-rs")
OLD = os.environ.get("AMUX_E2E_OLD_SERVER_BIN", "")
ONLY = sys.argv[sys.argv.index("--only") + 1].split(",") if "--only" in sys.argv else []
TMP = tempfile.mkdtemp(prefix="amux-recvid-", dir=os.environ.get("AMUX_TEST_TMP"))
fails = 0
out_lock = threading.Lock()
CTX = ssl.create_default_context()
CTX.check_hostname, CTX.verify_mode = False, ssl.CERT_NONE


def check(case, label, ok, detail=""):
    global fails
    with out_lock:
        print(("  ok   " if ok else "  FAIL ") + f"[{case}] {label}" + ("" if ok else f": {str(detail)[:900]}"), flush=True)
        fails += 0 if ok else 1
    return ok


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class Server:
    def __init__(self, name, binary):
        self.home, self.recs = os.path.join(TMP, name), os.path.join(TMP, name + "-recordings")
        self.tmux = tempfile.mkdtemp(prefix="arv-", dir="/tmp")
        os.makedirs(self.home)
        self.port, self.token = free_port(), secrets.token_hex(16)
        self.url = f"https://localhost:{self.port}"
        env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE") and not k.startswith("AMUX_")}
        env.update(AMUX_HOME=self.home, AMUX_RS_PORT=str(self.port), AMUX_AUTH_TOKEN=self.token, AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1",
                   TMUX_TMPDIR=self.tmux, AMUX_RECORDINGS_DIR=self.recs)
        self.log = os.path.join(TMP, name + ".log")
        self.p = subprocess.Popen([binary], env=env, stdout=open(self.log, "w"), stderr=subprocess.STDOUT)
        end = time.time() + 120
        while time.time() < end and self.api("/health")[0] != 200:
            time.sleep(0.5)

    def api(self, path):
        req = urllib.request.Request(self.url + path, headers={"Authorization": "Bearer " + self.token})
        try:
            with urllib.request.urlopen(req, context=CTX, timeout=10) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, {}
        except (OSError, ValueError):
            return 0, {}

    def sidecar(self, rid):
        f = glob.glob(os.path.join(self.recs, f"*_{rid}.json"))
        return json.load(open(f[0])) if f else None

    def stop(self):
        self.p.send_signal(signal.SIGTERM)
        try:
            self.p.wait(15)
        except subprocess.TimeoutExpired:
            self.p.kill()
        # This server's own socket, never a bare kill-server.
        subprocess.run(["env", "-u", "TMUX", "tmux", "-S", os.path.join(self.tmux, f"tmux-{os.getuid()}", "default"), "kill-server"], capture_output=True)
        shutil.rmtree(self.tmux, ignore_errors=True)


class Between:
    """In front of a server, does `rule(method, path)` to the picture's requests:
    None passes it on, an int answers that status, a float waits first."""

    def __init__(self, server, rule):
        self.seen = []
        me = self

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def go(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                what = rule(self.command, self.path)
                me.seen.append((time.time(), self.command, self.path.split("?")[0], what))
                if isinstance(what, float):
                    time.sleep(what)
                    what = None
                if what is not None:
                    st, data = what, b'{"error":"refused by the test"}'
                else:
                    req = urllib.request.Request(server.url + self.path, data=body if self.command != "GET" else None, method=self.command,
                                                 headers={k: v for k, v in self.headers.items() if k.lower() in ("authorization", "content-type")})
                    try:
                        with urllib.request.urlopen(req, context=CTX, timeout=60) as r:
                            st, data = r.status, r.read()
                    except urllib.error.HTTPError as e:
                        st, data = e.code, e.read()
                self.send_response(st)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(data)
            do_GET = do_PUT = do_POST = go
        self.h = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.url = f"http://127.0.0.1:{self.h.server_address[1]}"
        threading.Thread(target=self.h.serve_forever, daemon=True).start()


class Take:
    """One run of the recorder, with its own spool."""

    def __init__(self, case, server, *args, url=None, spool=None, env=None):
        self.case, self.spool = case, spool or os.path.join(TMP, case + "-spool")
        self.lines, self.err = [], os.path.join(TMP, case + ".err")
        self.p = subprocess.Popen([HARNESS, "--server", url or server.url, "--token", server.token, *args], stdout=subprocess.PIPE, text=True,
                                  stderr=open(self.err, "a"), env=dict(os.environ, AMUX_RECORDER_SPOOL=self.spool, **(env or {})))
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for l in self.p.stdout:
            try:
                self.lines.append(json.loads(l))
            except ValueError:
                pass

    def step(self, name, timeout=200):
        end = time.time() + timeout
        while time.time() < end:
            for l in list(self.lines):
                if l.get("step") == name:
                    return l
            if self.p.poll() is not None and not any(l.get("step") == name for l in self.lines):
                time.sleep(0.5)
                if not any(l.get("step") == name for l in self.lines):
                    return {}
            time.sleep(0.2)
        return {}

    def end(self, timeout=240):
        try:
            self.p.wait(timeout)
        except subprocess.TimeoutExpired:
            self.p.kill()
        return self.log()

    def log(self):
        return open(self.err, errors="replace").read()

    def manifest(self, rid):
        return json.load(open(os.path.join(self.spool, rid, "manifest.json")))


def frames(f):
    """[(where it plays, the wall ms drawn on it)] in the file."""
    pts = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "frame=pts_time", "-of", "csv=p=0", f], capture_output=True, text=True).stdout.split()
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", f, "-map", "0:v:0", "-fps_mode", "passthrough", "-vf", "scale=8:6:flags=area,format=gray", "-f", "rawvideo", "-"],
                         capture_output=True).stdout
    out = []
    for i, t in enumerate(pts):
        px = raw[i * 48:i * 48 + 48]
        if len(px) == 48:
            out.append((float(t.strip(",")), sum(1 << b for b, v in enumerate(px) if v > 125)))
    return out


def beeps(f):
    """Where each beep starts, in seconds of the file."""
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", f, "-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "s16le", "-"], capture_output=True).stdout
    a = array.array("h", raw)
    on, quiet = [], 800
    for i in range(0, len(a) - 8, 8):       # 1 ms at a time
        loud = max(abs(x) for x in a[i:i + 8]) > 1500
        if loud and quiet >= 300:
            on.append(i / 8000)
        quiet = 0 if loud else quiet + 1
    return on, len(a) / 8000


def apart(f, zero_ms, spans):
    """How far the picture is behind the sound (ms), near each span of the file."""
    vs, (on, length) = frames(f), beeps(f)
    out = {}
    for name, (a, b) in spans.items():
        pic = sorted(w - zero_ms - t * 1000 for t, w in vs if a <= t <= b)
        # A beep starts on a whole second of wall time.
        snd = sorted(((zero_ms + t * 1000 + 500) % 1000) - 500 for t in on if a <= t <= b)
        out[name] = round(pic[len(pic) // 2] + snd[len(snd) // 2]) if pic and snd else None
    return out, vs, length


def longest_hole(on):
    return max((b - a for a, b in zip(on, on[1:])), default=99)


def filed(case, srv, take, rid, timeout=120):
    take.end(timeout + 120)
    sc = srv.sidecar(rid)
    if not check(case, "it is filed", sc is not None, take.log()[-1500:]):
        return None, None
    return sc, os.path.join(srv.recs, sc["file"])


def sync(srv):
    t = Take("sync", srv, "--plan", "0:add,60:stop")
    rid = t.step("start").get("id", "")
    time.sleep(25)
    _, ses = srv.api(f"/api/recordings/sessions/{rid}")
    check("sync", "pieces of the picture reach amux during the meeting", (ses.get("tracks", {}).get("video") or {}).get("received", 0) >= 3, ses)
    sc, f = filed("sync", srv, t, rid)
    if not sc:
        return
    check("sync", "one recording with a picture and both sounds", sc["media"] == "video" and sorted(sc["session"]["track_files"]) == ["mic", "system"]
          and sc["session"]["video"].get("error") is None and sc["session"]["video"]["lost_chunks"] == 0, sc["session"])
    off, vs, length = apart(f, sc["started_at"], {"start": (1, 6), "middle": (27, 33), "end": (54, 59.5)})
    check("sync", f"sound and picture agree within 100 ms: {off}", all(v is not None and abs(v) <= 100 for v in off.values()), off)
    check("sync", f"60 s long ({length:.1f} s of sound, the last frame at {vs[-1][0]:.1f} s)", abs(length - 60) < 1.5 and vs[-1][0] > 58, length)
    check("sync", f"about 15 frames a second ({len(vs)} frames)", 600 <= len(vs) <= 960, len(vs))


def midway(srv):
    t = Take("midway", srv, "--plan", "20:add,40:drop,60:stop")
    rid = t.step("start").get("id", "")
    sc, f = filed("midway", srv, t, rid)
    if not sc:
        return
    off, vs, length = apart(f, sc["started_at"], {"start": (20.5, 25), "end": (35, 39.5)})
    on, _ = beeps(f)
    check("midway", f"the sound is 60 s and unbroken ({length:.1f} s, longest quiet {longest_hole(on):.2f} s)", abs(length - 60) < 1.5 and longest_hole(on) < 1.3, on)
    check("midway", f"the picture is there from 0:20 to 0:40 ({vs[0][0]:.1f} to {vs[-1][0]:.1f})", abs(vs[0][0] - 20) < 1 and abs(vs[-1][0] - 40) < 1, (vs[0], vs[-1]))
    check("midway", f"and agrees with the sound: {off}", all(v is not None and abs(v) <= 100 for v in off.values()), off)
    g = [x for x in sc["session"]["gaps"] if x["track"] == "video"]
    check("midway", "the time without a picture is noted", len(g) == 1 and g[0]["why"] == "off" and abs(g[0]["dur_ms"] - 20_000) < 1500, g)


def again(srv):
    t = Take("again", srv, "--plan", "1:add,12:pause,17:resume,25:drop,31:add,34:sleep,46:stop")
    rid = t.step("start").get("id", "")
    sc, f = filed("again", srv, t, rid)
    if not sc:
        return
    off, vs, _ = apart(f, sc["started_at"], {"before": (4, 11), "after a pause": (18.5, 24), "after a sleep": (39.5, 45)})
    check("again", f"after a pause, a drop and a sleep they still agree: {off}", all(v is not None and abs(v) <= 100 for v in off.values()), off)
    why = [x["why"] for x in sc["session"]["gaps"] if x["track"] == "video"]
    check("again", "each hole says why", why == ["paused", "off", "sleep"], sc["session"]["gaps"])
    held = [w - sc["started_at"] for p, w in vs if 13 < p < 16.5]
    check("again", "the picture holds still while paused", all(w < 13_000 for w in held), held)


def crash(srv):
    t = Take("crash", srv, "--plan", "0:add")
    rid = t.step("start").get("id", "")
    time.sleep(35)
    t.p.send_signal(signal.SIGKILL)
    t.p.wait()
    t2 = Take("crash", srv, "--recover", spool=t.spool)
    sc, f = filed("crash", srv, t2, rid)
    if not sc:
        return
    off, vs, length = apart(f, sc["started_at"], {"start": (1, 6), "end": (24, 29.5)})
    check("crash", f"30 s of picture and 33 s of sound survive ({vs[-1][0]:.1f} s, {length:.1f} s)", vs[-1][0] >= 29 and length >= 33, (vs[-1], length))
    check("crash", f"they agree: {off}", all(v is not None and abs(v) <= 100 for v in off.values()), off)
    check("crash", "marked recovered, filed once", sc["recovered"] is True and len(glob.glob(os.path.join(srv.recs, f"*_{rid}.json"))) == 1, sc)


def still(srv):
    t = Take("still", srv, "--plan", "0:still,45:stop")
    rid = t.step("start").get("id", "")
    time.sleep(35)
    _, ses = srv.api(f"/api/recordings/sessions/{rid}")
    n = (ses.get("tracks", {}).get("video") or {}).get("received", 0)
    check("still", f"a picture that never changes still sends a piece about every 10 s ({n} by 0:35)", n >= 4, ses)
    sc, f = filed("still", srv, t, rid)
    if sc:
        vs = frames(f)
        check("still", f"and lasts as long as the sound ({vs[-1][0]:.1f} s)", vs[-1][0] > 43 and len({w for _, w in vs}) == 1, vs[-3:])


def sound_only(case, srv, t, rid, secs, why):
    sc, f = filed(case, srv, t, rid)
    if not sc:
        return None
    on, length = beeps(f)
    check(case, f"all {secs} s of sound are filed ({length:.1f} s, longest quiet {longest_hole(on):.2f} s)", abs(length - secs) < 1.5 and longest_hole(on) < 1.3, on)
    said = json.dumps([l.get("video") for l in t.lines if l.get("video")]) + json.dumps(sc["session"].get("video"))
    check(case, f"and it says why there is no whole picture ({why})", why in said, said[-600:])
    return sc


def broken(srv):
    # macOS says no.
    t = Take("no-permission", srv, "--plan", "0:refused,12:stop")
    sound_only("no-permission", srv, t, t.step("start").get("id", ""), 12, "has not allowed")

    # amux refuses every piece of picture.
    b = Between(srv, lambda m, p: 400 if "/chunks/video/" in p else None)
    t = Take("refused", srv, "--plan", "0:add,25:stop", "--wait", "200", url=b.url)
    rid = t.step("start").get("id", "")
    sound_only("refused", srv, t, rid, 25, "could not be sent")
    kept = os.path.join(t.spool, f"kept-{rid}.mp4")
    check("refused", "the picture is kept on the Mac as a file that plays", os.path.exists(kept) and len(frames(kept)) > 200, os.listdir(t.spool))

    # Two pieces vanish from the disk, one of them the header.
    b2 = Between(srv, lambda m, p: 503 if "/chunks/video/" in p and not go.is_set() else None)
    go = threading.Event()
    t = Take("header-gone", srv, "--plan", "0:add,25:stop", "--wait", "200", url=b2.url)
    rid = t.step("start").get("id", "")
    time.sleep(24)
    for n in (0, 1):
        os.remove(os.path.join(t.spool, rid, f"video-{n:08d}.m4s"))
    go.set()
    sc = sound_only("header-gone", srv, t, rid, 25, "header")
    if sc:
        check("header-gone", "it is filed as sound", sc["media"] == "audio", sc["media"])


def slow(srv):
    b = Between(srv, lambda m, p: 25.0 if "/chunks/video/" in p else None)
    t = Take("slow", srv, "--plan", "0:add,40:stop", "--wait", "200", url=b.url)
    rid = t.step("start").get("id", "")
    time.sleep(35)
    _, ses = srv.api(f"/api/recordings/sessions/{rid}")
    n = {k: v["received"] for k, v in ses.get("tracks", {}).items()}
    check("slow", f"while the picture crawls, the sound keeps up ({n} at 0:35)", n.get("mic", 0) >= 3 and n.get("system", 0) >= 3 and n.get("video", 0) <= 1, ses)
    sc, f = filed("slow", srv, t, rid, 200)
    if sc:
        check("slow", "and the whole picture arrives in the end", sc["media"] == "video" and sc["session"]["video"]["lost_chunks"] == 0, sc["session"])


def disk(srv):
    t = Take("disk", srv, "--plan", "0:add,12:stop", env={"AMUX_RECORDER_TEST_FREE_GB": "3"})
    sound_only("disk", srv, t, t.step("start").get("id", ""), 12, "Less than 5 GB")


def old(_):
    if not OLD:
        print("  SKIP [old] AMUX_E2E_OLD_SERVER_BIN names no server from before video")
        return
    srv = Server("old-server", OLD)
    try:
        t = Take("old", srv, "--plan", "0:add,30:stop")
        rid = t.step("start").get("id", "")
        sound_only("old", srv, t, rid, 30, "too old to keep a picture")
        late = [l["video"]["state"] for l in t.lines if l.get("step") == "tick"][-1:]
        check("old", "the capture stopped once that was known", late == ["off"], late)
        check("old", "what was filmed is kept on the Mac", os.path.exists(os.path.join(t.spool, f"kept-{rid}.mp4")), os.listdir(t.spool))
    finally:
        srv.stop()


HARNESS = os.environ.get("AMUX_RECVID_HARNESS") or os.path.join(TMP, "harness")
if not os.environ.get("AMUX_RECVID_HARNESS"):
    arch = "arm64" if subprocess.run(["/usr/sbin/sysctl", "-n", "hw.optional.arm64"], capture_output=True, text=True).stdout.strip() == "1" else "x86_64"
    r = subprocess.run(["xcrun", "swiftc", "-O", "-parse-as-library", "-target", f"{arch}-apple-macos13.0",
                        *[os.path.join(DESK, f"amux-{n}.swift") for n in ("recorder-core", "recorder-video", "livescribe-core", "livesound-core", "screenrec-core", "webcookies")],
                        os.path.join(HERE, "recorder-video-harness.swift"), "-o", HARNESS], capture_output=True, text=True)
    if r.returncode:
        sys.exit("the harness did not compile:\n" + r.stderr[-3000:])

CASES = [sync, midway, again, crash, still, broken, slow, disk, old]
srv = Server("server", SERVER)
try:
    todo = [c for c in CASES if not ONLY or c.__name__ in ONLY]

    def run(c):
        try:
            c(srv)
        except Exception as e:
            check(c.__name__, "the case ran to its end", False, repr(e))
    ts = [threading.Thread(target=run, args=(c,)) for c in todo]
    for th in ts:
        th.start()
    for th in ts:
        th.join()
finally:
    srv.stop()
print("PASS" if not fails else f"FAIL ({fails})")
if "--keep" in sys.argv or fails:
    print("kept: " + TMP)
else:
    shutil.rmtree(TMP, ignore_errors=True)
sys.exit(1 if fails else 0)
