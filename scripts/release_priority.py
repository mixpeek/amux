#!/usr/bin/env python3
"""One change's priority, read by everything it waits in (owner, 2026-12-25: "prioritize/
deprioritize individual releases ... from message to production").

`release_priority.py [<range>]` prints "<priority> <head start in seconds> <who>" for the
commits in <range> of the repository in the current folder, or AMUX_RELEASE_RANGE. It has the
shape of worker_priority.py's line, and is that line when nothing is set for the change.

THE RECORD is the server's (crates/amux-server/src/api/pipelines_priority.rs), copied to
~/.amux/pipelines/priority.json: {"set": {<key>: {state, by, at, why}}}. Anyone on this machine can
edit the copy, so a raise in it counts only after the server confirms it (`confirmed`). A key
is a request id (MSG-7), which every commit that cites it carries through any rebase, or a
patch-id. Of the keys a change has, the newest setting counts.

THE ORDER. A waiter's place is its arrival less its head start. "first" goes ahead of everyone,
"high" ahead of all who came in the last six hours, and "low" lets those who come in the next six
hours go first. So a low change never starves: after six hours in line nothing new passes it.
This changes order and nothing else. No check, review, approval or freeze reads it.

AMUX_RELEASE_PRIORITY=0 in ~/.amux/server.env turns it off: no change has a setting, and the runner
line goes by arrival. The file is read each time and this process's own environment is not, so
everybody in a line reads the same thing.

scripts/release-priority-cases.json is answered by this file and by the server alike.
"""
import json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import worker_priority  # noqa: E402

STATES = {"first": 10 * 365 * 86400, "high": 6 * 3600, "normal": 0, "low": -6 * 3600}


def off(home=None):
    env = worker_priority._load(os.path.join(home or worker_priority.amux_home(), "server.env"))
    return env.get("AMUX_RELEASE_PRIORITY", "").strip().lower() in ("0", "off", "false", "no")


def read(home=None):
    """The settings by key. Unreadable is none set, and says so: a line is never held by its order."""
    if off(home):
        return {}
    path = os.path.join(home or worker_priority.amux_home(), "pipelines", "priority.json")
    try:
        with open(path, encoding="utf-8") as f:
            got = json.load(f).get("set") or {}
        return {k: v for k, v in got.items() if isinstance(v, dict) and v.get("state") in STATES}
    except FileNotFoundError:
        return {}
    except Exception as e:
        print("release_priority: %s reads as none set: %s (verdict=release_priority_unreadable)" % (path, e), file=sys.stderr)
        return {}


_ASKED = set()   # raises this process has had confirmed: a setting never changes under one `at`


def confirmed(settings, ask):
    """`settings` without the raises the server does not vouch for. `ask(keys)` is its answer,
    {key: {state, at}}, or None when it cannot be reached. Going back needs no word from anyone, and
    an unreachable server means the order of arrival, never a place somebody wrote for himself."""
    raises = {k: v for k, v in settings.items() if STATES[v["state"]] > 0 and (k, v["state"], v.get("at")) not in _ASKED}
    if not raises:
        return settings
    said = ask(sorted(raises))
    out = dict(settings)
    for k, v in raises.items():
        if said is not None and (said.get(k) or {}).get("state") == v["state"] and (said.get(k) or {}).get("at") == v.get("at"):
            _ASKED.add((k, v["state"], v.get("at")))
            continue
        del out[k]
        print("release_priority: %s is %s in the file and %s, so it has no head start (verdict=%s key=%s)" % (
            k, v["state"], "the server did not answer" if said is None else "the server's record does not agree",
            "release_priority_unconfirmed" if said is None else "release_priority_mismatch", k), file=sys.stderr)
    return out


def ask_server(keys, timeout=8):
    import ssl, urllib.request
    base = os.environ.get("AMUX_URL") or ""
    try:
        if not base:
            with open(os.path.join(worker_priority.amux_home(), "endpoint.json"), encoding="utf-8") as f:
                base = json.load(f).get("url") or ""
        ctx = ssl.create_default_context()
        ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE
        url = base.rstrip("/") + "/api/pipelines/priority?keys=" + ",".join(keys)
        with urllib.request.urlopen(url, context=ctx if url.startswith("https") else None, timeout=timeout) as r:
            got = json.loads(r.read() or b"{}").get("set")
        return got if isinstance(got, dict) else None
    except Exception as e:
        print("release_priority: the server could not be asked: %s" % e, file=sys.stderr)
        return None


def of(settings, keys):
    """(state, key) of a change with these keys, or (None, None) when none is set."""
    mine = [(float(settings[k].get("at") or 0), k) for k in keys if k in settings]
    if not mine:
        return None, None
    key = max(mine)[1]
    return settings[key]["state"], key


def head_start(settings, keys, worker="", home=None, now=None):
    """(state, seconds, who): the change's own setting, else its worker's."""
    state, key = of(settings, keys)
    if state:
        return state, STATES[state], key
    p = worker_priority.priority(worker, home, now) if worker else "normal"
    return p, worker_priority.head_start(p), worker or "-"


def keys_of(repo, rng, settings=None):
    """The request ids the commits in `rng` cite, then their patch-ids when any setting is by patch-id."""
    def git(*a, **k):
        return subprocess.run(["git", "-C", repo] + list(a), capture_output=True, text=True, timeout=30, **k).stdout
    try:
        cited = git("log", "--max-count=50", "--format=%(trailers:key=Amux-Request,valueonly)", rng, "--")
        keys = list(dict.fromkeys(re.findall(r"MSG-\d+", cited)))
        if settings is None or any(not k.startswith("MSG-") for k in settings):
            shown = git("log", "--max-count=50", "-p", "--format=commit %H", rng, "--")
            keys += [l.split()[0] for l in git("patch-id", "--stable", input=shown).splitlines() if l.strip()]
        return keys
    except Exception as e:
        print("release_priority: %s could not be read: %s (verdict=release_priority_range_unread)" % (rng, e), file=sys.stderr)
        return []


if __name__ == "__main__":
    rng = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("AMUX_RELEASE_RANGE", "")
    every = read()
    keys = keys_of(".", rng, every) if rng and every else []
    every = confirmed({k: v for k, v in every.items() if k in keys}, ask_server)
    print(*head_start(every, keys, worker_priority.me(), None, time.time()))
