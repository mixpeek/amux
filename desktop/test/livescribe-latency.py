#!/usr/bin/env python3
"""How soon the live transcript says what was said (MSG-160399).

Makes a call out of two generated voices (`say`, written to files: nothing is
played and nothing is recorded), one side per sound track, and feeds both
tracks to the on-device recognizer at the speed they would be spoken. Then for
every word: when it was said, when it first showed, when it was final.

  python3 desktop/test/livescribe-latency.py                 # Apple's recognizer alone (step 0)
  python3 desktop/test/livescribe-latency.py --scribe        # the app's own LiveScribe
  ... [--turns N] [--options volatile,fast] [--pause-ms N] [--one] [--keep events.jsonl] [--replay events.jsonl]

A word's time is the end of the word on the recognizer's own clock. "First
shown" is the first result that has the word in its place. Words are also checked
against what `say` was given, so a fast engine that hears nothing fails.

Exits 0 when the first-shown p50 is at most 1.0 s and p95 at most 2.0 s with
90% of the words right; 3 when this Mac has no model (nothing was measured).
"""
import json, os, re, subprocess, sys, tempfile, time, wave

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
RATE = 48000
SIDES = {"system": "Samantha", "mic": "Daniel"}
# No numbers: the recognizer writes "14th" for "fourteenth", which is right and would count as wrong.
TURNS = [
    ("system", "Good morning everyone, thanks for joining the weekly planning call."),
    ("mic", "Morning. I have the numbers from last week ready to share."),
    ("system", "Great. Before that, the launch moves to the end of March because the review took longer."),
    ("mic", "That works for me. I will tell the design team this afternoon."),
    ("system", "Can you also check whether the signup page is still slow on phones?"),
    ("mic", "Yes. It took a long time yesterday, and I think the images are too large."),
    ("system", "Please send me the measurements, and copy Dana on the message."),
    ("mic", "Sure. Is there anything else we should decide before Friday?"),
    ("system", "Only the budget. We agreed on a smaller amount for the first quarter."),
    ("mic", "Okay, I will write that down and send the summary tonight."),
]


def arg(name, default=None):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def norm(s):
    return re.sub(r"[^a-z0-9]", "", s.lower())


def make_call(d, turns, gap_ms=700, overlap_every=5):
    """Two wav files on one clock. Every fifth turn starts over the end of the one before."""
    tracks = {t: bytearray() for t in SIDES}
    said, at = [], 500
    cache = {}
    for i in range(turns):
        side, text = TURNS[i % len(TURNS)]
        if text not in cache:
            p = os.path.join(d, f"t{len(cache)}.wav")
            subprocess.run(["say", "-v", SIDES[side], "-o", p, f"--data-format=LEI16@{RATE}", text], check=True)
            with wave.open(p) as w:
                cache[text] = w.readframes(w.getnframes())
        pcm = cache[text]
        start = max(0, at - 1200) if i and i % overlap_every == 0 else at
        want = start * RATE // 1000 * 2
        if len(tracks[side]) < want:
            tracks[side].extend(bytes(want - len(tracks[side])))
        tracks[side].extend(pcm)
        end = start + len(pcm) // 2 * 1000 // RATE
        said.append({"track": side, "from": start, "to": end, "text": text})
        at = end + gap_ms
    total = max(len(b) for b in tracks.values()) + RATE * 2 * 3
    files = {}
    for t, b in tracks.items():
        b.extend(bytes(total - len(b)))
        files[t] = os.path.join(d, t + ".wav")
        with wave.open(files[t], "wb") as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(RATE); w.writeframes(bytes(b))
    return files, said, total / 2 / RATE


def pct(v, p):
    v = sorted(v)
    return v[min(len(v) - 1, int(round(p / 100 * (len(v) - 1))))] if v else None


def in_order(a, b):
    """How many words of `a` are in `b` in the same order. The longest run first
    (difflib) lines a long call up with the wrong repeat of its ten turns, and
    scored a run that heard 97% of the words at 36%."""
    row = [0] * (len(b) + 1)
    for x in a:
        diag = 0
        for j, y in enumerate(b):
            up = row[j + 1]
            row[j + 1] = diag + 1 if x == y else max(up, row[j])
            diag = up
    return row[-1]


def analyse(events, said, clock=None):
    out = {}
    for t in sorted({e["track"] for e in events if "track" in e}):
        evs = [e for e in events if e.get("track") == t and "at" in e]
        # Every final word with its time, in order. An unfinished result has ONE
        # time range for all of its text, so its words are placed by order: they
        # follow the final words that end before it starts.
        words = [(norm(p), w["to"]) for e in (clock or events) if e.get("track") == t and e.get("final") and "at" in e
                 for w in e["words"] for p in w["t"].split() if norm(p)]
        shown, settled = {}, {}
        for e in evs:
            base = sum(1 for w in words if w[1] <= e["from"] + 80)
            for k, x in enumerate(p for p in map(norm, e["text"].split()) if p):
                for i in (base + k, base + k - 1, base + k + 1):
                    if 0 <= i < len(words) and words[i][0] == x and e["at"] >= words[i][1] - 400 and (i not in shown or (e["final"] and i not in settled)):
                        shown.setdefault(i, e["at"])
                        if e["final"]:
                            settled[i] = e["at"]
                        break
        first = [shown[i] - words[i][1] for i in shown]
        final = [settled[i] - words[i][1] for i in settled]
        got = [norm(x) for e in evs if e["final"] for x in e["text"].split()]
        want = [norm(x) for s in said if s["track"] == t for x in s["text"].split()]
        hit = in_order(want, got)
        # After a turn ends, how long until all of its words are final.
        settle = []
        for s in (s for s in said if s["track"] == t):
            done = [e["at"] for e in evs if e["final"] and e["from"] < s["to"] - 200 and e["to"] > s["from"]]
            if done:
                settle.append(max(done) - s["to"])
        out[t] = {"words": len(first), "never_shown": len(words) - len(first), "words_said": len(want), "words_right": round(hit / max(1, len(want)), 3),
                  "partials": sum(not e["final"] for e in evs), "finals": sum(e["final"] for e in evs),
                  "first_shown_ms": {p: round(pct(first, int(p[1:]))) for p in ("p50", "p95")} if first else None,
                  "final_ms": {p: round(pct(final, int(p[1:]))) for p in ("p50", "p95")} if final else None,
                  "settled_after_turn_ms": {p: round(pct(settle, int(p[1:]))) for p in ("p50", "p95")} if settle else None}
        out[t]["_first"] = first
    return out


