#!/usr/bin/env python3
"""amux CI/CD audit: is a change live within two minutes, end to end?

Owner, 2026-12-13: "a worker to have a recurring audit of amux CI/CD, make it
fast and keep it under two minutes end to end".

END TO END is measured per landed commit: the start of `amux land` (its
verdict=land_timeline line in ~/.amux/logs/land.log) to the first healthy
activation of a build that contains the commit (~/.amux/deploy-latency.jsonl,
joined through git ancestry). The older figure, land gate p50 + push to live
p50, adds two medians of two populations; it is still reported, as an estimate.

Every metric in the report's `metrics` says how many records it is over
(`n_considered`), how many gave a number (`n`), and `measured` with
`why_unmeasured`. A value that was not measured is null, never 0. Each is
compared with the previous 7 days (`regression`), with the threshold stated.
What each metric means and where it comes from: docs/design/cicd-two-minutes.md,
"Metrics".

Usage:
  scripts/cicd-audit.py                 report, write ~/.amux/cicd-audit/, exit 0
  scripts/cicd-audit.py --when-over     exit 0 ONLY when over budget (a schedule's
                                        `when` gate: the worker wakes when there is
                                        something to fix, or the server's timings
                                        could not be read), 1 otherwise
Options: --hours N (window, default 24), --budget-s N (default 120), --json,
--no-github (skip the one land.yml call; its metrics read unmeasured).
No model. The network is the local server and one GitHub call, kept 10 minutes.
A schedule runs this file from a temporary copy, so it imports nothing beside it.
"""
import argparse
import calendar
import glob
import json
import os
import re
import ssl
import subprocess
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

HOME = os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux")
RECEIPTS = os.path.join(HOME, "land-gate", "receipts")
OUT = os.path.join(HOME, "cicd-audit")
REPO = os.environ.get("AMUX_AUDIT_REPO") or os.path.expanduser("~/Dev/amux")
DAY = 86400.0
BASELINE_DAYS = 7
MIN_N = 5                   # fewer records than this on either side gives no regression verdict
WORSE, BETTER = 1.25, 0.80  # current / baseline
FLOOR = {"s": 10.0, "ratio": 0.05, "per_hour": 0.25, "count": 0.5, "usd": 0.05}
RUNS_TTL_S = 600
RUNNER_USD_H = 0.17         # c3d-standard-16 spot, approximate
# GitHub's node id of .github/workflows/land.yml in mixpeek/amux.
LAND_WORKFLOW_NODE = "W_kwDORTJIs84bxwx9"
LINES = ("land-gate", "land-gate-ci", "land-gate-light")


def pct(xs, p):
    if not xs:
        return None
    xs = sorted(xs)
    k = max(0, min(len(xs) - 1, int(round(p / 100 * (len(xs) - 1)))))
    return round(xs[k], 1)


def num(x):
    return x if isinstance(x, (int, float)) and not isinstance(x, bool) else None


def server_url():
    try:
        return subprocess.run(["amux", "url"], capture_output=True, text=True, timeout=10).stdout.strip()
    except Exception:
        return ""


def push_to_live(url):
    if not url:
        return None, "no server url (amux url printed nothing)"
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    try:
        with urllib.request.urlopen(url + "/api/pull", context=ctx, timeout=8) as r:
            d = json.load(r)
    except Exception as e:  # reported, never swallowed: the report says unmeasured and why
        return None, "GET /api/pull failed: %s" % e
    p = d.get("push_to_live") or {}
    if not p.get("measured"):
        return None, "the server did not measure push_to_live"
    return p, ""


# ---------- sources: each returns (records, why); why is "" when it was read ----------

def read_lines(path):
    try:
        with open(path, errors="replace") as f:
            return f.read().splitlines(), ""
    except OSError as e:
        return [], "cannot read %s: %s" % (path, e.strerror or e)


def kv(s):
    return dict(re.findall(r"(\w+)=(\S+)", s))


def utc(s):
    try:
        return float(calendar.timegm(time.strptime(s[:19], "%Y-%m-%dT%H:%M:%S")))
    except (ValueError, TypeError):
        return None


def local(s):
    try:
        return time.mktime(time.strptime(s[:19].replace("T", " "), "%Y-%m-%d %H:%M:%S"))
    except (ValueError, TypeError):
        return None


def load_receipts():
    if not (os.path.isdir(RECEIPTS) and os.access(RECEIPTS, os.R_OK)):
        return [], 0, "no readable receipts directory at " + RECEIPTS
    rows, bad = [], 0
    for f in glob.glob(os.path.join(RECEIPTS, "*.json")):
        try:
            with open(f) as fh:
                d = json.load(fh)
        except (OSError, ValueError):
            bad += 1
            continue
        if num(d.get("at")) is not None and num(d.get("secs")) is not None:
            rows.append(d)
    return rows, bad, ""


def load_gate_log():
    """land-gate.log as [(at, verdict, fields)]; its times are this machine's local time."""
    path = os.path.join(HOME, "logs", "land-gate.log")
    lines, why = read_lines(path)
    out = []
    for l in lines:
        m = re.match(r"(\S+) land_(?:gate|review) verdict=(\w+)", l)
        if m and m.group(2) != "land_ci_poll":
            t = local(m.group(1))
            if t is not None:
                out.append((t, m.group(2), kv(l)))
    if not why and not out:
        why = "no verdict line in " + path
    return out, why


def load_commits(now):
    """origin/main's commits of the last 10 days: {sha: (committed_at, parents, worker)}."""
    try:
        r = subprocess.run(["git", "-C", REPO, "log", "origin/main", "--since=%d" % (now - 10 * DAY),
                            "--format=%H%x09%ct%x09%P%x09%(trailers:key=Amux-Session,valueonly,separator=%x2C)"],
                           capture_output=True, text=True, timeout=10)
    except (OSError, subprocess.TimeoutExpired) as e:
        return {}, "git log of origin/main failed: %s" % e
    if r.returncode:
        return {}, "git log of origin/main failed in %s: %s" % (REPO, r.stderr.strip()[-200:])
    out = {}
    for l in r.stdout.splitlines():
        p = l.split("\t")
        if len(p) >= 4 and p[1].isdigit():
            out[p[0]] = (int(p[1]), p[2].split(), p[3].strip())
    return out, "" if out else "origin/main has no commit in the last 10 days"


