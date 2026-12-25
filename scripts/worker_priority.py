#!/usr/bin/env python3
"""A worker's priority, read once per wait by everything that queues work.

`worker_priority.py [worker]` prints "<priority> <head start in seconds> <worker>".
With no worker named, the caller's own identity is used; with none, normal.
scripts/safe-cargo.sh, `amux land` (land_gate_slot_take) and scripts/land_gate.py read
it here, and nowhere else. The server's reader is `priority_setting` in
crates/amux-server/src/tool_host.rs; both answer every case in
scripts/worker-priority-cases.json, so one cannot drift from the other.

AMUX_WORKER_PRIORITY is high, normal, low or background, set for a worker, a group or
globally. AMUX_WORKER_PRIORITY_UNTIL (epoch seconds) beside it ends that one layer's
value: after it, the layer reads as if it set none. An end that is not a number has
already passed, so a typo never leaves a worker raised for good. Anything unreadable
is normal.

THE LAND LINES. A waiter's place is its arrival time minus its head start, so a high
worker goes ahead of everyone who arrived in the last six hours, and a low or
background one lets those who arrive up to one or two hours after it go first. Nobody
starves: once a waiter has waited longer than the gap, nothing that arrives later
passes it.
"""
import os, re, sys, time

KEY = "AMUX_WORKER_PRIORITY"
UNTIL = "AMUX_WORKER_PRIORITY_UNTIL"
HEAD_START_S = {"high": 6 * 3600, "normal": 0, "low": -3600, "background": -2 * 3600}
WORKER_ENV = ("AMUX_SESSION", "AMUX_WORKER", "AMUX_ISOLATED_WORKER", "AMUX_TOOL_OWNER")


def amux_home(env=os.environ):
    return env.get("AMUX_HOME") or env.get("CC_HOME") or os.path.join(env.get("HOME") or "/", ".amux")


def _load(path):
    """The keys of one env file, read as the server's EnvFile does."""
    out = {}
    try:
        with open(path, encoding="utf-8") as f:
            lines = f.read().splitlines()
    except (OSError, UnicodeDecodeError):
        return out
    for line in lines:
        line = line.strip()
        k, eq, v = line.partition("=")
        if not eq or line.startswith("#") or not re.fullmatch(r"[A-Za-z0-9_]+", k):
            continue
        v = v.strip()
        if len(v) >= 2 and v[0] == v[-1] == '"':
            v = re.sub(r'\\([\\"$`])', r"\1", v[1:-1])
        elif len(v) >= 2 and v[0] == v[-1] == "'":
            v = v[1:-1]
        out[k] = v
    return out


def setting(home, worker, now):
    """(priority, the layer it comes from or None, when it ends or None)."""
    if not worker or "/" in worker:
        return "normal", None, None
    own = _load(os.path.join(home, "sessions", worker + ".env"))
    groups = sorted({t.strip().strip('"').lower() for t in own.get("CC_TAGS", "").split(",")} - {""})
    layers = [("worker", own)]
    layers += [("group " + g, _load(os.path.join(home, "env", g + ".env"))) for g in groups]
    layers.append(("global", _load(os.path.join(home, "amux.env"))))
    for name, env in layers:
        value = env.get(KEY, "").strip().lower()
        if not value:
            continue
        end = env.get(UNTIL, "").strip()
        if end:
            end = int(end) if re.fullmatch(r"[0-9]{1,18}", end) else 0
            if end <= now:
                continue
        return (value if value in HEAD_START_S else "normal"), name, end or None
    return "normal", None, None


def me(env=os.environ):
    return next((env[k].strip() for k in WORKER_ENV if env.get(k, "").strip()), "")


def priority(worker, home=None, now=None):
    try:
        return setting(home or amux_home(), worker, time.time() if now is None else now)[0]
    except Exception as e:   # a line is never held up by its own ordering
        print("worker_priority: %s reads normal: %s (verdict=worker_priority_unreadable)" % (worker, e), file=sys.stderr)
        return "normal"


def head_start(name):
    return HEAD_START_S.get(name, 0)


if __name__ == "__main__":
    who = sys.argv[1] if len(sys.argv) > 1 else me()
    p = priority(who)
    print(p, head_start(p), who or "-")
