#!/usr/bin/env python3
"""The CI/CD audit against a made-up ~/.amux and repository with known answers, then with one
source broken at a time: a figure whose source is gone must read unmeasured (null), never 0.

    python3 scripts/test-cicd-audit.py
"""
import importlib.util
import json
import os
import shutil
import subprocess
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
NOW = float(int(time.time()))
TAG = "4b823636f28872d9"
utc = lambda t: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))
loc = lambda t: time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(t))
fails = []


def ok(what, got, want):
    if got != want:
        fails.append(what)
    print("%s %s%s" % ("PASS" if got == want else "FAIL", what, "" if got == want else ": got %r, want %r" % (got, want)))


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def git(repo, *a, at=None):
    env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
    for k in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
        env.pop(k, None)
    if at:
        env.update(GIT_COMMITTER_DATE="%d +0000" % at, GIT_AUTHOR_DATE="%d +0000" % at)
    return subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, env=env,
                          capture_output=True, text=True).stdout.strip()


def build(root):
    """Six lands an hour apart in the window (land to live 400 s) and six in the days before (200 s)."""
    home, repo = os.path.join(root, "home"), os.path.join(root, "repo")
    os.makedirs(repo)
    git(repo, "init", "-q")
    land, deploys, gate, builder, runs = [], [], [], [], []
    for i in range(12):
        new = i >= 6
        done = NOW - 3600 * (12 - i) if new else NOW - 86400 * (7.5 - i)
        gate_s, live_s, wait = (300, 100, 50) if new else (120, 80, 20)
        git(repo, "commit", "-q", "--allow-empty", "-m", "c%d\n\nAmux-Session: w%d" % (i, i), at=done - 5)
        sha = git(repo, "rev-parse", "HEAD")
        land.append("%s w%d verdict=land_timeline outcome=landed rc=0 sha=%s gate_s=%d enqueue_s=0 queued_s=0 lease_wait_s=7 "
                    "compose_s=0 push_s=0 total_s=%d [%s]" % (utc(done), i, sha[:9], gate_s, gate_s, TAG))
        # Another repository's land in the same log is not amux's.
        land.append("%s x verdict=land_timeline outcome=landed rc=0 sha=%s gate_s=1 lease_wait_s=9999 total_s=9999 [%s]" % (
            utc(done), "f" * 9, "0" * 16))
        deploys.append(json.dumps({"sha": sha, "at": done + live_s, "from_push_s": live_s, "kind": "compiled"}))
        patch, secs = "%012x" % (i + 1) + "0" * 28, gate_s - wait
        gate += ["%s land_gate verdict=land_gate_pass head=x patch_id=%s secs=%d lane=w%d" % (loc(done), patch[:12], secs, i),
                 "%s land_gate verdict=pre_push_receipt_ok commits=1 lane=w%d" % (loc(done), i)]
        legs = {"load": {"verdict": "load_ok"}, "rust": {"verdict": "rust_pass", "secs": 100, "summary": "Summary [  40.0s] 9 tests run"},
                "review": {"verdict": "review_pass", "secs": 30, "cost_usd": 0.5}, "e2e": {"verdict": "e2e_pass", "secs": 20}}
        if i == 11:   # a pool gate: its legs are inside `pool`, and its verdict carries no nextest summary
            legs = {"load": {"verdict": "load_ci_line"}, "pool": {"verdict": "pool_pass", "secs": 200, "legs": {"rust": {"secs": 180}}},
                    "rust": {"verdict": "rust_skipped"}, "e2e": {"verdict": "e2e_skipped"}}
        write(os.path.join(home, "land-gate", "receipts", patch + ".json"), json.dumps(
            {"patch_id": patch, "composed": sha, "at": done, "secs": secs, "legs": legs, "pass": True, "lane": "w%d" % i}))
        builder += ["== %s PREBUILD %s started jobs=1" % (loc(done + 10).replace("T", " "), sha),
                    "== !! ACTIVATION AUTHORITY LOCAL GATE %s green in 30s (x)" % sha,
                    "== %s building %s (trigger: x)" % (loc(done + 15).replace("T", " "), sha), "== deploy build elapsed_s=60 ok=1 jobs=1",
                    "== ACTIVATION HEALTHY sha=%s after 4s verdict=activation_healthy" % sha]
        runs.append({"databaseId": i, "createdAt": utc(done - 200), "checkSuite": {
            "status": "COMPLETED", "conclusion": "CANCELLED" if i == 11 else "SUCCESS",
            "checkRuns": {"nodes": [{"name": "land", "startedAt": utc(done - 110), "completedAt": utc(done - 10)}]}}})
    # A commit pushed without `amux land`, and not live yet: no number, and it says so.
    git(repo, "commit", "-q", "--allow-empty", "-m", "direct", at=NOW - 60)
    git(repo, "update-ref", "refs/remotes/origin/main", "HEAD")
    t = NOW - 5000
    gate += ["%s land_gate verdict=land_pool_check result=fail id=a attempt=0 secs=9 lane=w1" % loc(t),
             "%s land_gate verdict=land_pool_check result=pass id=b attempt=1 secs=9 lane=w1" % loc(t + 5),
             "%s land_gate verdict=land_pool_round batch=4 left_out=0 decided=4 probes=2 lane=w1" % loc(t + 9),
             # The same change gated again while its first gate still ran.
             "%s land_gate verdict=land_gate_fail head=x patch_id=%s secs=400 lane=w11" % (loc(NOW - 3500), "%012x" % 12)]
    write(os.path.join(home, "logs", "land.log.1"), "")
    write(os.path.join(home, "logs", "land.log"), "\n".join(land) + "\n")
    write(os.path.join(home, "logs", "land-gate.log"), "\n".join(gate) + "\n")
    write(os.path.join(home, "logs", "rust-auto-build.log"), "\n".join(builder) + "\n")
    write(os.path.join(home, "deploy-latency.jsonl"), "\n".join(deploys) + "\n")
    for line in ("land-gate", "land-gate-ci", "land-gate-light"):
        os.makedirs(os.path.join(home, "locks", line))
    write(os.path.join(home, "locks", "land-gate", "slot-1", "owner"), "%d w9 %d\n" % (os.getpid(), NOW - 500))
    write(os.path.join(home, "locks", "land-gate", "slot-1", "ci-wait-pool-1"), "1")
    os.utime(os.path.join(home, "locks", "land-gate", "slot-1", "ci-wait-pool-1"), (NOW - 100, NOW - 100))
    write(os.path.join(home, "locks", "land-gate", "wait-%012d-%d" % (NOW - 300, os.getpid())), "x")
    write(os.path.join(home, "land-ci", "pool", "req", "1-1-a"), json.dumps({"lane": "w9", "pid": os.getpid(), "at": NOW - 90}))
    return home, repo, runs