def load_land_log(commits):
    """land.log's timelines and lease lines for this repository. The log holds every repository's
    lands, each line tagged [repo key]; this one's keys are those that landed a commit of its main."""
    lines, whys = [], []
    for n in ("land.log.1", "land.log"):
        l, why = read_lines(os.path.join(HOME, "logs", n))
        lines += l
        if why and n == "land.log":
            whys.append(why)
    short = {}
    for s in commits:
        short.setdefault(s[:7], []).append(s)
    raw, ours = [], set()
    for l in lines:
        if "verdict=land_timeline" not in l and "verdict=land_remote_lease_" not in l:
            continue
        tag = re.search(r"\[([0-9a-f]{16})\]\s*$", l)
        at = utc(l)
        if not tag or at is None:
            continue
        f = kv(l)
        full = None
        if f.get("verdict") == "land_timeline":
            sha = f.get("sha", "")
            full = next((s for s in short.get(sha[:7], []) if s.startswith(sha)), None) if len(sha) >= 7 else None
            if f.get("outcome") == "landed" and full:
                ours.add(tag.group(1))
        raw.append((at, tag.group(1), (l.split(None, 2) + ["", ""])[1], l, f, full))
    tl, lease = [], []
    for at, tag, lane, l, f, full in raw:
        if tag not in ours:
            continue
        if f.get("verdict") == "land_timeline":
            spans = {k: int(v) for k, v in f.items() if k.endswith("_s") and v.isdigit()}
            tl.append({"at": at, "lane": lane, "outcome": f.get("outcome"), "sha": full, "spans": spans})
        elif "land_remote_lease_taken" in l or "land_remote_lease_released" in l:
            lease.append((at, lane, "land_remote_lease_taken" in l))
    why = "; ".join(whys) or ("" if ours else "no land in land.log could be matched to a commit on origin/main")
    return tl, lease, why


def load_deploys():
    path = os.path.join(HOME, "deploy-latency.jsonl")
    lines, why = read_lines(path)
    out = []
    for l in lines:
        try:
            d = json.loads(l)
        except ValueError:
            continue
        if isinstance(d, dict) and d.get("sha") and num(d.get("at")) is not None:
            out.append(d)
    return sorted(out, key=lambda d: d["at"]), why or ("" if out else "no deploy recorded in " + path)


def load_builder():
    """{sha: stage times} from the builder's log. Undated lines belong to the sha named before them."""
    lines, why = read_lines(os.path.join(HOME, "logs", "rust-auto-build.log"))
    out, building = {}, None
    for l in lines:
        if not l.startswith("== "):
            continue
        m = re.match(r"== (\S+ \S+) PREBUILD ([0-9a-f]{40}) started", l)
        if m:
            out.setdefault(m.group(2), {}).setdefault("noticed_at", local(m.group(1)))
            continue
        m = re.search(r"LOCAL GATE ([0-9a-f]{40}) green in (\d+)s", l)
        if m:
            out.setdefault(m.group(1), {})["local_gate_s"] = int(m.group(2))
            continue
        m = re.match(r"== \S+ \S+ building ([0-9a-f]{40})", l)
        if m:
            building = m.group(1)
            continue
        m = re.match(r"== deploy build elapsed_s=(\d+) ok=1", l)
        if m and building:
            out.setdefault(building, {})["build_s"] = int(m.group(1))
            continue
        m = re.match(r"== ACTIVATION HEALTHY sha=([0-9a-f]{40}) after (\d+)s", l)
        if m:
            out.setdefault(m.group(1), {})["health_s"] = int(m.group(2))
            building = None
    return out, why or ("" if out else "the builder's log names no deploy")


