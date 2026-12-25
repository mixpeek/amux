#!/usr/bin/env python3
"""scripts/cicd_opportunities.py on records made here: each detector finds what is there, says
"not measured" when its source is gone, and says nothing for an empty history; a saving is read
again after landing; and a change that weakens a test is refused."""
import importlib.util
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
os.environ["AMUX_HOME"] = tempfile.mkdtemp(prefix="opps-")
spec = importlib.util.spec_from_file_location("opps", os.path.join(HERE, "cicd_opportunities.py"))
o = importlib.util.module_from_spec(spec)
spec.loader.exec_module(o)

NOW = 1798200000.0
DAY = 86400.0
FAILED = []


def check(name, ok, got=""):
    print("%s %s%s" % ("ok  " if ok else "FAIL", name, "" if ok else ": %r" % (got,)))
    if not ok:
        FAILED.append(name)


def receipt(i, ago_days, **kw):
    legs = {"load": {"verdict": "load_ok"}, "rust": {"verdict": "rust_pass", "secs": 100}, "e2e": {"verdict": "e2e_pass", "secs": 600, "specs": ["quiet.spec.ts", "auth.spec.ts"]},
            "review": {"verdict": "review_pass", "secs": 60, "cost_usd": 1.0, "round": 1}}
    for k, v in (kw.pop("legs", None) or {}).items():
        legs[k] = dict(legs.get(k) or {}, **v)
    r = {"at": NOW - ago_days * DAY, "secs": 700, "patch_id": "p%d" % i, "pass": True, "legs": legs, "blocked_by": []}
    r.update(kw)
    return r


def data(receipts=None, durations=None, github=None, files=None, land=None, checks=None):
    src = lambda v, empty, why: o.Source(empty, why) if v is None else o.Source(v, "" if v else why)
    return o.Data(NOW, src(receipts, [], "no receipts"), src(durations, {}, "no timing file"), src(checks, {}, "no check times"),
                  src(files, {}, "no git log"), github or {"o/r": {"why": "the App gave no token"}}, src(land, [], "no land.log"))


def run(i, wf, ago_days, ok="success", event="push", sha=None, branch="main"):
    at = NOW - ago_days * DAY
    return {"id": i, "wf": wf, "name": wf, "status": "completed", "ok": ok, "event": event, "branch": branch, "sha": sha or "s%d" % i, "created": at, "started": at, "ended": at + 600, "try": 1}


def job(mins, label="ubuntu-latest", runner="GitHub Actions 1", wait=5):
    return {"name": "j", "labels": [label], "runner": runner, "ok": "success", "created": 1.0, "started": 1.0 + wait, "ended": 1.0 + wait + mins * 60.0}


def hub(runs, jobs=None, private=True, artifacts=None):
    g = {"private": private, "runs": {str(r["id"]): r for r in runs}, "jobs": {str(k): v for k, v in (jobs or {}).items()}}
    if artifacts:
        g["artifacts"] = {"at": NOW, "rows": artifacts}
    return {"o/r": g}


DUR = {"desktop|quiet.spec.ts": 100, "mobile|quiet.spec.ts": 100, "desktop|auth.spec.ts": 200, "desktop|pair.spec.ts": 50}
MANY = [receipt(i, 1 + i * 0.1) for i in range(30)]

# --- every detector: empty history finds nothing and claims nothing; a gone source says why
for name, fn in o.DETECTORS:
    got, n, why = fn(data())
    check("%s: no source reads not measured, with a reason" % name, got == [] and n == 0 and bool(why), (got, n, why))
res = o.compute(data())
check("a server with no records says so", res["measured"] is False and res["opportunities"] == [] and all(d["why_unmeasured"] for d in res["detectors"]), res["detectors"])
json.dumps(res)

# --- receipts
got, n, why = o.d_never_failed(data(MANY, DUR))
check("a file that never failed is found, and one about sign-in is left out", len(got) == 1 and got[0]["subjects"] == ["quiet.spec.ts"], got)
check("... and the evidence says what was left out", any("left out" in e for e in got[0]["evidence"]), got[0]["evidence"])
check("... with the population it was measured on", got[0]["population"]["n"] == 30, got[0]["population"])
check("... and never asks for a removal", "Keep every one" in got[0]["goal"], got[0]["goal"])
got, n, why = o.d_never_failed(data(MANY[:5], DUR))
check("five checks are too few to say never", got == [] and "20 are needed" in why, why)
broke = [dict(receipt(99, 0.5), legs=dict(MANY[0]["legs"], e2e=dict(MANY[0]["legs"]["e2e"], failing=["[desktop] quiet.spec.ts > a"])))]
check("one failure ends the claim", o.d_never_failed(data(MANY + broke, DUR))[0] == [])
check("a pool check's failure counts too", o.d_never_failed(data(MANY + [receipt(98, 0.5, legs={"pool": {"failing": ["e2e: [mobile] quiet.spec.ts > a"]}})], DUR))[0] == [])

