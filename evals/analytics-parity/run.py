#!/usr/bin/env python3
"""Does amux Analytics count what PostHog and Google Analytics count?

    python3 evals/analytics-parity/run.py --mode maths --from 2026-12-18 --to 2026-12-24
    python3 evals/analytics-parity/run.py --mode live  --from 2026-12-28 --to 2026-12-28
    python3 evals/analytics-parity/run.py --check      # the scorer alone, no network

maths: events copied from PostHog, counted by both. A gap is amux's arithmetic.
live:  events amux collected itself, against what the others collected.

Exit 0: every comparison made is inside its limit, and every reference answered.
Exit 1: something is outside its limit. Exit 2: nothing failed, but something
could not be compared. Read-only: it writes one result file and no events.
"""
import argparse, concurrent.futures as cf, datetime as dt, json, os, re, ssl, subprocess, sys, time, urllib.error, urllib.parse, urllib.request, zoneinfo

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.expanduser("~/.amux/evals/analytics-parity")
SCOPE = "https://www.googleapis.com/auth/analytics.readonly"
# Set 2026-12-26, before the first run. Counts and seconds are relative to the
# reference; bounce is in points. Google fills gaps with estimates and drops
# known bots, so it gets more room.
LIMITS = {
    ("maths", "posthog"): {"people": .01, "views": .01, "visits": .01, "seconds": .10, "bounce": .03, "list": .05},
    ("live", "posthog"): {"people": .05, "views": .05, "visits": .05, "seconds": .15, "bounce": .05, "list": .10},
    ("live", "google"): {"people": .15, "views": .15, "visits": .15, "seconds": .30, "bounce": .15, "list": .25},
}
FEW = 100      # a reference count under this is noise, for headline numbers
FEW_LIST = 20  # and for one row of a list
LISTS = {"pages": ("properties.$pathname", "pagePath"), "countries": ("properties.$geoip_country_code", "countryId"),
         "devices": ("properties.$device_type", "deviceCategory"), "browsers": ("properties.$browser", "browser")}


class Missing(Exception):
    """A reference that could not be asked."""


def secret(name):
    if os.environ.get(name):
        return os.environ[name]
    try:
        for line in open(os.path.expanduser("~/.amux/server.env")):
            if line.startswith(name + "="):
                return line.split("=", 1)[1].strip().strip("\"'")
    except OSError:
        pass
    return ""


def post(url, body, headers=None, local=False):
    ctx = ssl.create_default_context()
    if local:
        ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE   # amux's own certificate
    q = urllib.request.Request(url, data=json.dumps(body).encode() if body is not None else None, headers={"Content-Type": "application/json", **(headers or {})})
    for wait in (3, 10, None):
        try:
            return json.load(urllib.request.urlopen(q, timeout=60, context=ctx))
        except urllib.error.HTTPError as e:
            if wait is None or e.code not in (429, 500, 502, 503, 504):
                raise Missing("%s answered %s" % (urllib.parse.urlparse(url).hostname, e.code))
        except OSError as e:
            if wait is None:
                raise Missing("%s: %s" % (urllib.parse.urlparse(url).hostname, e))
        time.sleep(wait)


def span(a, tz):
    z = zoneinfo.ZoneInfo(tz)
    day = lambda s, n: dt.datetime.combine(dt.date.fromisoformat(s) + dt.timedelta(days=n), dt.time(), z).astimezone(dt.timezone.utc)
    return day(a.start, 0), day(a.end, 1)


def project(a, s):
    """maths reads the frozen copy in its own project, so it never mixes with live visits."""
    return s["amux_eval" if a.mode == "maths" else "amux"]


