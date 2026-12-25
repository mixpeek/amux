#!/usr/bin/env python3
"""Score dictation cleanup against the eval takes.

Posts each take in crates/amux-server/tests/fixtures/dictation_cleanup_eval.json to
POST /api/dictation/clean on the running server (as the Mac bar does, with the app as
context and the bar's budget) and compares the answer with the expected text.

  scripts/dictation-eval.py                 # budget 800 ms, the Mac bar's default
  scripts/dictation-eval.py --budget-ms 2500 --json out.json

Each take costs one cleanup model call at most. Scores:
  exact  the answer equals the expected text, ignoring case, spaces and a final period
  sim    difflib ratio of the two, case-insensitive, 0..1 (mean over takes)
The model column says whether the model's pass made it into the answer, and verdict why not.
"""
import argparse, difflib, json, os, re, ssl, subprocess, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURE = os.path.join(HERE, "..", "crates", "amux-server", "tests", "fixtures", "dictation_cleanup_eval.json")


def norm(s):
    s = s.strip().lower().replace("\u2019", "'")
    s = re.sub(r"[ \t]+", " ", s)
    s = re.sub(r" *\n *", "\n", s)
    return s.rstrip(".!")


def url():
    u = os.environ.get("AMUX_URL", "").strip()
    if not u:
        u = subprocess.run(["amux", "url"], capture_output=True, text=True).stdout.strip()
    return u.rstrip("/")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--budget-ms", type=int, default=800)
    ap.add_argument("--json", help="write per-take results here")
    ap.add_argument("--only", help="comma-separated take ids")
    a = ap.parse_args()
    takes = json.load(open(FIXTURE))["takes"]
    if a.only:
        keep = set(a.only.split(","))
        takes = [t for t in takes if t["id"] in keep]
    base, ctx = url(), ssl._create_unverified_context()
    rows, exact, sims = [], 0, []
    for t in takes:
        body = json.dumps({"text": t["raw"], "budget_ms": a.budget_ms,
                           "context": {"app": t.get("app", ""), "bundle_id": t.get("bundle_id", "")}}).encode()
        req = urllib.request.Request(base + "/api/dictation/clean", data=body, method="POST",
                                     headers={"Content-Type": "application/json",
                                              "X-Amux-Session": os.environ.get("AMUX_SESSION", "dictation-eval")})
        t0 = time.time()
        try:
            d = json.load(urllib.request.urlopen(req, context=ctx, timeout=30))
        except Exception as e:  # a failed request scores zero and says why
            d = {"text": "", "verdict": "request_failed: %s" % e, "model": False}
        got = d.get("text", "")
        ok = norm(got) == norm(t["expected"])
        sim = difflib.SequenceMatcher(None, norm(got), norm(t["expected"])).ratio()
        exact += ok
        sims.append(sim)
        rows.append({"id": t["id"], "exact": ok, "sim": round(sim, 3), "model": d.get("model"), "verdict": d.get("verdict"),
                     "ms": int((time.time() - t0) * 1000), "got": got, "expected": t["expected"]})
        print("%-24s %s sim=%.2f model=%-5s %-34s %5dms  %r" % (t["id"], "PASS" if ok else "miss", sim, d.get("model"),
              d.get("verdict"), rows[-1]["ms"], got))
    n = len(takes)
    print("\n%d takes (eval fixture), budget %d ms: exact %d/%d, mean sim %.3f, model used on %d" % (
        n, a.budget_ms, exact, n, sum(sims) / max(n, 1), sum(1 for r in rows if r["model"])))
    if a.json:
        json.dump({"budget_ms": a.budget_ms, "exact": exact, "n": n, "mean_sim": sum(sims) / max(n, 1), "rows": rows},
                  open(a.json, "w"), indent=1)


if __name__ == "__main__":
    sys.exit(main())
