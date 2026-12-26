#!/usr/bin/env python3
"""Find workers whose work a machine crash cut off, and tell them to carry on.

fleet-boot.sh starts the worker processes and Claude reopens the conversation,
but a reopened conversation sits at its prompt: the turn that was running when
the power went is gone and nothing asks for it again. On 2026-12-26 the owner
typed "continue" into workers by hand. This reads each worker's own transcript:

  mid_turn   the last record before the boot is not a finished answer
  lost_job   the turn finished, but a background command, agent or monitor it
             had started never reported back, and it died with the machine

A worker that has had any new turn since the boot is left alone, so a second
run, or one after the owner has already typed, sends nothing. Paused, archived
and idle-stopped workers are not running and are never touched.

Codex and Gemini transcripts are not read; those workers print as unreadable.

Default is a dry run. --send delivers, through the normal send API.
"""
import argparse, datetime, json, os, re, ssl, subprocess, sys, time, urllib.request

HOME = os.path.expanduser("~")
AMUX_HOME = os.environ.get("AMUX_HOME") or os.path.join(HOME, ".amux")
TAIL = 6_000_000
LAUNCH = re.compile(r"(?:running in background with ID: |moved to the background \(ID: |agentId: |Monitor started \(task )([A-Za-z0-9_-]+)")
DONE = re.compile(r"<task-id>([^<]+)</task-id>")


def boot_epoch():
    out = subprocess.run(["/usr/sbin/sysctl", "-n", "kern.boottime"], capture_output=True, text=True).stdout
    return int(re.search(r"\{ sec = (\d+), usec", out).group(1))


def when(rec):
    try:
        return datetime.datetime.fromisoformat(rec["timestamp"].replace("Z", "+00:00")).timestamp()
    except (KeyError, ValueError, AttributeError):
        return None


def text_of(rec):
    content = (rec.get("message") or {}).get("content")
    return content if isinstance(content, str) else json.dumps(content or "", ensure_ascii=False)


def read_records(path):
    size = os.path.getsize(path)
    with open(path, "rb") as fh:
        fh.seek(max(0, size - TAIL))
        lines = fh.read().decode("utf-8", "replace").splitlines()
    for line in lines[1 if size > TAIL else 0:]:
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        if isinstance(rec, dict) and not rec.get("isSidechain"):
            yield rec


def classify(records, boot, window):
    """(verdict, detail) for one transcript."""
    last, jobs, touched = None, {}, False
    for rec in records:
        at = when(rec)
        if at is None:
            continue
        kind = rec.get("type")
        if at >= boot:
            # Only a new model answer means the work moved. A restart writes its own records.
            if kind == "assistant" and (rec.get("message") or {}).get("model") != "<synthetic>":
                touched = True
            continue
        if kind in ("user", "attachment", "queue-operation", "system"):
            blob = text_of(rec) if kind == "user" else json.dumps(rec, ensure_ascii=False)
            for done in DONE.findall(blob):
                jobs.pop(done, None)
            if kind == "user" and "tool_result" in blob:
                for job in LAUNCH.findall(blob):
                    jobs[job] = at
        # Not turns: an idle compaction's summary, and the filler answer Claude
        # writes for itself when it reopens a conversation.
        if rec.get("isCompactSummary") or (kind == "user" and text_of(rec).startswith("This session is being continued from")):
            continue
        if kind == "assistant" and (rec.get("message") or {}).get("model") == "<synthetic>":
            continue
        if kind in ("user", "assistant") and not rec.get("isMeta"):
            last = rec
    if last is None:
        return "no_history", ""
    at = when(last)
    stamp = datetime.datetime.fromtimestamp(at).strftime("%m-%d %H:%M:%S")
    if touched:
        return "already_moving", stamp
    if boot - at <= window:
        if last["type"] == "assistant":
            ended = (last.get("message") or {}).get("stop_reason") in ("end_turn", "stop_sequence")
        else:
            said = text_of(last)
            if "<task-notification>" in said and "<status>stopped</status>" in said:
                # The previous restart's own notice, never answered.
                return "lost_job", stamp + " " + ",".join(j for j in DONE.findall(said) if not j.startswith("__"))
            ended = "[Request interrupted by user" in said or "<local-command" in said or "<command-name>" in said
        if not ended:
            return "mid_turn", stamp
    lost = [j for j, t in jobs.items() if boot - t <= window]
    if lost:
        return "lost_job", stamp + " " + ",".join(lost[:4])
    return "finished", stamp


def find_transcript(conv, cwd):
    """The project folder is the cwd with punctuation dashed. Globbing every
    folder instead took minutes: this Mac has 16,000 of them."""
    if not conv or not cwd:
        return None
    for form in (cwd, os.path.realpath(cwd)):
        path = os.path.join(HOME, ".claude/projects", re.sub(r"[^A-Za-z0-9]", "-", form.rstrip("/")), conv + ".jsonl")
        if os.path.exists(path):
            return path
    return None