def from_amux(a, s):
    base = a.amux + "/api/analytics/" + project(a, s)
    total = {"people": 0, "views": 0, "visits": 0, "seconds": 0.0, "bounce": 0.0}
    lists = {k: {} for k in LISTS}
    # One question per host: filters are all "and", and a visitor to www and the
    # bare name is rare enough to show as a gap, which is the honest outcome.
    for host in s["hosts"]:
        got = post(base + "/web", {"from": a.start, "to": a.end, "filters": [{"key": "$host", "op": "is", "value": host},
                   {"key": "$imported", "op": "set" if a.mode == "maths" else "not_set", "value": ""}]}, local=True)
        if got.get("partial"):
            raise Missing("amux read only part of the events")
        n = got["now"]
        for k in ("people", "views", "visits"):
            total[k] += n[k]
        for k in ("seconds", "bounce"):
            total[k] += n[k] * n["visits"]
        for k in LISTS:
            for r in got["lists"].get(k, []):
                lists[k][r["name"].lower()] = lists[k].get(r["name"].lower(), 0) + r["views"]
    for k in ("seconds", "bounce"):
        total[k] = total[k] / total["visits"] if total["visits"] else 0.0
    return {**total, "lists": lists}


def from_posthog(a, s, tz):
    key = secret("POSTHOG_PERSONAL_API_KEY")
    if not key:
        raise Missing("POSTHOG_PERSONAL_API_KEY is not set")
    t0, t1 = (t.strftime("%Y-%m-%d %H:%M:%S") for t in span(a, tz))
    where = "event = '$pageview' AND timestamp >= toDateTime64('%s', 6, 'UTC') AND timestamp < toDateTime64('%s', 6, 'UTC') AND properties.$host IN (%s)" % (
        t0, t1, ",".join("'%s'" % h for h in s["hosts"]))
    ask = lambda sql: post("https://us.posthog.com/api/projects/%s/query/" % s["posthog"], {"query": {"kind": "HogQLQuery", "query": sql}}, {"Authorization": "Bearer " + key})["results"]
    views, people, visits = ask("SELECT count(), uniqExact(person_id), uniqExact(properties.$session_id) FROM events WHERE " + where)[0]
    secs, bounce = ask("SELECT avg(d), avg(b) FROM (SELECT properties.$session_id AS s, any(session.$session_duration) AS d, any(session.$is_bounce) AS b FROM events WHERE %s GROUP BY s)" % where)[0]
    lists = {k: {str(n).lower(): c for n, c in ask("SELECT %s AS n, count() AS c FROM events WHERE %s GROUP BY n ORDER BY c DESC LIMIT 10" % (col[0], where)) if n} for k, col in LISTS.items()}
    return {"people": people, "views": views, "visits": visits, "seconds": secs or 0, "bounce": bounce or 0, "lists": lists}


def from_google(a, s, tz):
    prop = secret(s["ga_env"])
    if not re.fullmatch(r"\d+", prop or ""):
        raise Missing("%s is not set: no Google Analytics property to read" % s["ga_env"])
    who = secret("GA4_SERVICE_ACCOUNT")
    cmd = ["gcloud", "auth", "print-access-token", "--scopes=" + SCOPE] + (["--account=" + who] if who else [])
    got = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    if got.returncode:
        raise Missing("no Google token")

    def ask(metrics, dim=None):
        return post("https://analyticsdata.googleapis.com/v1beta/properties/%s:runReport" % prop, {
            "dateRanges": [{"startDate": a.start, "endDate": a.end}], "metrics": [{"name": m} for m in metrics],
            "dimensions": [{"name": dim}] if dim else [], "limit": 10,
            "orderBys": [{"metric": {"metricName": metrics[0]}, "desc": True}],
            "dimensionFilter": {"filter": {"fieldName": "hostName", "inListFilter": {"values": s["hosts"]}}}}, {"Authorization": "Bearer " + got.stdout.strip()})
    r = ask(["totalUsers", "screenPageViews", "sessions", "averageSessionDuration", "bounceRate"])
    zone = r.get("metadata", {}).get("timeZone", tz)
    if zone != tz:
        raise Missing("Google's days are in %s and amux's in %s, so a day is not the same day" % (zone, tz))
    if not r.get("rows"):
        raise Missing("Google Analytics has no visits for these days")
    v = [float(x["value"]) for x in r["rows"][0]["metricValues"]]
    lists = {k: {x["dimensionValues"][0]["value"].lower(): float(x["metricValues"][0]["value"]) for x in ask(["screenPageViews"], col[1]).get("rows", [])} for k, col in LISTS.items()}
    return {"people": v[0], "views": v[1], "visits": v[2], "seconds": v[3], "bounce": v[4], "lists": lists}


