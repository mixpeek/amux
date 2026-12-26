#!/usr/bin/env python3
"""One land check on an amux-land runner: run the land gate on a commit, write land-verdict.json.

    run.py --id ID --base SHA --head SHA --out land-verdict.json      (cwd: a full checkout)

The gate script is the BASE commit's, so a change cannot weaken the gate that judges it. It runs
in a clone whose `origin` is a local mirror with main set to BASE. The answer is therefore about
exactly base..head, whatever main has done since, and a commit already on main can be checked too
(base = the last good main commit, head = the main commit).

Verdicts: land_pass, land_fail, land_unmeasured (no answer; never a pass). The review is the
caller's. Changes to [owner] paths are unmeasured here: their approval lives on the owner's server.
"""
import argparse, fcntl, glob, hashlib, io, json, os, platform, re, shutil, subprocess, sys, tarfile, tempfile, time, types
import urllib.request

SHA = re.compile(r"^[0-9a-f]{40}$")
ID = re.compile(r"^[A-Za-z0-9._-]{1,80}$")
MIN_FREE_GB = 40


def verdict_of(rec):
    """(verdict, failing, flaky, inherited) from a land gate receipt. A real failure outranks a leg that
    could not measure; a blocked leg that is neither is unmeasured, never a pass."""
    failing, flaky, inherited, failed = [], [], [], False
    for name, leg in (rec.get("legs") or {}).items():
        v = str(leg.get("verdict") or "")
        flaky += [{"leg": name, "test": str(x)} for x in leg.get("flaky") or []]
        inherited += [{"leg": name, "test": str(x)} for x in leg.get("inherited") or []]
        if name not in (rec.get("blocked_by") or []):
            continue
        if v.endswith("_fail") or v == "revert_missing":
            failed = True
            failing += ["%s: %s" % (name, x if isinstance(x, str) else json.dumps(x))
                        for x in (leg.get("failing") or leg.get("missing") or [v])]
        else:
            failing.append("%s: %s %s" % (name, v, str(leg.get("why_unmeasured") or leg.get("detail") or "")[-600:]))
    if rec.get("pass") is True and not rec.get("blocked_by"):
        return "land_pass", [], flaky, inherited
    return ("land_fail" if failed else "land_unmeasured"), failing, flaky, inherited


def compile_errors(text):
    """The compiler's first errors in `text`, each with its place, or []. The gate reports a tree
    that does not compile as unmeasured with only an exit code (2026-12-23: main's tests had not
    compiled for two hours and every Rust land read rust_unmeasured)."""
    blocks = re.findall(r"^error(?:\[E\d+\])?: .*(?:\n(?!error|warning|\s*$).*){0,6}", text, re.M)
    return [b.strip()[:700] for b in blocks if "could not compile" not in b.split("\n")[0]
            and not b.startswith("error: aborting")][:5]


def check_tree(tree, sha, env):
    """compile_errors of every amux-server test target at `sha`; None when the check gave no answer."""
    git(tree, "checkout", "-q", "--force", "--detach", sha)
    r = subprocess.run(["bash", "scripts/safe-cargo.sh", "check", "-p", "amux-server", "--tests"], cwd=tree,
                       env=dict(env, CARGO_TARGET_DIR=env["AMUX_LAND_GATE_TARGET"]), capture_output=True, text=True, timeout=1800)
    errs = compile_errors(r.stdout + r.stderr)
    return errs if errs or r.returncode == 0 else None


def explain_unmeasured(tree, base, head, env, check=check_tree):
    """(verdict, reasons) for a Rust leg that did not measure: whose compile error is it?"""
    errs = check(tree, head, env)
    if not errs:
        return "land_unmeasured", []
    theirs = check(tree, base, env)
    if theirs:
        return "land_unmeasured", ["base: %s does not compile, so no change on it can be measured: %s" % (base[:12], theirs[0])]
    if theirs is None:
        return "land_unmeasured", ["rust: does not compile, and base could not be checked: " + e for e in errs]
    return "land_fail", ["rust: does not compile: " + e for e in errs]


