#!/usr/bin/env python3
"""Bring a site's history from PostHog into amux Analytics, so charts do not start at zero.

    scripts/analytics-import-posthog.py --posthog 378145 --key amx_... --days 90
    scripts/analytics-import-posthog.py ... --dry-run      # count, send nothing

Reads through PostHog's query API with POSTHOG_PERSONAL_API_KEY (from the environment or
~/.amux/server.env), a day at a time and by timestamp within it, so it uses no billed export.
Every event keeps its PostHog uuid: running it twice, or over a day already counted, adds
nothing twice. Ids are PostHog's own, sign-ins included, and a page with `data-mirror="posthog"` uses
the same id, so a visit counted here and a sign-up PostHog heard from an app are one person.
Imported events carry `$imported: posthog`.

    # after the snippet is on the site: only what the site itself does not send
    scripts/analytics-import-posthog.py ... --hours 3 --not-host mixpeek.com,www.mixpeek.com

Left behind: visits to a copy on localhost or a private address, recordings, heatmap points, flag calls, element trees, IP addresses, and the
noisy server events named in SKIP.
"""
import argparse, concurrent.futures, datetime, gzip, json, os, re, ssl, sys, time, urllib.error, urllib.parse, urllib.request

SKIP = ["$snapshot", "$heatmap", "$$heatmap", "$feature_flag_called", "$groupidentify", "$set", "$create_alias", "$opt_in", "$dead_swipe",
        "search_executed", "vectors_upserted", "server_api_4xx", "health_score_computed", "batch_completed", "batch_submitted", "auth_refresh_401"]
DROP = re.compile(r"^(\$ip|token|\$elements.*|\$set.*|\$sdk.*|\$config.*|\$device_id|\$user_id|\$autocapture_.*|\$web_vitals_.*_event|\$active_feature_flags|\$feature/.*|\$replay.*|\$recording.*|\$session_recording.*|\$geoip_(lat|long|accuracy|postal|subdivision).*|\$raw_user_agent|\$transformations.*|\$lib_.*|\$process_.*|\$prev_.*|\$insert_id|\$time|distinct_id|\$groups|\$group_\d|\$initial_.*|\$anon_distinct_id|\$performance.*)$")
PAGE = 5000
# A page open on somebody's own machine is work on the site, not a visit to it.
DEV = re.compile(r"(localhost|127\.|10\.|192\.168\.|[^:]+\.(local|ts\.net)(:|$))")


def host_of(row):
    p = json.loads(row[4]) if isinstance(row[4], str) else row[4] or {}
    return str(p.get("$host") or "")


def secret(name):
    if os.environ.get(name):
        return os.environ[name]
    for line in open(os.path.expanduser("~/.amux/server.env")):
        if line.startswith(name + "="):
            return line.split("=", 1)[1].strip().strip("\"'")
    sys.exit(name + " is not set")


def ask(a, sql):
    q = urllib.request.Request("%s/api/projects/%s/query/" % (a.host, a.posthog), data=json.dumps({"query": {"kind": "HogQLQuery", "query": sql}}).encode(),
                               headers={"Authorization": "Bearer " + a.token, "Content-Type": "application/json"})
    for wait in (5, 20, 60, None):
        try:
            return json.load(urllib.request.urlopen(q, timeout=120))["results"]
        except urllib.error.HTTPError as e:
            if wait is None or e.code not in (429, 500, 502, 503, 504):
                sys.exit("PostHog answered %s: %s" % (e.code, e.read()[:300].decode(errors="replace")))
        except OSError:
            if wait is None:
                raise
        time.sleep(wait)


