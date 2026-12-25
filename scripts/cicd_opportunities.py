#!/usr/bin/env python3
"""Where CI/CD time or money can be cut, computed from what is already recorded.

Owner, 2026-12-25 (MSG-166909): "there should also be ways to showcase areas where
cicd can be reduced like if we can reduce tests ... I just see things, press a button".
Contract and field names: docs/design/pipeline-opportunities.md. The server
(crates/amux-server/src/api/opportunities.rs) runs this file every hour, serves the
answer, and starts a Home Work item for one when a person asks.

  scripts/cicd_opportunities.py                    compute, write opportunities.json
  scripts/cicd_opportunities.py --print [N]        and list the top N
  scripts/cicd_opportunities.py --no-github        no GitHub call; keeps what was cached
  scripts/cicd_opportunities.py --check-change A..B   refuse a change that removes, skips
                                                   or weakens a test without its proof

Reads: land gate receipts, land.log, e2e/durations.json, scripts/ci-checks-durations.json,
origin/main, and GitHub's run lists through the App's token (kept in
github-opportunities.json, so a refresh asks only for what is new). No model.

A source that could not be read leaves its detectors `measured: false` with the reason.
An opportunity is never computed from a missing source, and a zero is never written for one.
"""
import argparse
import collections
import glob
import hashlib
import json
import os
import re
import subprocess
import sys
import time

HOME = os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux")
OUT = os.path.join(HOME, "cicd-audit")
REPO = os.environ.get("AMUX_AUDIT_REPO") or os.path.expanduser("~/Dev/amux")
DAY = 86400.0
WINDOW_DAYS = 14
MONTH_DAYS = 30.44
MIN_N = 20          # records a claim about "never" or "usually" needs
MIN_AFTER = 10      # records after a landing before its saving is called measured
GH_CALLS = 45       # GitHub requests one refresh may make
SAMPLES = 4         # runs per workflow whose jobs are read
KEEP_GONE_DAYS = 14
RATES = {
    "gke_usd_hour": {"value": 0.17, "source": "c3d-standard-16 spot, approximate (docs/design/pipelines.md)"},
    "github_linux_usd_min": {"value": 0.006, "source": "GitHub's list price for a 2-core Linux runner on a private repository; the plan's included minutes are not subtracted"},
    "github_macos_usd_min": {"value": 0.062, "source": "GitHub's list price for a macOS runner on a private repository"},
}
# A test about any of these is never proposed for removal, merging or a later stage.
PROTECTED = re.compile(
    r"secur|secret|auth(?!or)|approv|permission|isolat|guard|migrat|backup|restore|delet|destr|vault|encrypt|credential|"
    r"(?<!design.)token|\bsso|\bmfa|scim|\bsign(?!al)|boundar|tenant|\bmembers?\b|\bgrant|privacy|leak|sanitiz|escap|xss|csrf|injection|"
    r"data.?loss|persist|durab|sigkill|rollback|revert|payment|spend|budget", re.I)


# ---------- small helpers ----------

def num(x):
    return x if isinstance(x, (int, float)) and not isinstance(x, bool) else None


def median(xs):
    xs = sorted(xs)
    n = len(xs)
    return None if not n else (xs[n // 2] if n % 2 else (xs[n // 2 - 1] + xs[n // 2]) / 2.0)


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round(p / 100.0 * (len(xs) - 1))))] if xs else None


def r1(x):
    return None if x is None else round(x, 1)