def git(cwd, *a, check=True):
    r = subprocess.run(["git", "-C", cwd, *a], capture_output=True, text=True, timeout=900)
    if check and r.returncode:
        raise RuntimeError("git %s: %s" % (" ".join(a[:3]), (r.stderr or r.stdout).strip()[-400:]))
    return r.stdout.strip()


def refuse(work, base, head):
    """Why this request cannot be measured, or ""."""
    if not (SHA.match(base) and SHA.match(head)):
        return "base and head must be full commit shas"
    if base == head:
        return "base equals head, so there is no change to check; pass the last good main commit as base"
    if git(work, "rev-parse", "HEAD") != head:
        return "the dispatched ref is at %s, not head %s" % (git(work, "rev-parse", "HEAD")[:12], head[:12])
    r = subprocess.run(["git", "-C", work, "merge-base", "--is-ancestor", base, head], capture_output=True)
    if r.returncode:
        return "base %s is not an ancestor of head %s; compose on it first" % (base[:12], head[:12])
    return ""


def fetch(url):
    with urllib.request.urlopen(url, timeout=120) as r:
        return r.read()


def ensure_node(tree, home, get=fetch, machine=None):
    """Install the Node that rust.yml pins under `home`, the volume, where land_gate.pin_node looks
    for it (NVM_DIR). In the pod's own home every check downloaded it again.
    setup.sh installs the newest Node 22, and 22.24.0 drops fresh localhost
    connections: a browser test failed with "socket hang up" on a change that had
    nothing to do with it (land-runner, 2026-12-24). Returns the verdict; a runner
    that cannot install it still runs the check, on the Node it has."""
    try:
        with open(os.path.join(tree, ".github/workflows/rust.yml")) as f:
            pin = re.search(r"node-version: '(\d+\.\d+\.\d+)'", f.read())
        if not pin:
            return "verdict=land_runner_node_unpinned why=no_pin_in_rust_yml"
        name = "node-v%s-linux-%s" % (pin.group(1), {"x86_64": "x64", "aarch64": "arm64", "arm64": "arm64"}[machine or platform.machine()])
        root = os.path.join(home, ".nvm", "versions", "node")
        dst = os.path.join(root, "v" + pin.group(1))
        if os.access(os.path.join(dst, "bin", "node"), os.X_OK):
            return "verdict=land_runner_node_ready node=%s" % pin.group(1)
        at = "https://nodejs.org/dist/v%s/" % pin.group(1)
        sums = dict(reversed(l.split()) for l in get(at + "SHASUMS256.txt").decode().splitlines() if len(l.split()) == 2)
        blob = get(at + name + ".tar.gz")
        if hashlib.sha256(blob).hexdigest() != sums.get(name + ".tar.gz"):
            return "verdict=land_runner_node_unpinned why=checksum_mismatch file=%s.tar.gz" % name
        os.makedirs(root, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            with tarfile.open(fileobj=io.BytesIO(blob)) as t:
                t.extractall(tmp, filter="data")
            if not os.path.isdir(dst):  # another pod on this volume may have just put it there
                os.replace(os.path.join(tmp, name), dst)
        return "verdict=land_runner_node_installed node=%s" % pin.group(1)
    except (OSError, KeyError, ValueError, tarfile.TarError) as e:
        return "verdict=land_runner_node_unpinned why=%s detail=%s" % (type(e).__name__, str(e)[:200])


_held = []  # open lock files: a check holds its slot until its process ends


def boot_id():
    try:
        with open("/proc/sys/kernel/random/boot_id") as f:
            return f.read().strip()
    except OSError:
        return "unknown"


def claim_slot(root, now=time.time, boot=boot_id):
    """(slot directory, verdict line): the first ~/land-state/slot-N no other check is using.

    A slot is everything one check compiles from and into: clone, checkouts, targets. Two runner pods
    share one volume, and both used one target with their checkouts at the same path, so cargo told
    their sources apart by file time only: a check whose files were older than the other's build
    could have been handed the other change's library and passed on it (found 12-25).

    The slot keeps its checkouts between checks, so a file's mtime moves only when its bytes do and
    always past the last build. Two things could break that, and each drops the compiled output: a
    clock behind the last check's end, and a check that never ended before its host went away, which
    may have left half-written files."""
    for n in range(1, 10):
        slot = os.path.join(root, "slot-%d" % n)
        os.makedirs(slot, exist_ok=True)
        f = open(os.path.join(slot, "lock"), "a+")
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            f.close()
            continue
        _held.append(f)
        why, used = "", os.path.join(slot, "used.json")
        try:
            with open(used) as u:
                last = json.load(u)
            if now() < last["at"]:
                why = "clock_behind"
            elif not last["ended"] and last["boot"] != boot():
                why = "host_lost"
        except FileNotFoundError:
            why = "new" if not glob.glob(os.path.join(slot, "target*")) else "no_record"
        except (OSError, ValueError, KeyError, TypeError):
            why = "record_unreadable"
        if why:
            for t in glob.glob(os.path.join(slot, "target*")):
                shutil.rmtree(t)
        mark_slot(slot, False, now, boot)
        # A git that was killed leaves its lock, and every later check would fail on it.
        for l in glob.glob(os.path.join(slot, "src/.git/**/index.lock"), recursive=True):
            os.unlink(l)
        return slot, "verdict=land_runner_slot slot=%d warm=%s cold_because=%s" % (n, "false" if why else "true", why or "-")
    raise RuntimeError("nine checks are running on this volume")


def mark_slot(slot, ended, now=time.time, boot=boot_id):
    tmp = os.path.join(slot, "used.json.new")
    with open(tmp, "w") as f:
        json.dump({"at": now(), "ended": ended, "boot": boot()}, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, os.path.join(slot, "used.json"))


def trim_incremental(target, keep_gb=40, idle_s=86400, now=time.time):
    """Drop compiler caches (target/debug/incremental) that no check used for `idle_s`, then the oldest
    past `keep_gb`. Each set of build flags leaves its own 5 to 7 GB for amux-server and cargo never
    removes one: a day of incremental checks took a target past the 96 GB cap and stopped a build on
    it (GKE run of land 7e2d3d33313f-amuxcicd-p1, 12-25). Only this check holds the slot, and a
    missing cache costs one slower compile. Returns (folders dropped, GB kept)."""
    root, rows = os.path.join(target, "debug", "incremental"), []
    for d in (os.scandir(root) if os.path.isdir(root) else ()):
        size = 0
        for at, _, files in os.walk(d.path):
            for f in files:
                try:
                    size += os.lstat(os.path.join(at, f)).st_size
                except OSError:
                    pass
        rows.append((d.stat().st_mtime, size, d.path))
    kept = dropped = freed = 0
    for used, size, path in sorted(rows, reverse=True):
        if now() - used > idle_s or kept + size > keep_gb * 2**30:
            shutil.rmtree(path, ignore_errors=True)
            dropped, freed = dropped + 1, freed + size
        else:
            kept += size
    print("verdict=land_runner_incremental_trimmed target=%s n_considered=%d dropped=%d freed_gb=%.1f kept_gb=%.1f"
          % (os.path.basename(target), len(rows), dropped, freed / 2**30, kept / 2**30), flush=True)
    return dropped, kept / 2**30


def drop_old_layout(root, now=time.time):
    """Before slots, one target, clone and mirror sat in the root. Free them a day after their last use."""
    old = os.path.join(root, "target", "debug")
    if os.path.isdir(old) and now() - os.path.getmtime(old) > 86400:
        for d in ("target", "src", "mirror.git"):
            shutil.rmtree(os.path.join(root, d), ignore_errors=True)
        print("verdict=land_runner_old_layout_dropped", flush=True)


def prepare(work, base, head, state):
    """The gate's clone, checked out at base, with node_modules for head's lockfile."""
    mirror, src = os.path.join(state, "mirror.git"), os.path.join(state, "src")
    if not os.path.isdir(mirror):
        subprocess.run(["git", "init", "-q", "--bare", mirror], check=True)
    git(work, "push", "-q", "--no-verify", "--force", mirror, "%s:refs/heads/main" % base, "%s:refs/heads/change" % head)
    if not os.path.isdir(os.path.join(src, ".git")):
        subprocess.run(["git", "clone", "-q", mirror, src], check=True)
    git(src, "fetch", "-q", "--force", "origin", "+refs/heads/*:refs/remotes/origin/*")
    git(src, "checkout", "-q", "--force", "--detach", head)
    lock = hashlib.sha256(open(os.path.join(src, "package-lock.json"), "rb").read()).hexdigest()
    stamp = os.path.join(state, "npm-lock")
    if not os.path.isdir(os.path.join(src, "node_modules")) or not os.path.exists(stamp) or open(stamp).read() != lock:
        subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=src, check=True, timeout=900)
        subprocess.run(["npx", "playwright", "install", "chromium"], cwd=src, check=True, timeout=900)
        with open(stamp, "w") as f:
            f.write(lock)
    git(src, "checkout", "-q", "--force", "--detach", base)
    return src


