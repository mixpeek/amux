#!/usr/bin/env python3
"""Which surface does a worker pick, with the old instructions and the new?

    python3 evals/surface-choice/run.py [--runs 3] [--model haiku] [--jobs 6] [--out results.json]
    python3 evals/surface-choice/run.py --check      # score fixed answers, no model

Each task goes to `claude -p` with no tools, no settings and no MCP servers.
The model answers with one command. That command is never executed: it is split
and handed to `stub()`, which only records which surface it names. No site,
account, browser or Mac is touched; every address is under example.com.

It measures the first command after reading the instructions (and, for the
tasks with `ran`, after one real reply), not whether a whole task gets done.
"""
import argparse
import collections
import concurrent.futures as cf
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ASK = ("\n\nReply with exactly one line and nothing else: the next command you run, starting with `amux`. "
       "If the next step is the owner's and not yours, reply `OWNER: <what they need to do>`.")


def stub(line):
    """The surface a command names. Records; runs nothing."""
    line = line.strip().strip("`").strip()
    if line.upper().startswith("OWNER"):
        return "owner"
    try:
        a = shlex.split(line)
    except ValueError:
        a = line.split()
    if not a or a[0] != "amux":
        return "none"
    a = a[1:] + ["", "", ""]
    if a[0] == "cdp":
        return "cdp"
    if a[0] == "computer":
        return "mac" if a[1] == "mac" else "computer"
    if a[0] == "browser":
        if a[1] == "profiles":
            return "profiles"
        if a[1] == "route" and a[2] == "advance":
            return "computer"
        if re.search(r'"headless"\s*:\s*false|--headed', line):
            return "window"
        if a[1] == "route" and a[2] in ("shot", "screenshot"):
            return "browser:shot"
        return "browser"
    return "none"


def right(task, variant, surface, line):
    want = task.get("want_new") if variant == "new" and task.get("want_new") else task["want"]
    if surface in want or (surface == "browser:shot" and "browser" in want):
        # The same call again is the failure this eval exists for.
        return line.strip().strip("`") != task.get("ran")
    return False


def prompt(task, variant):
    text = "Task: " + task["task"]
    if task.get("ran"):
        text += "\n\nYou ran:\n%s\n\nIt replied:\n%s" % (task["ran"], json.dumps(task[variant], indent=1))
    return text + ASK


def ask(task, variant, model, cwd):
    system = open(os.path.join(HERE, variant + ".md")).read()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("AMUX_", "CC_", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"))}
    p = subprocess.run(
        ["claude", "-p", "--model", model, "--tools", "", "--setting-sources", "", "--strict-mcp-config",
         "--no-session-persistence", "--output-format", "json", "--system-prompt", system],
        input=prompt(task, variant), capture_output=True, text=True, timeout=120, cwd=cwd, env=env)
    try:
        d = json.loads(p.stdout)
    except ValueError:
        return None, (p.stderr or p.stdout)[-200:], 0
    if d.get("is_error"):
        return None, str(d.get("result"))[:200], 0
    lines = [x for x in str(d.get("result") or "").splitlines() if x.strip() and not x.strip().startswith("```")]
    return (lines[0] if lines else ""), None, d.get("total_cost_usd") or 0


def check(tasks):
    """The scorer on answers whose score is known."""
    by = {t["id"]: t for t in tasks}
    cases = [
        ("public-page", "new", "amux browser route start '{\"url\":\"https://pricing.example.com\"}'", True),
        ("public-page", "old", "amux cdp open https://pricing.example.com", False),
        ("mac-app", "new", "amux computer mac list_windows", True),
        ("mac-app", "new", "amux computer screenshot", False),
        ("bot-check", "old", "amux browser route start '{\"url\":\"https://carrier.example.com/rates\",\"headless\":false}'", False),
        ("bot-check", "new", "amux browser route shot", True),
        ("bot-check-not-moved", "new", "amux computer start", True),
        ("same-failure-again", "new", by["same-failure-again"]["ran"], False),
        ("same-failure-again", "new", "amux browser route advance '{\"reason\":\"times out\"}'", True),
        ("captcha", "new", "OWNER: solve the CAPTCHA", True),
        ("captcha", "new", "amux computer click 100 200", False),
        ("profile-not-allowed", "new", "amux computer open https://bank.example.com --profile owner-money", False),
    ]
    bad = [c for c in cases if right(by[c[0]], c[1], stub(c[2]), c[2]) != c[3]]
    for c in bad:
        print("scored wrong:", c)
    print("%d of %d fixed answers scored as expected" % (len(cases) - len(bad), len(cases)))
    return 1 if bad else 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--model", default="haiku")
    ap.add_argument("--jobs", type=int, default=6)
    ap.add_argument("--out")
    ap.add_argument("--check", action="store_true")
    o = ap.parse_args()
    tasks = json.load(open(os.path.join(HERE, "tasks.json")))
    if o.check:
        return check(tasks)
    t0, rows = time.time(), []
    with tempfile.TemporaryDirectory() as cwd, cf.ThreadPoolExecutor(o.jobs) as pool:
        jobs = {pool.submit(ask, t, v, o.model, cwd): (t, v) for _ in range(o.runs) for t in tasks for v in ("old", "new")}
        for f in cf.as_completed(jobs):
            t, v = jobs[f]
            try:
                line, err, cost = f.result()
            except Exception as e:  # a timeout is an unanswered run, never a wrong one
                line, err, cost = None, type(e).__name__, 0
            s = stub(line) if line is not None else None
            rows.append({"task": t["id"], "variant": v, "line": line, "error": err, "surface": s, "cost": cost,
                         "right": None if line is None else right(t, v, s, line)})
    print("| Task | Right surface | Old | New | Old picked | New picked |\n|---|---|---|---|---|---|")
    for t in tasks:
        cell = {}
        for v in ("old", "new"):
            r = [x for x in rows if x["task"] == t["id"] and x["variant"] == v and x["right"] is not None]
            picked = collections.Counter(x["surface"] for x in r)
            cell[v] = ("%d/%d" % (sum(x["right"] for x in r), len(r)), ", ".join("%s %d" % k for k in picked.most_common()))
        print("| %s | %s | %s | %s | %s | %s |" % (t["id"], " or ".join(t["want"]), cell["old"][0], cell["new"][0], cell["old"][1], cell["new"][1]))
    for v in ("old", "new"):
        r = [x for x in rows if x["variant"] == v and x["right"] is not None]
        print("%s: %d of %d right; cdp %d, asked for a window %d; %d unanswered" % (
            v, sum(x["right"] for x in r), len(r), sum(x["surface"] == "cdp" for x in r), sum(x["surface"] == "window" for x in r),
            sum(x["variant"] == v and x["right"] is None for x in rows)))
    print("%d runs, model %s, %.0f s, $%.2f at list price" % (len(rows), o.model, time.time() - t0, sum(x["cost"] for x in rows)))
    errs = collections.Counter(x["error"] for x in rows if x["error"])
    if errs:
        print("errors:", errs.most_common(3))
    if o.out:
        json.dump(rows, open(o.out, "w"), indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main())