def audit(root, runs):
    os.environ.update(AMUX_HOME=os.path.join(root, "home"), AMUX_AUDIT_REPO=os.path.join(root, "repo"))
    spec = importlib.util.spec_from_file_location("cicd_audit", os.path.join(HERE, "cicd-audit.py"))
    a = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(a)
    a.gh_runs = lambda: runs
    a.load_runs.__defaults__ = (True, a.gh_runs)
    src = a.collect(NOW)
    return a, src, a.build_metrics(NOW, 24, src)


def main():
    top = tempfile.mkdtemp(prefix="cicd-audit-test-")
    try:
        good = os.path.join(top, "good")
        _, _, nodes = build(good)
        # The broken cases copy this one: a second build is 26 git processes.
        clean = os.path.join(top, "clean")
        shutil.copytree(good, clean)
        a, src, m = audit(good, (nodes, ""))
        e = m["land_to_live"]
        ok("land to live joins each commit's own land and deploy", (e["p50"], e["p90"], e["p95"], e["n"]), (400, 400, 400, 6))
        ok("a commit with no land start is considered, counted and gives no number",
           (e["n_considered"], e["commits_without_a_land_start"], e["landed_not_yet_live"]), (7, 1, 1))
        ok("twice the week before is a regression", (e["regression"]["verdict"], e["regression"]["ratio"]), ("regressed", 2.0))
        ok("the baseline says how many of its days have records", e["baseline"]["covers_days"], 6.5)
        few = a.Metrics(NOW, 24)
        few.dist("x", "x", [(NOW - 9, 100 if i < 6 else None) for i in range(20)] + [(NOW - 2 * 86400, 900)] * 9, "", "", "")
        few.dist("y", "y", [(NOW - 9, 900 if i < 6 else None) for i in range(20)] + [(NOW - 2 * 86400, 100)] * 9, "", "", "")
        ok("a faster median over a third of the records is no improvement, a slower one is still a regression",
           (few.out["x"]["regression"]["verdict"], few.out["y"]["regression"]["verdict"]), ("unmeasured", "regressed"))
        ok("another repository's lands stay out", m["line_wait.main-lease"]["max"], 7)
        ok("line wait is the land's gate time minus the gate's own", (m["line_wait.land-gate"]["p50"], m["line_wait.land-gate"]["n"]), (50, 5))
        ok("a gate in the ci line is counted there", m["line_wait.land-gate-ci"]["n"], 1)
        ok("the wait no leg accounts for", m["gate_unattributed"]["p50"], 100)
        ok("a pool gate's rust leg counts as rust", (m["leg.rust"]["n"], m["leg.rust"]["max"]), (6, 180))
        ok("compile and test seconds come apart", (m["rust_test"]["p50"], m["rust_build"]["p50"]), (40, 60))
        ok("a pool leg with no summary is counted", (m["rust_test"]["n"], m["rust_test"]["n_considered"], m["rust_test"]["pool_legs_without_a_summary"]), (5, 6, 1))
        ok("run queue and provisioning time", (m["run_queue"]["p50"], m["runner_provisioning"]["p50"]), (90, 90))
        ok("cancelled runs", (m["cancel_rate"]["count"], m["cancel_rate"]["n"]), (1, 6))
        ok("a round with a red check is red", (m["pool_round_red_rate"]["value"], m["pool_probes"]["p50"], m["pool_batch"]["p50"]), (1.0, 2, 4))
        ok("resubmitted checks", m["resubmit_rate"]["value"], 0.5)
        ok("retries and overlapping gates", (m["retry_rate"]["count"], m["duplicate_land_rate"]["count"]), (1, 1))
        ok("deploy stages", [m["deploy." + k]["p50"] for k in ("notice", "local_gate", "build", "health", "total")], [10, 30, 60, 4, 90])
        ok("runner cost: 6 runs of 100 s over 6 lands", m["runner_cost_per_land"]["value"], round(100 / 3600 * 0.17, 3))
        ok("a real zero is measured", (m["gone_rate"]["measured"], m["line_wait.main-queue"]["p50"], m["line_wait.main-queue"]["measured"]), (False, 0, True))
        ok("a metric whose log line does not exist yet says which", "gate_started=" in m["gate_to_live"]["why_unmeasured"], True)
        h = src["holders"]["land-gate"]
        ok("a holder's worker, stage, age and last progress",
           [(x["worker"], x["stage"], x["age_s"], x["last_progress_s_ago"], x["alive"]) for x in h["holders"]],
           [("w9", "waiting for the runner pool", 500, 100, True)])
        ok("the line's waiters", (h["waiting"], h["oldest_wait_s"]), (1, 300))
        lg = a.land_gate(NOW - 86400)
        ok("land_gate keeps its keys", {"measured", "why_unmeasured", "n_considered", "unreadable", "p50_s", "p90_s", "max_s", "passed",
                                        "under_120_s", "legs_p50_s", "legs_n"} <= set(lg), True)
        ok("the slowest leg is by total time", next(iter(lg["legs_total_s"])), "rust")

        # The three log fields the audit asks for, once something writes them.
        rich = os.path.join(top, "rich")
        shutil.copytree(clean, rich)
        with open(os.path.join(rich, "home", "logs", "land-gate.log"), "a") as f:
            f.write("%s land_gate verdict=land_gate_slot_waited line=land-gate-ci waited_s=77 place=1 slot=slot-1 lane=w8\n" % loc(NOW - 50))
            f.write("%s land_gate verdict=pre_push_receipt_ok commits=1 lane=w11 head=%s gate_started=%d\n" % (
                loc(NOW - 3600), src["deploys"][-1]["sha"], NOW - 3900))
        p11 = os.path.join(rich, "home", "land-gate", "receipts", "%012x" % 12 + "0" * 28 + ".json")
        with open(p11) as f:
            d11 = json.load(f)
        d11["legs"]["pool"]["legs"]["rust"]["summary"] = "Summary [ 47.1s] 9 tests run"
        write(p11, json.dumps(d11))
        _, _, x = audit(rich, (nodes, ""))
        ok("a logged slot wait replaces the derived one", (x["line_wait.land-gate-ci"]["p50"], x["line_wait.land-gate-ci"]["estimate"]), (77, False))
        ok("a push that names its gate's start is timed to live", x["gate_to_live"]["p50"], 400)
        ok("a pool leg's summary splits it", (x["rust_test"]["n"], x["rust_test"]["pool_legs_without_a_summary"]), (6, 0))

        # One source gone at a time: what stood on it is null with a reason, and the rest still reads.
        H = lambda r, *p: os.path.join(r, "home", *p)
        cases = [
            ("land.log", lambda r: os.remove(H(r, "logs", "land.log")), ["land_to_live", "land_total", "line_wait.main-lease"], "gate"),
            ("deploy-latency.jsonl", lambda r: os.remove(H(r, "deploy-latency.jsonl")), ["land_to_live", "main_to_live", "deploy.build"], "land_total"),
            ("land-gate.log", lambda r: os.remove(H(r, "logs", "land-gate.log")),
             ["retry_rate", "resubmit_rate", "pool_check_red_rate", "landed_per_hour", "arrivals_per_hour"], "land_to_live"),
            ("receipts", lambda r: shutil.rmtree(H(r, "land-gate", "receipts")), ["gate", "gate_unattributed", "leg.rust", "rust_test"], "land_to_live"),
            ("the builder's log", lambda r: os.remove(H(r, "logs", "rust-auto-build.log")), ["deploy.build", "deploy.health"], "land_to_live"),
            ("the repository", lambda r: shutil.rmtree(os.path.join(r, "repo")), ["land_to_live", "land_total"], "gate"),
            ("GitHub", None, ["run_queue", "runner_provisioning", "runner_utilization", "cancel_rate", "runner_cost_per_land"], "land_to_live"),
        ]
        for i, (what, smash, gone, stands) in enumerate(cases):
            r = os.path.join(top, "c%d" % i)
            shutil.copytree(clean, r)
            if smash:
                smash(r)
            _, s2, b = audit(r, (nodes, "") if smash else (None, "the land.yml run list failed: x"))
            for k in gone:
                v = b[k]
                ok("without %s, %s is unmeasured and null" % (what, k),
                   (v["measured"], bool(v["why_unmeasured"]), v.get("p50", v.get("value")), v["regression"]["verdict"] in ("unmeasured", "not_judged")),
                   (False, True, None, True))
            ok("without %s, %s still reads" % (what, stands), b[stands]["measured"], True)
            if what == "GitHub":
                ok("without GitHub the pool's running checks are unknown, never none", s2["holders"]["runner-pool"]["holders"], None)

        # The whole script, server and GitHub away: exits 0, writes the report, keeps the old keys.
        env = dict(os.environ, AMUX_HOME=H(good), AMUX_AUDIT_REPO=os.path.join(good, "repo"), PATH=os.path.join(top, "nobin") + ":/usr/bin:/bin")
        write(os.path.join(top, "nobin", "amux"), "#!/bin/sh\nexit 1\n")
        os.chmod(os.path.join(top, "nobin", "amux"), 0o755)
        shutil.rmtree(H(good, "cicd-audit"), ignore_errors=True)
        r = subprocess.run(["python3", os.path.join(HERE, "cicd-audit.py"), "--no-github"], capture_output=True, text=True, env=env)
        ok("the script runs: " + r.stderr.strip()[-200:], r.returncode, 0)
        with open(H(good, "cicd-audit", "latest.json")) as f:
            d = json.load(f)
        ok("latest.json keeps every key it had", {"at", "window_h", "budget_s", "measured", "why_unmeasured", "end_to_end_p50_s_estimate",
           "over_budget", "land_gate", "push_to_live", "slowest_land_leg", "audit_ms"} <= set(d), True)
        ok("the joined figure stands without the server, the estimate does not", (d["end_to_end_p50_s"], d["end_to_end_p50_s_estimate"], d["over_budget"]), (400, None, True))
        ok("the summary says unmeasured in words", "run_queue                      unmeasured (--no-github)" in r.stdout, True)
    finally:
        shutil.rmtree(top, ignore_errors=True)
    print("%d failed" % len(fails))
    return 1 if fails else 0


if __name__ == "__main__":
    raise SystemExit(main())
