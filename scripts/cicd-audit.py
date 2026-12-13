#!/usr/bin/env python3
"""amux CI/CD audit: is a change live within two minutes, end to end?

Owner, 2026-12-13: "a worker to have a recurring audit of amux CI/CD, make it
fast and keep it under two minutes end to end".

END TO END is two measured legs, both from amux's own records:

- the land gate, `amux land` (scripts/land_gate.py): one receipt per run in
  ~/.amux/land-gate/receipts/<patch>.json with `secs` and per-leg timings;
- push to live, the push to main until this server runs it, published by
  the server as GET /api/pull `push_to_live` (from_push_s per deploy).

The two are not joined per commit (a receipt names the pre-rebase head, the
deploy the rebased sha), so end to end is reported as land p50 + push p50 and
labelled an estimate. Every number says how many runs it is over.

Usage:
  scripts/cicd-audit.py                 report, write ~/.amux/cicd-audit/, exit 0
  scripts/cicd-audit.py --when-over     exit 0 ONLY when over budget (a schedule's
                                        `when` gate: the worker wakes when there is
                                        something to fix, or the server's timings
                                        could not be read), 1 otherwise
Options: --hours N (window, default 24), --budget-s N (default 120), --json.
Runs in under a few seconds: no network beyond the local server, no model.
"""
import argparse
import glob
import json
import os
import ssl
import statistics
import subprocess
import sys
import time
import urllib.request

HOME = os.path.expanduser("~/.amux")
RECEIPTS = os.path.join(HOME, "land-gate", "receipts")
OUT = os.path.join(HOME, "cicd-audit")


def pct(xs, p):
    if not xs:
        return None
    xs = sorted(xs)
    k = max(0, min(len(xs) - 1, int(round(p / 100 * (len(xs) - 1)))))
    return round(xs[k], 1)


def server_url():
    try:
        return subprocess.run(["amux", "url"], capture_output=True, text=True, timeout=10).stdout.strip()
    except Exception:
        return ""


def push_to_live(url):
    """The server's own push-to-live summary, or why it could not be read."""
    if not url:
        return None, "no server url (amux url printed nothing)"
    ctx = ssl.create_default_context()
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    try:
        with urllib.request.urlopen(url + "/api/pull", context=ctx, timeout=15) as r:
            d = json.load(r)
    except Exception as e:  # reported, never swallowed: the report says unmeasured and why
        return None, "GET /api/pull failed: %s" % e
    p = d.get("push_to_live") or {}
    if not p.get("measured"):
        return None, "the server did not measure push_to_live"
    return p, ""


