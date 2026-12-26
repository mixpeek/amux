#!/usr/bin/env python3
"""scripts/ci-checks.py: the shards run all of checks.yml's catalogue, and verify can fail.

Cells:
  1. every plan of the REAL catalogue, 1 to 30 shards, owns each check exactly once
  1b. no check uses an image or a scratch file another check made
  2. a shard keeps running after a failing check, records it, and exits 1
  3. verify passes a complete, green set of results
  4. verify refuses a missing shard, a duplicate, a failure, a foreign name and a wrong total
  5. after a re-run, the newest attempt of a shard is the one judged
  6. the catalogue refuses a step it could not run faithfully (a `uses` or `if`)
  7. verify names slow checks whose recorded timings are wrong, and stays quiet when they are right
  8. a check nobody has timed is planned as a slow one
Exit 0 = all pass.
"""
import json
import os
import re
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "ci-checks.py")
fails = 0


def check(label, got, want):
    global fails
    ok = got == want
    print(("ok   " if ok else "FAIL ") + label + ("" if ok else f": got {got!r}, want {want!r}"))
    fails += 0 if ok else 1


def cc(args, root=None):
    env = dict(os.environ)
    env.pop("GITHUB_ACTIONS", None)
    env.pop("GITHUB_RUN_ATTEMPT", None)
    if root:
        env["CI_CHECKS_ROOT"] = root
    return subprocess.run([sys.executable, SCRIPT] + args, env=env, capture_output=True, text=True)


def fake_root(steps, shards):
    root = tempfile.mkdtemp()
    os.makedirs(os.path.join(root, ".github", "workflows"))
    os.makedirs(os.path.join(root, "scripts"))
    import yaml
    wf = {"jobs": {"shard": {"strategy": {"matrix": {"shard": list(range(1, shards + 1))}}},
                   "catalogue": {"if": False, "steps": steps}}}
    with open(os.path.join(root, ".github", "workflows", "checks.yml"), "w") as f:
        yaml.safe_dump(wf, f)
    return root


# 1. the real catalogue
names = None
for n in range(1, 31):
    r = cc(["plan", str(n)])
    plan = json.loads(r.stdout)
    owned = [c for b in plan for c in b["checks"]]
    if names is None:
        names = owned
    if len(owned) != len(set(owned)) or set(owned) != set(names) or len(plan) != n:
        check(f"plan of {n} shards owns each check once", False, True)
        break
else:
    check(f"plans of 1..30 shards each own all {len(names)} catalogue checks exactly once", True, True)

# 1b. no check leans on another: shards run steps on different machines. Four Cloud server
# checks ran an image a fifth step built, and were red (exit 125) wherever it was not (12-25).
def leaning(steps):
    """[(what, the step that makes it, a step that only uses it)]: an image one step builds with
    `docker build -t`, or a $RUNNER_TEMP path one step writes, named in another."""
    makes, found = {}, []
    for s in steps:
        for m in re.findall(r"docker build\b[^\n]*?(?:-t|--tag)[ =]([\w./:-]+)", s["run"]):
            makes.setdefault(m, s["name"])
        for m in re.findall(r"(?:-o|>|mkdir(?: -p)?) ?\"?\$\{?RUNNER_TEMP\}?/([\w.-]+)", s["run"]):
            makes.setdefault(m, s["name"])
    for what, maker in makes.items():
        found += [(what, maker, s["name"]) for s in steps
                  if s["name"] != maker and re.search(r"(?<![\w-])%s(?![\w-])" % re.escape(what), s["run"])]
    return found


import yaml
with open(os.path.join(os.path.dirname(HERE), ".github", "workflows", "checks.yml")) as f:
    check("no catalogue check uses what another one made", leaning(yaml.safe_load(f)["jobs"]["catalogue"]["steps"]), [])
check("and one that did is named", leaning([{"name": "build", "run": "docker build -q -t my-test ."},
                                            {"name": "use", "run": "docker run --rm my-test bash x.sh"}]), [("my-test", "build", "use")])

# 2. a shard runs on past a failure
steps = [{"name": "a passes", "run": "true"},
         {"name": "b fails", "run": "echo boom; exit 3"},
         {"name": "c passes", "run": "echo fine"}]
root = fake_root(steps, 1)
out = os.path.join(root, "r1.json")
r = cc(["run", "1/1", "--out", out], root)
check("a shard with a failing check exits 1", r.returncode, 1)
doc = json.load(open(out))
check("every check in the shard still ran", [x["name"] for x in doc["results"]], ["a passes", "b fails", "c passes"])
check("the failure is recorded with its exit code", [x["rc"] for x in doc["results"]], [0, 3, 0])
r = cc(["run", "1/2", "--out", out], root)
check("a shard count the matrix does not have is refused", r.returncode != 0, True)

