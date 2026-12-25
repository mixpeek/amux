"""What each step of a land check used: processor, memory and disk, sampled while it ran.

    m = Meter().start()
    with m.leg("rust"): ...
    m.usage("rust")   # -> the dict a receipt and land-verdict.json carry

A sample covers everything the machine's meter covers (`covers`): the whole pod on a runner, since
its legs run at once and share it, or the gate's own process tree on a Mac. Two legs that overlap
therefore show the same use for that stretch; `start_s` and `end_s` say which stretch it was.

Memory leaves out file cache the kernel can drop (`memory.current` less `inactive_file`, what
Kubernetes calls the working set). Counting the cache, every check that links reads as full.

A meter that fails says so (`measured: false`, `why_unmeasured`) and never fails a check."""
import contextlib, os, socket, subprocess, sys, threading, time

CG = "/sys/fs/cgroup"
MAX_POINTS = 120
MB = 1024 * 1024


def _read(path):
    with open(path) as f:
        return f.read()


def _pairs(text):
    return {k: int(v) for k, v in (l.split()[:2] for l in text.splitlines() if len(l.split()) >= 2)}


class Cgroup:
    """cgroup v2, as a container sees its own."""
    def __init__(self, root=CG):
        self.root = root
        self.read()  # raises where there is none: the root cgroup of a whole machine has no memory.current
        self.cores = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count()
        with contextlib.suppress(OSError, ValueError):
            quota, period = _read(root + "/cpu.max").split()
            self.cores = min(self.cores, int(quota) / int(period))
        self.mem = None
        with contextlib.suppress(OSError, ValueError):
            self.mem = int(_read(root + "/memory.max")) / MB
        self.covers = "the whole container; legs that overlap share its use"

    def read(self):
        """(cpu seconds so far, memory MB now, bytes read so far, bytes written so far)"""
        cpu = _pairs(_read(self.root + "/cpu.stat"))["usage_usec"] / 1e6
        cache = _pairs(_read(self.root + "/memory.stat")).get("inactive_file", 0)
        mem = max(0, int(_read(self.root + "/memory.current")) - cache) / MB
        try:
            rd = wr = 0
            for line in _read(self.root + "/io.stat").splitlines():
                dev, *kv = line.split()
                if dev.split(":")[0] in ("7", "253"):  # loop and device-mapper repeat the disk below them
                    continue
                kv = dict(x.split("=") for x in kv if "=" in x)
                rd, wr = rd + int(kv.get("rbytes", 0)), wr + int(kv.get("wbytes", 0))
        except (OSError, ValueError):
            rd = wr = None
        return cpu, mem, rd, wr


class Proc:
    """/proc of a whole Linux machine that runs one check."""
    def __init__(self, root="/proc", sys_block="/sys/block"):
        self.root, self.sys_block = root, sys_block
        self.hz = os.sysconf("SC_CLK_TCK")
        self.read()
        self.cores = os.cpu_count()
        self.mem = self._mem()["MemTotal:"] / 1024
        self.covers = "the whole machine; legs that overlap share its use"

    def _mem(self):
        return _pairs(_read(self.root + "/meminfo"))

    def read(self):
        t = [int(x) for x in _read(self.root + "/stat").splitlines()[0].split()[1:9]]
        m = self._mem()
        try:
            disks = {d for d in os.listdir(self.sys_block) if not d.startswith(("loop", "ram", "zram", "dm-"))}
            rows = [l.split() for l in _read(self.root + "/diskstats").splitlines()]
            rd = sum(int(r[5]) for r in rows if r[2] in disks) * 512
            wr = sum(int(r[9]) for r in rows if r[2] in disks) * 512
        except (OSError, ValueError, IndexError):
            rd = wr = None
        return (sum(t) - t[3] - t[4]) / self.hz, (m["MemTotal:"] - m["MemAvailable:"]) / 1024, rd, wr


def _secs(clock):
    """ps's cpu time ([[dd-]hh:]mm:ss.cc) in seconds."""
    days, _, rest = clock.rpartition("-")
    out = 0.0
    for part in rest.split(":"):
        out = out * 60 + float(part)
    return out + int(days or 0) * 86400


class Tree:
    """This process and its descendants, from ps: a Mac shared by many workers has no group to read.
    The use of a process that ended between two samples is not seen, so cores read low."""
    def __init__(self, ps=None):
        self.ps, self.used, self.seen = ps or self._ps, 0.0, {}
        self.read()
        self.cores, self.mem = os.cpu_count(), None
        with contextlib.suppress(OSError, ValueError):
            self.mem = os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE") / MB
        self.covers = "the gate's own processes; one that starts and ends between samples is missed"

    @staticmethod
    def _ps():
        return subprocess.run(["ps", "-axo", "pid=,ppid=,time=,rss="], capture_output=True, text=True, timeout=20).stdout

    def read(self):
        rows, kids = {}, {}
        for l in self.ps().splitlines():
            pid, ppid, t, rss = l.split()[:4]
            rows[pid] = (_secs(t), int(rss))
            kids.setdefault(ppid, []).append(pid)
        me = str(os.getpid())
        if me not in rows:
            raise ValueError("ps does not list this process")
        now, todo, rss = {}, [me], 0
        while todo:
            p = todo.pop()
            if p in now:
                continue
            now[p] = rows[p][0]
            rss += rows[p][1]
            todo += kids.get(p, [])
        self.used += sum(max(0.0, t - self.seen.get(p, 0.0)) for p, t in now.items())
        self.seen = now
        return self.used, rss / 1024, None, None


