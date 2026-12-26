#!/usr/bin/env python3
"""Remove the temp folders of gate runs: this run's own when it ends, and what dead ones left.

  gate-leftovers.py run PID NAME...   sweep, wait until PID has ended, then remove the folders of the
                                      temp folder that NAME (a shell pattern) names
  gate-leftovers.py sweep             the sweep alone

A run removed its folders itself, so one that was killed left them. On 2026-12-26 the temp folder of
one Mac held about 430 browser-test homes and 34 copies of the tree from that day alone. The clean-up
tick takes such a folder after 24 idle hours, and the browser tests' own reaper after 6.

`run` is started detached beside a run and outlives it, a kill -9 included. The sweep takes what is
left when this process was killed as well: a folder with one of the exact names below, owned by this
user, older than AMUX_GATE_LEFTOVERS_AGE_H (3), that no process has open, stands in or names on its
command line. Either way a folder is renamed first, looked at again, and only then deleted. When the
open files cannot be read, nothing is removed.

It never slows a gate: nobody waits for it, it runs at the lowest priority, one sweep at a time, at
most one each 20 minutes, and it takes no new folder after AMUX_GATE_LEFTOVERS_S (180).
Log: ~/.amux/logs/gate-leftovers.log, verdict=gate_leftovers_swept n= gb= free_change_gb=. `gb` counts
the folders' blocks. Files cloned on APFS share theirs, so free_change_gb is what the disk gave back.
"""
import fcntl, fnmatch, glob, os, re, shutil, stat, subprocess, sys, tempfile, time

NAMES = re.compile(r"amux-(?:e2e-(?:desktop|mobile|ios-safari)|script-tests)-[A-Za-z0-9_-]+(?:\.gone)?")
AGE_S = float(os.environ.get("AMUX_GATE_LEFTOVERS_AGE_H") or 3) * 3600
LIMIT_S = float(os.environ.get("AMUX_GATE_LEFTOVERS_S") or 180)
EVERY_S = float(os.environ.get("AMUX_GATE_LEFTOVERS_EVERY_S") or 1200)
LOG = os.path.expanduser("~/.amux/logs/gate-leftovers.log")


def log(line):
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a") as f:
        f.write("%s %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), line))


def out(cmd, timeout):
    try:
        return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=timeout).stdout.decode("utf-8", "replace")
    except (OSError, subprocess.SubprocessError):
        return ""


def in_use(names):
    """Those of `names` some other process has open, stands in or names on its command line. None: unknown."""
    lsof = shutil.which("lsof") or "/usr/sbin/lsof"
    opened = out([lsof, "-nP", "-Fn"], 90)
    said = out(["ps", "-axww", "-o", "pid=,args="], 30)
    if "\nn/" not in opened or not said:
        return None
    # This process names its own folders on its command line.
    said = "\n".join(l for l in said.splitlines() if l.split(None, 1)[:1] != [str(os.getpid())])
    return {n for n in names if any(re.search(re.escape(n) + r"(?![A-Za-z0-9_-])", t) for t in (opened, said))}


def held_by_a_server():
    """The paths running amux servers have open, as one text. None: unknown."""
    listing = out([shutil.which("lsof") or "/usr/sbin/lsof", "-nP", "-Fcn"], 90)
    if "\nn/" not in listing:
        return None
    return "\n".join(p for p in re.split(r"(?m)^(?=p\d+$)", listing) if re.search(r"(?m)^camux-server", p))


