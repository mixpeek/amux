#!/usr/bin/env python3
"""The meter behind each land leg's `usage` (scripts/land_usage.py): the numbers are right for a known
load, a leg gets its own stretch, and a meter that breaks never breaks the check."""
import json
import os
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_usage as u  # noqa: E402
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


class Fake:
    """4 cores for 100 s, then 1; memory 1000 then 5000; writes 10 MB a second."""
    cores, mem, covers = 8, 16000, "test"

    def __init__(self, now):
        self.now = now

    def read(self):
        t = self.now[0]
        return 4 * min(t, 100) + max(0, t - 100), 1000 if t <= 100 else 5000, 0, int(t * 10 * u.MB)


def metered(end=600, step=2):
    now = [0.0]
    m = u.Meter(src=lambda: Fake(now), clock=lambda: now[0], every=9999)
    m.start()
    return m, now


m, now = metered()
with m.leg("a"):
    while now[0] < 100:
        now[0] += 2
        m.sample()
with m.leg("b"):
    while now[0] < 700:
        now[0] += 2
        m.sample()
a, b, whole = m.usage("a"), m.usage("b"), m.usage()
check(a["measured"] and a["cores_avg"] == 4 and a["cores_p95"] == 4 and a["mem_peak_mb"] == 1000, "a leg's processor and memory: %s" % {k: a[k] for k in ("cores_avg", "mem_peak_mb")})
check(b["cores_avg"] == 1 and b["mem_peak_mb"] == 5000 and (b["start_s"], b["end_s"]) == (100, 700), "the next leg has its own stretch and its own peak")
check(a["disk_write_mb"] == 1000 and a["disk_read_mb"] == 0, "disk moved during the leg: %s" % a["disk_write_mb"])
check(len(b["samples"]) <= u.MAX_POINTS and len(whole["samples"]) <= u.MAX_POINTS and b["samples"][-1] == [700, 1, 5000], "at most %d points, times on the check's own clock" % u.MAX_POINTS)
check(all(k in a for k in ("cores_limit", "mem_limit_mb", "where", "host", "covers")), "and it says what was measured where")
json.dumps(whole)

m, now = metered()
with m.leg("instant"):
    pass
now[0] = 5
r = m.usage("instant")
check(r["measured"] is False or r["cores_avg"] >= 0, "a leg that took no time is no error")


class Broken(Fake):
    def read(self):
        raise OSError("gone")


m = u.Meter(src=lambda: Broken([0]), every=9999).start()
with m.leg("x"):
    ran = True
check(ran and m.usage("x")["measured"] is False and "gone" in m.usage("x")["why_unmeasured"], "a meter that cannot start says why, and the leg runs")
check(u.Meter(src=lambda: 1 / 0, every=9999).start().usage("never")["measured"] is False, "so does one asked about a leg it never saw")

with tempfile.TemporaryDirectory() as d:
    def put(name, text):
        with open(os.path.join(d, name), "w") as f:
            f.write(text)
    put("cpu.stat", "usage_usec 5000000\nuser_usec 1\n")
    put("memory.current", str(900 * u.MB))
    put("memory.stat", "anon 1\ninactive_file %d\n" % (300 * u.MB))
    put("memory.max", str(4096 * u.MB))
    put("cpu.max", "150000 100000")
    put("io.stat", "259:1 rbytes=100 wbytes=200 rios=1\n253:0 rbytes=100 wbytes=200\n7:0 rbytes=9 wbytes=9\n")
    c = u.Cgroup(d)
    check(c.read() == (5.0, 600.0, 100, 200), "cgroup: cache left out, stacked disks counted once: %s" % (c.read(),))
    check(c.cores == min(1.5, os.cpu_count()) and c.mem == 4096, "and its limits")
    put("memory.max", "max")
    check(u.Cgroup(d).mem is None, "no memory limit is said as none")
    os.unlink(os.path.join(d, "memory.current"))
    try:
        u.Cgroup(d)
        check(False, "a root cgroup has no memory.current, so /proc is read instead")
    except OSError:
        check(True, "a root cgroup has no memory.current, so /proc is read instead")

me = os.getpid()
table = ["%d 1 0:10.00 2048\n99999 %d 1-00:00:01.50 1024\n88888 1 9:00.00 9\n" % (me, me), "%d 1 0:11.00 2048\n" % me]
t = u.Tree(ps=lambda: table[0])
table.pop(0)
check(t.seen == {str(me): 10.0, "99999": 86401.5} and t.read()[0] == 86412.5, "ps: descendants only, and a child that ended keeps its use")

live = u.Meter(every=0.2).start()
with live.leg("busy"):
    end = time.time() + 1.5
    while time.time() < end:
        pass
r = live.usage("busy")
live.stop()
check(r["measured"] and r["cores_avg"] > 0, "this machine, for real: %s cores, %s" % (r.get("cores_avg"), r["where"]))

# The gate puts it on the legs that ran and on nothing else.
m, now = metered()
g.METER = m
with g.metered("rust"):
    with g.metered("rust.build"):
        now[0] = 50
    now[0] = 70
    with g.metered("rust.build"):
        now[0] = 80
with g.metered("e2e"):
    now[0] = 90
legs = {"rust": {"verdict": "rust_pass"}, "e2e": {"verdict": "e2e_skipped"}, "owner": {"verdict": "owner_ok"}}
g.record_usage(legs)
check(legs["rust"]["usage"]["end_s"] == 80 and legs["rust"]["steps"]["build"]["end_s"] == 50 and "samples" not in legs["rust"]["steps"]["build"], "the Rust leg's build is apart from its tests")
check(legs["rust"]["steps"]["build_again"]["start_s"] == 70, "a rerun's build does not replace the first one's numbers")
check("usage" not in legs["e2e"] and legs["owner"] == {"verdict": "owner_ok"}, "a leg that did not run carries none")
g.METER = None
with g.metered("rust"):
    pass
g.record_usage(legs)
check(True, "and with no meter the gate runs the same")

print("test-land-usage:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
