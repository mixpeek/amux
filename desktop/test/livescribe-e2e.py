#!/usr/bin/env python3
"""The live words never cost the recording anything (MSG-160399).

Runs the app's own recorder and scribe (livescribe-harness.swift) on generated
speech. No window, no microphone, nothing played aloud, and a spool folder of its
own. With --server URL (a private amux of this checkout, AMUX_TEST_TOKEN set) it
also files the meeting there and reads it back.

  python3 desktop/test/livescribe-e2e.py [--server URL]
"""
import importlib.util, json, os, signal, ssl, subprocess, sys, tempfile, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("lat", os.path.join(HERE, "livescribe-latency.py"))
lat = importlib.util.module_from_spec(spec); spec.loader.exec_module(lat)
bad = []


def check(what, ok, got=""):
    print(("ok   " if ok else "FAIL ") + what + (f": {got}" if got != "" else ""), flush=True)
    if not ok:
        bad.append(what)


def run(exe, d, name, files, *flags, env=None, kill_after=None):
    spool = os.path.join(d, name)
    e = {**os.environ, "AMUX_RECORDER_SPOOL": spool, **(env or {})}
    p = subprocess.Popen([exe, *flags, *(f"{t}={f}" for t, f in files.items())], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=e)
    if kill_after:
        time.sleep(kill_after); p.send_signal(signal.SIGKILL)
    out, err = p.communicate(timeout=400)
    evs = [json.loads(x) for x in out.splitlines() if x.startswith("{")]
    man = None
    for root, _, fs in os.walk(spool):
        if "manifest.json" in fs:
            man = json.load(open(os.path.join(root, "manifest.json"))); man["_dir"] = root
    return evs, err, man


def shape(man):
    """How long each track's audio is, and its holes."""
    ms = {}
    for s in man["segments"]:
        ms[s["track"]] = ms.get(s["track"], 0) + s["dur_ms"]
    return ms, [g for g in man["gaps"] if g.get("why") != "paused"]


def finals(evs, track=None):
    return [e for e in evs if e.get("final") and e.get("text") and (track is None or e["track"] == track)]


def main():
    with tempfile.TemporaryDirectory(prefix="amux-livescribe-") as d:
        exe = lat.build(d, True)
        r = subprocess.run([exe, "--rules"], capture_output=True, text=True)
        for x in map(json.loads, r.stdout.splitlines()):
            check(x["rule"], x["ok"])
        files, said, secs = lat.make_call(d, 6)
        on, _, m_on = run(exe, d, "on", files)
        off, _, m_off = run(exe, d, "off", files, "--off")
        if any(e.get("ended", {}).get("mic") == "unavailable" for e in on):
            print("this Mac has no speech model: nothing about the words was measured"); sys.exit(3)
        (a, ga), (b, gb) = shape(m_on), shape(m_off)
        check("words were heard on both tracks", len(finals(on, "mic")) > 1 and len(finals(on, "system")) > 1, len(finals(on)))
        check("with the scribe off there are none", not finals(off))
        check("the audio is as long with the scribe as without it", set(a) == set(b) and all(abs(a[t] - b[t]) < 400 for t in a), f"{a} / {b}")
        check("and has no holes", not ga and not gb, f"{ga} {gb}")

        evs, err, m = run(exe, d, "behind", files, env={"AMUX_LIVESCRIBE_MAX_BEHIND_MS": "1"})
        ended = {t: w for e in evs for t, w in e.get("ended", {}).items()}
        c, gc = shape(m)
        check("a scribe too far behind stops itself", set(ended.values()) == {"behind"}, ended)
        check("and says so in the log", "verdict=livescribe_behind" in err)
        check("and the recording carries on whole", all(abs(c[t] - b[t]) < 400 for t in b) and not gc, f"{c} {gc}")

        # Paused for 4 s after the first two turns: the rest keeps its own time.
        at = said[1]["to"] / 1000 + 0.3
        evs, err, m = run(exe, d, "pause", files, "--pause-at", f"{at:.1f}", "--pause-for", "4")
        gap = [g for g in m["gaps"] if g.get("why") == "paused"]
        before = [e for e in finals(evs) if e["to_ms"] <= at * 1000 + 300]
        after = [e for e in finals(evs) if e["from_ms"] >= at * 1000 + 3500]
        # The first word after the pause, said[2], is 4 s later on the clock.
        first = min((e["from_ms"] for e in after), default=0)
        check("a pause is one gap in the recording for each track", len(gap) == 2, len(gap))
        check("words before and after a pause are both heard", bool(before) and bool(after), f"{len(before)} / {len(after)}")
        check("words after a pause carry the recording's time", abs(first - (said[2]["from"] + 4000)) < 1200, f"{first} for {said[2]['from'] + 4000}")
        check("nothing is said to be heard in the pause", not [e for e in finals(evs) if e["from_ms"] > at * 1000 + 600 and e["to_ms"] < at * 1000 + 3800])

        # Killed mid-meeting: the settled words are beside the audio.
        evs, err, m = run(exe, d, "kill", files, kill_after=16)
        kept = json.load(open(os.path.join(m["_dir"], "live.json")))
        have = [s["text"] for s in kept["segments"]]
        shown = [e["text"] for e in finals([e for e in evs if e.get("at", 0) < 13_000])]
        check("killed mid-meeting, every word settled 3 s before is on disk", bool(shown) and all(t in have for t in shown), f"{len(shown)} shown, {len(have)} kept")

        if lat.arg("--server"):
            served(exe, d, files, said, lat.arg("--server"))
    print(f"{'FAIL' if bad else 'PASS'} livescribe-e2e, {len(bad)} failed")
    sys.exit(1 if bad else 0)


def served(exe, d, files, said, url):
    ctx = ssl._create_unverified_context()

    def get(p):
        q = urllib.request.Request(url + p, headers={"Authorization": "Bearer " + os.environ["AMUX_TEST_TOKEN"]})
        try:
            return json.load(urllib.request.urlopen(q, timeout=20, context=ctx if url.startswith("https") else None))
        except urllib.error.HTTPError as e:
            return {"status": e.code}
    evs, err, _ = run(exe, d, "served", files, "--server", url)
    rid = next(e["started"] for e in evs if e.get("started"))
    check("the last words reached the server before it was filed", "verdict=livescribe_shipped" in err and "status=200" in err.split("verdict=livescribe_shipped")[1][:80])
    v = {}
    for _ in range(90):
        v = get("/api/recordings/" + rid)
        if (v.get("transcript") or {}).get("status") == "done":
            break
        time.sleep(2)
    t = v.get("transcript") or {}
    segs = t.get("segments") or []
    want = {e["text"] for e in finals(evs)}
    check("the finished transcript is what was shown live", bool(want) and want <= {s.get("said", s["text"]) for s in segs}, f"{len(want)} lines, engine {t.get('engine')}")
    s = ((v.get("live") or {}).get("stream")) or {}
    print(f"     said to server, by the server's clock: p50 {s.get('p50_ms')} ms, p95 {s.get('p95_ms')} ms over {s.get('n_considered')} posts")


if __name__ == "__main__":
    main()