got, _, _ = o.d_slow_tests(data(MANY, DUR))
check("slow files are found, most costly first", [g["subjects"][0] for g in got] and all("ran in 30 of 30" in g["title"] for g in got), [g["title"] for g in got])
check("a protected file may be made faster and is marked", [g["protected"] for g in got if g["subjects"] == ["auth.spec.ts"]] == [True], got)

same = [receipt(i, 1 + i * 0.1, legs={"e2e": {"specs": ["pair.spec.ts"], "failing": ["[desktop] pair.spec.ts > a", "[mobile] pair.spec.ts > a"]}}) for i in range(6)]
check("tests that always fail together are paired", o.d_fail_together(data(same, DUR))[0][0]["subjects"] == ["pair.spec.ts"])
apart = same + [receipt(50, 0.2, legs={"e2e": {"specs": ["pair.spec.ts"], "failing": ["[desktop] pair.spec.ts > a"]}})]
check("one that failed alone once is not", o.d_fail_together(data(apart, DUR))[0] == [])

flaky = [receipt(i, 1 + i * 0.1, legs={"e2e": {"flaky": ["[mobile] quiet.spec.ts > b"]}}) for i in range(6)]
got = o.d_flaky(data(flaky, DUR))[0]
check("a flaky test's reruns are counted and priced", got[0]["measure"]["value"] == 100 and got[0]["saving"]["seconds_per_land"] == 200, got)
got = o.d_flaky(data([receipt(i, 1, legs={"rust": {"flaky": ["amux-server x::y"]}}) for i in range(6)], DUR))[0]
check("a Rust rerun has no recorded time, so it is null and says why", got[0]["saving"]["seconds_per_land"] is None and got[0]["saving"]["seconds_why"], got)
inh = [receipt(i, 1, legs={"rust": {"inherited": ["amux-server a::b"]}}) for i in range(6)]
check("a test red on main is found", o.d_red_on_main(data(inh))[0][0]["kind"] == "red_on_main")

built = [receipt(i, 1, legs={"rust": {"secs": 900, "summary": "Summary [ 60.0s] 10 tests run: 10 passed"}, "e2e": {"secs": 100}}) for i in range(8)]
got = o.d_build_overhead(data(built))[0]
check("build time is the leg less its tests", got[0]["measure"]["value"] == 840 and got[0]["saving"]["seconds_per_land"] == 420, got)
hidden = [receipt(i, 1, legs={"rust": {"secs": 900, "summary": "Summary [ 60.0s] x"}, "e2e": {"secs": 5000}}) for i in range(8)]
check("a cut in a leg that is not the longest saves no waiting", o.d_build_overhead(data(hidden))[0][0]["saving"]["seconds_per_land"] == 0)

twice = [receipt(1, 3 - i * 0.1) for i in range(7)]
got = [g for g in o.d_repeat_checks(data(twice))[0] if g["kind"] == "duplicate_check"]
check("a patch that passed and was checked again is counted per change", got and got[0]["measure"]["value"] == 6 * 700, got)
red = [receipt(i, 1, **{"pass": False, "blocked_by": ["rust"]}) for i in range(12)]
check("checks that did not pass are found", [g["kind"] for g in o.d_repeat_checks(data(red))[0]] == ["retry"])
red[0]["legs"]["pool"] = {"run_url": "https://github.com/o/r/actions/runs/7"}
check("the evidence links the run behind it", o.d_repeat_checks(data(red))[0][0]["links"] == [{"label": "Run 7", "href": "https://github.com/o/r/actions/runs/7"}])
later = [receipt(i, 1 + i * 0.1, legs={"review": {"round": 2, "cost_usd": 2.0}}) for i in range(25)]
got = o.d_review_rounds(data(later))[0]
check("later review rounds carry their measured dollars", got and "$50" in got[0]["title"] and got[0]["saving"]["usd_per_month"] > 0, got)

slow = [receipt(i, 1, secs=4000, legs={"load": {"pressure": "critical", "waited_s": 60}}) for i in range(5)]
check("time no leg accounts for is a wait", o.d_waits(data(slow))[0][0]["measure"]["value"] == 3400, o.d_waits(data(slow))[0])
line = [{"at": NOW - DAY, "repo": "o/r", "wait": 300} for _ in range(25)]
check("the merge line's wait is per repository", o.d_waits(data(None, land=line))[0][0]["measure"]["value"] == 300)