def gh_runs():
    """land.yml's newest 100 runs with their job times, in ONE call. `gh run list` has no job start
    (its startedAt equals createdAt), so it cannot tell a queued minute from a running one."""
    env = dict(os.environ)
    mint = os.path.join(HOME, "github-app", "get-token.sh")
    if os.access(mint, os.X_OK):
        try:
            tok = subprocess.run([mint, "--min-remaining", "60", "--raw"], capture_output=True, text=True,
                                 timeout=8).stdout.strip()
        except (OSError, subprocess.TimeoutExpired):
            tok = ""
        if tok:
            env["GH_TOKEN"] = tok
    q = ('query{node(id:"%s"){... on Workflow{runs(first:100,orderBy:{field:CREATED_AT,direction:DESC}){nodes{'
         'databaseId createdAt checkSuite{status conclusion checkRuns(first:3){nodes{name startedAt completedAt}}}}}}}}'
         % LAND_WORKFLOW_NODE)
    try:
        r = subprocess.run(["gh", "api", "graphql", "-f", "query=" + q], capture_output=True, text=True, timeout=10, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        return None, "the land.yml run list failed: %s" % type(e).__name__
    try:
        nodes = json.loads(r.stdout)["data"]["node"]["runs"]["nodes"]
    except (ValueError, KeyError, TypeError):
        return None, "the land.yml run list failed: %s" % (r.stderr or r.stdout).strip()[-200:]
    return nodes, ""


def load_runs(now, github=True, fetch=gh_runs):
    """[{id, created, started, done, status, conclusion}], kept in land-runs.json so the 7 days
    before the window build up past the newest 100. started is None while a run is queued."""
    path = os.path.join(OUT, "land-runs.json")
    try:
        with open(path) as f:
            c = json.load(f)
    except (OSError, ValueError):
        c = {}
    runs = c.get("runs") or {}
    why, fetched = "", c.get("at") or 0
    if now - fetched > RUNS_TTL_S:
        nodes, why = fetch() if github else (None, "--no-github")
        if nodes is not None:
            fetched = now
            for n in nodes:
                cs = n.get("checkSuite") or {}
                job = next((x for x in (cs.get("checkRuns") or {}).get("nodes") or [] if x.get("name") == "land"), {})
                st = (cs.get("status") or "").lower()
                begun = st in ("in_progress", "completed")
                runs[str(n["databaseId"])] = {
                    "id": n["databaseId"], "created": utc(n.get("createdAt")), "status": st,
                    "conclusion": (cs.get("conclusion") or "").lower() or None,
                    "started": utc(job.get("startedAt")) if begun else None,
                    "done": utc(job.get("completedAt")) if begun else None}
            runs = {k: v for k, v in runs.items() if (v.get("created") or 0) > now - 10 * DAY}
            os.makedirs(OUT, exist_ok=True)
            with open(path + ".tmp", "w") as f:
                json.dump({"at": now, "runs": runs}, f)
            os.replace(path + ".tmp", path)
    if why:
        return [], why
    rows = sorted((r for r in runs.values() if r.get("created")), key=lambda r: r["created"])
    return rows, "" if rows else "GitHub listed no land.yml run"


# ---------- joins ----------

def first_live(commits, deploys):
    """{sha: time the server first ran a build containing it}. Deploys oldest first; each marks every
    ancestor no earlier deploy had."""
    live = {}
    for d in deploys:
        todo = [d["sha"]]
        while todo:
            s = todo.pop()
            if s in live or s not in commits:
                continue
            live[s] = d["at"]
            todo += commits[s][1]
    return live


def land_starts(commits, timelines):
    """{sha: (start, landed_at)} for the commits `amux land` put on main. A land names its tip; the
    commits under it by the same worker, down to another land's tip, came in the same land."""
    lands = [t for t in timelines if t["outcome"] in ("landed", "batched", "landed_elsewhere")
             and t["sha"] and "total_s" in t["spans"]]
    tips = {t["sha"] for t in lands}
    out = {}
    for t in sorted(lands, key=lambda t: t["at"]):
        s, first = t["sha"], True
        while s in commits and s not in out and (first or (s not in tips and commits[s][2] == commits[t["sha"]][2]
                                                             and commits[s][2]
                                                             and commits[s][0] > t["at"] - t["spans"]["total_s"] - DAY)):
            out[s] = (t["at"] - t["spans"]["total_s"], t["at"])
            s, first = (commits[s][1] or [None])[0], False
    return out


def leg_secs(r):
    """(a receipt's own leg seconds, the seconds of the legs its runner pool check ran). The second
    are part of the first's `pool`, so only the first may be summed."""
    out = {}
    for k, v in (r.get("legs") or {}).items():
        if not isinstance(v, dict):
            continue
        if num(v.get("secs")) is not None:
            out[k] = v["secs"]
        if k == "load" and num(v.get("waited_s")) is not None:
            out["load_wait"] = v["waited_s"]
    inner = {}
    for k, v in (((r.get("legs") or {}).get("pool") or {}).get("legs") or {}).items():
        if isinstance(v, dict) and num(v.get("secs")) is not None:
            inner[k] = v["secs"]
    return out, inner


def unattributed(r):
    return max(0, r["secs"] - sum(leg_secs(r)[0].values()))


def test_secs(summary):
    m = re.search(r"Summary \[\s*([\d.]+)s\]", summary or "")
    return float(m.group(1)) if m else None


def gate_line(r):
    """Which gate line a receipt waited in, from what its gate did."""
    legs = r.get("legs") or {}
    if (legs.get("load") or {}).get("verdict") == "load_ci_line":
        return "land-gate-ci"
    if all((legs.get(k) or {}).get("verdict", "").endswith(("_not_affected", "_skipped")) for k in ("rust", "e2e")):
        return "land-gate-light"
    return "land-gate"


# ---------- metrics ----------

class Metrics:
    """Computes each metric over the window and over the 7 days before it."""

    def __init__(self, now, hours):
        self.now, self.since = now, now - hours * 3600
        self.base = self.since - BASELINE_DAYS * DAY
        self.out = {}

    def split(self, rows):
        return ([r for r in rows if self.since <= r[0] <= self.now], [r for r in rows if self.base <= r[0] < self.since])

    def _emit(self, name, label, unit, first, cur, old, key, defn, source, extra, estimate, better):
        m = {"label": label, "unit": unit, "measured": cur["measured"], "why_unmeasured": cur.pop("why"), **cur,
             "definition": defn, "source": source, "estimate": estimate, **(extra or {})}
        m["baseline"] = {"days": BASELINE_DAYS, "measured": old["measured"], "n": old["n"], "value": old.get(key),
                         # A source younger than the baseline covers less of it than its name says.
                         "covers_days": round((self.since - max(first, self.base)) / DAY, 1) if old["n"] else 0}
        m["regression"] = self.judge(unit, cur, old, key, better)
        self.out[name] = m

    def judge(self, unit, cur, old, key, better):
        rule = "%s: worse at %.2fx or more of the previous %d days and %g %s apart, n >= %d on both sides" % (
            key, WORSE, BASELINE_DAYS, FLOOR[unit], unit, MIN_N)
        if better == "higher":
            rule = "%s: worse at %.2fx or less of the previous %d days and %g %s apart, n >= %d on both sides" % (
                key, BETTER, BASELINE_DAYS, FLOOR[unit], unit, MIN_N)
        out = {"verdict": "unmeasured", "why": "", "ratio": None, "threshold": rule}
        if better is None:
            out.update(verdict="not_judged", why="neither direction is worse on its own")
        elif not cur["measured"]:
            out["why"] = "this window is unmeasured"
        elif not old["measured"]:
            out["why"] = "the previous %d days are unmeasured" % BASELINE_DAYS
        elif cur["n"] < MIN_N or old["n"] < MIN_N:
            out["why"] = "too few records: %d now, %d before" % (cur["n"], old["n"])
        else:
            a, b = cur[key], old[key]
            far = abs(a - b) >= FLOOR[unit]
            out["ratio"] = round(a / b, 2) if b else None
            up, down = far and a >= b * WORSE, far and a <= b * BETTER
            if better == "higher":
                up, down = down, up
            out["verdict"] = "regressed" if up else "improved" if down else "steady"
            part = min(s["n"] / s["n_considered"] for s in (cur, old))
            if down and part < 0.5:
                # 2026-12-25: 24 of 153 commits gave a land-to-live time and their median had halved,
                # while the gate's own p50 had risen from 1931 s to 5388 s.
                out.update(verdict="unmeasured", why="better, but only %d%% of the records gave a number" % round(part * 100))
        return out

    def dist(self, name, label, rows, why, defn, source, extra=None, estimate=False, unit="s", better="lower"):
        """rows: [(at, seconds or None)]. None is a record that gave no number."""
        def side(rs):
            xs = [v for _, v in rs if v is not None]
            w = why or ("" if xs else "none of the %d records in the window gave a number" % len(rs) if rs
                        else "no record in the window")
            ok = not w
            return {"measured": ok, "why": w, "n_considered": len(rs), "n": len(xs) if ok else 0,
                    "p50": pct(xs, 50) if ok else None, "p90": pct(xs, 90) if ok else None,
                    "p95": pct(xs, 95) if ok else None, "max": round(max(xs), 1) if ok else None}
        cur, old = map(side, self.split(rows))
        self._emit(name, label, unit, min((r[0] for r in rows), default=0), cur, old, "p50", defn, source, extra, estimate, better)

    def rate(self, name, label, rows, why, defn, source, extra=None, better="lower"):
        """rows: [(at, True/False)]: the share that is True."""
        def side(rs):
            w = why or ("" if rs else "no record in the window")
            ok = not w
            return {"measured": ok, "why": w, "n_considered": len(rs), "n": len(rs) if ok else 0,
                    "count": sum(1 for _, v in rs if v) if ok else None,
                    "value": round(sum(1 for _, v in rs if v) / len(rs), 3) if ok else None}
        cur, old = map(side, self.split(rows))
        self._emit(name, label, "ratio", min((r[0] for r in rows), default=0), cur, old, "value", defn, source, extra, False, better)

    def scalar(self, name, label, unit, fn, rows, why, defn, source, extra=None, estimate=False, better="lower"):
        """fn(rows in the side, seconds in the side) -> value or None."""
        def side(rs, span):
            v = None if why or not rs else fn(rs, span)
            w = why or ("" if rs else "no record in the window") or ("" if v is not None else "nothing to divide by in the window")
            return {"measured": not w, "why": w, "n_considered": len(rs), "n": len(rs) if not w else 0,
                    "value": round(v, 3) if v is not None else None}
        cur, old = self.split(rows)
        # The span the records cover, so a source that began 2 days ago is not divided by 7 days.
        old_span = self.since - max(self.base, min((r[0] for r in rows), default=self.base))
        self._emit(name, label, unit, min((r[0] for r in rows), default=0), side(cur, self.now - self.since), side(old, max(old_span, 1)), "value",
                   defn, source, extra, estimate, better)


def pid_alive(pid):
    try:
        os.kill(int(pid), 0)
        return True
    except PermissionError:
        return True
    except (OSError, ValueError, TypeError):
        return False


def holders(now, gate_log, lease, runs, runs_why):
    """Who holds and who waits in each line right now."""
    last = {}
    for at, _, f in gate_log:
        if f.get("lane"):
            last[f["lane"]] = at
    out = {}
    for line in LINES:
        d = os.path.join(HOME, "locks", line)
        if not os.path.isdir(d):
            out[line] = {"measured": False, "why_unmeasured": "no " + d, "holders": None, "waiting": None}
            continue
        hs, bad = [], 0
        for s in sorted(glob.glob(os.path.join(d, "slot-*"))):
            try:
                with open(os.path.join(s, "owner")) as f:
                    pid, who, at = f.read().split()[:3]
                marks = sorted(((os.path.getmtime(x), os.path.basename(x)) for x in glob.glob(os.path.join(s, "ci-wait-*"))))
                at = float(at)
            except (OSError, ValueError):
                bad += 1
                continue
            stage = "running here"
            if marks:
                stage = "checking on land.yml or rust.yml" if any("land-ci_" in n for _, n in marks) else "waiting for the runner pool"
            prog = max([at] + [t for t, _ in marks] + ([last[who]] if last.get(who, 0) > at else []))
            hs.append({"slot": os.path.basename(s), "worker": who, "pid": int(pid), "alive": pid_alive(pid), "stage": stage,
                       "age_s": round(now - at), "last_progress_s_ago": round(now - prog)})
        waits = []
        for w in glob.glob(os.path.join(d, "wait-*")):
            m = re.match(r"wait-(\d+)-(\d+)$", os.path.basename(w))
            if m and pid_alive(m.group(2)):
                waits.append(round(now - int(m.group(1))))
        out[line] = {"measured": True, "why_unmeasured": "", "holders": hs, "unreadable_slots": bad,
                     "waiting": len(waits), "oldest_wait_s": max(waits) if waits else None}
    d = os.path.join(HOME, "land-ci", "pool", "req")
    if os.path.isdir(d):
        reqs = []
        for f in glob.glob(os.path.join(d, "*")):
            try:
                with open(f) as fh:
                    r = json.load(fh)
                reqs.append({"worker": r.get("lane"), "pid": r.get("pid"), "alive": pid_alive(r.get("pid")),
                             "stage": "in the pool's queue or its round", "age_s": round(now - r["at"]),
                             "last_progress_s_ago": None})
            except (OSError, ValueError, KeyError, TypeError):
                continue
        out["runner-pool"] = {"measured": True, "why_unmeasured": "", "waiting": len([r for r in reqs if r["alive"]]),
                              "oldest_wait_s": max([r["age_s"] for r in reqs if r["alive"]], default=None), "requests": reqs,
                              "holders": None if runs_why else [
                                  {"run": r["id"], "stage": "running", "age_s": round(now - r["started"])}
                                  for r in runs if r["status"] == "in_progress" and r["started"]],
                              "runs_queued": None if runs_why else sum(1 for r in runs if r["status"] == "queued"),
                              "why_holders_unmeasured": runs_why}
    else:
        out["runner-pool"] = {"measured": False, "why_unmeasured": "no " + d, "holders": None, "waiting": None}
    if lease is None:
        out["main-lease"] = {"measured": False, "why_unmeasured": "land.log could not be read", "holders": None, "waiting": None}
    else:
        open_ = {}
        for at, who, taken in lease:
            open_.pop(who, None)
            if taken:
                open_[who] = at
        out["main-lease"] = {"measured": True, "why_unmeasured": "", "waiting": None, "holders": [
            {"worker": w, "stage": "landing", "age_s": round(now - t), "last_progress_s_ago": None}
            for w, t in open_.items() if now - t < 3600]}
    return out


def build_metrics(now, hours, src):
    m = Metrics(now, hours)
    rc, gl, commits, tl = src["receipts"], src["gate_log"], src["commits"], src["timelines"]
    w_rc, w_gl, w_c, w_tl = src["why"]["receipts"], src["why"]["gate_log"], src["why"]["commits"], src["why"]["land_log"]
    w_dep, w_b, w_runs = src["why"]["deploys"], src["why"]["builder"], src["why"]["runs"]
    deploys, builder, runs = src["deploys"], src["builder"], src["runs"]

    # End to end, per commit on main.
    live, starts = first_live(commits, deploys), land_starts(commits, tl)
    rows, no_start, pending = [], 0, []
    for s, (ct, _, _) in commits.items():
        at = starts[s][1] if s in starts else ct
        v = live[s] - starts[s][0] if s in starts and s in live else None
        if v is not None and v < 0:
            v = None
        rows.append((at, v))
        if at >= m.since:
            no_start += s not in starts
            if s not in live:
                pending.append(round(now - at))
    m.dist("land_to_live", "amux land to live, per commit", rows, w_c or w_tl or w_dep,
           "start of the `amux land` that landed the commit (a detached or requeued land keeps its first start; an "
           "earlier land that failed its gate is not included) to the first healthy activation of a build containing it",
           "land.log land_timeline + deploy-latency.jsonl + git ancestry",
           {"commits_without_a_land_start": no_start, "landed_not_yet_live": len(pending),
            "oldest_not_live_s": max(pending) if pending else None})
    m.dist("land_total", "amux land to main", [(t["at"], t["spans"].get("total_s")) for t in tl if t["outcome"] != "failed"], w_tl,
           "start of `amux land` to the change on main, per land", "land.log land_timeline total_s")
    m.dist("main_to_live", "main to live, per commit", [(starts[s][1], live[s] - starts[s][1] if s in live and live[s] >= starts[s][1]
                                                      else None) for s in starts], w_c or w_tl or w_dep,
           "the land's push to main to the first healthy activation containing the commit", "as land_to_live")

    pushes = [(at, f) for at, v, f in gl if v in ("pre_push_receipt_ok", "pre_push_receipt_skipped")]
    named = [(at, f) for at, f in pushes if f.get("gate_started", "").isdigit() and len(f.get("head", "")) == 40]
    m.dist("gate_to_live", "gate start to live, per push", [
        (at, live[f["head"]] - int(f["gate_started"]) if f["head"] in live else None) for at, f in named],
        w_gl or w_c or w_dep or ("" if named else "no pre_push_receipt_ok line names head= and gate_started= yet"),
        "start of the gate that passed to live, for every push to main, `git push` ones included. The line wait is not in it",
        "land-gate.log pre_push_receipt_ok + deploy-latency.jsonl")

    # Waits. A land's gate_s covers its line and its gate; the receipt's secs is the gate alone.
    ends = [(at, f.get("lane"), int(f["secs"]), f.get("patch_id", "")) for at, v, f in gl
            if v in ("land_gate_pass", "land_gate_fail") and f.get("secs", "").isdigit()]
    by_patch = {r["patch_id"][:12]: r for r in rc if r.get("patch_id")}
    exact = {}
    for at, v, f in gl:
        if v == "land_gate_slot_waited" and f.get("waited_s", "").isdigit():
            exact.setdefault(f.get("line"), []).append((at, int(f["waited_s"])))
    waits, unjoined = {k: [] for k in LINES}, []
    for t in tl:
        g = t["spans"].get("gate_s")
        if g is None:
            continue
        end = t["at"] - t["spans"].get("total_s", 0) + g
        near = min((e for e in ends if e[1] == t["lane"] and abs(e[0] - end) <= 120), key=lambda e: abs(e[0] - end), default=None)
        r = by_patch.get(near[3]) if near else None
        if r is None:
            unjoined.append(t["at"])
        else:
            waits[gate_line(r)].append((t["at"], max(0, g - near[2])))
    lost = sum(1 for x in unjoined if x >= m.since)
    for line in LINES:
        if any(a >= m.since for a, _ in exact.get(line, [])):
            m.dist("line_wait." + line, "wait in the %s line" % line, exact[line], w_gl,
                   "the wait for a slot, as the gate logged it", "land-gate.log land_gate_slot_waited")
        else:
            m.dist("line_wait." + line, "wait in the %s line" % line, waits[line], w_tl or w_gl or w_rc,
                   "a land's gate_s minus its gate's own seconds: the wait for a slot plus unpacking the gate. Lands that "
                   "reached the queue only, and the line is read from what the gate did",
                   "land.log gate_s - land-gate.log secs", {"lands_not_joined": lost}, estimate=True)
    sent, pool_total = {}, []
    receipts_by_tree = {r["composed"][:12]: r for r in rc if r.get("composed")}
    for at, v, f in gl:
        ref = f.get("ref", "")
        if v != "land_gate_slot_ci_wait" or not ref.startswith("pool-"):
            continue
        if f.get("state") == "waiting":
            sent[ref] = at
        elif ref in sent:
            r = receipts_by_tree.get(ref.rsplit("-", 1)[-1])
            chk = num((((r or {}).get("legs") or {}).get("pool") or {}).get("secs"))
            pool_total.append((at, max(0, at - sent[ref] - chk) if chk is not None else None))
    m.dist("line_wait.runner-pool", "wait for the runner pool", pool_total, w_gl or w_rc,
           "request filed to verdict, minus the seconds of the check that decided it (earlier probes of a red batch count as wait)",
           "land-gate.log land_gate_slot_ci_wait + receipts legs.pool.secs")
    m.dist("line_wait.main-lease", "wait for main's land lease", [(t["at"], t["spans"].get("lease_wait_s")) for t in tl], w_tl,
           "local landing lock taken to the remote lease taken", "land.log lease_wait_s")
    m.dist("line_wait.main-queue", "wait in main's local landing queue", [(t["at"], t["spans"].get("queued_s")) for t in tl], w_tl,
           "ticket to the local landing lock", "land.log queued_s")
    m.dist("gate_unattributed", "gate time no leg accounts for", [(r["at"], unattributed(r)) for r in rc], w_rc,
           "gate seconds minus the sum of its legs, never below 0. Legs overlap, so this is a lower bound; almost all of it "
           "is waiting for the runner pool or CI", "receipts secs and legs")
    m.dist("gate", "land gate", [(r["at"], r["secs"]) for r in rc], w_rc, "one gate, its legs and waits, line excluded",
           "receipts secs")

    # The runner pool.
    ran = [r for r in runs if r["started"]]
    m.dist("run_queue", "land.yml run queue time", [(r["created"], r["started"] - r["created"] if r["started"] else None) for r in runs],
           w_runs, "run created to its job starting; a run still queued is considered and gives no number", "GitHub, land.yml")

    def alone(r):
        return not any(o is not r and o["created"] <= r["created"] and (o["done"] or now) > r["created"]
                       for o in runs if o["status"] != "completed" or o["done"])
    m.dist("runner_provisioning", "runner provisioning time", [(r["created"], r["started"] - r["created"]) for r in ran if alone(r)],
           w_runs, "queue time of the runs created while no other run was queued or running: with nothing ahead of it, what "
           "a run waits for is its runner", "GitHub, land.yml", estimate=True)
    m.dist("run_time", "land.yml run time", [(r["created"], r["done"] - r["started"] if r["done"] else None) for r in ran], w_runs,
           "job start to job end", "GitHub, land.yml")

    def overlap(a, b):
        return [(max(r["started"], a), min(r["done"] or now, b)) for r in ran if r["started"] < b and (r["done"] or now) > a]

    def peak(iv):
        ev, n, top = sorted([(s, 1) for s, _ in iv] + [(e, -1) for _, e in iv]), 0, 0
        for _, d in ev:
            n += d
            top = max(top, n)
        return top
    # Utilization needs records for the whole side, so each side's rows are the runs that touch it.
    for name, a, b in (("cur", m.since, now), ("old", max(m.base, min((r["created"] for r in runs), default=m.base)), m.since)):
        iv = overlap(a, b)
        src["_util_" + name] = (sum(e - s for s, e in iv), peak(iv), max(b - a, 1), len(iv))
    busy = {"cur": src["_util_cur"], "old": src["_util_old"]}

    def util(rs, _span):
        s, p, span, _n = busy["cur"] if rs and rs[0][0] >= m.since else busy["old"]
        return s / (span * p) if p else None
    m.scalar("runner_utilization", "land runner utilization", "ratio", util, [(r["created"],) for r in ran], w_runs,
             "seconds running land.yml / (window x the most runs seen at once). Runners that never ran beside another are not "
             "seen, so the true figure is this or lower", "GitHub, land.yml", {"runners_seen_at_once": busy["cur"][1] or None},
             estimate=True, better=None)
    checks = [(at, f) for at, v, f in gl if v == "land_pool_check"]
    rounds, prev = [], {}
    for at, v, f in gl:
        if v == "land_pool_round" and f.get("batch", "").isdigit() and f.get("probes", "").isdigit():
            lane = f.get("lane")
            seen = [c for t, c in checks if c.get("lane") == lane and prev.get(lane, 0) < t <= at]
            rounds.append((at, int(f["batch"]), int(f["probes"]), any(c.get("result") == "fail" for c in seen) if seen else None))
            prev[lane] = at
    m.dist("pool_batch", "lands per pool round", [(r[0], r[1]) for r in rounds], w_gl, "changes stacked into one round",
           "land-gate.log land_pool_round batch", unit="count", better=None)
    m.dist("pool_probes", "checks per pool round", [(r[0], r[2]) for r in rounds], w_gl, "land.yml checks one round ran",
           "land-gate.log land_pool_round probes", unit="count")
    m.rate("pool_round_red_rate", "pool rounds with a red check", [(r[0], r[3]) for r in rounds if r[3] is not None], w_gl,
           "rounds in which a check failed / rounds whose checks are in the log", "land-gate.log land_pool_check, land_pool_round")
    m.rate("pool_check_red_rate", "red pool checks", [(at, f.get("result") == "fail") for at, f in checks], w_gl,
           "checks that answered fail / all checks", "land-gate.log land_pool_check")

    # Legs.
    legs, tests, build, pool_no_summary = {}, [], [], 0
    for r in rc:
        own, inner = leg_secs(r)
        for k in ("rust", "e2e", "checks", "push_hooks", "review"):
            v = inner.get(k, own.get(k))
            if v is not None:
                legs.setdefault(k, []).append((r["at"], v))
        L = r.get("legs") or {}
        for rust, via_pool in (((L.get("pool") or {}).get("legs") or {}).get("rust"), True), (L.get("rust"), False):
            if not isinstance(rust, dict) or num(rust.get("secs")) is None:
                continue
            t = test_secs(rust.get("summary"))
            tests.append((r["at"], t))
            build.append((r["at"], max(0, rust["secs"] - t) if t is not None else None))
            pool_no_summary += via_pool and t is None and r["at"] >= m.since
    for k in ("rust", "e2e", "checks", "push_hooks", "review"):
        m.dist("leg." + k, k.replace("_", " ") + " leg", legs.get(k, []), w_rc,
               "the leg's own seconds, on the runner pool or here", "receipts legs.%s and legs.pool.legs.%s" % (k, k))
    note = {"pool_legs_without_a_summary": pool_no_summary}
    m.dist("rust_test", "rust: running tests", tests, w_rc, "nextest's Summary time", "receipts legs.rust.summary", note)
    m.dist("rust_build", "rust: compile, link and build wait", build, w_rc, "the rust leg minus nextest's Summary time",
           "receipts legs.rust", note)

    # Rates.
    seen, again, dup = {}, [], []
    for at, _lane, secs, p in sorted(ends):
        prior = seen.get(p, [])
        again.append((at, bool(prior)))
        dup.append((at, any(e > at - secs for e in prior)))
        seen.setdefault(p, []).append(at)
    m.rate("retry_rate", "gates run again on the same change", again, w_gl, "gates whose patch-id an earlier gate already judged / all judged gates",
           "land-gate.log patch_id")
    m.rate("duplicate_land_rate", "gates run twice at once on one change", dup, w_gl,
           "gates that overlapped another gate of the same patch-id / all judged gates", "land-gate.log patch_id, secs")
    m.rate("resubmit_rate", "pool checks resubmitted", [(at, f.get("attempt") not in (None, "0")) for at, f in checks], w_gl,
           "checks that were a second or third attempt after an unmeasured one / all checks", "land-gate.log land_pool_check attempt")
    m.rate("cancel_rate", "land.yml runs cancelled", [(r["created"], r["conclusion"] == "cancelled") for r in runs
                                                     if r["status"] == "completed"], w_runs, "cancelled / completed runs", "GitHub, land.yml")
    # Answered requests are in the log since the slot marks are; before that only dropped ones were.
    marks = min(sent.values(), default=now)
    m.rate("gone_rate", "pool requests whose gate died", [(at, False) for at, _ in pool_total] + [
        (at, True) for at, v, _ in gl if v == "land_pool_request_dropped" and at >= marks], w_gl,
        "requests dropped because their gate was gone / requests answered or dropped", "land-gate.log land_pool_request_dropped")
    now_in = [x for x in src["holders"].values()]
    open_n = sum(len(x.get("holders") or []) + (x.get("waiting") or 0) for k, x in src["holders"].items() if k in LINES)
    per_h = lambda rs, span: len(rs) / (span / 3600)
    ages = [h["age_s"] for k in LINES for h in (src["holders"].get(k, {}).get("holders") or [])]
    m.scalar("arrivals_per_hour", "land gates started per hour", "per_hour", per_h,
             [(at - secs,) for at, _, secs, _ in ends] + [(now - a,) for a in ages], w_gl,
             "gates that began, finished or still holding a slot. A gate killed before its verdict left no line",
             "land-gate.log + slot owners", {"in_flight_now": open_n if now_in else None}, better=None)
    landed = [t for t in tl if t["outcome"] != "failed"]
    m.scalar("landed_per_hour", "lands on main per hour", "per_hour", per_h, [(at,) for at, _ in pushes], w_gl,
             "pushes to main the pre-push gate check let through, from `amux land` and `git push` alike. One that lost the race "
             "for main and went again counts twice", "land-gate.log pre_push_receipt_ok, pre_push_receipt_skipped",
             {"by_amux_land": None if w_tl else sum(1 for t in landed if t["at"] >= m.since),
              "commits_on_main": None if w_c else sum(1 for r in rows if r[0] >= m.since)}, better="higher")
    m.rate("gate_pass_rate", "gates that pass", [(at, v == "land_gate_pass") for at, v, _ in gl
                                               if v in ("land_gate_pass", "land_gate_fail")], w_gl, "pass / judged gates",
           "land-gate.log", better="higher")

    # Deploy stages.
    dep = [(d["at"], d, builder.get(d["sha"], {})) for d in deploys]
    tip_at = {t["sha"]: t["at"] for t in landed if t["sha"]}
    w_db = w_dep or w_b
    pos = lambda v: v if v is not None and v >= 0 else None
    m.dist("deploy.notice", "deploy: main moved to builder start", [
        (at, pos(b["noticed_at"] - tip_at[d["sha"]]) if b.get("noticed_at") and d["sha"] in tip_at else None) for at, d, b in dep],
        w_db or w_tl, "the land's end to the builder's first line about that commit; deploys of a commit no land names give no number",
        "land.log + rust-auto-build.log")
    m.dist("deploy.local_gate", "deploy: the builder's fast gate", [(at, b.get("local_gate_s")) for at, _, b in dep], w_db,
           "the fast gate's own seconds", "rust-auto-build.log LOCAL GATE green")
    m.dist("deploy.build", "deploy: release build", [(at, b.get("build_s")) for at, d, b in dep if d.get("kind") == "compiled"], w_db,
           "the deploy build of the deploys that compiled here", "rust-auto-build.log deploy build elapsed_s")
    m.dist("deploy.health", "deploy: restart to healthy", [(at, b.get("health_s")) for at, _, b in dep], w_db,
           "server swap to a healthy answer from the new build", "rust-auto-build.log ACTIVATION HEALTHY")
    m.dist("deploy.total", "deploy: builder start to live", [(at, pos(at - b["noticed_at"]) if b.get("noticed_at") else None)
                                                            for at, _, b in dep], w_db, "all stages above after the notice, with their gaps",
           "rust-auto-build.log + deploy-latency.jsonl")

    # Cost.
    def usd(rs, _span):
        n = sum(1 for r in rs if r[1] == "land")
        return sum(r[2] for r in rs if r[1] == "run") / 3600 * RUNNER_USD_H / n if n else None
    m.scalar("runner_cost_per_land", "land runner cost per land", "usd", usd,
             [(r["created"], "run", (r["done"] or now) - r["started"]) for r in ran]
             + [(at, "land") for at, _ in pushes if runs and at >= runs[0]["created"]], w_runs or w_gl,
             "land.yml run hours x %.2f USD / lands on main, counted as in landed_per_hour. Idle runners, disks and this Mac are not in it" % RUNNER_USD_H,
             "GitHub, land.yml + land-gate.log", {"usd_per_runner_hour": RUNNER_USD_H}, estimate=True)
    m.scalar("review_cost_per_land", "review cost per land", "usd",
             lambda rs, _s: (lambda n: sum(r[2] for r in rs if r[1] == "review") / n if n else None)(sum(1 for r in rs if r[1] == "land")),
             [(r["at"], "review", c) for r in rc for c in [num(((r.get("legs") or {}).get("review") or {}).get("cost_usd"))] if c is not None]
             + [(at, "land") for at, _ in pushes], w_rc or w_gl,
             "the review leg's cost_usd (model list price) / lands on main, counted as in landed_per_hour. A gate run again on one patch keeps its last receipt only",
             "receipts legs.review.cost_usd + land-gate.log", estimate=True)
    return m.out


def land_gate(since, rows=None, bad=0, why=""):
    if rows is None:
        rows, bad, why = load_receipts()
    # Measured means the receipts directory could be read; an empty window
    # then reads n_considered 0, and a missing directory reads unmeasured.
    rows = [d for d in rows if d["at"] >= since]
    legs = {}
    for d in rows:
        own, inner = leg_secs(d)
        # The rust, e2e, checks and push_hooks figures cover pool gates too. Before 2026-12-25 only
        # gates that skipped the pool had a rust leg here, so rust was named slowest while the
        # hours went to waiting; that wait is its own line, `unattributed`.
        for k, v in {**own, **inner}.items():
            legs.setdefault(k, []).append(v)
        legs.setdefault("unattributed", []).append(unattributed(d))
    secs = [d["secs"] for d in rows]
    return {
        "measured": not why,
        "why_unmeasured": why,
        "n_considered": len(rows),
        "unreadable": bad,
        "p50_s": pct(secs, 50),
        "p90_s": pct(secs, 90),
        "max_s": max(secs) if secs else None,
        "passed": sum(1 for d in rows if d.get("pass")),
        "under_120_s": sum(1 for s in secs if s <= 120),
        # Where the gates' time went, most first: a leg few gates run no longer leads on its median.
        "legs_p50_s": {k: pct(v, 50) for k, v in sorted(legs.items(), key=lambda kv: -sum(kv[1]))},
        "legs_n": {k: len(v) for k, v in legs.items()},
        "legs_total_s": {k: round(sum(v)) for k, v in sorted(legs.items(), key=lambda kv: -sum(kv[1]))},
    }


def collect(now, github=True):
    # Side by side: each mostly waits on the disk, git or GitHub of a busy machine.
    with ThreadPoolExecutor(6) as ex:
        f_rc, f_gl, f_dep, f_b = (ex.submit(f) for f in (load_receipts, load_gate_log, load_deploys, load_builder))
        f_runs = ex.submit(load_runs, now, github)
        commits, w_c = load_commits(now)
        tl, lease, w_tl = load_land_log(commits)
        rc, bad, w_rc = f_rc.result()
        (gl, w_gl), (deploys, w_dep), (builder, w_b), (runs, w_runs) = (f.result() for f in (f_gl, f_dep, f_b, f_runs))
    src = {"receipts": rc, "bad": bad, "gate_log": gl, "commits": commits, "timelines": tl, "deploys": deploys, "builder": builder,
           "runs": runs, "why": {"receipts": w_rc, "gate_log": w_gl, "commits": w_c, "land_log": w_c or w_tl, "deploys": w_dep,
                                 "builder": w_b, "runs": w_runs}}
    src["holders"] = holders(now, gl, None if w_c or w_tl else lease, runs, w_runs)
    return src


def show(m):
    if not m["measured"]:
        return "unmeasured (%s)" % m["why_unmeasured"]
    u = {"s": " s", "ratio": "", "per_hour": "/h", "count": "", "usd": " USD"}[m["unit"]]
    if "p50" in m:
        v = "p50 %g%s, p90 %g%s, p95 %g%s" % (m["p50"], u, m["p90"], u, m["p95"], u)
    elif "count" in m:
        v = "%.1f%% (%d)" % (m["value"] * 100, m["count"])
    else:
        v = "%g%s" % (m["value"], u)
    of = "n=%d" % m["n"] + ("/%d" % m["n_considered"] if m["n_considered"] != m["n"] else "")
    r, b = m["regression"], m["baseline"]
    was = "" if b["value"] is None else ", was %g over %g days" % (b["value"], b["covers_days"])
    return "%s, %s%s -> %s%s%s" % (v, of, " (estimate)" if m["estimate"] else "",
                                 "no verdict" if r["verdict"] == "unmeasured" else r["verdict"], was,
                                 " (%s)" % r["why"] if r["verdict"] == "unmeasured" else "")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=24)
    ap.add_argument("--budget-s", type=float, default=120)
    ap.add_argument("--when-over", action="store_true")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--no-github", action="store_true")
    a = ap.parse_args()
    t0 = time.time()
    since = t0 - a.hours * 3600
    with ThreadPoolExecutor(1) as ex:
        f_ptl = ex.submit(lambda: push_to_live(server_url()))
        src = collect(t0, not a.no_github)
        ptl, why = f_ptl.result()
    land = land_gate(since, src["receipts"], src["bad"], src["why"]["receipts"])
    metrics = build_metrics(t0, a.hours, src)
    e2e = None
    if land["p50_s"] is not None and ptl and ptl.get("p50_s") is not None:
        e2e = round(land["p50_s"] + ptl["p50_s"], 1)
    true = metrics["land_to_live"]
    measured = e2e is not None or true["measured"]
    # Either figure over the budget is over: the joined one replaces the estimate as the headline,
    # and never makes the audit quieter than it was.
    over = any(v is not None and v > a.budget_s for v in (e2e, true["p50"]))
    worst = next(iter(land["legs_total_s"].items()), (None, None))
    regressed = sorted(k for k, v in metrics.items() if v["regression"]["verdict"] == "regressed")
    report = {
        "at": int(t0),
        "window_h": a.hours,
        "budget_s": a.budget_s,
        "measured": measured,
        "why_unmeasured": "" if measured else (land["why_unmeasured"] or why or "no land gate receipts in the window"),
        "end_to_end_p50_s": true["p50"],
        "end_to_end_p50_s_estimate": e2e,
        "end_to_end_estimate_note": "land gate p50 + push to live p50: two medians of two populations, line waits not in it",
        "over_budget": over,
        "land_gate": land,
        "push_to_live": ptl,
        "why_push_to_live_unmeasured": why,
        "slowest_land_leg": {"leg": worst[0], "p50_s": land["legs_p50_s"].get(worst[0]), "total_s": worst[1], "by": "total seconds in the window"},
        "metrics": metrics,
        "holders": src["holders"],
        "regressions": regressed,
        "unmeasured": sorted(k for k, v in metrics.items() if not v["measured"]),
        "audit_ms": int((time.time() - t0) * 1000),
    }
    os.makedirs(OUT, exist_ok=True)
    stamp = time.strftime("%Y-%m-%dT%H%M", time.localtime(t0))
    for path in (os.path.join(OUT, stamp + ".json"), os.path.join(OUT, "latest.json")):
        with open(path + ".tmp", "w") as fh:
            json.dump(report, fh, indent=1)
        os.replace(path + ".tmp", path)
    with open(os.path.join(OUT, "history.jsonl"), "a") as fh:
        fh.write(json.dumps({**{k: report[k] for k in ("at", "end_to_end_p50_s", "end_to_end_p50_s_estimate", "over_budget",
                                                       "measured", "regressions")},
                             "land_p50_s": land["p50_s"], "land_n": land["n_considered"],
                             "push_p50_s": (ptl or {}).get("p50_s"), "push_n": (ptl or {}).get("n_considered")}) + "\n")
    if a.json:
        print(json.dumps(report, indent=1))
    else:
        print("amux CI/CD audit, last %gh, budget %ds end to end, %.1f s to run" % (a.hours, a.budget_s, report["audit_ms"] / 1000))
        print("  END TO END (joined per commit): %s" % show(true))
        print("  old estimate (land gate p50 + push p50): %s" % ("%s s" % e2e if e2e is not None else "unmeasured (%s)" % (
            why or land["why_unmeasured"] or "no land gate receipts in the window")))
        print("  budget: %s" % ("unmeasured" if not measured else "OVER" if over else "within"))
        print("  most gate time: " + (", ".join("%s %d s (p50 %s s, n=%d)" % (k, v, land["legs_p50_s"][k], land["legs_n"][k])
                                                for k, v in list(land["legs_total_s"].items())[:4]) or "unmeasured or no gate in the window"))
        for k, v in metrics.items():
            if k != "land_to_live":
                print("  %-30s %s" % (k, show(v)))
        for k, h in src["holders"].items():
            if not h["measured"]:
                print("  holders %-22s unmeasured (%s)" % (k, h["why_unmeasured"]))
                continue
            hs = h["holders"]
            print("  holders %-22s %s held, %s waiting%s" % (
                k, "?" if hs is None else len(hs), "?" if h["waiting"] is None else h["waiting"],
                "" if not h.get("oldest_wait_s") else ", oldest %d s" % h["oldest_wait_s"]))
            for x in sorted(hs or [], key=lambda x: -x["age_s"]):
                print("    %s: %s, %d s%s%s" % (x.get("worker") or "run %s" % x.get("run"), x["stage"], x["age_s"],
                                               "" if x.get("last_progress_s_ago") is None else ", last progress %d s ago" % x["last_progress_s_ago"],
                                               "" if x.get("alive", True) else ", its process is GONE"))
        print("  regressed: %s" % (", ".join(regressed) or "none of the %d judged" % sum(
            1 for v in metrics.values() if v["regression"]["verdict"] in ("steady", "improved"))))
        print("  report: %s" % os.path.join(OUT, "latest.json"))
    if a.when_over:
        # A probe that could not read the server is itself something to fix;
        # a quiet window with no lands is not.
        broken = (not measured or ptl is None) and land["n_considered"] > 0
        sys.exit(0 if (over or broken) else 1)


if __name__ == "__main__":
    main()