def start_meter(work, base):
    """The base commit's scripts/land_usage.py, started, or None. This file runs alone, outside any
    checkout, so the module is read from git. It records; it never fails a check."""
    try:
        m = types.ModuleType("land_usage")
        exec(compile(git(work, "show", base + ":scripts/land_usage.py"), "land_usage.py", "exec"), m.__dict__)
        return m.Meter().start()
    except Exception as e:
        print("verdict=land_runner_usage_unmeasured why=%s" % str(e)[:200], flush=True)
        return None


def without_points(v):
    """`v` without the sampled points, for the job log; the artifact keeps them."""
    if isinstance(v, dict):
        return {k: without_points(x) for k, x in v.items() if k != "samples"}
    return v


def print_gate_log(path="~/.amux/logs/land-gate.log"):
    """The gate's own verdict lines: where its time went and how much of the build was reused. The
    file is on the pod, which is gone a minute later."""
    try:
        with open(os.path.expanduser(path)) as f:
            lines = [l.rstrip()[:600] for l in f if " land_gate " in l][-80:]
    except OSError as e:
        lines = ["verdict=land_runner_gate_log_unread why=%s" % e]
    print("\n".join(["gate log:"] + lines), flush=True)


def main():
    ap = argparse.ArgumentParser()
    for k in ("id", "base", "head", "out"):
        ap.add_argument("--" + k, required=True)
    a = ap.parse_args()
    t0, work, root, state = time.time(), os.getcwd(), os.path.expanduser("~/land-state"), None
    meter = None
    out = {"id": a.id, "base": a.base, "head": a.head, "verdict": "land_unmeasured", "blocked_by": [],
           "failing": [], "flaky": [], "inherited": [], "run_url": os.environ.get("LAND_RUN_URL", "")}
    try:
        if not ID.match(a.id):
            raise RuntimeError("id must match %s" % ID.pattern)
        why = refuse(work, a.base, a.head)
        if why:
            raise RuntimeError(why)
        meter = start_meter(work, a.base)
        state, said = claim_slot(root)
        print(said, flush=True)
        out["warm"], out["cold_because"] = "warm=true" in said, said.rsplit("=", 1)[1]
        drop_old_layout(root)
        target, base_target, trees = (os.path.join(state, d) for d in ("target", "target-base", "trees"))
        for t in (base_target, target):
            trim_incremental(t)
            free = shutil.disk_usage(state).free // 2**30
            if free < MIN_FREE_GB and os.path.isdir(t):
                print("verdict=land_runner_target_dropped free_gb=%d target=%s" % (free, os.path.basename(t)), flush=True)
                if t == target:
                    out["warm"], out["cold_because"] = False, "disk_full"
                shutil.rmtree(t, ignore_errors=True)
        src = prepare(work, a.base, a.head, state)
        print(ensure_node(src, root), flush=True)
        prep = time.time() - t0
        if meter:
            meter.sample()
            out["prep_usage"] = meter.usage()
        env = dict(os.environ, AMUX_LAND_GATE_TARGET=target, AMUX_LAND_GATE_BASE_TARGET=base_target,
                   NVM_DIR=os.path.join(root, ".nvm"), AMUX_LAND_GATE_TREES=trees, AMUX_LAND_GATE_ONE_BUILD="1", AMUX_CARGO_SPLIT_LIB_TESTS="0", AMUX_LAND_GATE_HOME=os.path.join(state, "gate"),
                   AMUX_LAND_GATE_CI_RUST="off", AMUX_LAND_GATE_LOAD_WAIT_S="0", AMUX_SESSION="land",
                   AMUX_REQUIRE_TMUX="1", CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0")
        env.pop("GITHUB_TOKEN", None)
        # safe-cargo.sh turns incremental builds off to spare a shared Mac's disk, so a one-line change
        # compiled all 31 MB of amux-server from nothing, each time. This slot is one check's alone.
        env["CARGO_INCREMENTAL"] = "1"
        # A test program was 440 MB, 194 MB of it symbol names, and a full run linked over a hundred of
        # them at the volume's 250 MB/s with the processors idle (GKE run 51811058345).
        env.update(CARGO_PROFILE_DEV_STRIP="symbols", CARGO_PROFILE_TEST_STRIP="symbols")
        # Linking raises the load average by waiting on the disk, and safe-cargo.sh then gives the next
        # build one job. That rule protects a host shared by many workers; a check here has its own.
        env.setdefault("AMUX_CARGO_CRITICAL_LOAD_PER_CORE", "1000")
        # One check has the machine to itself, so a build may use most of it. safe-cargo.sh's own
        # cap is sized for a host shared by many workers, and stopped a full test build here.
        env.setdefault("AMUX_CARGO_MAX_RSS_MB", str(os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE") * 85 // 100 // 2**20))
        p = subprocess.run([sys.executable, "scripts/land_gate.py", "--head", a.head,
                            "--no-review", "the caller reviewed it before the hand-off"],
                           cwd=src, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        print(p.stdout, flush=True)
        print_gate_log()
        m = re.search(r"^receipt: (.+)$", p.stdout, re.M)
        if not m:
            raise RuntimeError("the gate wrote no receipt (exit %d): %s" % (p.returncode, p.stdout.strip()[-600:]))
        rec = json.load(open(m.group(1)))
        v, failing, flaky, inherited = verdict_of(rec)
        if v == "land_unmeasured" and "rust" in (rec.get("blocked_by") or []):
            v, why = explain_unmeasured(os.path.join(trees, "land"), a.base, a.head, env)
            failing = why + failing
        out.update(verdict=v, failing=failing, flaky=flaky, inherited=inherited, blocked_by=rec.get("blocked_by") or [], prep_secs=round(prep),
                   legs={k: {"verdict": l.get("verdict"), "secs": l.get("secs"), "summary": l.get("summary"),
                             **{x: l[x] for x in ("usage", "steps") if x in l}} for k, l in rec["legs"].items()})
    except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as e:
        out["failing"] = [str(e)[-800:]]
    if meter:
        meter.stop()
        out["usage"] = meter.usage()
    if state:
        mark_slot(state, True)
    out["secs"] = round(time.time() - t0)
    with open(a.out, "w") as f:
        json.dump(out, f, indent=1)
    print(json.dumps(without_points(out), indent=1))
    print("verdict=%s id=%s secs=%d" % (out["verdict"], a.id, out["secs"]))
    return 0 if out["verdict"] == "land_pass" else 1


if __name__ == "__main__":
    sys.exit(main())
