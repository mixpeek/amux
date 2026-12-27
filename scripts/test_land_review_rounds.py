#!/usr/bin/env python3
"""A land-review round whose reviewers all timed out reviews nothing, so the next
round still reads the whole change (2026-12-24: round 2 read only what had moved
since a timed-out round 1, and passed a change nobody had reviewed)."""
import os, subprocess, sys, tempfile, glob, json, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import land_review as lr  # noqa: E402


def git(repo, *a):
    return subprocess.run(["git", "-C", repo, *a], check=True, capture_output=True, text=True).stdout.strip()


def main():
    tmp = tempfile.mkdtemp(prefix="lr-rounds-")
    lr.STATE_DIR, lr.LOG, lr.SCOPE_ENV = (os.path.join(tmp, x) for x in ("state", "log", "amux.env"))
    os.environ.pop(lr.STREAM_KEY, None)
    repo = os.path.join(tmp, "r")
    os.makedirs(repo)
    git(repo, "init", "-q")
    git(repo, "config", "user.email", "t@example.com")
    git(repo, "config", "user.name", "t")

    def commit(name, text):
        with open(os.path.join(repo, name), "w") as f:
            f.write(text)
        git(repo, "add", "-A")
        git(repo, "commit", "-qm", name)
        return git(repo, "rev-parse", "HEAD")
    base = commit("a.py", "one\n")
    first = commit("b.py", "two\n")
    up, asked = {"ok": False}, []

    def claude(_repo, prompt, _schema, _model, _effort="", _info=None):
        asked.append(prompt)
        return ({"summary": "read", "findings": []}, 0.0, None) if up["ok"] else (None, 0.0, "timed out")
    real, lr.claude = lr.claude, claude
    go = lambda head: lr.run(repo, base, head, "quick", "k", "m", base)
    r = go(first)
    assert (r["verdict"], r["round"], r["mode"]) == ("review_unmeasured", 1, "full"), r
    second = commit("c.py", "three\n")
    up["ok"] = True
    asked.clear()
    r = go(second)
    assert (r["verdict"], r["round"], r["mode"]) == ("review_pass", 1, "full"), "a timed-out round was counted: %s" % r
    assert "review round 2 or 3" not in asked[0], "the change was not read whole"
    # After a round that ran, the next one is incremental, as before.
    third = commit("d.py", "four\n")
    r = go(third)
    assert (r["round"], r["mode"]) == (2, "incremental"), r
    # The same patch on a newer main is the same change: main's own commits are
    # not read as this change's, and nothing is asked again.
    git(repo, "checkout", "-q", "--detach", base)
    main2 = commit("peer.py", "someone else's line\n")
    git(repo, "cherry-pick", "%s..%s" % (base, third))
    moved = git(repo, "rev-parse", "HEAD")
    asked.clear()
    r = lr.run(repo, main2, moved, "quick", "k", "m", main2)
    assert (r["verdict"], r["mode"], r["cost_usd"], asked) == ("review_pass", "reused", 0.0, []), r
    # ...and a real edit on top of it is reviewed alone, without the peer's line.
    fourth = commit("d.py", "four, fixed\n")
    r = lr.run(repo, main2, fourth, "quick", "k", "m", main2)
    assert (r["round"], r["mode"]) == (3, "incremental"), r
    assert "someone else" not in asked[0] and "four, fixed" in asked[0] and "(below), in: d.py." in asked[0]
    # Taking a file out of the change is a change to it, so a finding there can close.
    git(repo, "checkout", "-q", "--detach", first)
    git(repo, "rm", "-q", "b.py")
    fifth = commit("c.py", "three\n")
    assert lr.moved_since(repo, base, fifth, second, ["c.py"])[0] == ["b.py"]
    git(repo, "checkout", "-q", "--detach", fourth)
    # A lighter tier's answer does not stand in for a heavier one's.
    asked.clear()
    r = lr.run(repo, main2, fourth, "standard", "k", "m", main2)
    assert r["mode"] != "reused", r
    # Nor does an answer kept before rounds named their tier.
    r = lr.run(repo, base, first, "quick", "old", "m", base)
    kept = max(glob.glob(os.path.join(lr.STATE_DIR, "reviews", "*.json")), key=os.path.getmtime)
    with open(kept) as f:
        st = json.load(f)
    for x in st["rounds"]:
        assert x.pop("tier") == "quick", x
    with open(kept, "w") as f:
        json.dump(st, f)
    r = lr.run(repo, base, first, "deep", "old", "m", base)
    assert r["mode"] != "reused", r

    # One part that never answers: asked twice, then unmeasured.
    # The part that did answer is not asked again.
    seen, dead = [], {"on": True}

    def half(_repo, prompt, _schema, _model, _effort="", _info=None):
        focus = "blast" if "CONTRACTS AND BLAST RADIUS" in prompt else "correct"
        seen.append(focus)
        return (None, 0.0, "ran out of time") if focus == "blast" and dead["on"] else ({"summary": "", "findings": []}, 0.0, None)
    lr.claude = half
    r = lr.run(repo, base, first, "standard", "k2", "m", base)
    assert r["verdict"] == "review_unmeasured" and r["missing_parts"] == 1, r
    assert sorted(seen) == ["blast", "blast", "correct"], seen
    assert "CHANGE IS NOT AT FAULT" in lr.render(r).upper(), lr.render(r)
    seen.clear()
    dead["on"] = False
    r = lr.run(repo, base, first, "standard", "k2", "m", base)
    assert (r["verdict"], r["mode"], seen) == ("review_pass", "full", ["blast"]), (r, seen)

    # A gate that waited for a review whose part stayed silent takes that answer; one that comes later asks again.
    dead["on"] = True
    came = time.time()
    lr.run(repo, base, first, "standard", "k5", "m", base)
    seen.clear()
    r = lr._run(repo, base, first, "standard", "k5", "m", base, came)
    assert (r["verdict"], r["missing_parts"], seen) == ("review_unmeasured", 1, []), (r, seen)
    r = lr.run(repo, base, first, "standard", "k5", "m", base)
    assert (r["verdict"], seen) == ("review_unmeasured", ["blast", "blast"]), (r, seen)

    # A verifier that skips a finding has not refuted it.
    def skips(_repo, prompt, schema, _model, _effort="", _info=None):
        if schema is lr.VOTE_SCHEMA:
            return {"votes": []}, 0.0, None
        return {"summary": "", "findings": [{"file": "b.py", "line": 1, "severity": "important", "title": "bad",
                                             "failure_scenario": "x", "bug_class": "y"}]}, 0.0, None
    lr.claude = skips
    r = lr.run(repo, base, first, "quick", "k3", "m", base)
    assert r["verdict"] == "review_blocking", r

    # The model and effort are always passed, and the receipt says which.
    fake = os.path.join(tmp, "fake")
    with open(fake, "w") as f:
        f.write("#!/bin/sh\necho \"$@\" | tail -1 >> %s\necho '{\"structured_output\": {\"findings\": [], \"summary\": \"\"}}'\n" % (fake + ".log"))
    os.chmod(fake, 0o755)
    os.environ["AMUX_LAND_REVIEW_CLAUDE"] = fake
    lr.claude = real
    for tier in lr.HUNTERS:
        r = lr.run(repo, base, first, tier, "pin-" + tier, "", base)
        assert r["verdict"] == "review_pass" and r["hunter"] == "%s/%s" % lr.HUNT[tier], r
    args = open(fake + ".log").read().splitlines()
    assert len(args) == sum(lr.HUNTERS.values()), args
    for a in args:
        assert "--model claude-" in a and "--effort " in a, a
    # The real call: what each try took, when a try is ended, and a cost that is never 0 when nobody knows it.
    say = lambda t, **k: "print(json.dumps(dict({'type': %r}, **%r)), flush=True)" % (t, k)
    done = say("result", structured_output={"findings": [], "summary": ""}, total_cost_usd=0.5)

    def program(*lines):
        with open(fake, "w") as f:
            f.write("#!%s\nimport json, time\n%s\n" % (sys.executable, "\n".join(lines)))
    ask = lambda: lr.ask(repo, "p", {}, ("m", "high"), "hunt 1")
    limits = lr.CALL_TIMEOUT_S, lr.QUIET_S
    assert limits == (1800, 600), limits
    program("time.sleep(.5)", say("system"), "time.sleep(.5)", say("stream_event"), done)
    got, cost, err, calls = ask()
    c = calls[0]
    assert (got["findings"], cost, err, len(calls)) == ([], 0.5, None, 1), (got, cost, err, calls)
    assert .5 <= c["start_s"] < c["first_s"] <= c["secs"] and c["cost_usd"] == 0.5 and c["quiet_s"] >= .5, c
    # A turn after the answer keeps the answer and has the last word on the cost, unless it failed.
    program(done, say("result", result="also done", total_cost_usd=0.75))
    assert ask()[:3] == ({"findings": [], "summary": ""}, 0.75, None)
    program(done, say("result", result="refused", is_error=True, total_cost_usd=0.75))
    assert "refused" in ask()[2]
    # Working past the silence limit is not silence.
    lr.CALL_TIMEOUT_S, lr.QUIET_S = 60, 3
    program(*[x for _ in range(5) for x in (say("stream_event"), "time.sleep(1)")], done)
    assert ask()[2] is None, "a working reviewer was cut off"
    program(say("system"), "time.sleep(60)")
    t = time.time()
    got, cost, err, calls = ask()
    assert "sent nothing for 3 s" in err and len(calls) == 2 and time.time() - t < 30, (err, calls)
    assert all(x["cost_usd"] is None and "first_s" not in x for x in calls), calls
    lr.CALL_TIMEOUT_S, lr.QUIET_S = 3, 60
    program("while True:", "    " + say("stream_event"), "    time.sleep(.2)")
    assert "ran out of time after 3 s" in ask()[2]
    r = lr.run(repo, base, first, "quick", "k6", "m", base)
    assert (r["verdict"], r["cost_unknown"]) == ("review_unmeasured", 2), r
    assert "2 tries of unknown cost" in lr.render(r), lr.render(r)
    said = open(lr.LOG).read()
    assert "verdict=review_try part=hunt_1 try=1 call=stream ok=true start_s=" in said and "ok=false" in said and "cost_usd=unknown" in said
    lr.CALL_TIMEOUT_S, lr.QUIET_S = limits

    # A stream this file cannot read is asked again the old way, so a CLI update cannot stop every land.
    how = lambda calls: ["stream" if c["stream"] else "json" for c in calls]
    lines = lambda: [l for l in open(lr.LOG).read().splitlines() if "review_stream_unread" in l]
    old = ["import sys", "if 'stream-json' not in sys.argv:", "    print(json.dumps({'structured_output': {'findings': [], 'summary': 'old'}, 'total_cost_usd': 0.25})); sys.exit()"]
    for name, new, want in (
            ("a result without the answer", [say("system", subtype="init"), say("result", subtype="success", result="SECRET words", total_cost_usd=0.5)],
             "exit=0 events=result/success,system/init result_keys=result,subtype,total_cost_usd,type"),
            ("no result at all", [say("system", subtype="init"), say("a type with SECRET words")], "exit=0 events=?,system/init result_keys=-"),
            ("an option the CLI no longer has", ["sys.stderr.write('unknown option SECRET'); sys.exit(1)"], "exit=1 events=- result_keys=-")):
        program(*old, *new)
        before = len(lines())
        got, cost, err, calls = ask()
        assert (got or {}).get("summary") == "old" and err is None and how(calls) == ["stream", "json"], (name, got, err, calls)
        assert len(lines()) == before + 1 and lines()[-1].endswith("verdict=review_stream_unread " + want), (name, lines()[-1])
        assert "SECRET" not in lines()[-1]
    # A try that was cut off says nothing about the stream: the second reads it too.
    lr.CALL_TIMEOUT_S, lr.QUIET_S = 60, 2
    program(*old, say("system"), "time.sleep(60)")
    before = len(lines())
    assert how(ask()[3]) == ["stream", "stream"] and len(lines()) == before
    # The old call says nothing until its end, so only the whole limit holds for it. The switch asks that way at once.
    program(*[l.replace("    print", "    time.sleep(3.5); print") for l in old], say("system"))
    for place in ("environment", "scope file"):
        if place == "environment":
            os.environ[lr.STREAM_KEY] = "0"
        else:
            del os.environ[lr.STREAM_KEY]
            with open(lr.SCOPE_ENV, "w") as f:
                f.write("OTHER=1\n%s='0'\n" % lr.STREAM_KEY)
        got, cost, err, calls = ask()
        assert (got or {}).get("summary") == "old" and cost == 0.25 and how(calls) == ["json"], (place, err, calls)
    os.remove(lr.SCOPE_ENV)
    assert lr.stream_wanted()
    lr.CALL_TIMEOUT_S, lr.QUIET_S = limits
    # A state saved before this fix: an incremental round built on a timed-out one covers nothing.
    old = [{"head": first, "mode": "full", "measured": False}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(old) == [], lr.counted(old)
    ran = [{"head": first, "mode": "full", "measured": True}, {"head": second, "mode": "incremental", "measured": True}]
    assert lr.counted(ran) == ran
    assert "verdict=review_round_not_counted key=k rounds=1 counted=0" in open(lr.LOG).read()
    print("ok: a review round that did not run is not counted, and the next reads the whole change; an "
          "unchanged patch is reused; a silent part is asked twice, then unmeasured")


if __name__ == "__main__":
    main()