# --- GitHub
canc = [run(i, "a.yml", 1 + i * 0.1, ok="cancelled") for i in range(12)] + [run(100, "a.yml", 0.5)]
g = hub(canc, {0: [job(20)], 1: [job(20)]})
got = o.d_cancelled(data(github=g))[0]
check("cancelled runs cost runner minutes", got and got[0]["saving"]["runner_minutes_per_month"] > 60 and got[0]["saving"]["usd_per_month"] > 0, got)
check("... and a public repository's are free, which is 0 and not null", o.d_cancelled(data(github=hub(canc, {0: [job(20)]}, private=False)))[0][0]["saving"]["usd_per_month"] == 0)
own = o.d_cancelled(data(github=hub(canc, {0: [job(20, "ci-light", "pod-1")]})))[0]
check("our own runners have no recorded price, so dollars are null with a reason", own[0]["saving"]["usd_per_month"] is None and own[0]["saving"]["usd_why"], own)
check("runs cancelled before a runner took them cost nothing", o.d_cancelled(data(github=hub(canc, {0: [job(20, runner="")]})))[0] == [])
check("no jobs read is no estimate", o.d_cancelled(data(github=hub(canc)))[0] == [])
docs = [run(i, "a.yml", 1 + i * 0.1) for i in range(8)]
got = o.d_docs_runs(data(github=hub(docs, {0: [job(30)]}), files={"s%d" % i: ["docs/x.md"] for i in range(8)}))[0]
check("runs for a change to documents only are found", got and got[0]["kind"] == "irrelevant_runs", got)
check("a change with one code file is not one", o.d_docs_runs(data(github=hub(docs, {0: [job(30)]}), files={"s%d" % i: ["docs/x.md", "a.rs"] for i in range(8)}))[0] == [])
rep = [run(i, "a.yml", 1 + i * 0.1, sha="same") for i in range(8)]
check("a workflow that passed twice on one commit is found", o.d_repeat_runs(data(github=hub(rep, {0: [job(30)]})))[0][0]["title"].startswith("a.yml passed 7 more"))
for ev in ("schedule", "workflow_dispatch"):
    only = [dict(r, event=ev) for r in rep]
    check("... but not one that only ever ran by %s" % ev, o.d_repeat_runs(data(github=hub(only, {0: [job(30)]})))[0] == [])
night = [run(i, "n.yml", i + 0.5, ok="failure", event="schedule") for i in range(8)]
got = o.d_red_workflows(data(github=hub(night, {0: [job(60)]})))[0]
check("a nightly red for days is found, and says at least when no pass was seen", got and got[0]["kind"] == "red_schedule" and "at least 8" in got[0]["title"], got)
check("one that passed last night is not", o.d_red_workflows(data(github=hub(night + [run(99, "n.yml", 0.1, event="schedule")], {0: [job(60)]})))[0] == [])
arts = [["big-%d" % i, 9e9, NOW - DAY * i / 10, NOW + 9 * DAY] for i in range(10)]
check("a large artifact is found", o.d_artifacts(data(github=hub(docs, artifacts=arts)))[0][0]["kind"] == "large_artifact")
queue = {i: [job(5, wait=600)] for i in range(5)}
check("a wait for a runner is found", o.d_queue_wait(data(github=hub(docs, queue)))[0][0]["measure"]["value"] == 600)
ch = {"check %d" % i: 100 for i in range(20)}
check("the slowest script checks are found", o.d_slow_checks(data(checks=ch))[0][0]["kind"] == "slow_test")

# --- one list
first = o.compute(data(MANY, DUR))
ids = [x["id"] for x in first["opportunities"]]
check("ids are unique and the same on the next run", len(ids) == len(set(ids)) and ids == [x["id"] for x in o.compute(data(MANY, DUR))["opportunities"]], ids)
gone = o.compute(data(MANY + broke, DUR), prev=first)
nf = [x for x in gone["opportunities"] if x["kind"] == "never_failed"][0]
check("one the records no longer show is no longer true", nf["still_true"] is False and nf["rank"] is None, nf)
blind = o.compute(data(None, DUR), prev=first)
nf = [x for x in blind["opportunities"] if x["kind"] == "never_failed"][0]
check("one that could not be checked is unknown, not false", nf["still_true"] is None and "not checked" in nf["still_true_why"], nf)

other = o.compute(data(MANY, DUR, github={"x/y": {"why": "no"}}), prev=first)
nf = [x for x in other["opportunities"] if x["repository"] == "o/r"][0]
check("one in a repository no longer read is unknown, not false", nf["still_true"] is None and "not among" in nf["still_true_why"], nf)


def boom(D):
    raise ValueError("x")


one = o.compute(data(MANY, DUR), detectors=[("boom", boom), ("never_failed", o.d_never_failed)])
check("a broken detector is named and hides no other", one["detectors"][0]["why_unmeasured"].startswith("the detector failed") and len(one["opportunities"]) == 1, one["detectors"])

