#!/usr/bin/env python3
"""main-review-sweep.py reviews each commit on main nobody reviewed, once, and
tells its author what it found. Runs the shipped script and the shipped
land_review.py against a temp repo, a stub model and a stub `amux send`."""
import json
import os
import stat
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
fails = 0


def check(name, ok, detail=""):
    global fails
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else ": %s" % str(detail)[:900]))
    fails += 0 if ok else 1


with tempfile.TemporaryDirectory(prefix="review-sweep.") as d:
    home, repo, bin_ = (os.path.join(d, x) for x in ("home", "repo", "bin"))
    for p in (home, repo, bin_):
        os.makedirs(p)
    calls, sent = os.path.join(d, "calls"), os.path.join(d, "sent")

    def script(name, body):
        p = os.path.join(bin_, name)
        with open(p, "w") as f:
            f.write("#!%s\n%s" % (sys.executable, body))
        os.chmod(p, os.stat(p).st_mode | stat.S_IEXEC)
        return p

    # The stub model: logs each call; finds a problem in any commit whose diff
    # adds BADLINE; a file named `broken` makes it answer nothing.
    model = script("claude", """
import json, os, re, sys
open(%r, "a").write("call\\n")
if os.path.exists(%r): sys.exit(1)
if os.path.exists(%r):
    import time; time.sleep(60)
prompt, schema = sys.argv[sys.argv.index("-p") + 1], json.loads(sys.argv[sys.argv.index("--json-schema") + 1])
if "findings" in schema["properties"]:
    out = {"findings": [{"file": "bad.py", "line": 1, "severity": "important", "title": "asks the owner to pick a colour",
        "failure_scenario": "a worker picking a colour stops", "bug_class": "in-the-way"}] if "BADLINE" in prompt else [], "summary": "s"}
else:
    out = {"votes": [{"id": i, "verdict": "real", "why": "yes"} for i in re.findall(r"^- id (\\S+):", prompt, re.M)]}
print(json.dumps({"total_cost_usd": 0, "structured_output": out}))
""" % (calls, os.path.join(d, "broken"), os.path.join(d, "slow")))
    # The stub send refuses a lane called `gone`, as amux does.
    send = script("send", "import sys\nif sys.argv[1] == 'gone': sys.exit(1)\nopen(%r, 'a').write(sys.argv[1] + '|' + sys.stdin.read() + '\\n')\n" % sent)
    env = dict(os.environ, AMUX_HOME=home, HOME=home, AMUX_LAND_REVIEW_CLAUDE=model, AMUX_REVIEW_SWEEP_SEND=send,
               GIT_CONFIG_GLOBAL="/dev/null", GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    env["AMUX_LAND_GATE_HOME"] = os.path.join(home, "land-gate")   # never the real receipts or state

    def git(*a, stdin=None):
        return subprocess.run(["git", "-C", repo, *a], input=stdin, env=env, capture_output=True, text=True, check=True).stdout

    def commit(name, text, msg):
        with open(os.path.join(repo, name), "w") as f:
            f.write(text)
        git("add", name)
        git("commit", "-qm", msg)
        return git("rev-parse", "HEAD").strip()

    def sweep(*a, **e):
        r = subprocess.run([sys.executable, os.path.join(HERE, "main-review-sweep.py"), "--repo", repo, "--ref", "main", *a],
                           env=dict(env, **e), capture_output=True, text=True)
        return r.returncode, r.stdout + r.stderr

    def lines(p):
        return open(p).read().splitlines() if os.path.exists(p) else []

    git("init", "-qb", "main")
    commit("REVIEW.md", "rubric\n", "base\n\nAmux-Session: lane-a")
    good = commit("good.py", "x = 1\n", "feat: gated\n\nAmux-Session: lane-a")
    os.makedirs(os.path.join(home, "land-gate", "receipts"))

    def receipt(sha, verdict):
        p = git("patch-id", "--stable", stdin=git("show", sha)).split()[0]
        with open(os.path.join(home, "land-gate", "receipts", sha + ".json"), "w") as f:
            json.dump({"patch_id": p, "commit_patch_ids": [p], "pass": False, "legs": {"review": {"verdict": verdict}}}, f)

    receipt(good, "review_pass")
    receipt(git("rev-parse", "HEAD~1").strip(), "review_pass")

    rc, out = sweep()
    check("a reviewed commit costs no model call", rc == 0 and "already_reviewed=2 reviewed_now=0" in out and not lines(calls), out)

    bad = commit("bad.py", "BADLINE = 1\n", "feat: pushed past the gate\n\nAmux-Session: lane-b")
    skipped = commit("skip.py", "y = 2\n", "feat: gate skipped its review\n\nAmux-Session: lane-a")
    receipt(skipped, "review_skipped")
    rc, out = sweep("--dry-run")
    check("a dry run finds both and reviews neither", "already_reviewed=2 reviewed_now=0" in out and not lines(calls), out)
    rc, out = sweep()
    check("an unreviewed commit and a skipped review are both reviewed", rc == 0 and "reviewed_now=2" in out, out)
    msg = "\n".join(lines(sent))
    check("the finding goes to the commit's author, once", msg.startswith("lane-b|") and msg.count("lane-") == 1
          and bad[:9] in msg and "asks the owner to pick a colour" in msg, msg or out)
    n = len(lines(calls))
    rc, out = sweep()
    check("a second run reviews nothing again", "reviewed_now=0" in out and len(lines(calls)) == n, out)

    for i in range(3):
        commit("m%d.py" % i, "z = %d\n" % i, "feat: m%d\n\nAmux-Session: lane-a" % i)
    rc, out = sweep(AMUX_REVIEW_SWEEP_MAX="2")
    check("a run takes its limit and counts the rest", "reviewed_now=2" in out and "deferred=1" in out, out)
    rc, out = sweep(AMUX_REVIEW_SWEEP_MAX="2")
    check("the next run takes what was deferred", "reviewed_now=1" in out and "deferred=0" in out, out)

    commit("late.py", "w = 1\n", "feat: late\n\nAmux-Session: lane-a")
    open(os.path.join(d, "broken"), "w").close()
    rc, out = sweep()
    check("a review that did not run is said, not passed", rc == 1 and "verdict=review_sweep_unmeasured" in out, out)
    os.remove(os.path.join(d, "broken"))
    rc, out = sweep()
    check("and it is tried again", rc == 0 and "reviewed_now=1" in out, out)

    # A review that is killed counts as a try, so it cannot hold the line.
    def killed():
        p = subprocess.Popen([sys.executable, os.path.join(HERE, "main-review-sweep.py"), "--repo", repo, "--ref", "main"],
                             env=dict(env, AMUX_REVIEW_SWEEP_MAX="1"), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
        before, t = len(lines(calls)), time.time()
        while len(lines(calls)) == before and time.time() - t < 60:
            time.sleep(0.1)
        busy = sweep()[1] if killed.first else ""
        killed.first = False
        try:
            os.killpg(p.pid, 9)
        except OSError:
            pass   # it had already ended
        p.wait()
        return busy
    killed.first = True
    stuck = commit("big.py", "v = 1\n", "feat: a review that never ends\n\nAmux-Session: lane-a")
    commit("next.py", "u = 1\n", "feat: behind it\n\nAmux-Session: lane-a")
    open(os.path.join(d, "slow"), "w").close()
    busy = [killed() for _ in range(3)][0]
    check("a second sweep beside a running one stops and says so", "verdict=review_sweep_busy" in busy and "reviewed_now" not in busy, busy)
    os.remove(os.path.join(d, "slow"))
    rc, out = sweep(AMUX_REVIEW_SWEEP_MAX="1")
    check("a review killed three times is given up, and the next commit gets its turn",
          rc == 0 and "commit=%s verdict=review_sweep_gave_up tries=3" % stuck[:9] in out and "reviewed_now=1" in out and "gave_up=1" in out, out)

    # A finding whose author has no worker name, or cannot be reached.
    for i, who in enumerate(("(human)", "gone")):
        del_before = len(lines(sent))
        commit("bad.py", "BADLINE = %d\n" % (i + 2), "feat: by %s\n\nAmux-Session: %s" % (who, who))
        rc, out = sweep(AMUX_REVIEW_SWEEP_FALLBACK="keeper")
        new = "\n".join(lines(sent)[del_before:])
        check("a finding for %s goes to the fallback" % who, new.startswith("keeper|") and "told=keeper" in out and "untold=0" in out, new or out)
    commit("bad.py", "BADLINE = 9\n", "feat: nobody\n\nAmux-Session: (human)")
    rc, out = sweep()
    check("with no fallback it is counted as told to nobody", "told=nobody" in out and "untold=1" in out, out)

    rc, out = sweep("--ref", "no-such-ref")
    check("an unreadable main is unmeasured, never clean", rc == 1 and "measured=false" in out and "clean" not in out, out)

print("test-main-review-sweep: " + ("all checks passed" if not fails else "FAILED (%d)" % fails))
sys.exit(1 if fails else 0)