def score(ours, ref, limits):
    """One row per number: ours, theirs, the gap, and pass, fail or few. A list the
    reference had nothing to judge in gets one `unmeasured` row, never silence."""
    out = []

    def row(name, a, b, limit, few, points=False):
        gap = (a - b) if points else ((a - b) / b if b else (0.0 if not a else float("inf")))
        out.append({"name": name, "amux": a, "ref": b, "gap": gap, "limit": limit, "points": points,
                    "verdict": "few" if few else "pass" if abs(gap) <= limit + 1e-9 else "fail"})
    thin = ref["visits"] < FEW
    for k in ("people", "views", "visits", "seconds"):
        row(k, ours[k], ref[k], limits[k], ref[k] < FEW if k != "seconds" else thin)
    row("bounce", ours["bounce"], ref["bounce"], limits["bounce"], thin, True)
    for k in LISTS:
        judged = {name: n for name, n in ref["lists"].get(k, {}).items() if n >= FEW_LIST}
        for name, n in judged.items():
            row("%s: %s" % (k, name), ours["lists"].get(k, {}).get(name, 0), n, limits["list"], False)
        if not judged:
            out.append({"name": k, "measured": False, "n_considered": 0, "verdict": "unmeasured",
                        "why": "the reference returned %d rows, none with %d views" % (len(ref["lists"].get(k, {})), FEW_LIST)})
    return out


def verdict(results):
    if any(r["verdict"] == "fail" for c in results for r in c["rows"]):
        return 1
    whole = lambda c: not c.get("missing") and any(r["verdict"] == "pass" for r in c["rows"]) and not any(r["verdict"] == "unmeasured" for r in c["rows"])
    return 0 if results and all(whole(c) for c in results) else 2


def compare(a, s, tz):
    refs = {"posthog": from_posthog, "google": from_google} if a.mode == "live" else {"posthog": from_posthog}
    with cf.ThreadPoolExecutor(3) as ex:
        ours = ex.submit(from_amux, a, s)
        asked = {k: ex.submit(f, a, s, tz) for k, f in refs.items()}
        out = []
        for k, f in asked.items():
            c = {"site": s["site"], "ref": k, "rows": []}
            try:
                c["rows"] = score(ours.result(), f.result(), LIMITS[(a.mode, k)])
            except Missing as e:
                c["missing"] = str(e)
            out.append(c)
    return out


def show(c, every):
    if c.get("missing"):
        return print("\n%s against %s: NOT COMPARED, %s" % (c["site"], c["ref"], c["missing"]))
    n = {v: sum(r["verdict"] == v for r in c["rows"]) for v in ("pass", "fail", "few")}
    print("\n%s against %s: %d of %d inside the limit, %d too small to judge" % (c["site"], c["ref"], n["pass"], n["pass"] + n["fail"], n["few"]))
    for r in c["rows"]:
        if r["verdict"] == "unmeasured":
            print("  %-34s NOT COMPARED, %s" % (r["name"], r["why"]))
        elif every or ":" not in r["name"] or r["verdict"] == "fail":
            num = (lambda x: "%.1f%%" % (100 * x)) if r["points"] else (lambda x: "%.1f" % x if x % 1 else "%d" % x)
            print("  %-34s %10s %10s  %+7.1f%s  limit %g  %s" % (r["name"][:34], num(r["amux"]), num(r["ref"]), 100 * r["gap"], " pts" if r["points"] else "%", 100 * r["limit"], r["verdict"]))