def land_gate(since):
    rows, unreadable = [], 0
    # Measured means the receipts directory could be read; an empty window
    # then reads n_considered 0, and a missing directory reads unmeasured.
    readable = os.path.isdir(RECEIPTS) and os.access(RECEIPTS, os.R_OK)
    for f in glob.glob(os.path.join(RECEIPTS, "*.json")):
        try:
            d = json.load(open(f))
        except Exception:
            unreadable += 1
            continue
        at = d.get("at") or 0
        if at < since or not isinstance(d.get("secs"), (int, float)):
            continue
        rows.append(d)
    legs = {}
    for d in rows:
        for k, v in (d.get("legs") or {}).items():
            if isinstance(v, dict) and isinstance(v.get("secs"), (int, float)):
                legs.setdefault(k, []).append(v["secs"])
            if k == "load" and isinstance(v, dict) and isinstance(v.get("waited_s"), (int, float)):
                legs.setdefault("load_wait", []).append(v["waited_s"])
    secs = [d["secs"] for d in rows]
    return {
        "measured": readable,
        "why_unmeasured": "" if readable else "no readable receipts directory at " + RECEIPTS,
        "n_considered": len(rows),
        "unreadable": unreadable,
        "p50_s": pct(secs, 50),
        "p90_s": pct(secs, 90),
        "max_s": max(secs) if secs else None,
        "passed": sum(1 for d in rows if d.get("pass")),
        "under_120_s": sum(1 for s in secs if s <= 120),
        # The slowest legs, by median, are where the next cut is.
        "legs_p50_s": {k: pct(v, 50) for k, v in sorted(legs.items(), key=lambda kv: -(statistics.median(kv[1])))},
        "legs_n": {k: len(v) for k, v in legs.items()},
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=24)
    ap.add_argument("--budget-s", type=float, default=120)
    ap.add_argument("--when-over", action="store_true")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args()
    t0 = time.time()
    since = t0 - a.hours * 3600
    land = land_gate(since)
    ptl, why = push_to_live(server_url())
    e2e = None
    if land["p50_s"] is not None and ptl and ptl.get("p50_s") is not None:
        e2e = round(land["p50_s"] + ptl["p50_s"], 1)
    measured = e2e is not None
    over = measured and e2e > a.budget_s
    worst = next(iter(land["legs_p50_s"].items()), (None, None))
    report = {
        "at": int(t0),
        "window_h": a.hours,
        "budget_s": a.budget_s,
        "measured": measured,
        "why_unmeasured": "" if measured else (land["why_unmeasured"] or why or "no land gate receipts in the window"),
        "end_to_end_p50_s_estimate": e2e,
        "over_budget": over,
        "land_gate": land,
        "push_to_live": ptl,
        "slowest_land_leg": {"leg": worst[0], "p50_s": worst[1]},
        "audit_ms": int((time.time() - t0) * 1000),
    }
    os.makedirs(OUT, exist_ok=True)
    stamp = time.strftime("%Y-%m-%dT%H%M", time.localtime(t0))
    for path in (os.path.join(OUT, stamp + ".json"), os.path.join(OUT, "latest.json")):
        with open(path + ".tmp", "w") as fh:
            json.dump(report, fh, indent=1)
        os.replace(path + ".tmp", path)
    with open(os.path.join(OUT, "history.jsonl"), "a") as fh:
        fh.write(json.dumps({k: report[k] for k in ("at", "end_to_end_p50_s_estimate", "over_budget", "measured")}
                            | {"land_p50_s": land["p50_s"], "land_n": land["n_considered"],
                               "push_p50_s": (ptl or {}).get("p50_s"), "push_n": (ptl or {}).get("n_considered")}) + "\n")
    if a.json:
        print(json.dumps(report, indent=1))
    else:
        print("amux CI/CD audit, last %gh, budget %ds end to end" % (a.hours, a.budget_s))
        print("  land gate:    p50 %s s, p90 %s s over %d runs (%d passed, %d under 120 s)" % (
            land["p50_s"], land["p90_s"], land["n_considered"], land["passed"], land["under_120_s"]))
        print("  slowest legs: " + ", ".join("%s %s s" % (k, v) for k, v in list(land["legs_p50_s"].items())[:4]))
        if ptl:
            print("  push to live: p50 %s s, p90 %s s over %d deploys (%d under 120 s, %d unmeasured)" % (
                ptl.get("p50_s"), ptl.get("p90_s"), ptl.get("n_considered", 0), ptl.get("under_120_s", 0), ptl.get("unmeasured", 0)))
        else:
            print("  push to live: unmeasured (%s)" % why)
        print("  end to end:   %s" % ("p50 ~%s s (estimate: land p50 + push p50) -> %s" % (e2e, "OVER budget" if over else "within budget")
                                       if measured else "unmeasured: " + report["why_unmeasured"]))
        print("  report: %s" % os.path.join(OUT, "latest.json"))
    if a.when_over:
        # A probe that could not read the server is itself something to fix;
        # a quiet window with no lands is not.
        broken = not measured and land["n_considered"] > 0
        sys.exit(0 if (over or broken) else 1)


if __name__ == "__main__":
    main()