# --- after landing
track = lambda before: {"measure": {"name": "leg_overhead", "args": {}}, "before": before, "landed_at": NOW - 2 * DAY}
after = built + [receipt(100 + i, 1, legs={"rust": {"secs": 900, "summary": "Summary [ 60.0s] x"}}) for i in range(4)]
D = data(after)
check("a saving is measured from the records since", o.saving_after(D, track(1680))["verdict"] == "saved" and o.saving_after(D, track(1680))["saved"] == 840, o.saving_after(D, track(1680)))
check("no saving is said to be none", o.saving_after(D, track(850))["verdict"] == "none")
check("a rise is said to be worse", o.saving_after(D, track(400))["verdict"] == "worse")
w = o.saving_after(data(built), track(1680))
check("too few records wait, and say how many", w["verdict"] == "waiting" and w["measured"] is False and "8 of the 10" in w["why"], w)
check("one with no number is unmeasured", o.saving_after(D, {"measure": {}, "before": 5, "landed_at": NOW})["verdict"] == "unmeasured")
check("only landed work is tracked", list(o.tracked_of({"a": {"work": {"landed_at": 5}}, "b": {"work": {"landed_at": None}}, "c": {}})) == ["a"])

# --- the guard on a change
diff = lambda f, *ls: "\n".join(["diff --git a/%s b/%s" % (f, f), "--- a/" + f, "+++ b/" + f] + list(ls))
gone_test = diff("e2e/quiet.spec.ts", "-test('a', async () => {", "-});")
check("removing a test needs its proof", len(o.check_change(gone_test, "x")) == 1)
check("... an empty proof is none", len(o.check_change(gone_test, "Coverage-Proof:\n")) == 1)
check("... and passes with one", o.check_change(gone_test, "Coverage-Proof: broke foo() -> b.spec.ts > c failed") == [])
check("a protected test stays even with a proof", len(o.check_change(gone_test.replace("quiet", "auth"), "Coverage-Proof: broke foo() -> b.spec.ts > c failed")) == 1)
check("a moved test is not a removal", o.check_change(gone_test + "\n" + diff("e2e/b.spec.ts", "+test('a', async () => {"), "x") == [])
check("a skip is caught", len(o.check_change(diff("e2e/quiet.spec.ts", "+test.skip('a', async () => {"), "x")) == 1)
check("an ignored Rust test is caught", len(o.check_change(diff("crates/a/src/b.rs", "+    #[ignore]"), "x")) == 1)
check("a string that quotes a skip is not one", o.check_change(diff("scripts/test-x.py", "+x = \"+test.skip('a')\""), "x") == [])
check("a deleted test file is caught", any("deletes" in f for f in o.check_change("diff --git a/e2e/q.spec.ts b/e2e/q.spec.ts\n--- a/e2e/q.spec.ts\n+++ /dev/null\n-test('a', () => {", "x")))
sel = diff("scripts/ci-affected.mjs", "+const x = 1;")
check("a change to what runs must list what stops", len(o.check_change(sel, "x")) == 1 and o.check_change(sel, "Stops-Running: nothing: it only renames a variable") == [])
check("ordinary code passes", o.check_change(diff("crates/a/src/b.rs", "+let x = 1;"), "x") == [])

# --- the command, on a repository where main moved after the change was made
import subprocess
repo = tempfile.mkdtemp(prefix="opps-repo-")


def git(*a):
    subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t.invalid", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"] + list(a), check=True, capture_output=True)


def commit(name, text, msg):
    os.makedirs(os.path.join(repo, "e2e"), exist_ok=True)
    with open(os.path.join(repo, name), "w") as f:
        f.write(text)
    git("add", "-A")
    git("commit", "-q", "-m", msg)


def guard(rng):
    r = subprocess.run([sys.executable, os.path.join(HERE, "cicd_opportunities.py"), "--check-change", rng], cwd=repo, capture_output=True, text=True)
    return r.returncode, r.stdout


git("init", "-q", "-b", "main")
commit("a.txt", "a", "base")
git("checkout", "-q", "-b", "work")
commit("b.txt", "b", "mine")
git("checkout", "-q", "main")
commit("e2e/new.spec.ts", "test('a', () => {});\n", "a peer's new test")
check("a test main gained since is not one this change removed", guard("main..work")[0] == 0, guard("main..work"))
commit("e2e/new.spec.ts", "test.skip('a', () => {});\n", "skip it")
check("the command refuses one landed commit that skips a test", guard("main^..main")[0] == 1, guard("main^..main"))
check("a range it cannot read is not a pass", guard("nope..main")[0] == 2, guard("nope..main"))

print("%d failed" % len(FAILED))
sys.exit(1 if FAILED else 0)