def check():
    lim = LIMITS[("maths", "posthog")]
    ref = {"people": 1000, "views": 2000, "visits": 1100, "seconds": 60.0, "bounce": .5, "lists": {"pages": {"/": 900, "/rare": 3}, "countries": {"us": 800}, "devices": {"mobile": 700}, "browsers": {"chrome": 600}}}
    same = score(ref, ref, lim)
    assert all(r["verdict"] == "pass" for r in same) and len(same) == 9, same     # /rare is left out
    off = score({**ref, "people": 1020}, ref, lim)
    assert [r["name"] for r in off if r["verdict"] == "fail"] == ["people"]
    assert score({**ref, "people": 980}, ref, lim)[0]["verdict"] == "fail"        # counting too few fails too
    assert score({**ref, "bounce": .54}, ref, lim)[4]["verdict"] == "fail"
    assert score({**ref, "lists": {}}, ref, lim)[5]["verdict"] == "fail"          # a page amux never saw
    empty = {"people": 0, "views": 0, "visits": 0, "seconds": 0, "bounce": 0, "lists": {}}
    assert [r["verdict"] for r in score(empty, empty, lim)] == ["few"] * 5 + ["unmeasured"] * len(LISTS)
    for gone in ({}, {"us": 3}):                                                  # no rows, or none big enough
        part = score(ref, {**ref, "lists": {**ref["lists"], "countries": gone}}, lim)
        assert [(r["name"], r["n_considered"]) for r in part if r["verdict"] == "unmeasured"] == [("countries", 0)]
        assert verdict([{"rows": part}]) == 2 and verdict([{"rows": part}, {"rows": off}]) == 1
    good, none = {"rows": same}, {"rows": [], "missing": "no key"}
    assert verdict([good]) == 0 and verdict([good, none]) == 2 and verdict([]) == 2
    assert verdict([good, {"rows": off}, none]) == 1 and verdict([good, {"rows": score(empty, empty, lim)}]) == 2
    print("scorer ok")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--mode", choices=("maths", "live"), default="live")
    yesterday = (dt.date.today() - dt.timedelta(days=1)).isoformat()
    ap.add_argument("--from", dest="start", default=yesterday)
    ap.add_argument("--to", dest="end", default=yesterday)
    ap.add_argument("--site", default="")
    ap.add_argument("--all-rows", action="store_true")
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--amux", default=os.environ.get("AMUX_URL") or "https://localhost:8824")
    a = ap.parse_args()
    if a.check:
        return check()
    if dt.date.fromisoformat(a.end) >= dt.date.today():
        sys.exit("--to must be a finished day: today is still being counted")
    sites = [s for s in json.load(open(os.path.join(HERE, "sites.json"))) if a.site in ("", s["site"])]
    if not sites:
        sys.exit("no such site")
    zones = {p["id"]: p.get("tz") or p.get("timezone") or "UTC" for p in projects(a)}
    with cf.ThreadPoolExecutor(2) as ex:
        results = [c for got in ex.map(lambda s: compare(a, s, zones.get(project(a, s), "UTC")), sites) for c in got]
    for c in results:
        show(c, a.all_rows)
    code = verdict(results)
    os.makedirs(OUT, exist_ok=True)
    path = os.path.join(OUT, "%s_%s_%s.json" % (a.mode, a.start, a.end))
    json.dump({"mode": a.mode, "from": a.start, "to": a.end, "ran": dt.datetime.now(dt.timezone.utc).isoformat(), "exit": code, "results": results}, open(path, "w"), indent=1)
    print("\nverdict=%s  %s" % (("parity_pass", "parity_fail", "parity_incomplete")[code], path))
    sys.exit(code)


def projects(a):
    ctx = ssl._create_unverified_context()   # amux's own certificate
    got = json.load(urllib.request.urlopen(a.amux + "/api/analytics", timeout=30, context=ctx))
    return got if isinstance(got, list) else got["projects"]


if __name__ == "__main__":
    main()