def build(d, scribe):
    exe = os.path.join(d, "scribe" if scribe else "spike")
    src = [os.path.join(HERE, "livescribe-harness.swift" if scribe else "livescribe-spike.swift")]
    if scribe:
        src = [os.path.join(REPO, "desktop", f) for f in ("amux-livescribe-core.swift", "amux-livesound-core.swift", "amux-recorder-core.swift", "amux-webcookies.swift")] + src
    r = subprocess.run(["xcrun", "swiftc", "-O", "-parse-as-library", "-target", "arm64-apple-macos13.0", *src, "-o", exe], capture_output=True, text=True)
    if r.returncode:
        print(r.stderr[-4000:]); sys.exit("the bench did not compile")
    return exe


def daemon_cpu():
    """CPU seconds of the system processes that may do the work for us."""
    s = 0.0
    for line in subprocess.run(["ps", "ax", "-o", "time=,comm="], capture_output=True, text=True).stdout.splitlines():
        t, _, c = line.strip().partition(" ")
        if re.search(r"speech|aned", c, re.I):
            p = t.split(":")
            s += float(p[-1]) + 60 * float(p[-2])
    return s


def reanalyse(path):
    """Work the numbers out again from a kept run (--keep), against the default call."""
    with tempfile.TemporaryDirectory() as d:
        _, said, _ = make_call(d, int(arg("--turns", "10")))
    evs = [json.loads(x) for x in open(path) if x.startswith("{")]
    res = analyse(evs, [s for s in said if any(e.get("track") == s["track"] for e in evs)])
    for t in res.values():
        t.pop("_first")
    print(json.dumps(res, indent=1))


def main():
    if arg("--replay"):
        return reanalyse(arg("--replay"))
    with tempfile.TemporaryDirectory(prefix="amux-livescribe-") as d:
        scribe = "--scribe" in sys.argv
        exe = build(d, scribe)
        files, said, secs = make_call(d, int(arg("--turns", "10")))
        if "--one" in sys.argv:
            files.pop("mic"); said = [s for s in said if s["track"] == "system"]
        cmd = [exe] + sum(([k, arg(k)] for k in ("--options", "--pause-ms") if arg(k)), []) + [f"{t}={p}" for t, p in files.items()]
        load0, dc = os.getloadavg()[0], daemon_cpu()
        # Never the owner's spool folder.
        env = {**os.environ, "AMUX_RECORDER_SPOOL": os.path.join(d, "spool")}
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=secs * 3 + 120, env=env)
        if r.returncode == 3:
            print(r.stdout.strip()); sys.exit(3)
        if r.returncode:
            sys.exit("the bench failed: " + r.stderr[-1500:])
        evs = [json.loads(x) for x in r.stdout.splitlines() if x.startswith("{")]
        for e in evs:
            if "error" in e:
                sys.exit(f"the recognizer failed: {e}")
        if arg("--keep"):
            open(arg("--keep"), "w").write(r.stdout)
        clock = None
        if scribe:
            # LiveScribe sends lines, with no time for each word. The bare
            # recognizer, not held to real time, says when each word was said.
            c = subprocess.run([build(d, False), "--flat-out"] + [f"{t}={p}" for t, p in files.items()], capture_output=True, text=True, timeout=600)
            clock = [json.loads(x) for x in c.stdout.splitlines() if x.startswith("{")]
        end = next(e for e in evs if e.get("done"))
        res = analyse(evs, said, clock)
        first = [x for t in res.values() for x in t.pop("_first")]
        row = {"tracks": res, "audio_s": round(secs, 1), "cpu_pct_of_a_core": round(100 * end["cpu_s"] / end["wall_s"], 1),
               "system_speech_cpu_pct": round(100 * (daemon_cpu() - dc) / end["wall_s"], 1), "max_rss_mb": round(end["max_rss_mb"]),
               "first_shown_ms": {"p50": round(pct(first, 50)), "p95": round(pct(first, 95))} if first else None,
               "n_considered": len(first), "load_before": round(load0, 1), "load_after": round(os.getloadavg()[0], 1)}
        print(json.dumps(row, indent=1))
        right = min(t["words_right"] for t in res.values())
        ok = bool(first) and set(res) == set(files) and right >= 0.9 and row["first_shown_ms"]["p50"] <= 1000 and row["first_shown_ms"]["p95"] <= 2000
        print(("PASS" if ok else "FAIL") + f" first shown p50 {row['first_shown_ms']['p50']} ms, p95 {row['first_shown_ms']['p95']} ms over {len(first)} words on {len(res)} track(s); worst track had {right:.0%} of the words right")
        sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