def source():
    if sys.platform == "darwin":
        return Tree()
    try:
        return Cgroup()
    except (OSError, ValueError, KeyError):
        return Proc()


def where():
    if sys.platform == "darwin":
        return "mac"
    if os.environ.get("KUBERNETES_SERVICE_HOST"):
        return "land-runner pod"
    if os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted":
        return "github-hosted runner"
    return "land-runner host" if os.environ.get("GITHUB_ACTIONS") else "linux host"


class Meter:
    def __init__(self, src=source, every=None, clock=time.time):
        self.src, self.clock, self.every = src, clock, every or (20 if sys.platform == "darwin" else 2)
        self.t0, self.rows, self.legs, self.why, self.s = clock(), [], {}, "", None
        self.stop_, self.lock = threading.Event(), threading.Lock()

    def start(self):
        try:
            self.s = self.src()
            self.sample()
            threading.Thread(target=self._loop, daemon=True).start()
        except Exception as e:  # a record, never the check's failure
            self.why = "%s: %s" % (type(e).__name__, str(e)[:160])
        return self

    def sample(self):
        if self.s is None:
            return
        try:
            with self.lock:
                self.rows.append((self.clock() - self.t0, *self.s.read()))
        except Exception as e:
            self.why = "%s: %s" % (type(e).__name__, str(e)[:160])

    def _loop(self):
        while not self.stop_.wait(self.every):
            self.sample()

    def stop(self):
        self.stop_.set()

    @contextlib.contextmanager
    def leg(self, name):
        """Time a step. It is sampled at both ends, so a short one is measured too."""
        self.sample()
        span = self.legs[name] = [self.clock() - self.t0, None]
        try:
            yield
        finally:
            self.sample()
            span[1] = self.clock() - self.t0

    def usage(self, name=None):
        """One leg's use, or everything so far. Never raises."""
        out = {"measured": False, "where": where(), "host": socket.gethostname()}
        try:
            a, b = self.legs[name] if name else (0.0, None)
            b = self.clock() - self.t0 if b is None else b
            out.update(start_s=round(a, 1), end_s=round(b, 1))
            rows = list(self.rows)
            # From the last sample before the leg to the last one in it.
            lo = max([i for i, r in enumerate(rows) if r[0] <= a] or [0])
            hi = max([i for i, r in enumerate(rows) if r[0] <= b] or [0])
            rows = rows[lo:hi + 1]
            if len(rows) < 2:
                out["why_unmeasured"] = self.why or "the step ended before a second sample"
                return out
            pts = [(q[0], max(0.0, q[1] - p[1]) / (q[0] - p[0]), q[2], q[0] - p[0])
                   for p, q in zip(rows, rows[1:]) if q[0] > p[0]]
            step = -(-len(pts) // MAX_POINTS)
            shown = [pts[i:i + step] for i in range(0, len(pts), step)]
            cores = sorted(p[1] for p in pts)

            def moved(k):
                return None if rows[0][k] is None or rows[-1][k] is None else round(max(0, rows[-1][k] - rows[0][k]) / MB)
            out.update(
                measured=True, covers=self.s.covers, every_s=self.every,
                cores_limit=round(self.s.cores, 2), mem_limit_mb=self.s.mem and round(self.s.mem),
                cores_avg=round(sum(p[1] * p[3] for p in pts) / sum(p[3] for p in pts), 2),
                cores_p95=round(cores[min(len(cores) - 1, int(len(cores) * 0.95))], 2),
                mem_peak_mb=round(max(r[2] for r in rows)), disk_read_mb=moved(3), disk_write_mb=moved(4),
                samples=[[round(g[-1][0], 1), round(sum(p[1] for p in g) / len(g), 2), round(max(p[2] for p in g))] for g in shown])
            if self.why:
                out["sample_errors"] = self.why
            if out["disk_read_mb"] is None:
                out["why_no_disk"] = "this meter does not count disk"
        except Exception as e:
            out.update(measured=False, why_unmeasured="%s: %s" % (type(e).__name__, str(e)[:160]))
        return out


class NoMeter:
    """Stands in when the module or its thread could not start, so callers need no second path."""
    def __init__(self, why):
        self.why = str(why)[:200]

    def leg(self, name):
        return contextlib.nullcontext()

    def usage(self, name=None):
        return {"measured": False, "why_unmeasured": self.why}

    def stop(self):
        pass