def read_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def write_json(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = "%s.%d.tmp" % (path, os.getpid())
    with open(tmp, "w") as f:
        json.dump(value, f, indent=1)
    os.replace(tmp, path)


def utc(s):
    import calendar
    try:
        return float(calendar.timegm(time.strptime((s or "")[:19], "%Y-%m-%dT%H:%M:%S")))
    except (ValueError, TypeError):
        return None


def dur(s):
    if s is None:
        return "not measured"
    s = float(s)
    if s < 90:
        return "%d s" % round(s)  # whole units read faster than decimals
    if s < 5400:
        return "%d min" % round(s / 60)
    return "%.1f h" % (s / 3600)


def git(*args, repo=None, stdin=None, timeout=20):
    try:
        r = subprocess.run(["git", "-C", repo or REPO] + list(args), capture_output=True, text=True,
                           timeout=timeout, input=stdin, errors="replace")
    except (OSError, subprocess.TimeoutExpired):
        return None
    return r.stdout if r.returncode == 0 else None


class Source(object):
    """Rows, or why there are none. `why` is empty exactly when the source was read."""

    def __init__(self, rows, why="", **extra):
        self.rows, self.why = rows, why
        self.__dict__.update(extra)


# ---------- sources ----------

def load_receipts(now):
    d = os.path.join(HOME, "land-gate", "receipts")
    if not os.path.isdir(d):
        return Source([], "no land gate receipts at " + d)
    rows = []
    for f in glob.glob(os.path.join(d, "*.json")):
        r = read_json(f)
        if isinstance(r, dict) and num(r.get("at")) and num(r.get("secs")) is not None and isinstance(r.get("legs"), dict):
            r["_path"] = f
            rows.append(r)
    rows.sort(key=lambda r: r["at"])
    return Source(rows, "" if rows else "the receipts directory holds no receipt")


def load_durations():
    e2e = read_json(os.path.join(REPO, "e2e", "durations.json"))
    text = git("show", "origin/main:e2e/durations.json")
    if text:
        try:
            e2e = json.loads(text)
        except ValueError:
            pass
    rows = {k: v for k, v in (e2e or {}).items() if num(v) is not None and "|" in k}
    return Source(rows, "" if rows else "e2e/durations.json could not be read")


def load_check_durations():
    v = None
    text = git("show", "origin/main:scripts/ci-checks-durations.json")
    try:
        v = json.loads(text) if text else read_json(os.path.join(REPO, "scripts", "ci-checks-durations.json"))
    except ValueError:
        pass
    rows = {k: s for k, s in ((v or {}).get("seconds") or {}).items() if num(s) is not None}
    return Source(rows, "" if rows else "scripts/ci-checks-durations.json could not be read")


def load_files_by_sha(now):
    """{sha: [files]} for origin/main in the window."""
    text = git("log", "origin/main", "--since=%d" % (now - WINDOW_DAYS * DAY), "--name-only", "--format=%x01%H")
    if text is None:
        return Source({}, "git log of origin/main failed in " + REPO)
    out = {}
    for part in text.split("\x01")[1:]:
        lines = part.split("\n")
        out[lines[0].strip()] = [l for l in lines[1:] if l.strip()]
    return Source(out, "" if out else "origin/main has no commit in the window")


def app_env():
    env = dict(os.environ)
    mint = os.path.join(HOME, "github-app", "get-token.sh")
    if not os.access(mint, os.X_OK):
        return None, "no GitHub App is set up on this server"
    env.pop("GH_TOKEN", None)
    try:
        r = subprocess.run([mint, "--min-remaining", "300", "--raw"], capture_output=True, text=True, timeout=20, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        return None, "the GitHub App gave no token: %s" % type(e).__name__
    if r.returncode or not r.stdout.strip():
        return None, "the GitHub App gave no token (exit %d)" % r.returncode
    env["GH_TOKEN"] = r.stdout.strip()
    return env, ""


def gh_get(env, path):
    try:
        r = subprocess.run(["gh", "api", path], capture_output=True, text=True, timeout=25, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        return None, "GitHub did not answer: %s" % type(e).__name__
    if r.returncode:
        return None, (r.stderr or r.stdout).strip()[:200]
    try:
        return json.loads(r.stdout), ""
    except ValueError:
        return None, "GitHub's answer did not parse"


def slim_run(r):
    return {"id": r["id"], "wf": (r.get("path") or "").split("/")[-1].split("@")[0] or r.get("name"), "name": r.get("name"),
            "status": r.get("status"), "ok": r.get("conclusion"), "event": r.get("event"), "branch": r.get("head_branch"),
            "sha": r.get("head_sha"), "created": utc(r.get("created_at")), "started": utc(r.get("run_started_at")),
            "ended": utc(r.get("updated_at")) if r.get("status") == "completed" else None, "try": r.get("run_attempt")}


def slim_jobs(v):
    return [{"name": j.get("name"), "labels": j.get("labels") or [], "runner": j.get("runner_name"), "ok": j.get("conclusion"),
             "created": utc(j.get("created_at")), "started": utc(j.get("started_at")), "ended": utc(j.get("completed_at"))}
            for j in v.get("jobs") or []]


def repos():
    """The GitHub repositories to read: this server's own, and any the owner's settings name."""
    out = []
    url = (git("remote", "get-url", "origin") or "").strip()
    m = re.search(r"github\.com[:/]([^/]+/[^/]+?)(?:\.git)?$", url)
    if m:
        out.append(m.group(1))
    kept = read_json(os.path.join(OUT, "opportunity-state.json")) or {}
    more = (kept.get("settings") or {}).get("repos") or []
    for s in [str(m) for m in more] + re.split(r"[,\s]+", os.environ.get("AMUX_CICD_REPOS") or ""):
        if re.fullmatch(r"[\w.-]+/[\w.-]+", s) and s not in out:
            out.append(s)
    return out


def refresh_github(now, slugs, get=gh_get, env=None):
    """{slug: {private, runs: {id: run}, jobs: {id: [job]}, artifacts, oldest, why}}. One refresh
    reads the newest pages back to what is kept, then goes further back until the window is full."""
    path = os.path.join(OUT, "github-opportunities.json")
    have = read_json(path) or {}
    if env is None:
        env, why = app_env()
        if env is None:
            for s in slugs:
                have.setdefault(s, {})["why"] = why
            return have
    for slug in slugs:
        h = have.setdefault(slug, {})
        budget = [GH_CALLS]
        fail = []

        def ask(p):
            if budget[0] <= 0:
                return None
            budget[0] -= 1
            v, why = get(env, "repos/%s%s" % (slug, p))
            if v is None:
                fail.append(why)
            return v
        runs, jobs = h.setdefault("runs", {}), h.setdefault("jobs", {})
        if "private" not in h:
            v = ask("")
            if v:
                h["private"] = bool(v.get("private"))
        newest = max([r["created"] or 0 for r in runs.values()] or [0])
        # Unfinished runs are asked again by re-reading the pages they are on.
        open_from = min([r["created"] or now for r in runs.values() if r["status"] != "completed" and (r["created"] or 0) > now - DAY] or [newest])
        for page in range(1, 16):
            v = ask("/actions/runs?per_page=100&page=%d" % page)
            rows = [slim_run(r) for r in (v or {}).get("workflow_runs") or []]
            runs.update({str(r["id"]): r for r in rows})
            if not rows or min(r["created"] or 0 for r in rows) < max(open_from, now - WINDOW_DAYS * DAY):
                break
        # Jobs of a few runs of the workflows that ran most, spread over the days that are kept.
        by = collections.defaultdict(list)
        for r in runs.values():
            if r["status"] == "completed" and r["ok"] != "skipped":
                by[r["wf"], "cancelled" if r["ok"] == "cancelled" else "ran"].append(r)
        for (_, _), rs in sorted(by.items(), key=lambda kv: -len(kv[1])):
            rs.sort(key=lambda r: -(r["created"] or 0))
            need = SAMPLES - sum(1 for r in rs if str(r["id"]) in jobs)
            for r in rs[::max(1, len(rs) // SAMPLES)]:
                if need <= 0 or budget[0] <= 10:
                    break
                if str(r["id"]) in jobs:
                    continue
                v = ask("/actions/runs/%s/jobs?per_page=100" % r["id"])
                if v is not None:
                    jobs[str(r["id"])] = slim_jobs(v)
                    need -= 1
        if now - (h.get("artifacts") or {}).get("at", 0) > DAY:
            sizes, seen = [], 0
            for page in (1, 2, 3):
                v = ask("/actions/artifacts?per_page=100&page=%d" % page)
                for a in (v or {}).get("artifacts") or []:
                    seen += 1
                    sizes.append([a.get("name"), a.get("size_in_bytes") or 0, utc(a.get("created_at")), utc(a.get("expires_at"))])
            if seen:
                h["artifacts"] = {"at": now, "rows": sizes}
        # Older days, a page at a time by date, until the window is covered.
        oldest = min([r["created"] or now for r in runs.values()] or [now])
        while runs and oldest > now - WINDOW_DAYS * DAY and budget[0] > 3 and not fail:
            stamp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(oldest))
            v = ask("/actions/runs?per_page=100&created=%%3C%s" % stamp)
            rows = [slim_run(r) for r in (v or {}).get("workflow_runs") or []]
            new = {str(r["id"]): r for r in rows if str(r["id"]) not in runs}
            if not new:
                h["reached_start"] = v is not None
                break
            runs.update(new)
            oldest = min(r["created"] or oldest for r in rows)
        for k in [k for k, r in runs.items() if (r["created"] or 0) < now - WINDOW_DAYS * DAY]:
            runs.pop(k)
            jobs.pop(k, None)
        h["why"] = fail[0] if fail and not runs else ""
        h["last_error"] = fail[0] if fail else ""
        h["at"] = now
    write_json(path, have)
    return have


class Data(object):
    """Everything a detector reads. Tests build one by hand."""

    def __init__(self, now, receipts=None, durations=None, checks=None, files=None, github=None, land=None, rates=None):
        self.now = now
        none = Source([], "not loaded")
        self.receipts = receipts or none
        self.durations = durations or Source({}, "not loaded")
        self.checks = checks or Source({}, "not loaded")
        self.files = files or Source({}, "not loaded")
        self.land = land or none
        self.github = github or {}
        self.rates = dict(RATES, **(rates or {}))
        self.slug = next(iter(self.github), "") or "this repository"

    def rate(self, k):
        return num((self.rates.get(k) or {}).get("value")) or 0.0

    def window(self, since=None, until=None):
        a = self.now - WINDOW_DAYS * DAY if since is None else since
        b = self.now if until is None else until
        return [r for r in self.receipts.rows if a <= r["at"] <= b]

    def runs(self, slug, since=None, until=None):
        a = self.now - WINDOW_DAYS * DAY if since is None else since
        b = self.now if until is None else until
        return [r for r in ((self.github.get(slug) or {}).get("runs") or {}).values() if a <= (r["created"] or 0) <= b]


# ---------- what a check spent ----------

def legs_of(r):
    """Seconds of the legs that run side by side, taken from the runner's own verdict when the
    check ran there."""
    out = {}
    legs = r["legs"]
    inner = (legs.get("pool") or {}).get("legs") or {}
    for k in ("rust", "e2e", "checks", "push_hooks", "review"):
        for src in (legs, inner):
            s = num((src.get(k) or {}).get("secs")) if isinstance(src.get(k), dict) else None
            if s is not None:
                out[k] = max(s, out.get(k, 0))
    if not inner and num((legs.get("pool") or {}).get("secs")) is not None:
        out["pool"] = legs["pool"]["secs"]
    return out


def wall_cut(r, leg, cut):
    """Seconds the check gets shorter when `leg` loses `cut` seconds. The legs run side by side,
    so a cut in a leg that is not the longest saves nobody any waiting."""
    legs = legs_of(r)
    if leg not in legs:
        return 0.0
    now = max(legs.values())
    rest = [v for k, v in legs.items() if k != leg] or [0]
    return max(0.0, now - max(max(rest), legs[leg] - cut))


def test_secs(summary):
    m = re.search(r"Summary \[\s*([\d.]+)s\]", summary or "")
    return float(m.group(1)) if m else None


def changes(rows):
    """Distinct changes among receipts. A change checked four times is one land."""
    return len({r.get("patch_id") or r.get("head") for r in rows})


def spec_of(test):
    m = re.search(r"([\w./-]+\.spec\.ts)", str(test))
    return m.group(1) if m else None


def results(r, leg):
    """(failed here, failed here and on main, passed only on a rerun) as test names."""
    v = r["legs"].get(leg) or {}
    p = r["legs"].get("pool") or {}
    names = lambda xs: [str(x.get("test") if isinstance(x, dict) else x) for x in xs or []]
    fail, inh, flaky = names(v.get("failing")), names(v.get("inherited")), names(v.get("flaky"))
    fail += [t.split(": ", 1)[1] for t in names(p.get("failing")) if t.startswith(leg + ": ")]
    for key, into in (("inherited", inh), ("flaky", flaky)):
        into += [str(x.get("test")) for x in p.get(key) or [] if isinstance(x, dict) and x.get("leg") == leg]
    return fail, inh, flaky


def ran_specs(r):
    v = r["legs"].get("e2e") or {}
    return set(v.get("specs") or []) if num(v.get("secs")) else set()


def spec_secs(D, spec):
    return sum(v for k, v in D.durations.rows.items() if k.split("|", 1)[1] == spec)


def lands_month(rows, days):
    return changes(rows) / max(days, 0.5) * MONTH_DAYS


def span_days(D, rows):
    return max(0.5, (D.now - min(r["at"] for r in rows)) / DAY) if rows else 0.5


# ---------- measures: the number an opportunity is judged by, before and after ----------
# Each answers (value, n, why). The same function gives the evidence today and the result
# after the work lands, so a saving is never judged by a second definition.

def m_leg_overhead(D, a, since, until):
    """Seconds of the rust leg that ran no test, per check."""
    xs = []
    for r in D.window(since, until):
        for legs in (r["legs"], (r["legs"].get("pool") or {}).get("legs") or {}):
            v = legs.get("rust") if isinstance(legs.get("rust"), dict) else {}
            t = test_secs(v.get("summary"))
            if num(v.get("secs")) and t is not None:
                xs.append(max(0.0, v["secs"] - t))
    return median(xs), len(xs), "" if xs else "no check in the period recorded both its rust time and its test time"


def m_spec_seconds(D, a, since, until):
    """Browser-test seconds these spec files cost per change checked, from the timing file."""
    rows = [r for r in D.window(since, until) if r["legs"].get("e2e")]
    if D.durations.why:
        return None, 0, D.durations.why
    if not rows:
        return None, 0, "no check in the period"
    want = set(a["specs"])
    total = sum(spec_secs(D, s) for r in rows for s in ran_specs(r) & want)
    return total / changes(rows), len(rows), ""


def m_flaky_reruns(D, a, since, until):
    rows = D.window(since, until)
    if not rows:
        return None, 0, "no check in the period"
    want = set(a["tests"])
    n = sum(1 for r in rows if want & set(results(r, a["leg"])[2]))
    return n * 100.0 / len(rows), len(rows), ""


def m_inherited(D, a, since, until):
    rows = D.window(since, until)
    if not rows:
        return None, 0, "no check in the period"
    want = set(a["tests"])
    n = sum(1 for r in rows if want & set(results(r, a["leg"])[1]))
    return n * 100.0 / len(rows), len(rows), ""


def m_repeat_checks(D, a, since, until):
    """Seconds per change spent checking a patch that had already passed."""
    rows, seen, extra = D.window(since, until), set(), 0.0
    if not rows:
        return None, 0, "no check in the period"
    for r in rows:
        p = r.get("patch_id")
        if p and p in seen:
            extra += r["secs"]
        if p and r.get("pass"):
            seen.add(p)
    return extra / changes(rows), len(rows), ""


def m_retry_checks(D, a, since, until):
    """Seconds per change spent on checks that did not pass."""
    rows = D.window(since, until)
    if not rows:
        return None, 0, "no check in the period"
    return sum(r["secs"] for r in rows if not r.get("pass")) / changes(rows), len(rows), ""


def m_unattributed(D, a, since, until):
    """Seconds of a check that no leg accounts for: lines, locks and a loaded machine."""
    xs = []
    for r in D.window(since, until):
        w = num((r["legs"].get("load") or {}).get("waited_s")) or 0
        legs = [num(v.get("secs")) or 0 for k, v in r["legs"].items() if isinstance(v, dict)]
        xs.append(max(0.0, r["secs"] - max(legs or [0]) - w) + w)
    return median(xs), len(xs), "" if xs else "no check in the period"


def m_review_usd(D, a, since, until):
    rows = D.window(since, until)
    if not rows:
        return None, 0, "no check in the period"
    usd = 0.0
    for r in rows:
        v = r["legs"].get("review") or {}
        if (num(v.get("round")) or 1) > 1:
            usd += num(v.get("cost_usd")) or 0
    return usd / changes(rows), len(rows), ""


def m_line_wait(D, a, since, until):
    lo = D.now - WINDOW_DAYS * DAY if since is None else since
    hi = D.now if until is None else until
    xs = [l["wait"] for l in D.land.rows if l["repo"] == a["repo"] and lo <= l["at"] <= hi]
    return median(xs), len(xs), "" if xs else (D.land.why or "no land in the period")


def job_minutes(D, slug, wf, state):
    """(average minutes over all jobs of one run, runs sampled, place) from the sampled runs. The
    average, because it is multiplied by a number of runs. A job that never got a runner used none."""
    g = D.github.get(slug) or {}
    xs, where = [], collections.Counter()
    for i, js in (g.get("jobs") or {}).items():
        r = (g.get("runs") or {}).get(i)
        if not r or r["wf"] != wf or (r["ok"] == "cancelled") != (state == "cancelled"):
            continue
        mins = [(j["ended"] - j["started"]) / 60.0 for j in js if j["ended"] and j["started"] and j["ended"] > j["started"] and j["runner"]]
        xs.append(sum(mins))
        for j in js:
            where[place(j)] += 1
    return sum(xs) / len(xs) if xs else None, len(xs), (where.most_common(1)[0][0] if where else None)


def place(j):
    l = " ".join(j.get("labels") or []).lower()
    if "macos" in l:
        return "github-macos"
    if "ubuntu" in l or "GitHub Actions" in (j.get("runner") or ""):
        return "github-linux"
    return "own"


def usd_per_min(D, slug, where):
    """(rate, why) for one runner minute. None when nobody recorded what the machine costs."""
    if where in ("github-linux", "github-macos"):
        if not (D.github.get(slug) or {}).get("private", True):
            return 0.0, "GitHub charges nothing for its standard runners on a public repository"
        k = "github_linux_usd_min" if where == "github-linux" else "github_macos_usd_min"
        return D.rate(k), "%g USD a minute: %s" % (D.rate(k), D.rates[k].get("source"))
    if where == "own":
        return None, "it runs on our own runners, whose cost per minute is not recorded for this workflow"
    return None, "no run of it was sampled, so where it runs is not known"


def pick_runs(D, slug, a, since, until):
    rs = [r for r in D.runs(slug, since, until) if r["wf"] == a["workflow"] and r["ok"] != "skipped"]
    how = a["pick"]
    if how == "cancelled":
        return [r for r in rs if r["ok"] == "cancelled"], rs
    if how == "docs":
        return [r for r in rs if r["event"] == "push" and docs_only(D.files.rows.get(r["sha"]))], rs
    if how == "repeat":
        # Only a workflow that judges commits, and only runs with no inputs: a dispatch can ask for
        # something else each time, and a purely timed job looks at the clock and not at the commit.
        seen, out = set(), []
        judged = [r for r in rs if r["event"] in ("push", "schedule")] if any(r["event"] == "push" for r in rs) else []
        for r in sorted(judged, key=lambda r: r["created"]):
            if r["ok"] == "success" and r["sha"] in seen:
                out.append(r)
            if r["ok"] == "success":
                seen.add(r["sha"])
        return out, rs
    if how == "red":
        return [r for r in rs if r["ok"] in ("failure", "timed_out", "startup_failure")], rs
    return rs, rs


def m_workflow_minutes(D, a, since, until):
    """Runner minutes a day spent on the runs this opportunity is about."""
    slug = a["repo"]
    picked, rs = pick_runs(D, slug, a, since, until)
    if not D.github.get(slug) or not rs:
        return None, 0, "no run of it in the period" if D.github.get(slug) else "GitHub was not read"
    per, n, _ = job_minutes(D, slug, a["workflow"], "cancelled" if a["pick"] == "cancelled" else "ran")
    if per is None:
        return None, 0, "the jobs of no such run were read"
    lo = min(r["created"] for r in rs) if since is None else since
    days = max(0.5, ((D.now if until is None else until) - lo) / DAY)
    return len(picked) * per / days, len(rs), ""


MEASURES = {
    "leg_overhead": (m_leg_overhead, "seconds a check"),
    "spec_seconds": (m_spec_seconds, "test seconds a land"),
    "flaky_reruns": (m_flaky_reruns, "% of checks"),
    "inherited": (m_inherited, "% of checks"),
    "repeat_checks": (m_repeat_checks, "seconds a land"),
    "retry_checks": (m_retry_checks, "seconds a land"),
    "unattributed": (m_unattributed, "seconds a check"),
    "review_usd": (m_review_usd, "USD a land"),
    "line_wait": (m_line_wait, "seconds a land"),
    "workflow_minutes": (m_workflow_minutes, "runner minutes a day"),
}


def measured_now(D, name, args, since=None, until=None):
    fn, unit = MEASURES[name]
    v, n, why = fn(D, args, since, until)
    return {"name": name, "args": args, "unit": unit, "value": None if v is None else round(v, 3), "n": n, "why": why or None}


# ---------- detectors ----------

def opp(D, kind, repo, title, subject, evidence, population, measure, how, secs=None, secs_why=None, usd=None, usd_why=None,
        minutes=None, risk="low", risk_why="", confidence="medium", goal="", files=(), subjects=(), links=(), protected=False):
    oid = "%s-%s" % (kind.replace("_", "-"), hashlib.sha256(("%s|%s|%s" % (kind, repo, subject)).encode()).hexdigest()[:10])
    return {
        "id": oid, "kind": kind, "repository": repo, "title": title,
        "evidence": evidence, "links": [{"label": l, "href": h} for l, h in links], "population": population,
        "saving": {"estimate": True, "seconds_per_land": r1(secs), "seconds_why": secs_why, "usd_per_month": None if usd is None else round(usd, 2),
                   "usd_why": usd_why, "runner_minutes_per_month": r1(minutes), "how": how},
        "risk": {"level": risk, "why": risk_why}, "confidence": confidence, "goal": goal, "files": list(files),
        "subjects": sorted(set(subjects))[:200], "protected": protected, "measure": measure, "owner": None,
    }


def population(D, rows, what):
    return {"n": len(rows), "what": what, "from": int(min(r["at"] for r in rows)) if rows else None, "to": int(D.now)}


def run_links(rows):
    """The newest runs behind these checks. Only a check that ran on the pool has one."""
    urls = [((r["legs"].get("pool") or {}).get("run_url")) for r in sorted(rows, key=lambda r: -r["at"])]
    return [("Run %s" % u.rsplit("/", 1)[-1], u) for u in list(dict.fromkeys(filter(None, urls)))[:3]]


NO_BILL = "the checks run on this machine and on pods whose share per test is not recorded"


def d_build_overhead(D):
    m = measured_now(D, "leg_overhead", {})
    if m["value"] is None or m["n"] < 5:
        return [], m["n"], m["why"] or "only %d checks recorded both times" % m["n"]
    rows = [r for r in D.window() if legs_of(r).get("rust") and test_secs((r["legs"].get("rust") or {}).get("summary")) is not None]
    if m["value"] < 120:
        return [], m["n"], ""
    tests = median([test_secs(r["legs"]["rust"]["summary"]) for r in rows]) or 0
    cut = m["value"] / 2
    secs = sum(wall_cut(r, "rust", cut) for r in rows) / changes(rows) if rows else None
    return [opp(D, "repeated_build", D.slug, "A Rust check spends %s building and waiting, and %s running tests" % (dur(m["value"]), dur(tests)), "rust",
                ["Half of %d checks spent %s or more of the rust leg on something other than tests." % (m["n"], dur(m["value"])),
                 "The tests themselves took %s at the median." % dur(tests)],
                population(D, rows, "checks with both a rust time and a test time"), m,
                "Assumes half of the time outside tests can go, and counts it only where the rust leg was the longest.",
                secs=secs, usd=None, usd_why=NO_BILL, risk="medium", risk_why="A wrong cache key can test the wrong code.",
                goal="Cut the part of the rust leg that runs no test, without running fewer tests.",
                files=["scripts/land_gate.py", "scripts/land-runner/run.py", "scripts/land-runner/setup.sh", "Cargo.toml"], subjects=["rust leg"], links=run_links(rows))], m["n"], ""


def spec_history(D):
    """{spec: [times run, times failed or needed a rerun]} and the receipts they are over."""
    rows = [r for r in D.window() if ran_specs(r)]
    out = collections.defaultdict(lambda: [0, 0])
    for r in rows:
        bad = set(filter(None, map(spec_of, sum(map(list, results(r, "e2e")), []))))
        for s in ran_specs(r):
            out[s][0] += 1
            out[s][1] += s in bad
    return out, rows


def e2e_scale(D, rows):
    """Wall seconds of the browser leg per second of listed test time. Files run side by side."""
    xs = []
    for r in rows:
        listed = sum(spec_secs(D, s) for s in ran_specs(r))
        if listed > 30:
            xs.append(r["legs"]["e2e"]["secs"] / listed)
    return median(xs)


def d_never_failed(D):
    if D.receipts.why or D.durations.why:
        return [], 0, D.receipts.why or D.durations.why
    hist, rows = spec_history(D)
    if len(rows) < MIN_N:
        return [], len(rows), "only %d checks ran browser tests; %d are needed to say never" % (len(rows), MIN_N)
    quiet = {s: n for s, (n, bad) in hist.items() if n >= MIN_N and not bad and spec_secs(D, s) > 0}
    kept = [s for s in quiet if PROTECTED.search(s)]
    quiet = {s: n for s, n in quiet.items() if s not in kept}
    if not quiet:
        return [], len(rows), ""
    m = measured_now(D, "spec_seconds", {"specs": sorted(quiet)})
    scale = e2e_scale(D, rows) or 1.0
    days = span_days(D, rows)
    # Assume half the runs were for changes the file does not cover.
    secs = sum(wall_cut(r, "e2e", 0.5 * scale * sum(spec_secs(D, s) for s in ran_specs(r) & set(quiet))) for r in rows) / changes(rows)
    top = sorted(quiet, key=lambda s: -spec_secs(D, s) * quiet[s])
    ev = ["%s: %d runs, no failure, %s each" % (s, quiet[s], dur(spec_secs(D, s))) for s in top[:8]]
    if kept:
        ev.append("%d more never failed and are left out, because they cover security, approvals, data or migrations." % len(kept))
    return [opp(D, "never_failed", D.slug, "%s not failed in %d days and cost%s %s of test time a land" % ("1 browser test file has" if len(quiet) == 1 else "%d browser test files have" % len(quiet), round(days), "s" if len(quiet) == 1 else "", dur(m["value"])),
                "e2e", ev, population(D, rows, "checks that ran browser tests; each file ran at least %d times" % MIN_N), m,
                "Assumes half of their runs were for changes they do not cover, and counts it only where the browser leg was the longest.",
                secs=secs, usd=None, usd_why=NO_BILL, risk="medium",
                risk_why="A test that has not failed still protects something. This proposes running it when it is relevant, or making it faster.",
                goal="Run these files only for changes that can affect them, or make them faster. Keep every one.",
                files=["scripts/ci-affected.mjs", "e2e/durations.json"] + ["e2e/" + s for s in top[:12]], subjects=quiet)], len(rows), ""


def d_slow_tests(D):
    if D.receipts.why or D.durations.why:
        return [], 0, D.receipts.why or D.durations.why
    hist, rows = spec_history(D)
    if not rows:
        return [], 0, "no check ran browser tests in the window"
    scale = e2e_scale(D, rows) or 1.0
    total = sum(spec_secs(D, s) * n for s, (n, _) in hist.items()) or 1.0
    out = []
    for s in sorted(hist, key=lambda s: -spec_secs(D, s) * hist[s][0])[:3]:
        each, n = spec_secs(D, s), hist[s][0]
        if each < 60 or n < 5:
            continue
        m = measured_now(D, "spec_seconds", {"specs": [s]})
        secs = sum(wall_cut(r, "e2e", scale * each / 2) for r in rows if s in ran_specs(r)) / changes(rows)
        out.append(opp(D, "slow_test", D.slug, "%s takes %s and ran in %d of %d browser checks" % (s, dur(each), n, len(rows)), s,
                       ["%s across desktop and mobile, from e2e/durations.json." % dur(each),
                        "%.0f%% of all listed browser test time in the window." % (100 * each * n / total)],
                       population(D, rows, "checks that ran browser tests"), m,
                       "Assumes the file can take half as long, and counts it only where the browser leg was the longest.",
                       secs=secs, usd=None, usd_why=NO_BILL, risk="low", risk_why="Every assertion stays.",
                       goal="Make this file take half as long with the same assertions.", files=["e2e/" + s], subjects=[s], links=run_links([r for r in rows if s in ran_specs(r)]), protected=bool(PROTECTED.search(s))))
    return out, len(rows), ""


def d_slow_checks(D):
    if D.checks.why:
        return [], 0, D.checks.why
    rows = D.checks.rows
    top = sorted(rows, key=lambda k: -rows[k])[:10]
    total, part = sum(rows.values()), sum(rows[k] for k in top)
    if part < 300:
        return [], len(rows), ""
    a = {"repo": D.slug, "workflow": "checks.yml", "pick": "all"}
    m = measured_now(D, "workflow_minutes", a)
    lands = len({r["sha"] for r in D.runs(D.slug) if r["wf"] == "checks.yml"})
    per_month = m["n"] and D.github.get(D.slug) and m["n"] / max(0.5, run_days(D, D.slug)) * MONTH_DAYS
    return [opp(D, "slow_test", D.slug, "10 of %d script checks take %.0f%% of the checks workflow's test time" % (len(rows), 100 * part / total), "checks",
                ["%s: %s" % (k, dur(rows[k])) for k in top], {"n": len(rows), "what": "checks with a recorded time in scripts/ci-checks-durations.json", "from": None, "to": int(D.now)}, m,
                "Assumes the ten can take half as long; %s runs over %d commits." % (m["n"], lands),
                secs=None, secs_why="it runs after the push, so no land waits for it", usd=0.0 if (D.github.get(D.slug) or {}).get("private") is False else None,
                usd_why=usd_per_min(D, D.slug, "github-linux")[1] if D.github.get(D.slug) else "GitHub was not read",
                minutes=per_month * part / 2 / 60 if per_month else None, risk="low", risk_why="Every assertion stays.",
                goal="Make the ten slowest checks take half as long with the same assertions.", files=["scripts/ci-checks-durations.json", ".github/workflows/checks.yml"],
                subjects=top, protected=any(PROTECTED.search(k) for k in top))], len(rows), ""


def d_fail_together(D):
    if D.receipts.why:
        return [], 0, D.receipts.why
    where, rows = collections.defaultdict(set), D.window()
    for i, r in enumerate(rows):
        fail, inh, flaky = results(r, "e2e")
        for t in fail + inh:
            where[t].add(i)
    groups = collections.defaultdict(list)
    for t, seen in where.items():
        if len(seen) >= 5 and not PROTECTED.search(t):
            groups[spec_of(t), frozenset(seen)].append(t)
    by_spec = {}
    for (s, seen), ts in groups.items():
        if s and len(ts) >= 2 and len(seen) > len(by_spec.get(s, (0, ()))[1]):
            by_spec[s] = (ts, seen)
    if not by_spec:
        return [], len(rows), ""
    m = measured_now(D, "spec_seconds", {"specs": sorted(by_spec)})
    e2e = [r for r in rows if ran_specs(r)]
    scale = e2e_scale(D, e2e) or 1.0
    secs = sum(wall_cut(r, "e2e", 0.5 * scale * sum(spec_secs(D, s) for s in ran_specs(r) & set(by_spec))) for r in e2e) / max(1, changes(e2e))
    order = sorted(by_spec, key=lambda s: -len(by_spec[s][1]))
    return [opp(D, "redundant_tests", D.slug, "%d browser test files hold tests that always fail together" % len(by_spec), "e2e",
                ["%s: %d tests failed in the same %d checks and never apart" % (s, len(by_spec[s][0]), len(by_spec[s][1])) for s in order[:8]],
                population(D, rows, "checks; a pair counts after 5 shared failures"), m,
                "Assumes one of each pair is enough on most changes, and counts it only where the browser leg was the longest.",
                secs=secs, usd=None, usd_why=NO_BILL, risk="medium", risk_why="Two tests can fail together and still cover different code.", confidence="low",
                goal="Show which of these tests cover the same code, then merge the duplicates or run one of them first.",
                files=["e2e/" + s for s in order[:12]], subjects=order)], len(rows), ""


def d_flaky(D):
    """One per browser file or Rust test, so two workers never fix the same file."""
    if D.receipts.why:
        return [], 0, D.receipts.why
    rows, hits, tests = D.window(), collections.Counter(), collections.defaultdict(collections.Counter)
    for r in rows:
        for leg in ("rust", "e2e"):
            here = collections.defaultdict(set)
            for t in results(r, leg)[2]:
                here[spec_of(t) or t].add(t)
            for k, ts in here.items():
                hits[leg, k] += 1
                tests[leg, k].update(ts)
    out = []
    for (leg, k), n in hits.most_common(5):
        if n < 5:
            break
        names = [t for t, _ in tests[leg, k].most_common()]
        m = measured_now(D, "flaky_reruns", {"leg": leg, "tests": names[:20]})
        each = spec_secs(D, k) if spec_of(k) else None
        short = k if len(k) < 90 else k[:87] + "..."
        out.append(opp(D, "flaky_test", D.slug, "%s passed only on a rerun in %d checks" % (short, n), leg + k,
                       ["%d of %d checks (%.1f%%) ran it again." % (n, len(rows), 100.0 * n / len(rows))] + ["%s: %d" % (t[:140], tests[leg, k][t]) for t in names[:5] if t != k] +
                       ["One rerun of its file is about %s." % dur(each) if each else "The time of its rerun is not recorded."],
                       population(D, rows, "checks"), m,
                       "Reruns times the file's own time, over the changes checked." if each else "The number of reruns is measured; their time is not.",
                       secs=n * each / changes(rows) if each else None, secs_why=None if each else "the receipt does not record how long the rerun took",
                       usd=None, usd_why=NO_BILL, risk="low", risk_why="Fixing the cause keeps the test.", confidence="high",
                       goal="Find why it needs a rerun and fix that. A longer timeout or a retry is not the fix.",
                       files=["e2e/" + k] if spec_of(k) else ["crates/"], subjects=names, links=run_links([r for r in rows if set(names) & set(results(r, leg)[2])]), protected=any(PROTECTED.search(t) for t in names)))
    return out, len(rows), ""


def d_red_on_main(D):
    if D.receipts.why:
        return [], 0, D.receipts.why
    rows, out = D.window(), []
    recent = [r for r in rows if r["at"] > D.now - 3 * DAY]
    for leg in ("rust", "e2e"):
        hits = collections.Counter(t for r in recent for t in set(results(r, leg)[1]))
        worst = [t for t, n in hits.most_common(12) if n >= 5]
        if not worst:
            continue
        m = measured_now(D, "inherited", {"leg": leg, "tests": worst})
        touched = [r for r in recent if set(worst) & set(results(r, leg)[1])]
        out.append(opp(D, "red_on_main", D.slug, "%d %s tests fail on main and were re-proved in %d checks in 3 days" % (len(worst), "browser" if leg == "e2e" else "Rust", len(touched)), leg,
                       ["%s: %d checks" % (t[:110], hits[t]) for t in worst[:8]], population(D, recent, "checks in the last 3 days"), m,
                       "Each such check builds and runs main again to show the failure is not the change's. That time is not split out in the receipt.",
                       secs=None, secs_why="the receipt does not split out the second run on main", usd=None, usd_why=NO_BILL,
                       risk="low", risk_why="The tests stay; what they found gets fixed.", confidence="high",
                       goal="Make these tests pass on main by fixing what they found.", files=["e2e/", "crates/"], subjects=worst, links=run_links(touched),
                       protected=any(PROTECTED.search(t) for t in worst)))
    return out, len(recent), ""


def d_repeat_checks(D):
    if D.receipts.why:
        return [], 0, D.receipts.why
    out, rows = [], D.window()
    n_ch = changes(rows) or 1
    m = measured_now(D, "repeat_checks", {})
    seen, again = set(), []
    for r in rows:
        p = r.get("patch_id")
        if p in seen:
            again.append(r)
        if r.get("pass") and p:
            seen.add(p)
    if len(again) >= 5 and m["value"]:
        out.append(opp(D, "duplicate_check", D.slug, "%d checks ran again on a patch that had already passed" % len(again), "patch",
                       ["%s in total, %s at the median." % (dur(sum(r["secs"] for r in again)), dur(median([r["secs"] for r in again]))),
                        "%d of %d changes were affected." % (changes(again), n_ch)], population(D, rows, "checks"), m,
                       "Assumes half of them were needed because main had moved under the patch.", secs=m["value"] / 2, usd=None, usd_why=NO_BILL,
                       risk="medium", risk_why="A pass on an older main does not prove the patch on the new one.",
                       goal="Reuse a pass when nothing the patch's tests read has changed on main, and say so in the receipt.",
                       files=["scripts/land_gate.py"], subjects=["same patch"]))
    red = [r for r in rows if not r.get("pass")]
    if len(red) >= 10:
        why = collections.Counter(b for r in red for b in r.get("blocked_by") or [])
        fast = [r for r in red if legs_of(r)]
        m2 = measured_now(D, "retry_checks", {})
        out.append(opp(D, "retry", D.slug, "%d of %d checks did not pass, and took %s a land" % (len(red), len(rows), dur(m2["value"])), "failed",
                       ["Stopped by: " + ", ".join("%s %d" % kv for kv in why.most_common(6)) + ".", "Half took %s or more before saying so." % dur(median([r["secs"] for r in fast]))],
                       population(D, rows, "checks"), m2, "Assumes the answer can come in half the time, by running first what usually stops a check.",
                       secs=(m2["value"] or 0) / 2, usd=None, usd_why=NO_BILL, risk="low", risk_why="Same checks, in a different order.",
                       goal="Say no sooner: run first the leg and the tests that most often stop this kind of change.", files=["scripts/land_gate.py", "scripts/ci-affected.mjs"], subjects=sorted(why), links=run_links(red)))
    return out, len(rows), ""


def d_review_rounds(D):
    if D.receipts.why:
        return [], 0, D.receipts.why
    rows = [r for r in D.window() if num((r["legs"].get("review") or {}).get("cost_usd")) is not None]
    if len(rows) < MIN_N:
        return [], len(rows), "only %d checks recorded what their review cost" % len(rows)
    later = [r for r in rows if (num(r["legs"]["review"].get("round")) or 1) > 1]
    cost = lambda rs: sum(r["legs"]["review"]["cost_usd"] for r in rs)
    m = measured_now(D, "review_usd", {})
    days = span_days(D, rows)
    if cost(later) < 5:
        return [], len(rows), ""
    return [opp(D, "retry", D.slug, "Second and later review rounds cost $%.0f in %d days" % (cost(later), round(days)), "review",
                ["All reviews: $%.0f over %d checks." % (cost(rows), len(rows)), "%d of them were a second or later round." % len(later),
                 "A round took %s at the median." % dur(median([num(r["legs"]["review"].get("secs")) or 0 for r in later]))],
                population(D, rows, "checks whose receipt has a review cost"), m, "Assumes half of the later rounds' cost can go. The cost itself is measured, at list price.",
                secs=sum(wall_cut(r, "review", legs_of(r).get("review", 0) / 2) for r in later) / changes(rows), usd=cost(later) / days * MONTH_DAYS / 2, usd_why=None,
                risk="medium", risk_why="A narrower second round can miss what the fix broke.", confidence="medium",
                goal="Make a later round read what changed since the last one and the findings still open.", files=["scripts/land_review.py", "scripts/land_gate.py"], subjects=["review rounds"])], len(rows), ""


def d_waits(D):
    out, n = [], 0
    rows = D.window()
    if rows:
        m = measured_now(D, "unattributed", {})
        n += m["n"]
        loaded = sum(1 for r in rows if (r["legs"].get("load") or {}).get("pressure") in ("critical", "strained"))
        if (m["value"] or 0) >= 60:
            out.append(opp(D, "wait", D.slug, "Half of all checks wait %s or more on a line, a lock or a loaded machine" % dur(m["value"]), "gate",
                           ["No leg of the check accounts for this time.", "%d of %d checks met a strained or critical machine." % (loaded, len(rows))],
                           population(D, rows, "checks"), m, "Assumes half of the median wait can go.", secs=m["value"] / 2 * len(rows) / changes(rows), usd=None,
                           usd_why="waiting uses no runner", risk="low", risk_why="No check changes.", goal="Name the longest wait in this gap, then cut it.",
                           files=["scripts/land_gate.py", "scripts/land-runner/run.py"], subjects=["gate wait"], links=run_links(rows)))
    for repo in sorted({l["repo"] for l in D.land.rows}):
        m = measured_now(D, "line_wait", {"repo": repo})
        n += m["n"]
        if m["n"] >= MIN_N and m["value"] >= 60:
            xs = [l["wait"] for l in D.land.rows if l["repo"] == repo]
            out.append(opp(D, "wait", repo, "A land waits %s in the merge line" % dur(m["value"]), "line",
                           ["Half wait longer, and one in ten waits %s or more." % dur(pct(xs, 90))], {"n": len(xs), "what": "lands in land.log", "from": int(min(l["at"] for l in D.land.rows if l["repo"] == repo)), "to": int(D.now)}, m,
                           "Assumes half of the median wait can go.", secs=m["value"] / 2, usd=None, usd_why="waiting uses no runner", risk="low", risk_why="No check changes.",
                           goal="Cut the time a land spends queued behind others.", files=["amux"], subjects=["merge line"]))
    why = "" if rows or D.land.rows else (D.receipts.why or D.land.why)
    return out, n, why


DOCS = re.compile(r"(^docs/|\.mdx?$|^gtm/|^notes/|\.(png|jpe?g|gif|svg|webp|mp4|pdf)$)")


def docs_only(files):
    return bool(files) and all(DOCS.search(f) for f in files)


def run_days(D, slug):
    rs = D.runs(slug)
    return max(0.5, (D.now - min(r["created"] for r in rs)) / DAY) if rs else 0.5


def wf_link(slug, wf):
    return "https://github.com/%s/actions/workflows/%s" % (slug, wf)


def github_gap(D):
    for g in D.github.values():
        if g.get("runs"):
            return ""
    whys = [g.get("why") for g in D.github.values() if g.get("why")]
    return whys[0] if whys else "GitHub was not read"


def ci_opp(D, slug, wf, pick, kind, title, evidence, how, part=1.0, **kw):
    """One workflow's wasted runs, as an opportunity; None under an hour of runner time a month."""
    m = measured_now(D, "workflow_minutes", {"repo": slug, "workflow": wf, "pick": pick})
    if m["value"] is None:
        return None
    month = m["value"] * MONTH_DAYS * part
    if month < 60:
        return None
    per, n, where = job_minutes(D, slug, wf, "cancelled" if pick == "cancelled" else "ran")
    rate, why = usd_per_min(D, slug, where)
    picked, rs = pick_runs(D, slug, m["args"], None, None)
    links = [("The workflow's runs", wf_link(slug, wf))] + [("Run %s" % r["id"], "https://github.com/%s/actions/runs/%s" % (slug, r["id"])) for r in sorted(picked, key=lambda r: -r["created"])[:3]]
    return opp(D, kind, slug, title, wf + pick, evidence + ["One run uses %.0f runner minutes on average, over %d runs whose jobs were read." % (per, n)],
               {"n": len(rs), "what": "runs of %s" % wf, "from": int(min(r["created"] for r in rs)), "to": int(D.now)}, m, how,
               secs=None, secs_why="it runs after the push, so no land waits for it", usd=None if rate is None else month * rate, usd_why=why, minutes=month,
               confidence="medium" if n >= 3 else "low", files=[".github/workflows/" + wf], subjects=[wf], links=links, **kw)


def by_workflow(D, slug):
    out = collections.defaultdict(list)
    for r in D.runs(slug):
        if r["ok"] != "skipped":
            out[r["wf"]].append(r)
    return out


def gh_detector(fn):
    def run(D):
        why = github_gap(D)
        if why:
            return [], 0, why
        out, n = [], 0
        for slug in D.github:
            for wf, rs in by_workflow(D, slug).items():
                n += len(rs)
                if wf.endswith((".yml", ".yaml")):
                    out.append(fn(D, slug, wf, rs))
        out = sorted(filter(None, out), key=score, reverse=True)
        return out[:6], n, ""
    return run


@gh_detector
def d_cancelled(D, slug, wf, rs):
    c = [r for r in rs if r["ok"] == "cancelled"]
    if len(c) < 10:
        return None
    return ci_opp(D, slug, wf, "cancelled", "cancelled_runs", "%d of %d runs of %s were cancelled" % (len(c), len(rs), wf),
                  ["%.0f%% of its runs ended cancelled over %.0f days." % (100.0 * len(c) / len(rs), run_days(D, slug))],
                  "Runner minutes of cancelled runs. Assumes half can be avoided by starting later, or by not starting a run a newer push will replace.", part=0.5,
                  risk="medium", risk_why="A commit whose run never starts is covered only by the next run.",
                  goal="Stop starting runs that a newer commit replaces, while every commit on main is still covered by a finished run.")


@gh_detector
def d_docs_runs(D, slug, wf, rs):
    if slug != D.slug or D.files.why:
        return None
    docs = [r for r in rs if r["event"] == "push" and docs_only(D.files.rows.get(r["sha"]))]
    if len(docs) < 5:
        return None
    return ci_opp(D, slug, wf, "docs", "irrelevant_runs", "%s ran %d times for commits that changed only documents" % (wf, len(docs)),
                  ["%d of its %d runs." % (len(docs), len(rs))], "Runner minutes of those runs. Checks that read documents must keep running, so the real saving is lower.", part=0.7,
                  risk="medium", risk_why="Some checks read documents (secret scan, wording and link checks).",
                  goal="Skip only the jobs that cannot be affected by a document, and list what stops running.")


@gh_detector
def d_repeat_runs(D, slug, wf, rs):
    again, _ = pick_runs(D, slug, {"workflow": wf, "pick": "repeat"}, None, None)
    if len(again) < 5:
        return None
    ev = collections.Counter(r["event"] for r in again)
    return ci_opp(D, slug, wf, "repeat", "duplicate_check", "%s passed %d more times on commits it had already passed" % (wf, len(again)),
                  ["Started by: " + ", ".join("%s %d" % kv for kv in ev.most_common(4)) + "."], "Runner minutes of the repeats.", part=1.0, risk="low",
                  risk_why="The same commit already passed. A timed run can still find a flaky test.", goal="Skip a run when the same workflow has already passed on the same commit.")


@gh_detector
def d_red_workflows(D, slug, wf, rs):
    done = sorted([r for r in rs if r["ok"] in ("success", "failure", "timed_out") and (r["event"] == "schedule" or r["branch"] in ("main", "master"))], key=lambda r: -r["created"])
    streak = 0
    for r in done:
        if r["ok"] == "success":
            break
        streak += 1
    if streak < 3:
        return None
    first = done[streak - 1]["created"]
    days = (D.now - first) / DAY
    timed = sum(1 for r in done[:streak] if r["event"] == "schedule") * 2 > streak
    if days < 3 or (not timed and streak < 20):
        return None
    begins = "at least " if streak == len(done) else ""
    kind = "red_schedule" if timed else "unread_workflow"
    return ci_opp(D, slug, wf, "red", kind, "%s has failed %s%d times in a row, for %s%d days" % (wf, begins, streak, begins, round(days)),
                  ["No run on main passed in that time, and work kept landing."], "Runner minutes of its failed runs. Fixing it keeps the run; retiring it needs someone to say nobody relies on it.", part=1.0,
                  risk="medium", risk_why="A red run nobody reads may still be the only one looking.", goal="Fix what it found, so that a red run means something again.")


def d_artifacts(D):
    out, n, seen = [], 0, False
    for slug, g in D.github.items():
        rows = (g.get("artifacts") or {}).get("rows")
        if not rows:
            continue
        seen = True
        n += len(rows)
        size, count, ttl = collections.Counter(), collections.Counter(), collections.defaultdict(list)
        for name, b, at, end in rows:
            k = re.sub(r"[-_.]?(\d+|[0-9a-f]{7,40})(?=$|[-_.])", "", name or "")
            size[k] += b
            count[k] += 1
            if at and end:
                ttl[k].append((end - at) / DAY)
        days = max(0.04, (D.now - min(a[2] or D.now for a in rows)) / DAY)
        k, b = size.most_common(1)[0]
        month = b / days * MONTH_DAYS / 1e9
        if month < 20:
            continue
        keep = median(ttl[k]) or 0
        gb = b / days * keep / 1e9
        out.append(opp(D, "large_artifact", slug, "%s uploads %.0f GB a month and keeps each copy %s" % (k, month, "a day" if round(keep) == 1 else "%d days" % round(keep)), k,
                       ["%d uploads, %.0f MB each at the median." % (count[k], median([a[1] for a in rows if (a[0] or "").startswith(k[:12])]) / 1e6)],
                       {"n": len(rows), "what": "the newest artifacts", "from": int(min(a[2] or D.now for a in rows)), "to": int(D.now)},
                       {"name": None, "args": {}, "unit": "GB kept", "value": round(gb, 1), "n": count[k], "why": None},
                       "Storage kept at any time, at $0.25 a GB a month on a private repository.", secs=None, secs_why="upload time is not recorded on its own",
                       usd=gb * 0.25 / 2 if g.get("private") else 0.0, usd_why="assumes half can go" if g.get("private") else "GitHub stores a public repository's artifacts for free",
                       risk="low", risk_why="Nothing reads a copy older than the run that made it, if that holds.", confidence="low", goal="Keep it for less time or make it smaller.",
                       files=[".github/workflows/"], subjects=[k]))
    return out, n, "" if seen else (github_gap(D) or "no artifact list was read")


def d_queue_wait(D):
    """How long a job waits for a runner, by workflow, from the sampled runs."""
    why = github_gap(D)
    if why:
        return [], 0, why
    out, n = [], 0
    for slug, g in D.github.items():
        by = collections.defaultdict(list)
        for i, js in (g.get("jobs") or {}).items():
            r = (g.get("runs") or {}).get(i)
            for j in js if r else []:
                if j["runner"] and j["created"] and j["started"]:
                    by[r["wf"], place(j)].append(max(0.0, j["started"] - j["created"]))
        for (wf, where), xs in by.items():
            n += len(xs)
            if len(xs) >= 4 and median(xs) >= 120:
                out.append(opp(D, "runner_size", slug, "A job of %s waits %s for a runner" % (wf, dur(median(xs))), wf + where,
                               ["Half of %d jobs read waited that long or longer; one in ten waited %s." % (len(xs), dur(pct(xs, 90))), "They run on %s." % ("our own runners" if where == "own" else "GitHub's runners")],
                               {"n": len(xs), "what": "jobs of the runs that were read", "from": None, "to": int(D.now)},
                               {"name": None, "args": {}, "unit": "seconds", "value": r1(median(xs)), "n": len(xs), "why": None},
                               "The wait itself. More runners would cost money; starting fewer jobs would not.", secs=median(xs) if wf == "land.yml" else None,
                               secs_why=None if wf == "land.yml" else "it runs after the push, so no land waits for it", usd=None, usd_why="waiting uses no runner",
                               risk="low", risk_why="No check changes.", confidence="low", goal="Cut the wait by starting fewer or shorter jobs. Do not add machines without the owner.", files=[".github/workflows/" + wf], subjects=[wf]))
    # The longest few: a page of thirteen waits hides the rest of the list.
    return sorted(out, key=lambda o: -o["measure"]["value"])[:4], n, ""


def d_idle_runners(D):
    return [], 0, "nothing records how busy a runner was: the App may not list runners, and pods do not report their processor use yet"


def d_images(D):
    return [], 0, "nothing records the size or the pull time of the runner images"


DETECTORS = [
    ("repeated_builds", d_build_overhead), ("never_failed", d_never_failed), ("slow_tests", d_slow_tests), ("slow_checks", d_slow_checks),
    ("fail_together", d_fail_together), ("flaky", d_flaky), ("red_on_main", d_red_on_main), ("repeat_checks", d_repeat_checks),
    ("review_rounds", d_review_rounds), ("waits", d_waits), ("cancelled", d_cancelled), ("irrelevant_runs", d_docs_runs), ("repeat_runs", d_repeat_runs),
    ("red_workflows", d_red_workflows), ("queue_wait", d_queue_wait), ("artifacts", d_artifacts), ("idle_runners", d_idle_runners), ("images", d_images),
]


def load_land_log(now, slugs):
    """The merge line's waits per land. land.log tags each repository with a key; a key is named
    by the repository whose main holds a commit it landed."""
    rows, why = [], ""
    keys = {}
    checkouts = {s: p for s, p in ((s, REPO if i == 0 else os.path.join(os.path.dirname(REPO), s.split("/")[1])) for i, s in enumerate(slugs)) if os.path.isdir(p)}
    shas = {s: {l[:11] for l in (git("log", "origin/main", "--since=%d" % (now - WINDOW_DAYS * DAY), "--format=%H", repo=p) or "").split()} for s, p in checkouts.items()}
    raw = []
    for name in ("land.log.1", "land.log"):
        try:
            with open(os.path.join(HOME, "logs", name), errors="replace") as f:
                raw += [l for l in f if "verdict=land_timeline" in l]
        except OSError as e:
            why = "land.log could not be read: %s" % (e.strerror or e) if name == "land.log" else why
    parsed = []
    for l in raw:
        tag = re.search(r"\[([0-9a-f]{16})\]\s*$", l)
        f = dict(re.findall(r"(\w+)=(\S+)", l))
        at = utc(l)
        if not tag or at is None or at < now - WINDOW_DAYS * DAY or f.get("outcome") not in ("landed", "batched"):
            continue
        for s, have in shas.items():
            if f.get("sha", "")[:11] in have:
                keys[tag.group(1)] = s
        parts = [int(f[k]) for k in ("queued_s", "lease_wait_s") if f.get(k, "").isdigit()]
        if parts:
            parsed.append((at, tag.group(1), sum(parts)))
    rows = [{"at": at, "repo": keys[k], "wait": w} for at, k, w in parsed if k in keys]
    return Source(rows, why or ("" if rows else "no land in land.log could be matched to a commit on main"))


# ---------- the answer ----------

CONF = {"high": 1.0, "medium": 0.7, "low": 0.4}


def score(o):
    """Hours a month people wait, plus dollars, plus a tenth of the runner hours, by confidence."""
    s = o["saving"]
    wait = (s["seconds_per_land"] or 0) * (o.get("_lands_month") or 300) / 3600.0
    return (wait + (s["usd_per_month"] or 0) + (s["runner_minutes_per_month"] or 0) / 600.0) * CONF[o["confidence"]]


def owners(o, files_repo):
    """The worker whose commits touched the opportunity's files most in the window."""
    paths = [f for f in o["files"] if not f.endswith("/")][:4]
    if not paths:
        return None
    text = git("log", "origin/main", "-n", "40", "--format=%(trailers:key=Amux-Session,valueonly,separator=%x2C)", "--", *paths, repo=files_repo)
    names = collections.Counter(l.strip() for l in (text or "").splitlines() if re.fullmatch(r"[\w.-]+", l.strip()))
    if not names:
        return None
    w, n = names.most_common(1)[0]
    return {"worker": w, "why": "%d of the last %d commits to these files" % (n, sum(names.values()))}


def compute(D, prev=None, tracked=None, detectors=DETECTORS):
    """The file the server serves. `tracked` is {id: {measure, before, landed_at}} for landed work."""
    found, ran = [], []
    for name, fn in detectors:
        t = time.time()
        try:
            got, n, why = fn(D)
        except Exception as e:  # one broken detector must not hide the rest, and says so
            got, n, why = [], 0, "the detector failed: %s: %s" % (type(e).__name__, e)
        for o in got:
            o["detector"] = name
        found += got
        ran.append({"detector": name, "measured": not why, "why_unmeasured": why or None, "n_considered": n, "found": len(got), "ms": int((time.time() - t) * 1000)})
    lands = {}
    if D.receipts.rows:
        rows = D.window()
        lands[D.slug] = lands_month(rows, span_days(D, rows)) if rows else 0
    for l in D.land.rows:
        if l["repo"] != D.slug:
            lands[l["repo"]] = lands.get(l["repo"], 0) + MONTH_DAYS / WINDOW_DAYS
    for o in found:
        o["_lands_month"] = lands.get(o["repository"], 0)
    found.sort(key=score, reverse=True)
    now_ids = {o["id"] for o in found}
    bad = {d["detector"]: d["why_unmeasured"] for d in ran if not d["measured"]}
    for i, o in enumerate(found):
        o.update(rank=i + 1, seen_at=int(D.now), still_true=True, still_true_why=None, lands_per_month=r1(o.pop("_lands_month")))
        old = next((p for p in (prev or {}).get("opportunities") or [] if p["id"] == o["id"]), None)
        o["first_seen_at"] = (old or {}).get("first_seen_at") or int(D.now)
    for p in (prev or {}).get("opportunities") or []:
        if p["id"] in now_ids:
            continue
        if D.now - (p.get("seen_at") or 0) > KEEP_GONE_DAYS * DAY and p["id"] not in (tracked or {}):
            continue
        why = bad.get(p.get("detector"))
        if not why and D.github and p.get("repository") not in D.github:
            why = "%s is not among the repositories that are read" % p.get("repository")
        # Not seeing it is only an answer when the detector could look.
        p.update(rank=None, still_true=None if why else False, still_true_why=("not checked this time: " + why) if why else "the records no longer show it")
        found.append(p)
    after = {}
    for oid, t in (tracked or {}).items():
        after[oid] = saving_after(D, t)
    return {"version": 1, "at": int(D.now), "window_days": WINDOW_DAYS, "opportunities": found, "detectors": ran, "after": after,
            "rates": D.rates, "measured": any(d["measured"] for d in ran), "n_considered": sum(d["n_considered"] for d in ran)}


def tracked_of(items):
    """{id: {measure, before, landed_at}} for the work that is on main, from the server's record."""
    out = {}
    for oid, i in items.items():
        w = i.get("work") or {}
        if num(w.get("landed_at")) is not None:
            out[oid] = {"measure": w.get("measure") or {}, "before": w.get("before"), "landed_at": w["landed_at"]}
    return out


def saving_after(D, t):
    """What the number is since the work landed, against what it was when the work started."""
    m, before = t.get("measure") or {}, num(t.get("before"))
    if m.get("name") not in MEASURES or before is None:
        return {"measured": False, "why": "this one has no number that can be read again", "verdict": "unmeasured"}
    v = measured_now(D, m["name"], m.get("args") or {}, since=t["landed_at"])
    out = {"measured": False, "before": before, "after": v["value"], "unit": v["unit"], "n": v["n"], "need": MIN_AFTER, "since": int(t["landed_at"]), "why": v["why"], "verdict": "waiting"}
    if v["value"] is None or v["n"] < MIN_AFTER:
        out["why"] = v["why"] or "%d of the %d records needed since it landed" % (v["n"], MIN_AFTER)
        return out
    cut = before - v["value"]
    share = cut / before if before else 0
    out.update(measured=True, why=None, saved=round(cut, 3), verdict="saved" if share >= 0.05 else "worse" if share <= -0.05 else "none")
    return out


# ---------- the guard on a change ----------

# At the start of a line, so a string that quotes one is not one.
ADDS = re.compile(r"^\s*((test|it|describe)(\.describe)?\.(skip|fixme|only)\b|#\[ignore|@?pytest\.mark\.skip|(retries|\"?retry\"?)\s*[:=]|(- )?continue-on-error:\s*true)")
IS_TEST = re.compile(r"^\s*(#\[(tokio::)?test\b|(test|it)(\.(skip|fixme|only))?\s*\(\s*['\"`]|def test_|async def test_)")
SELECTION = re.compile(r"(ci-affected|land_gate\.py|^\.github/workflows/|nextest\.toml|playwright\.config|quarantine)")


def is_test_file(f):
    return bool(re.search(r"(\.spec\.ts|\.test\.[mc]?js|(^|/)tests?/|(^|/)test[-_][^/]+$|_tests?\.rs$|_test\.py$)", f))


def check_change(diff, body):
    """What a change does to tests that its commit message does not account for."""
    f, bad, gone, added, selects, inline = "", [], collections.Counter(), collections.Counter(), set(), False
    for l in diff.splitlines():
        if l.startswith("--- a/"):
            f = l[6:]
        elif l.startswith("+++ b/"):
            f = l[6:]
        elif l.startswith("+++ /dev/null"):
            if is_test_file(f):
                bad.append("deletes the test file " + f)
        elif l.startswith("diff --git"):
            continue
        elif l[:1] in "+-" and l[1:].strip():
            t = l[1:]
            if IS_TEST.search(t):
                (gone if l[0] == "-" else added)[f] += 1
            if l[0] == "+" and ADDS.search(t) and (is_test_file(f) or f.endswith((".rs", ".ts", ".yml", ".py"))):
                bad.append("skips or weakens a test in %s: %s" % (f, t.strip()[:100]))
            if SELECTION.search(f):
                selects.add(f)
    if sum(gone.values()) > sum(added.values()):
        bad += ["removes %d test(s) from %s" % (gone[k] - added[k], k) for k in gone if gone[k] > added[k]]
    # A trailer answers only with something in it.
    has = lambda k: re.search(r"^%s:[ \t]*\S.{15,}" % k, body, re.M) is not None
    protected = [b for b in bad if PROTECTED.search(b)]
    out = []
    if bad and not has("Coverage-Proof"):
        out += [b + ". Name the test that still catches the break, in a `Coverage-Proof:` line." for b in bad]
    out += [b + ". A test for security, approvals, data or migrations stays." for b in protected if has("Coverage-Proof")]
    if selects and not has("Stops-Running"):
        out.append("changes what is run (%s). List what it stops running, or `nothing: <why>`, in a `Stops-Running:` line." % ", ".join(sorted(selects)))
    return out


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--print", dest="show", nargs="?", const=10, type=int)
    ap.add_argument("--no-github", action="store_true")
    ap.add_argument("--check-change", metavar="A..B")
    a = ap.parse_args(argv)
    if a.check_change:
        here = os.getcwd()
        # Three dots: what this change did, without what main gained since it was made.
        diff, body = git("diff", "-M", a.check_change.replace("...", "..").replace("..", "..."), repo=here), git("log", "--format=%B", a.check_change, repo=here)
        if diff is None or body is None:
            print("cicd_opportunities: cannot read %s here, so nothing was checked" % a.check_change, file=sys.stderr)
            return 2
        found = check_change(diff, body)
        for f in found:
            print("REFUSED: " + f)
        print("cicd_opportunities: verdict=%s findings=%d" % ("change_refused" if found else "change_ok", len(found)))
        return 1 if found else 0
    now = time.time()
    slugs = repos()
    gh = read_json(os.path.join(OUT, "github-opportunities.json")) or {} if a.no_github else refresh_github(now, slugs)
    gh = collections.OrderedDict((s, gh.get(s) or {"why": "GitHub has not been read yet"}) for s in slugs)
    conf = read_json(os.path.join(HOME, "pipelines", "budgets.json")) or {}
    rates = {k: v for k, v in (conf.get("rates") or {}).items() if isinstance(v, dict) and num(v.get("value")) is not None}
    D = Data(now, load_receipts(now), load_durations(), load_check_durations(), load_files_by_sha(now), gh, load_land_log(now, slugs), rates)
    out = os.path.join(OUT, "opportunities.json")
    kept = (read_json(os.path.join(OUT, "opportunity-state.json")) or {}).get("items") or {}
    res = compute(D, read_json(out), tracked_of(kept))
    where = dict(zip(slugs, [REPO] + [os.path.join(os.path.dirname(REPO), s.split("/")[1]) for s in slugs[1:]]))
    for o in res["opportunities"]:
        here = where.get(o["repository"], "")
        o["checkout"] = here if os.path.exists(os.path.join(here, ".git")) and here else None
        if o.get("rank") and o["checkout"]:
            o["owner"] = owners(o, where[o["repository"]])
    write_json(out, res)
    un = [d["detector"] for d in res["detectors"] if not d["measured"]]
    print("cicd_opportunities: verdict=%s n_considered=%d found=%d unmeasured=%s took_s=%.1f" % (
        "opportunities_computed" if res["measured"] else "opportunities_unmeasured", res["n_considered"], sum(1 for o in res["opportunities"] if o.get("rank")), ",".join(un) or "none", time.time() - now))
    for o in res["opportunities"][:a.show or 0]:
        s = o["saving"]
        print("%2s [%s] %s\n     %s | %s s/land, $%s/mo, %s runner min/mo | %s, risk %s | owner %s" % (o["rank"] or "-", o["id"], o["title"], o["repository"], s["seconds_per_land"], s["usd_per_month"], s["runner_minutes_per_month"], o["confidence"], o["risk"]["level"], (o["owner"] or {}).get("worker")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