def day_rows(a, span):
    """One stretch of events, oldest first."""
    skip = ",".join("'%s'" % s for s in SKIP)
    at, end = (t.strftime("%Y-%m-%d %H:%M:%S") for t in span)
    seen, out = set(), []
    hosts = [h for h in a.not_host.split(",") if h]
    odd = [h for h in hosts if not re.fullmatch(r"[a-z0-9.-]+(:[0-9]+)?", h)]
    if odd:
        sys.exit("--not-host: not a host: %s" % ", ".join(odd))   # dropped quietly, it would let that host in
    but = "AND ifNull(properties.$host, '') NOT IN (%s) " % ",".join("'%s'" % h for h in hosts) if hosts else ""
    while True:
        got = ask(a, "SELECT uuid, event, timestamp, distinct_id, properties, person.properties.email, person.properties.name FROM events WHERE timestamp >= toDateTime64('%s', 6, 'UTC') "
                     "AND timestamp < toDateTime64('%s', 6, 'UTC') AND event NOT IN (%s) %sORDER BY timestamp, uuid LIMIT %d" % (at, end, skip, but, PAGE))
        new = [r for r in got if r[0] not in seen]
        seen.update(r[0] for r in new)
        out += [r for r in new if not DEV.match(host_of(r))]
        if len(got) < PAGE:
            return out
        if not new:
            sys.exit("%s: more than %d events share one moment; raise PAGE" % (at, PAGE))
        at = got[-1][2].replace("T", " ").replace("Z", "")


def convert(r, visits):
    uuid, event, ts, person, props, email, name = r
    p = json.loads(props) if isinstance(props, str) else props or {}
    joins = p.get("$anon_distinct_id") if event == "$identify" else None
    p = {k: v for k, v in p.items() if not DROP.match(k) and v not in (None, "")}
    if joins:
        p["$anon_distinct_id"] = joins
    p["$imported"] = "posthog"
    s = p.get("$session_id")
    if event == "$pageview" and s and s not in visits:
        visits.add(s)
        p["$entry"] = True
    known = {k: v for k, v in (("email", email), ("name", name)) if v}
    if known:
        p["$set"] = known
    return {"uuid": uuid, "event": event, "distinct_id": str(person), "timestamp": ts, "properties": p}


def send(a, batch):
    q = urllib.request.Request(a.to + "/pub/t/batch/", data=gzip.compress(json.dumps({"api_key": a.key, "batch": batch}).encode()), headers={"User-Agent": "amux-import/1"})
    ctx = ssl.create_default_context()
    if urllib.parse.urlparse(a.to).hostname in ("localhost", "127.0.0.1"):
        ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE   # amux's own certificate
    urllib.request.urlopen(q, timeout=120, context=ctx).read()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--posthog", required=True, help="PostHog project id")
    ap.add_argument("--key", required=True, help="the amux project's key, amx_...")
    ap.add_argument("--days", type=int, default=90)
    ap.add_argument("--hours", type=int, default=0, help="only this many hours back, instead of --days")
    ap.add_argument("--until", default="", help="stop at this UTC time, YYYY-MM-DDTHH:MM: when the site began to send its own")
    ap.add_argument("--not-host", default="", help="leave out events from these hosts, with commas between")
    ap.add_argument("--host", default="https://us.posthog.com")
    ap.add_argument("--to", default=os.environ.get("AMUX_URL", "https://localhost:8824"))
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()
    a.token = secret("POSTHOG_PERSONAL_API_KEY")
    end = datetime.datetime.fromisoformat(a.until) if a.until else datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)
    at = end - (datetime.timedelta(hours=a.hours) if a.hours else datetime.timedelta(days=a.days))
    days = []
    while at < end:
        # Whole days, so a long history is read in pieces that end where the next begins.
        to = min(end, (at + datetime.timedelta(days=1)).replace(hour=0, minute=0, second=0, microsecond=0))
        days.append((at, to))
        at = to
    total, visits = 0, set()
    # Two at a time: PostHog allows three, and somebody may be looking at a chart.
    with concurrent.futures.ThreadPoolExecutor(2) as pool:
        for day, rows in zip(days, pool.map(lambda d: day_rows(a, d), days)):
            out = [convert(r, visits) for r in rows]
            for i in range(0, 0 if a.dry_run else len(out), 1000):
                send(a, out[i:i + 1000])
            total += len(out)
            print(day[0].strftime('%Y-%m-%d %H:%M'), len(out), flush=True)
    print("%d events %s" % (total, "found, none sent" if a.dry_run else "sent"))


if __name__ == "__main__":
    main()