def wait_for_calm(per_core, budget, load=os.getloadavg, nap=time.sleep):
    """Hold a send while the machine is overloaded. Returns the budget left.

    Fifty minutes after the 2026-12-26 crash the load was still 150 on 28 cores
    from everything restarting together. More resumed work waits its turn. The
    budget bounds the wait, so a machine that never calms still gets resumed.
    """
    limit = per_core * (os.cpu_count() or 8)
    while budget > 0 and load()[0] > limit:
        nap(15)
        budget -= 15
    return budget


def api(base, path, body=None):
    headers = {"Content-Type": "application/json"}
    if os.environ.get("AMUX_SESSION"):
        # Run by a worker, this is that worker's send, under that worker's limits.
        headers["X-Amux-Session"] = os.environ["AMUX_SESSION"]
    ctx = ssl._create_unverified_context()  # amux serves a self-signed cert on loopback
    req = urllib.request.Request(base + path, data=None if body is None else json.dumps(body).encode(),
                                 headers=headers)
    with urllib.request.urlopen(req, timeout=45, context=ctx) as res:
        return json.load(res)


def list_workers(base, tries=20, fetch=api, nap=time.sleep):
    """The worker list, waiting out a server that is still coming up (503, refused
    or slow for minutes after a boot). Only this read retries: a send that timed
    out may have arrived, so it is reported and a rerun skips workers that moved."""
    for left in range(tries - 1, -1, -1):
        try:
            return fetch(base, "/api/sessions")
        except OSError as err:  # URLError, HTTPError and timeouts are all OSError
            if not left or 400 <= getattr(err, "code", 503) < 500:
                raise
            print("  amux is not ready (%s); trying again" % err, flush=True)
            nap(15)


NOTE = {
    "mid_turn": "[amux, automatic after a restart] The Mac restarted at {at} and cut your turn off. Continue from where you stopped.",
    "lost_job": "[amux, automatic after a restart] The Mac restarted at {at}. Background jobs you were waiting on died with it ({jobs}). Continue from where you stopped.",
}
TAIL_NOTE = (" Check first what already landed (files, commits, sends) so nothing runs twice."
             " Restart only the background jobs you still need."
             " If the work was already finished, or waits on the owner, do nothing.")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--send", action="store_true")
    ap.add_argument("--window-hours", type=float, default=12, help="ignore work older than this at the crash")
    ap.add_argument("--stagger", type=float, default=15, help="seconds between sends; a fresh boot is already loaded")
    ap.add_argument("--skip", default="", help="comma-separated workers to leave alone")
    ap.add_argument("--max-load", type=float, default=1.5, help="hold sends above this load per core")
    ap.add_argument("--max-wait", type=float, default=3600, help="seconds to wait for that, in total")
    args = ap.parse_args()
    budget = args.max_wait
    boot = boot_epoch()
    base = subprocess.run([os.environ.get("AMUX_BIN", "amux"), "url"], capture_output=True, text=True).stdout.strip()
    skip = set(filter(None, args.skip.split(",")))
    counts, failed = {}, 0
    for s in sorted(list_workers(base), key=lambda s: s["name"]):
        name = s["name"]
        if s.get("archived") or not s.get("running") or name in skip:
            continue
        try:
            with open(os.path.join(AMUX_HOME, "sessions", name + ".meta.json")) as fh:
                meta = json.load(fh)
        except (OSError, ValueError):
            meta = {}
        conv = meta.get("cc_conversation_id")
        path = find_transcript(conv, meta.get("cc_cwd") or s.get("dir") or "")
        if s.get("provider") != "claude" or not path:
            verdict, detail = "unreadable", "provider=%s conversation=%s status=%s" % (s.get("provider"), conv, s.get("status"))
        else:
            verdict, detail = classify(read_records(path), boot, args.window_hours * 3600)
        counts[verdict] = counts.get(verdict, 0) + 1
        if verdict != "finished":
            print("%-14s %-30s %s" % (verdict, name, detail))
        if args.send and verdict in NOTE:
            if os.getloadavg()[0] > args.max_load * (os.cpu_count() or 8) and budget > 0:
                print("  load is %.0f; waiting for it to drop" % os.getloadavg()[0], flush=True)
            budget = wait_for_calm(args.max_load, budget)
            note = NOTE[verdict].format(at=time.strftime("%H:%M", time.localtime(boot)), jobs=detail.split(" ")[-1]) + TAIL_NOTE
            try:
                api(base, "/api/sessions/%s/send" % name, {"text": note})
                print("  sent")
            except Exception as err:  # one bad worker must not stop the rest
                failed += 1
                print("  SEND FAILED: %s" % err)
            time.sleep(args.stagger)
    print("crash-resume: " + " · ".join("%d %s" % (n, v) for v, n in sorted(counts.items())) + " · %d send failures" % failed)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