def close_tmux(path):
    """End the private terminal server of a browser-test home, and return how many were ended. Only a real
    socket inside that folder is ever named, in full, and TMUX and TMUX_TMPDIR are taken out of the call, so it cannot
    reach the shared server a gate was started from. No call at all without such a folder: an empty path would mean
    the current one."""
    if not path or not os.path.isabs(path) or not ours(path):
        return 0
    n, real = 0, os.path.realpath(path) + os.sep
    for sub in ("tmux", ""):
        for sock in glob.glob(os.path.join(glob.escape(path), sub, "tmux-*", "default")):
            try:
                if not stat.S_ISSOCK(os.lstat(sock).st_mode) or not os.path.realpath(sock).startswith(real):
                    continue
                n += subprocess.run(["env", "-u", "TMUX", "-u", "TMUX_TMPDIR", "tmux", "-S", sock, "kill-server"], timeout=10,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
            except (OSError, subprocess.SubprocessError):
                pass
    return n


def size(path):
    total = 0
    for top, dirs, files in os.walk(path):
        for n in dirs + files:
            try:
                total += os.lstat(os.path.join(top, n)).st_blocks * 512
            except OSError:
                pass
    return total


def ours(path):
    try:
        st = os.lstat(path)
    except OSError:
        return None
    return st if stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid() and NAMES.fullmatch(os.path.basename(path)) else None


def remove(paths, verdict, until):
    """Rename, look again, delete. Returns (removed, bytes, kept)."""
    base = lambda p: os.path.basename(p)
    used = in_use([base(p) for p in paths])
    if used is None:
        log("verdict=gate_leftovers_unmeasured measured=false n=%d: open files could not be read, so nothing was removed" % len(paths))
        return 0, 0, len(paths)
    moved = {}
    for p in paths:
        if base(p) in used or time.time() > until:
            continue
        gone = p if p.endswith(".gone") else p + ".gone"
        try:
            if gone != p:
                os.rename(p, gone)
            moved[p] = gone
        except OSError:
            pass
    again = in_use([n for p, g in moved.items() for n in (base(p), base(g))]) if moved else set()
    free0, n, total = shutil.disk_usage(tempfile.gettempdir()).free, 0, 0
    for p, gone in moved.items():
        if again is None or base(p) in again or base(gone) in again:
            if gone != p:
                os.rename(gone, p)
            continue
        if time.time() > until:
            break   # it keeps a name the next sweep takes
        b = size(gone)
        shutil.rmtree(gone, ignore_errors=True)
        if not os.path.exists(gone):
            n, total = n + 1, total + b
    log("verdict=%s n=%d gb=%.2f free_change_gb=%.2f kept_in_use=%d not_reached=%d" % (
        verdict, n, total / 1e9, (shutil.disk_usage(tempfile.gettempdir()).free - free0) / 1e9, len(used), len(paths) - n - len(used)))
    return n, total, len(paths) - n


def sweep(root):
    os.makedirs(os.path.expanduser("~/.amux/locks"), exist_ok=True)
    with open(os.path.expanduser("~/.amux/locks/gate-leftovers"), "a+") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return
        lock.seek(0)
        last = lock.read().strip()
        if last.isdigit() and time.time() - int(last) < EVERY_S:
            return
        lock.truncate(0)
        lock.write("%d" % time.time())
        lock.flush()
        old = []
        for e in os.scandir(root):
            st = ours(e.path) if NAMES.fullmatch(e.name) else None
            if st and time.time() - st.st_mtime > AGE_S:
                old.append((st.st_mtime, e.path))
        if not old:
            return
        paths = [p for _, p in sorted(old)]
        # A run that was killed leaves its terminal server, which would hold the folder for good. Where an
        # amux server still has the folder open the test is alive, and its terminals stay.
        held = held_by_a_server()
        for p in paths:
            if held is not None and os.path.basename(p) not in held:
                close_tmux(p)
        remove(paths, "gate_leftovers_swept", time.time() + LIMIT_S)


def run(root, pid, patterns):
    if os.fork():   # the caller's child ends at once, so nobody has to wait for it
        return
    os.setsid()
    os.nice(19)
    start = lambda: out(["ps", "-o", "lstart=", "-p", str(pid)], 20).strip()
    was = start()
    try:
        sweep(root)
    except OSError as e:
        log("verdict=gate_leftovers_error %s" % e)
    until, looks = time.time() + 6 * 3600, 0
    while time.time() < until:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            break
        except PermissionError:
            pass
        time.sleep(10)
        looks += 1
        if was and looks % 30 == 0 and start() not in ("", was):   # the number was given to another process
            break
    time.sleep(5)   # the servers a run started end just after it
    mine = lambda: [e.path for e in os.scandir(root) if any(fnmatch.fnmatchcase(e.name, p) for p in patterns) and ours(e.path)]
    for wait in (0, 30, 60):
        time.sleep(wait)
        left = mine()
        if not left:
            return
        for p in left:
            close_tmux(p)
        remove(left, "gate_folders_removed", time.time() + LIMIT_S)


def main(argv):
    root = os.path.realpath(tempfile.gettempdir())
    if argv[:1] == ["sweep"]:
        return sweep(root)
    if argv[:1] == ["run"] and len(argv) > 2 and argv[1].isdigit():
        return run(root, int(argv[1]), argv[2:])
    sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