# 3-5. verify
steps = [{"name": f"c{i}", "run": "true"} for i in range(6)]
root = fake_root(steps, 3)


def results(dirname, docs):
    d = os.path.join(root, dirname)
    os.makedirs(d, exist_ok=True)
    for i, x in enumerate(docs):
        sub = os.path.join(d, f"checks-shard-{x['shard']}-attempt-{x.get('attempt', 1)}")
        os.makedirs(sub, exist_ok=True)
        json.dump(x, open(os.path.join(sub, f"s{i}.json"), "w"))
    return d


def shard(k, names, rc=0, total=3, attempt=1):
    return {"shard": k, "total": total, "attempt": attempt, "seconds": 1,
            "results": [{"name": n, "rc": rc, "seconds": 1} for n in names]}


good = [shard(1, ["c0", "c1"]), shard(2, ["c2", "c3"]), shard(3, ["c4", "c5"])]
check("verify passes a complete green set", cc(["verify", results("good", good)], root).returncode, 0)
bad_cases = {
    "a missing shard": good[:2],
    "a duplicate check": [good[0], shard(2, ["c2", "c3", "c0"]), good[2]],
    "a failed check": [good[0], good[1], shard(3, ["c4", "c5"], rc=1)],
    "a name not in the catalogue": [good[0], good[1], shard(3, ["c4", "c5", "zz"])],
    "a result from another shard count": [good[0], good[1], shard(3, ["c4", "c5"], total=4)],
}
for label, docs in bad_cases.items():
    r = cc(["verify", results(label.replace(" ", "_"), docs)], root)
    check(f"verify refuses {label}", r.returncode, 1)
rerun = good[:2] + [shard(3, ["c4", "c5"], rc=1, attempt=1), shard(3, ["c4", "c5"], attempt=2)]
check("a green re-run of a red shard is the result judged", cc(["verify", results("rerun", rerun)], root).returncode, 0)
rerun_red = good[:2] + [shard(3, ["c4", "c5"], attempt=1), shard(3, ["c4", "c5"], rc=1, attempt=2)]
check("a red re-run of a green shard is the result judged", cc(["verify", results("rerun_red", rerun_red)], root).returncode, 1)
r = cc(["verify", os.path.join(root, "nothing-here")], root)
check("verify with no results at all is red and says unmeasured", (r.returncode, "measured=false" in r.stdout), (1, True))

# 6. a step the runner cannot run faithfully
root = fake_root([{"name": "x", "run": "true", "if": "always()"}], 1)
r = cc(["plan", "1"], root)
check("a catalogue step with `if` is refused", r.returncode != 0 and "exactly `name` and `run`" in r.stderr, True)

# 7. stale timings: a warning, never a failure
def timed(seconds, recorded):
    root = fake_root([{"name": "slow", "run": "true"}, {"name": "quick", "run": "true"}], 1)
    json.dump({"seconds": recorded}, open(os.path.join(root, "scripts", "ci-checks-durations.json"), "w"))
    d = os.path.join(root, "res")
    os.makedirs(d)
    json.dump({"shard": 1, "total": 1, "attempt": 1, "seconds": seconds + 1, "results": [
        {"name": "slow", "rc": 0, "seconds": seconds}, {"name": "quick", "rc": 0, "seconds": 1}]},
        open(os.path.join(d, "s.json"), "w"))
    r = cc(["verify", d], root)
    return r.returncode, "WARN" in r.stdout, "stale_timings=1" in r.stdout


check("a check 9x slower than recorded is named, and the run still passes", timed(619, {"slow": 65, "quick": 1}), (0, True, True))
check("a slow check with no recorded time is named", timed(80, {"quick": 1}), (0, True, True))
check("right timings are quiet", timed(80, {"slow": 70, "quick": 1}), (0, False, False))
check("a quick check that doubled is not worth a warning", timed(8, {"slow": 2, "quick": 1}), (0, False, False))

# 8. an untimed check is planned at the 90th percentile, not the median
root = fake_root([{"name": f"c{i}", "run": "true"} for i in range(11)], 2)
json.dump({"seconds": {f"c{i}": (100 if i == 9 else 1) for i in range(10)}},
          open(os.path.join(root, "scripts", "ci-checks-durations.json"), "w"))
shards = json.loads(cc(["plan", "2"], root).stdout)
home = {c: b["shard"] for b in shards for c in b["checks"]}
check("an untimed check does not join the shard that holds the longest one", home["c10"] != home["c9"], True)

print(f"verdict=test_ci_checks failures={fails} measured=true")
sys.exit(1 if fails else 0)
