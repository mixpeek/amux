#!/usr/bin/env python3
"""Harness worktree reaper: one verdict per git worktree, across every repo the fleet uses.

Why this exists (owner, 2026-12-23: "We have too many work trees just sitting idle
and this should be fixed at the root on the harness level ... the goal is set and
forget"). On that day the amux repo had 271 registered worktrees and mixpeek 230.
The only reaper was one arm of scripts/mac-cleanup-tick.sh, which shares a tick
budget with a dozen other arms: it judged 2 to 7 worktrees a tick ("over budget
230") and kept every dirty or unlanded checkout forever with nobody told.

This reaper reads git's own registry (`git worktree list --porcelain`) of every
repo, so a worktree made anywhere (a lane's ad-hoc `git worktree add` under
~/.amux/tmp/<worker>/, CC_WORKTREE, AMUX_WORKSPACE_ISOLATION's .worktrees/<w>,
land-gate scratch) is seen, and decides one of:

  remove            ALL of: nothing uncommitted and no untracked or ignored file
                    except known build output; every commit is on the repo's base branch
                    (base_ref: origin/main unless it says otherwise) by patch-id,
                    or was squashed into it, or is saved first under
                    refs/amux/retired/; no
                    process works in it or names it, and no land, gate or pool
                    ticket names its commit or its worker; its worker is archived
                    or gone, or it has been unused for AMUX_WORKTREE_IDLE_DAYS
                    (default 3, scoped per worker); it is not a main checkout.
  handoff_*         unlanded commits or uncommitted changes and no live owner:
                    never deleted, reported in the list (and as a card with
                    --file-cards) so the work gets landed or discarded.
  keep_*            anything else, including every state that could not be read
                    (keep_unmeasured, with the reason).
  keep_outside      it is not in a folder amux or its workers make (MANAGED). Kept
                    whatever its state, and listed with the verdict it would have
                    had, so its owner can remove it by hand.
  skip_*            a repo's main checkout, server-owned trees, a Claude session
                    scratchpad.

Why so many stayed behind (measured 2026-12-25): 547 worktrees, and the hourly
run judged 11 to 145 of them, because every run re-read `git cherry` and
`git status` for each from nothing on a loaded Mac. A landed commit stays landed,
so that answer is now kept per commit and only the new part of main is compared;
a worktree already kept for a cheap reason is not walked. The idle clock was wrong
too: it read the mtime of each HEAD log, and every `git gc` rewrites all of them.

Removal never happens in place. `git worktree move` takes the checkout into
~/.amux/worktree-trash (one rename), it is judged AGAIN there, and only then
deleted; a change made in between moves it back. A journal beside it lets the next
run finish or undo a run that died half way. `restore` brings back a saved commit.

Settings: AMUX_WORKTREE_CLEAN = off | dry_run (default) | apply decides what an
unattended --apply may do. `clean --apply`, typed on purpose, always applies.
Verbs (`amux worktrees ...`): list, clean, saved, restore. The report the server
shows on GET /api/worktrees is the --state file.

No read can hold a run up. On 2026-12-26 opening any file on the cold drive blocked
while stat still answered, and the first live scan sat for 35 minutes on one .git
file with nothing written. A checkout on another volume is judged only after a child
process has opened a file there within a time limit; a checkout that does not answer
is kept and named; and a run past --limit-s writes what it measured, lets go of its
lock and ends.

Every line carries verdict=; the summary carries measured=, n_considered= and the
counts, and says which probes did not run instead of reading them as "none".

Owner attribution, best first: the marker file `amux-owner` in the worktree's git
admin dir (written at creation by scripts/git-hooks/post-checkout), a session whose
worktree_path is this path, then the path's shape.
"""
from __future__ import annotations

import argparse
import fcntl
import json
import os
import queue
import re
import shutil
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

HOME = Path.home()
AMUX_HOME = Path(os.environ.get("CC_HOME") or os.environ.get("AMUX_HOME") or HOME / ".amux")
PROTECTED_NAMES = ("e2e-worktree", "activation-source", "deploy-build-src")
GIT_TIMEOUT = 30
LIST_TIMEOUT = 150
READ_TIMEOUT = int(os.environ.get("AMUX_REAPER_READ_TIMEOUT_S", "60"))   # one git status or git cherry
PROBE_TIMEOUT = float(os.environ.get("AMUX_REAPER_PROBE_TIMEOUT_S", "10"))   # opening one file on another volume
STUCK_S = float(os.environ.get("AMUX_REAPER_STUCK_S", str(READ_TIMEOUT + 30)))   # one checkout, before another takes its turn
DEFAULT_IDLE_DAYS = 3.0
MODES = ("off", "dry_run", "apply")
# The only folders anything is removed from: what amux and its workers make. Under amux's home, and
# under a repository's own top folder. The first live report (2026-12-26) held a checkout the Codex
# app keeps in the owner's Documents, landed and clean, and it was never amux's to remove.
MANAGED = ("tmp", "work")
MANAGED_IN_REPO = (".worktrees", ".claude/worktrees")
# Where the cold tier puts a folder it moved away. Only a link from a managed folder leads here.
COLD_TIER = os.environ.get("AMUX_REAPER_COLD_TIER", "/Volumes/Bulk/amux/tier")
RETIRED = "refs/amux/retired/"
HISTORY_MAX = 500
CARDS_PER_DAY = 10
# Folders a build or a tool makes again. The first set is trusted wherever git
# ignores it; an untracked one that git does NOT ignore must be in the second,
# because "build/" can also be somebody's new source folder.
BUILD_IGNORED = {"target", "node_modules", ".venv", "venv", "__pycache__", ".pytest_cache", ".ruff_cache", ".mypy_cache",
                 "dist", "build", "out", ".next", ".turbo", ".cache", ".parcel-cache", ".vite", "coverage", "htmlcov",
                 "test-results", "playwright-report", "blob-report", ".gradle", ".tox", ".swiftpm", "DerivedData", ".build",
                 ".DS_Store", ".hypothesis", ".wrangler", ".svelte-kit", ".astro", ".docusaurus"}
BUILD_UNTRACKED = {"target", "node_modules", ".venv", "venv", "__pycache__", ".pytest_cache", ".ruff_cache", ".mypy_cache",
                   ".DS_Store", "test-results", "playwright-report"}
BUILD_SUFFIX = (".pyc", ".pyo", ".tsbuildinfo", ".egg-info", ".o", ".rlib", ".rmeta")
# Made again by amux's own lint, build and clean-up tick; .gitignore names them.
GENERATED = {"eslint.globals.generated.json", "CLEANUP-NOTICE.txt", "Amux.app", "AmuxApp.xcodeproj"}
STALE_LOCK_H = 24
IN_PROGRESS = ("rebase-merge", "rebase-apply", "MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "index.lock")
WHY = {
    "would_remove": "landed or saved, clean, unused: can be removed",
    "removed": "removed",
    "remove_deferred": "can be removed; waits for the next run",
    "would_remove_outside_scope": "can be removed; outside the path this run was limited to",
    "remove_failed": "removal did not finish; nothing was lost",
    "handoff_unlanded": "commits that are not on main, and no worker is using it",
    "handoff_dirty": "uncommitted changes, and no worker is using it",
    "keep_unlanded": "commits that are not on main",
    "keep_dirty": "uncommitted changes",
    "keep_untracked": "files git does not track that are not build output",
    "keep_in_use": "a process is working in it",
    "keep_land": "a land or gate names it",
    "keep_active": "used recently",
    "keep_locked": "marked to keep (git worktree lock or .amux-keep)",
    "keep_in_progress": "a rebase, merge or other git step is part way through",
    "keep_changed": "it changed while it was being judged",
    "keep_unmeasured": "something could not be read, so it is kept",
    "keep_outside": "outside the folders amux manages",
    "keep_clone": "a full clone with its own history; never removed automatically",
    "prune_missing_dir": "the folder is already gone; only git's record is left",
    "skip_shared_checkout": "the repository's main checkout",
    "skip_server_owned": "belongs to the server",
    "skip_session_scratchpad": "inside a live Claude session's scratch folder",
}
# `git worktree remove` deletes file by file. On 2026-12-24 two mixpeek
# worktrees of 24k and 82k files were killed at a 60 s limit part way through,
# left half deleted, and the next run would have read the deletions as work.
REMOVE_TIMEOUT = int(os.environ.get("AMUX_REAPER_REMOVE_TIMEOUT_S", "900"))


# The run's limit. Once it is set nothing more is started or acted on: a thread that comes to
# start a command, or back from one that was ended, stays here until the process ends.
STOP = threading.Event()
LIVE, LIVE_LOCK = set(), threading.Lock()


def park():
    while True:
        time.sleep(60)


def launch(cmd, **kw):
    """A child the limit can end. Never one after it."""
    with LIVE_LOCK:
        if not STOP.is_set():
            p = subprocess.Popen(cmd, **kw)
            LIVE.add(p)
            return p
    park()


def ended(p):
    """`p` is done with. At the limit that is no answer to act on."""
    with LIVE_LOCK:
        LIVE.discard(p)
    if STOP.is_set():
        park()


def bounded(cmd, timeout, **kw):
    """(rc, stdout), rc 124 on timeout and 127 when it could not run. subprocess.run
    waits for a killed child without a limit, and one stuck in a drive read may not die."""
    try:
        p = launch(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, text=True, errors="surrogateescape", **kw)
    except OSError:
        return 127, ""
    try:
        out, _ = p.communicate(timeout=timeout)
        return p.returncode, out
    except subprocess.TimeoutExpired:
        p.kill()
        try:
            p.communicate(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        return 124, ""
    finally:
        ended(p)


def git(cwd, *args, timeout=GIT_TIMEOUT):
    """(rc, stdout). rc 124 on timeout, 127 when git could not run."""
    return bounded(["git", "-C", str(cwd), *args], timeout, env={**os.environ, "GIT_OPTIONAL_LOCKS": "0"})


# Opens one file under argv[2], which is on the volume mounted at argv[1]. It never reads: a read
# counts as use on a drive whose folders come back when they are used, and it is the open that
# blocks. `ls` still answered for hours on 2026-12-26 while every open() hung. No link is followed,
# so what blocks is this volume and never one a link points to.
PROBE = """
import os, stat, sys
cur, refused, seen = sys.argv[1], False, 0
for part in sys.argv[2][len(cur):].split("/"):
    q = os.path.join(cur, part)
    try:
        if part and not stat.S_ISDIR(os.lstat(q).st_mode): break
    except OSError:
        break
    cur = q
todo = [os.path.join(cur, ".git"), cur]
while todo and seen < 400:
    p = todo.pop(0); seen += 1
    try:
        m = os.lstat(p).st_mode
        if stat.S_ISDIR(m):
            todo += [os.path.join(p, n) for n in sorted(os.listdir(p))[:50]]
        elif stat.S_ISREG(m) or (seen == 1 and stat.S_ISFIFO(m)):   # a pipe is the tests' stand-in
            os.close(os.open(p, os.O_RDONLY)); sys.exit(0)
    except FileNotFoundError:
        pass
    except PermissionError:
        refused = True
sys.exit(1 if refused else 0)
"""


class Volumes:
    """Which volume a path is on, and whether files on it can be opened: asked once a run, by a
    child with a time limit. A path is resolved one link at a time with readlink, and no further
    than a volume that has not answered yet, so nothing on a dead drive is looked at."""

    def __init__(self):
        self.points, self.answers, self.lock = self.mounts(), {}, threading.Lock()
        self.home = self.at(os.path.realpath(AMUX_HOME))

    @staticmethod
    def mounts():
        extra = os.environ.get("AMUX_WT_REAPER_EXTRA_MOUNTS", "").split(":")   # tests
        if sys.platform == "darwin":
            _, out = bounded(["/sbin/mount"], 10)
            found = re.findall(r"^.*? on (/.*) \([^()]*\)$", out, re.M)
        else:
            try:
                found = [l.split()[1].replace("\\040", " ") for l in Path("/proc/self/mounts").read_text().splitlines()]
            except (OSError, IndexError):
                found = []
        return sorted({p.rstrip("/") for p in found + extra} - {""}, key=len, reverse=True)

    def at(self, path):
        # /Volumes/<name> counts even when the mount list could not be read.
        m = re.match(r"/Volumes/[^/]+", path)
        return next((p for p in self.points if path == p or path.startswith(p + "/")), m.group(0) if m else "/")

    def ours(self, vol):
        """This Mac's own disk, which has to answer for anything here to run."""
        return vol in ("/", self.home) or vol.startswith("/System/Volumes/")

    def next_volume(self, path, passed):
        """(volume, the path on it) of the first volume on the way that is not in `passed`, or ("", ...)."""
        path = os.path.normpath(str(path))
        for _ in range(40):
            cur = ""
            for part in path.split("/")[1:]:
                cur += "/" + part
                vol = self.at(cur)
                if not self.ours(vol) and vol not in passed:
                    return vol, path
                try:
                    to = os.readlink(cur)
                except OSError:
                    continue
                path = os.path.normpath(os.path.join(os.path.dirname(cur), to) + path[len(cur):])
                break
            else:
                break
        return "", path

    def blocked(self, path):
        """The first volume on the way to `path` whose files cannot be opened now, else ''."""
        passed = set()
        while True:
            vol, on = self.next_volume(path, passed)
            if not vol:
                return ""
            with self.lock:
                if vol not in self.answers:
                    rc, _ = bounded([sys.executable, "-I", "-c", PROBE, vol, on], PROBE_TIMEOUT)
                    why = "" if rc == 0 else (f"opening a file there did not finish in {PROBE_TIMEOUT:g} s" if rc == 124 else "files there cannot be opened")
                    self.answers[vol] = why
                    if why:
                        print(f"worktree-reaper: WARN verdict=volume_unresponsive mount={vol} why={why}")
                if self.answers[vol]:
                    return vol
            passed.add(vol)

    def unreadable(self):
        return [{"volume": v, "why": w} for v, w in sorted(self.answers.items()) if w]


def run_judges(entries, ctx, deadline, jobs, record):
    """Judge `entries` in order on `jobs` threads, calling record(entry, result) here. A checkout
    that does not answer in STUCK_S gives its turn to another thread, and nothing is waited for
    past the deadline and STUCK_S. Returns the entries never started."""
    todo, done, running, lock = list(entries), queue.Queue(), {}, threading.Lock()
    alive = [0]

    def work():
        while True:
            with lock:
                if not todo or time.time() >= deadline:
                    alive[0] -= 1
                    break
                e = todo.pop(0)
                running[id(e)] = [e, time.time(), False]
            try:
                res = judge(e, ctx)
            except Exception as ex:  # noqa: BLE001
                res = {"path": e["path"], "repo": e["repo"], "verdict": "keep_unmeasured", "reason": repr(ex)[:200]}
            done.put((e, res))
        done.put(None)

    def start():
        with lock:
            alive[0] += 1
        threading.Thread(target=work, daemon=True).start()

    for _ in range(max(1, jobs)):
        start()
    started = max(1, jobs)
    while True:
        try:
            got = done.get(timeout=0.5)
        except queue.Empty:
            got = None
        if got:
            with lock:
                running.pop(id(got[0]), None)
            record(*got)
            continue
        now = time.time()
        with lock:
            late = [x for x in running.values() if now - x[1] >= STUCK_S and not x[2]]
            idle = not running and (not todo or now >= deadline)
        for x in late:
            x[2] = True
            if started < 16:   # each one stuck holds a thread until the run ends
                started += 1
                start()
        if idle and done.empty():
            break
        with lock:
            only_stuck = bool(running) and all(x[2] for x in running.values()) and (not todo or now >= deadline or started >= 16)
        if (only_stuck and done.empty()) or now >= deadline + STUCK_S:
            break
    with lock:
        left, stuck = list(todo), [x[0] for x in running.values()]
        todo.clear()
    for e in stuck:
        print(f"worktree-reaper: verdict=read_stuck path={e['path']}")
        record(e, {"path": e["path"], "repo": e["repo"], "head": e["head"][:10], "commit": e["head"], "branch": e["branch"],
                   "stuck": True, "verdict": "keep_unmeasured", "reason": f"reading it did not finish in {STUCK_S:g} s"})
    return left


def real(p):
    try:
        return os.path.realpath(p)
    except OSError:
        return str(p)


def list_worktrees(repo):
    # It looks at every checkout, and without it the whole repository is left out of the run:
    # 442 took 14 s on 2026-12-26 at load 54, and more than 30 s at 80.
    rc, out = git(repo, "worktree", "list", "--porcelain", timeout=LIST_TIMEOUT)
    if rc != 0:
        return None
    entries, cur = [], None
    for line in out.splitlines():
        if line.startswith("worktree "):
            cur = {"path": line[9:], "head": "", "branch": "", "locked": False, "prunable": False, "bare": False}
            entries.append(cur)
        elif cur is None:
            continue
        elif line.startswith("HEAD "):
            cur["head"] = line[5:]
        elif line.startswith("branch "):
            cur["branch"] = line[7:]
        elif line.startswith("locked"):
            cur["locked"] = True
        elif line.startswith("prunable"):
            cur["prunable"] = True
        elif line == "bare":
            cur["bare"] = True
    return entries


def common_dir(path):
    """The repository's shared git dir, read from the files: one `git rev-parse`
    per worker folder took minutes on a loaded Mac with 200 workers."""
    for a in (Path(real(path)), *Path(real(path)).parents):
        g = a / ".git"
        if g.is_dir():
            return real(g)
        if g.is_file():
            try:
                gd = Path(os.path.join(a, g.read_text().split("gitdir:", 1)[1].strip()))
                c = gd / "commondir"
                return real(gd / c.read_text().strip()) if c.is_file() else real(gd)
            except (OSError, IndexError):
                return None
    return None


def repo_toplevel_of_common(cd):
    # <toplevel>/.git -> <toplevel>; a bare repo is its own dir.
    return str(Path(cd).parent) if Path(cd).name == ".git" else cd


def api_get(path, timeout=30):
    """(status, body). status 0 when the server did not answer."""
    try:
        # The server job names itself: launchd's PATH may hold no amux command.
        url = os.environ.get("AMUX_REAPER_URL") or bounded(["amux", "url"], 10)[1].strip()
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        with urllib.request.urlopen(url + path, context=ctx, timeout=timeout) as r:
            return r.status, json.load(r)
    except urllib.error.HTTPError as ex:
        return ex.code, None
    except Exception:  # noqa: BLE001 - any failure is "unmeasured", said in the summary
        return 0, None


def fetch_settings(args):
    """{mode, idle_days, per_worker}, or None when the server could not be read.

    A server without the route has nobody's setting to read, so that is the
    defaults; a server that did not answer is unmeasured, and nothing is removed.
    """
    raw = None
    if args.settings_json:
        try:
            raw = json.loads(Path(args.settings_json).read_text())
        except (OSError, ValueError):
            return None
    else:
        code, body = api_get("/api/worktrees?view=settings")
        if code == 404:
            raw = {}
        elif code == 200 and isinstance(body, dict):
            raw = body.get("settings")
    if not isinstance(raw, dict):
        return None
    try:
        per = {k: float(v) for k, v in (raw.get("per_worker") or {}).items()}
        days = float(raw.get("idle_days", DEFAULT_IDLE_DAYS))
    except (TypeError, ValueError, AttributeError):
        return None
    mode = raw.get("mode", "dry_run")
    return {"mode": mode if mode in MODES else "dry_run", "idle_days": days, "per_worker": per}


def fetch_lands(args):
    """[(worker, sha, common git dir)] of every queued or running land, or None.

    Two queues exist: `amux land`'s tickets under ~/.amux/locks/land-*.q (worker,
    sha, git dir, one per line) and the server's own at /api/land.
    """
    out = []
    try:
        for q in sorted((AMUX_HOME / "locks").glob("land-*.q")):
            for t in q.iterdir():
                try:
                    lines = t.read_text(errors="replace").splitlines()
                except FileNotFoundError:
                    continue   # its land finished as we read
                if t.name.startswith("."):
                    continue
                lines += [""] * 3
                out.append((lines[0].strip(), lines[1].strip(), real(lines[2].strip()) if lines[2].strip() else ""))
    except OSError:
        return None
    if args.lands_json:
        try:
            body = json.loads(Path(args.lands_json).read_text())
        except (OSError, ValueError):
            return None
        code = 200
    else:
        code, body = api_get("/api/land")
    if code == 404:
        return out
    if code != 200 or not isinstance(body, dict) or not isinstance(body.get("items"), list):
        return None
    for it in body["items"]:
        if it.get("state") in ("queued", "running"):
            out.append((it.get("lane") or "", it.get("sha") or "", real(it["repo"]) if it.get("repo") else ""))
    return out


def fetch_sessions(args):
    """{name: {running, archived, worktree_path, dir}} or None when unmeasured."""
    raw = None
    if args.sessions_json:
        try:
            raw = json.loads(Path(args.sessions_json).read_text())
        except (OSError, ValueError):
            return None
    elif not args.no_sessions:
        raw = api_get("/api/sessions")[1]
    if not isinstance(raw, list):
        return None
    out = {}
    for s in raw:
        if isinstance(s, dict) and s.get("name"):
            out[s["name"]] = {
                "running": bool(s.get("running")),
                "archived": bool(s.get("archived")),
                "worktree_path": s.get("worktree_path") or "",
                "worktree_repo": s.get("worktree_repo") or "",
                "dir": s.get("dir") or "",
            }
    return out


def process_cwds():
    """Real cwd of every process, or None when lsof produced nothing (unmeasured)."""
    try:
        # /usr/sbin is not on a launchd or schedule PATH, and a missing lsof must
        # read as unmeasured, never as "no process is in any worktree".
        exe = shutil.which("lsof") or "/usr/sbin/lsof"
        rc, out = bounded([exe, "-n", "-P", "-w", "-d", "cwd", "-Fn"], 45)
    except OSError:
        return None
    if rc in (124, 127):
        return None
    cwds = {line[1:] for line in out.splitlines() if line.startswith("n/")}
    return {real(c) for c in cwds} if cwds else None


def process_args():
    """Every other process's command line, or None. Our own git children name the
    worktrees we read, so this process's descendants are left out."""
    try:
        rc, out = bounded(["ps", "-axww", "-o", "pid=,ppid=,command="], 45)
    except ValueError:
        return None
    rows = []
    for line in out.splitlines():
        f = line.split(None, 2)
        if len(f) == 3 and f[0].isdigit() and f[1].isdigit():
            rows.append((int(f[0]), int(f[1]), f[2]))
    if rc != 0 or not rows:
        return None
    mine = {os.getpid()}
    while True:
        more = {pid for pid, ppid, _ in rows if ppid in mine} - mine
        if not more:
            break
        mine |= more
    # $TMPDIR ends in a slash on macOS, so a typed path often holds two.
    return [re.sub(r"/{2,}", "/", c) for pid, _, c in rows if pid not in mine]


def names_path(cmds, *paths):
    # macOS: /tmp and /var are links into /private, and a command line keeps what was typed.
    paths = {*paths, *(p[len("/private"):] for p in paths if p.startswith("/private/"))}
    pats = [re.compile(re.escape(p) + r"(?![\w.-])") for p in paths]
    return any(any(p in c for p in paths) and any(x.search(c) for x in pats) for c in cmds)


def gate_lock_held(path):
    """The land gate holds <tree>.lock while it uses a gate tree."""
    try:
        with open(path + ".lock") as f:
            fcntl.flock(f, fcntl.LOCK_SH | fcntl.LOCK_NB)
            return False
    except FileNotFoundError:
        return False
    except BlockingIOError:
        return True


def read_marker(gitdir):
    try:
        txt = (Path(gitdir) / "amux-owner").read_text()
    except OSError:
        return {}
    kv = {}
    for line in txt.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            kv[k.strip()] = v.strip()
    return kv


def attribute(path, marker, sessions):
    """(owner or '', mechanism, source)."""
    rp = real(path)
    if marker.get("session"):
        return marker["session"], marker.get("mechanism") or "marked", "marker"
    for name, s in (sessions or {}).items():
        if s["worktree_path"] and real(s["worktree_path"]) == rp:
            return name, "worker_worktree", "session"
    tmp = real(AMUX_HOME / "tmp")
    parts = Path(rp).parts
    if rp.startswith(tmp + "/"):
        rel = Path(rp[len(tmp) + 1:]).parts
        if rel[0] == "land-gate" and len(rel) > 1:
            return re.sub(r"(-base|-\d+)+$", "", rel[1]), "land_gate", "path"
        if len(rel) >= 2:
            return rel[0], "lane_tmp_adhoc", "path"
        return (rel[0] if rel[0] in (sessions or {}) else ""), "tmp_adhoc", "path"
    if ".worktrees" in parts:
        i = parts.index(".worktrees")
        if i + 1 < len(parts):
            return parts[i + 1], "workspace_isolation", "path"
    wt = real(AMUX_HOME / "worktrees")
    if rp.startswith(wt + "/"):
        return Path(rp[len(wt) + 1:]).parts[0], "cc_worktree", "path"
    if rp.startswith(real(AMUX_HOME / "work") + "/"):
        return "", "work_item", "path"
    return "", "other", "path"


def owner_state(owner, sessions, src="marker"):
    if sessions is None:
        return "unmeasured"
    if not owner or owner not in sessions:
        # ~/.amux/tmp/<name>/ is often a topic, never a worker: only a recorded
        # name that is missing says its worker is gone.
        return "gone" if owner and src != "path" else "unknown"
    s = sessions[owner]
    if s["archived"]:
        return "archived"
    return "running" if s["running"] else "stopped"


def idle_seconds(gitdir, path, now):
    """Seconds since git moved here, a top-level entry changed, or a build wrote.

    The HEAD log is read for the time of its last entry, never for its mtime:
    `git gc` rewrites every worktree's log. On 2026-12-25 one gc at 12:19 made
    375 worktrees of the amux repository, 135 of them unused for 3 days or more,
    read as used that minute.
    """
    ts = []
    try:
        last = (Path(gitdir) / "logs" / "HEAD").read_text(errors="replace").splitlines()[-1]
        ts.append(float(last.split("\t")[0].split()[-2]))
    except (FileNotFoundError, IndexError, ValueError):
        pass   # gc can empty a log; HEAD's own time still stands
    except OSError:
        return None
    for p in (Path(gitdir) / "HEAD", Path(gitdir) / "COMMIT_EDITMSG", Path(path),
              Path(path) / "target", Path(path) / "target" / "debug"):
        try:
            ts.append(os.stat(p).st_mtime)
        except FileNotFoundError:
            continue
        except OSError:
            return None
    return now - max(ts) if ts else None


_landed_ids = {}


def landed_ids(top, up):
    key = (top, up)
    if key not in _landed_ids:
        rc, out = git(top, "log", "--since=60 days ago", "--format=%at%x09%s", up, timeout=30)
        _landed_ids[key] = set(out.splitlines()) if rc == 0 else None
    return _landed_ids[key]


def patch_ids(path, *log_args):
    """{commit: patch-id} for a git log range, or None when it did not finish."""
    env = {**os.environ, "GIT_OPTIONAL_LOCKS": "0"}
    log = ["git", "-C", str(path), "log", "-p", "--no-merges", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color",
           "--full-diff", "--format=commit %H", *log_args]
    try:
        a = launch(log, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, env=env)
        b = launch(["git", "patch-id", "--stable"], stdin=a.stdout, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)
        a.stdout.close()
    except OSError:
        return None
    try:
        out = b.communicate(timeout=READ_TIMEOUT)[0].decode(errors="replace")
        if a.wait(timeout=5) != 0 or b.returncode != 0:
            return None
    except subprocess.TimeoutExpired:
        for p in (a, b):
            p.kill()
            try:
                p.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        return None
    finally:
        ended(a)
        ended(b)
    return {sha: pid for pid, sha in (l.split() for l in out.splitlines() if len(l.split()) == 2)}


def cherry(path, up, head, limit=""):
    """The commits of head whose patch-id is not on up, or None when git failed.
    With limit, only what up gained since limit is compared.

    `git cherry` diffs every commit of up that head lacks: ten mixpeek checkouts,
    1300 to 26800 commits behind with 1 to 7 of their own, never finished in
    120 s. A commit with the same patch touches the same files, so only the
    commits of up that touch those files are read.
    """
    rc, own = git(path, "rev-list", "--no-merges", f"{up}..{head}")
    own = own.split()
    if rc != 0:
        return None
    if not own:
        return []
    rc, stat = git(path, "log", "--no-merges", "--no-renames", "--format=", "--numstat", "-z", f"{up}..{head}", timeout=READ_TIMEOUT)
    if rc != 0:
        return None
    rows = [x.strip("\n").split("\t", 2) for x in stat.split("\0") if x.count("\t") >= 2]
    files = sorted({r[2] for r in rows})
    # patch-id says nothing about a binary file's bytes; git cherry does.
    if files and len(files) <= 500 and not any(r[0] == "-" for r in rows):
        mine = patch_ids(path, f"{up}..{head}")
        theirs = mine and patch_ids(path, up, "^" + head, *(["^" + limit] if limit else []), "--", *[":(literal,top)" + f for f in files])
        if theirs is not None and mine:
            on_up = set(theirs.values())
            return [c for c in own if mine.get(c) not in on_up]
    rc, out = git(path, "cherry", up, head, *([limit] if limit else []), timeout=2 * READ_TIMEOUT)
    return [l[2:] for l in out.splitlines() if l.startswith("+ ")] if rc == 0 else None


def base_ref(top):
    """The branch this repo's work lands on, as refs/remotes/origin/<name>, or "".

    Asked as crates/amux-server/src/base_ref.rs asks: git config amux.base, the
    committed .amux/repo.conf, origin/HEAD, then main. Every checkout of a repo
    whose shared branch is `staging` used to be kept with "no origin/main in repo".
    """
    asks = [["config", "--get", "amux.base"]]
    conf = os.path.join(top, ".amux", "repo.conf")
    if os.path.isfile(conf):
        asks.append(["config", "-f", conf, "--get", "repo.base"])
    asks.append(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
    names = [out.strip().removeprefix("refs/remotes/origin/") for rc, out in (git(top, *a) for a in asks) if rc == 0]
    for name in [*names, "main"]:
        ref = "refs/remotes/origin/" + name
        if name and git(top, "check-ref-format", ref)[0] == 0 and git(top, "rev-parse", "--verify", "-q", ref + "^{commit}")[0] == 0:
            return ref
    return ""


def squashed(path, up, head):
    """Would merging head into up change nothing? A squash merge puts all of a
    branch on the base in one commit that shares no patch-id with any of its own.
    A conflict, or a change since undone on the base, answers no."""
    rc, out = git(path, "merge-tree", "--write-tree", up, head, timeout=READ_TIMEOUT)
    rc2, tree = git(path, "rev-parse", up + "^{tree}")
    return rc == 0 and rc2 == 0 and out.strip() == tree.strip()


def landed_state(top, path, head, up, cache=None):
    """('merged'|'patch_equivalent'|'rewritten'|'squashed'|'unlanded'|'unmeasured', [unlanded 'sha subject']).

    cache (per commit) holds a landed answer for good, because main only grows,
    and for an unlanded one the main it was compared with.
    """
    cache = {} if cache is None else cache
    c = cache.get(head) or {}
    rc, upsha = git(top, "rev-parse", "--verify", "-q", up)
    upsha = upsha.strip()
    if rc != 0 or not upsha:
        return "unmeasured", []
    if c.get("state") in ("merged", "patch_equivalent", "rewritten", "squashed"):
        return c["state"], []
    if c.get("state") == "unlanded" and c.get("up") == upsha:
        return "unlanded", c["missing"]

    def keep(state, missing=(), plus=()):
        cache[head] = {"state": state, "up": upsha, "missing": list(missing)[:40], "plus": list(plus)}
        return state, list(missing)

    rc, _ = git(top, "merge-base", "--is-ancestor", head, up)
    if rc == 0:
        return keep("merged")
    if rc not in (0, 1):
        return "unmeasured", []
    plus = None
    if c.get("plus") and c.get("up") and git(top, "merge-base", "--is-ancestor", c["up"], up)[0] == 0:
        newer = cherry(path, up, head, c["up"])
        if newer is not None:
            plus = [x for x in c["plus"] if x in set(newer)]
    if plus is None:
        plus = cherry(path, up, head)
    if plus is None:
        return "unmeasured", []
    # git cherry skips merges, so work done while resolving one would read as landed.
    rc, merges = git(path, "log", "--merges", "--format=", "--cc", "--name-only", f"{up}..{head}", timeout=READ_TIMEOUT)
    if rc != 0:
        return "unmeasured", []
    if (merges.strip() or plus) and squashed(path, up, head):
        return keep("squashed")
    if merges.strip():
        rc, out = git(path, "log", "--merges", "--format=%h %s", f"{up}..{head}", timeout=READ_TIMEOUT)
        return keep("unlanded", [l + " (merge with its own edits)" for l in out.splitlines()] or ["a merge with its own edits"])
    if not plus:
        return keep("patch_equivalent")
    rc, out = git(top, "log", "--no-walk=unsorted", "--format=%H%x09%at%x09%s", *plus)
    ids = landed_ids(top, up)
    commits, missing = [], []
    for line in out.splitlines():
        sha, at, subj = (line.split("\t", 2) + ["", ""])[:3]
        commits.append(f"{sha[:10]} {subj}")
        if ids is None or f"{at}\t{subj}" not in ids:
            missing.append(f"{sha[:10]} {subj}")
    if rc == 0 and commits and not missing:
        return keep("rewritten")
    return keep("unlanded", missing or commits, plus)


def is_build_output(rel, ignored, root):
    parts = [p for p in rel.rstrip("/").split("/") if p]
    known = BUILD_IGNORED if ignored else BUILD_UNTRACKED
    if not parts or not (any(p in known for p in parts) or parts[-1].endswith(BUILD_SUFFIX) or (ignored and parts[-1] in GENERATED)
                         or rel == "CLEANUP-NOTICE.txt"):
        return False
    # A repository someone cloned into build/ is not build output.
    return not os.path.lexists(os.path.join(root, *parts, ".git"))


def same_file(a, b):
    try:
        if os.path.islink(a):
            return os.path.islink(b) and os.readlink(a) == os.readlink(b)
        if not (os.path.isfile(a) and os.path.isfile(b)) or os.path.getsize(a) != os.path.getsize(b):
            return False
        with open(a, "rb") as x, open(b, "rb") as y:
            return x.read() == y.read()
    except OSError:
        return False


def read_status(path, top):
    """What removing this checkout would lose, or (None, why)."""
    rc, out = git(path, "status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=normal", "--ignored=matching",
                  timeout=READ_TIMEOUT)
    if rc != 0:
        return None, "git status " + ("timed out" if rc == 124 else f"failed ({rc})")
    st = {"tracked": [], "deleted": 0, "untracked": [], "build": 0}
    for rec in out.split("\0"):
        if len(rec) < 4:
            continue
        code, rel = rec[:2], rec[3:]
        if code in ("??", "!!"):
            if is_build_output(rel, code == "!!", path):
                st["build"] += 1
            elif code == "!!" and same_file(os.path.join(path, rel), os.path.join(top, rel)):
                st["build"] += 1   # a copy of the main checkout's own file (.env, .cargo/config.toml)
            else:
                st["untracked"].append(rel)
        else:
            st["tracked"].append(rel)
            st["deleted"] += code == " D"
    return st, ""


def hidden_edits(path):
    """Files flagged assume-unchanged or skip-worktree that exist and differ:
    git status does not show them. None when they could not be read."""
    rc, out = git(path, "ls-files", "-v", "-z", timeout=READ_TIMEOUT)
    if rc != 0:
        return None
    # The flags are a lowercase letter (assume-unchanged) or S (skip-worktree).
    names = [r[2:] for r in out.split("\0") if len(r) > 2 and (r[0].islower() or r[0] == "S")]
    names = [n for n in names if os.path.lexists(os.path.join(path, n))]
    changed = []
    for n in names[:200]:
        rc1, want = git(path, "rev-parse", ":" + n)
        rc2, have = git(path, "hash-object", "--", n)
        if rc1 != 0 or rc2 != 0:
            return None
        if want.strip() != have.strip():
            changed.append(n)
    return changed if len(names) <= 200 else None


def inside(p, folders):
    return any(p.startswith(f.rstrip("/") + "/") for f in folders)


def managed_folders(repo):
    return [real(AMUX_HOME / m) for m in MANAGED] + [real(Path(repo) / m) for m in MANAGED_IN_REPO]


def managed(path, repo):
    """Whether amux may remove it: a checkout, or the link to one, that is in a managed folder,
    and that leads into one or into the cold tier."""
    folders, path = managed_folders(repo), os.path.normpath(path)
    where = os.path.join(real(os.path.dirname(path)), os.path.basename(path))
    return inside(where, folders) and inside(real(path), folders + [real(COLD_TIER)])


def judge(e, ctx):
    """The verdict on one checkout, and keep_outside in place of any that would act on one amux
    does not manage. A record whose folder is gone is git's, and is pruned wherever it was."""
    r = look(e, ctx)
    if r["verdict"].startswith("skip_") or r["verdict"] == "prune_missing_dir" or r.get("volume") or managed(e["path"], e["repo"]):
        return r
    return {**r, "verdict": "keep_outside", "otherwise": r["verdict"],
            "reason": f"outside the folders amux manages; otherwise: {r.get('reason') or WHY.get(r['verdict'], 'can be removed')}"}


def look(e, ctx):
    path, now = e["path"], ctx["now"]
    # Before anything on it is looked at.
    vol = ctx["volumes"].blocked(path)
    if vol:
        return {"path": path, "repo": e["repo"], "head": e["head"][:10], "commit": e["head"], "branch": e["branch"],
                "verdict": "keep_unmeasured", "volume": vol, "reason": f"its volume {vol} cannot be read now: {ctx['volumes'].answers[vol]}"}
    rp = real(path)
    r = {"path": path, "repo": e["repo"], "head": e["head"][:10], "commit": e["head"], "branch": e["branch"]}
    if e["main"] or rp in ctx["never"]:
        return {**r, "verdict": "skip_shared_checkout"}
    if Path(rp).name in PROTECTED_NAMES and Path(rp).parent == Path(real(AMUX_HOME)):
        return {**r, "verdict": "skip_server_owned"}
    if rp.startswith(real(trash_root()) + "/"):
        return {**r, "verdict": "skip_server_owned", "reason": "a removal that has not finished"}
    if re.search(r"/claude-\d+/", rp + "/"):
        return {**r, "verdict": "skip_session_scratchpad"}
    if e["prunable"] or not Path(path).is_dir():
        return {**r, "verdict": "prune_missing_dir"}
    gitfile = Path(path) / ".git"
    try:
        gitdir = gitfile.read_text().split("gitdir:", 1)[1].strip()
    except (OSError, IndexError):
        return {**r, "verdict": "keep_unmeasured", "reason": "no readable .git file"}
    if not os.path.isabs(gitdir):
        gitdir = str((Path(path) / gitdir).resolve())
    if not Path(gitdir).is_dir():
        return {**r, "verdict": "keep_unmeasured", "reason": "its git record is missing"}
    marker = read_marker(gitdir)
    owner, mech, src = attribute(path, marker, ctx["sessions"])
    ostate = owner_state(owner, ctx["sessions"], src)
    idle = idle_seconds(gitdir, path, now)
    r.update(owner=owner or "-", mechanism=mech, owner_source=src, owner_state=ostate, gitdir=gitdir,
             idle_h=round(idle / 3600, 1) if idle is not None else None,
             created=int(os.stat(gitfile).st_mtime))
    if e["locked"]:
        return {**r, "verdict": "keep_locked"}
    marked = next((str(a) for a in (Path(rp), Path(rp).parent) if (a / ".amux-keep").exists()), "")
    if marked:
        return {**r, "verdict": "keep_locked", "reason": f".amux-keep in {marked}"}
    busy = [m for m in IN_PROGRESS if os.path.lexists(os.path.join(gitdir, m))]
    if busy == ["index.lock"] and now - os.lstat(os.path.join(gitdir, "index.lock")).st_mtime > STALE_LOCK_H * 3600:
        # Left by a git that was killed (15 of 16 on 2026-12-25). It says nothing
        # about work: the process check and git status below still decide.
        busy = []
    if busy:
        return {**r, "verdict": "keep_in_progress", "reason": ", ".join(busy)}
    up = ctx["upstream"].get(e["repo"])
    if not up or not e["head"]:
        return {**r, "verdict": "keep_unmeasured", "reason": "no base branch on origin (set one: git config amux.base <branch>)"}
    land, unlanded = landed_state(e["repo"], path, e["head"], up, ctx["landed"])
    r["landed"] = land
    if unlanded:
        r["unlanded"] = unlanded[:40]
        r["n_unlanded"] = len(unlanded)
    # Why it must stay, cheapest first. The worktree is only walked when nothing
    # cheaper has settled it: on a loaded Mac that walk took 60 s for one checkout.
    keep = None
    if land == "unmeasured":
        keep = ("keep_unmeasured", "the landed check did not run")
    probes = {"processes' folders": ctx["cwds"], "process list": ctx["cmds"], "land queues": ctx["lands"], "workers": ctx["sessions"],
              "settings": ctx["settings"]}
    unread = [k for k, v in probes.items() if v is None]
    in_use = None if ctx["cwds"] is None or ctx["cmds"] is None else (
        any(c == rp or c.startswith(rp + "/") for c in ctx["cwds"]) or names_path(ctx["cmds"], *{rp, path}))
    r["in_use"] = in_use
    lands = [l for l in ctx["lands"] or [] if e["head"] == l[1] or (owner and l[0] == owner and l[2] in ("", ctx["common"].get(e["repo"])))]
    if in_use:
        keep = keep or ("keep_in_use", "")
    if lands or ("/land-gate/" in rp and gate_lock_held(rp)):
        keep = keep or ("keep_land", f"land of {lands[0][1][:9]} by {lands[0][0] or 'unknown'}" if lands else "the land gate holds this tree")
    st = ctx["settings"] or {}
    days = st.get("per_worker", {}).get(owner, st.get("idle_days", DEFAULT_IDLE_DAYS))
    limit_h = ctx["grace_h"] if ostate in ("gone", "archived") else days * 24
    active = idle is None or idle < limit_h * 3600
    # Orphaned: no live owner AND nobody has moved its HEAD for a while. An
    # unattributed checkout touched minutes ago belongs to someone mid-task.
    orphan = idle is not None and (
        (ostate in ("gone", "archived", "unknown") and idle >= ctx["grace_h"] * 3600)
        or (ostate == "stopped" and idle >= ctx["orphan_h"] * 3600))
    if keep and not ctx["full"]:
        return {**r, "verdict": keep[0], **({"reason": keep[1]} if keep[1] else {})}
    if land == "unlanded" and not ctx["full"]:
        return {**r, "verdict": "handoff_unlanded" if orphan else "keep_unlanded"}
    if active and not orphan and not ctx["full"]:
        return {**r, "verdict": "keep_active", "reason": f"unused for less than {limit_h:g}h"}
    status, why = read_status(path, e["repo"])
    if status is None:
        return {**r, "verdict": keep[0] if keep else "keep_unmeasured", "reason": (keep and keep[1]) or why}
    r.update(dirty_tracked=len(status["tracked"]), untracked=len(status["untracked"]), build_paths=status["build"])
    if status["untracked"]:
        r["untracked_paths"] = status["untracked"][:10]
    if keep:
        return {**r, "verdict": keep[0], **({"reason": keep[1]} if keep[1] else {})}
    if land == "unlanded":
        return {**r, "verdict": "handoff_unlanded" if orphan else "keep_unlanded"}
    if status["tracked"]:
        # A removal by the older reaper that was killed part way leaves most of the
        # tracked files deleted and nothing else changed. Those files are all in a
        # landed commit, so finishing it loses nothing. One deleted file is an edit.
        rc, tracked = git(path, "ls-files", "-z")
        if status["deleted"] == len(status["tracked"]) and rc == 0 and status["deleted"] * 2 > tracked.count("\0"):
            r["half_removed"] = status["deleted"]
        else:
            return {**r, "verdict": "handoff_dirty" if orphan else "keep_dirty"}
    if status["untracked"]:
        return {**r, "verdict": "keep_untracked", "reason": ", ".join(status["untracked"][:3])}
    if active:
        return {**r, "verdict": "keep_active", "reason": f"unused for less than {limit_h:g}h"}
    if unread:
        return {**r, "verdict": "keep_unmeasured", "reason": "could not read: " + ", ".join(unread)}
    hidden = hidden_edits(path)
    if hidden is None:
        return {**r, "verdict": "keep_unmeasured", "reason": "could not read files hidden from git status"}
    if hidden:
        return {**r, "verdict": "keep_dirty", "reason": "edits hidden from git status: " + ", ".join(hidden[:3])}
    return {**r, "verdict": "remove"}


def safe_name(path):
    return re.sub(r"[^A-Za-z0-9_-]+", "_", Path(path).name).strip("_") or "worktree"


def save_commit(top, sha, name, path, saved):
    """Keep sha under refs/amux/retired/ and read it back. The ref, or None."""
    ref = f"{RETIRED}{name}-{sha[:9]}"
    if git(top, "update-ref", ref, sha)[0] != 0:
        return None
    rc, got = git(top, "rev-parse", "--verify", "-q", ref + "^{commit}")
    if rc != 0 or got.strip() != sha:
        return None
    if not any(x["ref"] == ref and x["repo"] == top for x in saved):
        saved.append({"ref": ref, "sha": sha, "repo": top, "path": path, "at": int(time.time())})
    return ref


def named_only_here(gitdir):
    """Every commit a checkout's own record names besides HEAD: its log, ORIG_HEAD and the like (what
    a rebase or a reset left; the log can be empty, 2026-12-26), and refs of its own. FETCH_HEAD
    names other people's branches. Raises OSError when one cannot be read."""
    d, out = Path(gitdir), set()
    log = d / "logs" / "HEAD"
    if log.exists():
        out |= {x for l in log.read_text(errors="replace").splitlines() for x in l.split(" ", 2)[:2]}
    files = [p for p in d.glob("*_HEAD") if p.name != "FETCH_HEAD"] + [p for p in (d / "refs").rglob("*") if p.is_file()]
    for p in files:
        out |= set(p.read_text(errors="replace").split())
    return {x for x in out if re.fullmatch(r"[0-9a-f]{40}", x) and x != "0" * 40}


def record_of(top, path):
    """Git's folder for a checkout that is gone itself, or None."""
    rc, common = git(top, "rev-parse", "--path-format=absolute", "--git-common-dir")
    for f in Path(common.strip()).glob("worktrees/*/gitdir") if rc == 0 else ():
        try:
            if os.path.dirname(f.read_text().strip()) == path:
                return str(f.parent)
        except OSError:
            continue
    return None


def save_everything(top, path, gitdir, head, up, saved):
    """Refs for HEAD and for any commit only this worktree's own record names
    (an amended or checked-out-away commit), or None when one could not be kept."""
    name, refs = safe_name(path), []
    if git(top, "merge-base", "--is-ancestor", head, up)[0] != 0:
        ref = save_commit(top, head, name, path, saved)
        if not ref:
            return None
        refs.append(ref)
    try:
        named = named_only_here(gitdir)
    except OSError:
        return None
    for sha in sorted(named - {head}):
        if git(top, "cat-file", "-e", sha + "^{commit}")[0] != 0:
            continue   # git already dropped it
        rc, out = git(top, "for-each-ref", "--contains", sha, "--count=1", "--format=%(refname)", timeout=READ_TIMEOUT)
        if rc != 0:
            return None
        if not out.strip():
            ref = save_commit(top, sha, name, path, saved)
            if not ref:
                return None
            refs.append(ref)
    return refs


def trash_root():
    return AMUX_HOME / "worktree-trash"


def write_json(p, obj):
    tmp = f"{p}.tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, p)


def test_seam(name, *a):
    """Suites only: a command to run, or a crash, at a named point of a removal."""
    if os.environ.get("AMUX_REAPER_TEST_CRASH_AT") == name:
        os._exit(9)
    cmd = os.environ.get("AMUX_REAPER_TEST_" + name.upper())
    if cmd:
        subprocess.run(["sh", "-c", cmd, "sh", *a], check=False)


def move_back(top, held, path):
    if os.path.lexists(path):
        return False
    git(top, "worktree", "repair", held)
    return git(top, "worktree", "move", held, path, timeout=READ_TIMEOUT)[0] == 0 and Path(path).is_dir()


def delete_held(top, held):
    """Delete a checkout already in the trash, then git's record of it. One the cold tier moved
    is a link, and only the link was moved to the trash: what it leads to goes first."""
    root, at = real(trash_root()), real(held)
    link = os.path.islink(held)
    if not inside(at, managed_folders(top) + [real(COLD_TIER)] if link else [root]):
        return False
    try:
        if bounded(["rm", "-rf", "--", at], REMOVE_TIMEOUT)[0] in (124, 127) or os.path.lexists(at):
            return False
        if link:
            os.unlink(held)
    except OSError:
        return False
    if os.path.lexists(held):
        return False
    git(top, "worktree", "remove", "--force", at if link else held)   # git records what a moved link leads to
    return True


def finish_interrupted(apply, note):
    """A run that died part way: a checkout moved but not yet judged again goes
    back where it was; one judged removable is deleted. Returns what was done."""
    done = []
    for j in sorted(trash_root().glob("*.json")):
        try:
            d = json.loads(j.read_text())
            held, path, top = d["held"], d["path"], d["repo"]
        except (OSError, ValueError, KeyError):
            note(f"verdict=interrupted_unreadable journal={j}")
            continue
        if not apply:
            note(f"verdict=interrupted_pending path={path} phase={d.get('phase')}")
            continue
        if d.get("phase") == "verified":
            ok = delete_held(top, held)
            v = "interrupted_finished" if ok else "interrupted_pending"
            if ok:
                done.append(d)
        elif not os.path.lexists(held):
            ok, v = True, "interrupted_nothing_moved"
        else:
            ok = move_back(top, held, path)
            v = "interrupted_moved_back" if ok else "interrupted_pending"
        note(f"verdict={v} path={path}" + ("" if ok else f" held={held}"))
        if ok:
            j.unlink()
    return done


def do_remove(r, e, ctx, saved):
    """(verdict, why, refs). Moves the checkout aside, judges it again, deletes it."""
    top, path = r["repo"], r["path"]
    test_seam("before_move", path)
    root = trash_root()
    root.mkdir(parents=True, exist_ok=True)
    key = f"{safe_name(path)}.{int(time.time() * 1000)}"
    held, journal = str(root / key), root / (key + ".json")
    # The commit it stands on now, not the one it was judged on.
    fresh = {**ctx, "now": time.time(), "cwds": process_cwds() if ctx["live_cwds"] else ctx["cwds"], "cmds": process_args(), "full": False}
    rc, head = git(path, "rev-parse", "HEAD")
    head = head.strip()
    again = judge({**e, "head": head}, fresh) if rc == 0 else {"verdict": "keep_unmeasured", "reason": "HEAD unreadable"}
    if again["verdict"] != "remove":
        return ("keep_changed" if again["verdict"] != "keep_unmeasured" else "keep_unmeasured",
                again.get("reason") or WHY.get(again["verdict"], ""), [])
    refs = save_everything(top, path, r["gitdir"], head, ctx["upstream"][top], saved)
    if refs is None:
        return "remove_failed", "its commits could not be saved under " + RETIRED, []
    write_json(journal, {"path": path, "held": held, "repo": top, "head": head, "refs": refs, "phase": "moving",
                         "owner": r.get("owner"), "landed": r.get("landed"), "size_kb": r.get("size_kb"), "at": int(time.time())})
    rc, _ = git(top, "worktree", "move", path, held, timeout=READ_TIMEOUT)
    test_seam("moved", path, held)
    if rc != 0:
        if os.path.lexists(held) and not move_back(top, held, path):
            return "remove_failed", f"half moved; the next run puts it back from {held}", refs
        journal.unlink()
        return "remove_failed", "git would not move it (another disk, a submodule, or changed)", refs
    # Nobody can start using the old path now. Anything that got in before the
    # move travelled with it and shows here.
    cwds, rp = (process_cwds() if ctx["live_cwds"] else ctx["cwds"]), real(held)
    status, why = read_status(held, top)
    rc, head2 = git(held, "rev-parse", "HEAD")
    edits = status and [t for t in status["tracked"] if not r.get("half_removed")]
    problem = ("its process list could not be read again" if cwds is None else
               "a process started working in it" if any(c == rp or c.startswith(rp + "/") for c in cwds) else
               why if status is None else
               "files changed" if edits or status["untracked"] else
               "a new commit" if rc != 0 or head2.strip() != head else "")
    if problem:
        if move_back(top, held, path):
            journal.unlink()
            return "keep_changed", problem, refs
        return "remove_failed", f"{problem}; the next run puts it back from {held}", refs
    d = json.loads(journal.read_text())
    write_json(journal, {**d, "phase": "verified"})
    test_seam("verified", path, held)
    if not delete_held(top, held):
        return "remove_failed", "deleting it did not finish; the next run does", refs
    journal.unlink()
    return "removed", "finished an interrupted removal" if r.get("half_removed") else "", refs


def file_card(r, args):
    title = (f"Worktree with {'unlanded commits' if r['verdict'] == 'handoff_unlanded' else 'uncommitted changes'}"
             f" and no live owner: {r['path']}")
    commits = "\n".join(f"- {c}" for c in r.get("unlanded", []))
    base = base_ref(r["repo"]).removeprefix("refs/remotes/") or "origin/main"
    desc = (f"Found by scripts/worktree-reaper.py (verdict={r['verdict']}). It is never deleted while this holds.\n\n"
            f"repo: {r['repo']}\nhead: {r['head']}\nowner: {r['owner']} ({r['owner_state']}, from {r['owner_source']})\n"
            f"idle: {r.get('idle_h')}h\ndirty tracked files: {r.get('dirty_tracked')}\n\n"
            + (f"Commits not on {base} ({r.get('n_unlanded', 0)}):\n{commits}\n\n" if commits else "")
            + f"Land it: cd {r['path']} && git fetch origin && git rebase {base} && amux land\n"
            f"Or discard it on purpose: git -C {r['repo']} worktree remove --force {r['path']}\n")
    try:
        url = bounded(["amux", "url"], 10)[1].strip()
        body = json.dumps({"title": title, "desc": desc, "status": "todo",
                           "session": args.card_session}).encode()
        req = urllib.request.Request(url + "/api/board", data=body, method="POST", headers={
            "Content-Type": "application/json", "X-Amux-Session": args.card_session})
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        with urllib.request.urlopen(req, context=ctx, timeout=30) as resp:
            d = json.load(resp)
            return resp.status, d.get("id"), bool(d.get("card_created"))
    except Exception as ex:  # noqa: BLE001
        return getattr(ex, "code", 0), None, False


def measure_size(path, timeout):
    """{'size_kb','build_kb'} or None. APFS shares blocks between copies, so this
    is what the files add up to, an upper bound on what removing them frees."""
    def du(p):
        rc, out = bounded(["nice", "-n", "15", "du", "-skx", p], timeout)
        if rc in (124, 127):
            raise OSError("not measured")
        return int(out.split()[0])
    try:
        build = [p for p in (os.path.join(path, x) for x in ("target", "node_modules", ".venv", "server/.venv"))
                 if os.path.isdir(p) and not os.path.islink(p)]
        return {"size_kb": du(path), "build_kb": sum(du(b) for b in build), "at": int(time.time())}
    except (OSError, ValueError, IndexError):
        return None


def find_clones(known, budget_s):
    """Full clones (a .git folder) in the scratch places: reported, never removed."""
    deadline, out = time.time() + budget_s, []
    level = [str(AMUX_HOME / "work"), str(AMUX_HOME / "tmp")]
    for _ in range(3):
        nxt = []
        for d in level:
            if time.time() > deadline:
                return out, False
            try:
                with os.scandir(d) as it:
                    kids = [x.path for x in it if x.is_dir(follow_symlinks=False) and x.name not in BUILD_IGNORED and x.name != ".git"]
            except OSError:
                continue
            for k in kids:
                if real(k) in known:
                    continue
                if os.path.isdir(k + "/.git"):
                    out.append(k)
                else:
                    nxt.append(k)
        level = nxt
    return out, True


def gb(kb):
    return f"{(kb or 0) / 1048576:.1f} GB"


def totals(entries, sizes):
    """Counts and sizes by verdict, for the report and the list."""
    by = {}
    for p, r in entries.items():
        b = by.setdefault(r["verdict"], {"count": 0, "kb": 0, "unmeasured_size": 0, "why": WHY.get(r["verdict"], "")})
        b["count"] += 1
        if p in sizes:
            b["kb"] += sizes[p]["size_kb"]
        else:
            b["unmeasured_size"] += 1
    ready = [p for p, r in entries.items() if r["verdict"] in ("would_remove", "remove_deferred", "would_remove_outside_scope")]
    return {"count": len(entries), "kb": sum(sizes[p]["size_kb"] for p in entries if p in sizes),
            "sized": sum(p in sizes for p in entries), "reclaimable_count": len(ready),
            "reclaimable_kb": sum(sizes[p]["size_kb"] for p in ready if p in sizes),
            "build_kb": sum(sizes[p].get("build_kb", 0) for p in entries if p in sizes), "by_verdict": by}


def load_state(p):
    try:
        d = json.loads(Path(p).read_text())
        return d if isinstance(d, dict) else {}
    except (OSError, ValueError):
        return {}


def cmd_list(a):
    st = load_state(a.state)
    entries, sizes = st.get("entries", {}), st.get("sizes", {})
    if a.json:
        print(json.dumps({"measured": bool(st.get("last_run")), "n_considered": len(entries), "last_run": st.get("last_run"),
                          "totals": totals(entries, sizes), "worktrees": [{**r, **sizes.get(p, {}), "why": WHY.get(r["verdict"], "")}
                                                                          for p, r in sorted(entries.items())]}, indent=1))
        return 0
    if not st.get("last_run"):
        print("No worktree has been judged yet. Run: amux worktrees clean   (a dry run)")
        return 1
    t = totals(entries, sizes)
    for p, r in sorted(entries.items(), key=lambda x: (x[1]["verdict"], -sizes.get(x[0], {}).get("size_kb", 0))):
        if a.reason and a.reason not in r["verdict"]:
            continue
        size = gb(sizes[p]["size_kb"]) if p in sizes else "size ?"
        print(f"{r['verdict']:<18} {size:>9}  {p}  [{r.get('owner', '-')}, unused {r.get('idle_h', '?')}h]  {r.get('reason') or WHY.get(r['verdict'], '')}")
    print(f"\n{t['count']} checkouts, {gb(t['kb'])} measured in {t['sized']} of them, judged up to {time.strftime('%m-%d %H:%M', time.localtime(st['last_run']))}")
    for v, b in sorted(t["by_verdict"].items(), key=lambda x: -x[1]["kb"]):
        print(f"  {b['count']:>4}  {gb(b['kb']):>9}  {v}: {b['why']}")
    for d in st.get("volumes_unreadable", []):
        print(f"{d['volume']} cannot be read now ({d['why']}), so its {d['worktrees']} checkouts are kept.")
    for top, n in sorted(st.get("repos_unfinished", {}).items()):
        print(f"Nothing is removed from {top} until {n} more of its checkouts have been judged.")
    left = st.get("left_out", {})
    if left.get("not_judged") or left.get("not_answering"):
        print(f"The last run left out {left.get('not_judged', 0)} for the next one, and {left.get('not_answering', 0)} did not answer.")
    print(f"Can be removed now: {t['reclaimable_count']}, {gb(t['reclaimable_kb'])}. To do it: amux worktrees clean --apply")
    return 0


def cmd_saved(a):
    st, n = load_state(a.state), 0
    info = {(x["repo"], x["ref"]): x for x in st.get("saved", [])}
    for top in repo_tops(a.repo, None):
        rc, out = git(top, "for-each-ref", "--sort=-committerdate", "--format=%(refname)%09%(objectname:short=9)%09%(committerdate:short)%09%(subject)", RETIRED)
        if rc != 0:
            print(f"could not read {top}")
            continue
        for line in out.splitlines():
            ref, sha, day, subj = (line.split("\t", 3) + [""] * 3)[:4]
            x = info.get((top, ref), {})
            print(f"{ref[len(RETIRED):]}  {sha}  {day}  {subj}  [{top}{', was ' + x['path'] if x.get('path') else ''}]")
            n += 1
    print(f"{n} saved. Bring one back: amux worktrees restore <name> [--to <folder>]")
    return 0


def cmd_restore(a):
    found = []
    for top in repo_tops(a.repo, None):
        rc, sha = git(top, "rev-parse", "--verify", "-q", RETIRED + a.name.removeprefix(RETIRED) + "^{commit}")
        if rc == 0:
            found.append((top, sha.strip()))
    if len(found) != 1:
        print(f"worktrees restore: {a.name} is saved in {len(found)} repositories" + (" (name one with --repo)" if found else "; see: amux worktrees saved"))
        return 1
    top, sha = found[0]
    dest = os.path.abspath(a.to or str(AMUX_HOME / "tmp" / "restored" / a.name.removeprefix(RETIRED)))
    if os.path.lexists(dest):
        print(f"worktrees restore: {dest} exists already; choose another folder with --to")
        return 1
    Path(dest).parent.mkdir(parents=True, exist_ok=True)
    rc, _ = git(top, "worktree", "add", "--detach", dest, sha, timeout=REMOVE_TIMEOUT)
    if rc != 0 or git(dest, "rev-parse", "HEAD")[1].strip() != sha:
        print(f"worktrees restore: git could not check {sha[:9]} out at {dest} (verdict=restore_failed)")
        return 1
    print(f"restored {sha[:9]} at {dest}. The saved ref stays until you delete it. (verdict=restored)")
    return 0


def repo_tops(given, sessions, volumes=None):
    repos = list(given)
    if not repos:
        env = os.environ.get("AMUX_WT_REAPER_REPOS")
        repos = env.split(":") if env else [str(HOME / "Dev" / "amux"), str(HOME / "Dev" / "mixpeek")]
        for s in (sessions or {}).values():
            for p in (s["worktree_repo"], s["dir"]):
                if p and not (volumes and volumes.blocked(p)) and Path(p).is_dir():
                    repos.append(p)
    tops, seen = [], set()
    for p in dict.fromkeys(repos):
        cd = common_dir(p) if Path(p).is_dir() else None
        if cd and cd not in seen:
            seen.add(cd)
            tops.append(repo_toplevel_of_common(cd))
    return tops


def verbs(argv):
    """`amux worktrees <verb>`: everything except the judging run."""
    ap = argparse.ArgumentParser(prog="amux worktrees")
    sp = ap.add_subparsers(dest="verb", required=True)
    for name, h in (("list", "every checkout and why it is kept or removable"), ("saved", "commits kept when their worktree was removed"),
                    ("restore", "check a saved commit out again")):
        p = sp.add_parser(name, help=h)
        p.add_argument("--state", default=str(AMUX_HOME / "state" / "worktree-reaper.json"))
        p.add_argument("--repo", action="append", default=[])
        if name == "list":
            p.add_argument("--json", action="store_true")
            p.add_argument("--reason", default="", help="only verdicts containing this word")
        if name == "restore":
            p.add_argument("name")
            p.add_argument("--to", default="")
    a = ap.parse_args(argv)
    return {"list": cmd_list, "saved": cmd_saved, "restore": cmd_restore}[a.verb](a)


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] in ("list", "saved", "restore"):
        return verbs(argv)
    typed = bool(argv) and argv[0] == "clean"
    argv = argv[typed:]
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--apply", action="store_true", help="remove what is judged removable (default: dry run)")
    ap.add_argument("--repo", action="append", default=[], help="repo to read (repeatable)")
    ap.add_argument("--only-under", default="", help="remove only worktrees under this path")
    ap.add_argument("--never", action="append", default=[], help="path never touched (repeatable)")
    ap.add_argument("--grace-h", type=float, default=float(os.environ.get("AMUX_WT_REAPER_GRACE_H", 6)),
                    help="hours unused before a checkout whose worker is archived or gone may go")
    ap.add_argument("--orphan-h", type=float, default=48, help="a stopped owner idle this long counts as gone")
    # The judging budget. A schedule's shell run is killed at 600 s (SCHED-5558's
    # first run, 16:10 on 2026-12-23, judged 518 worktrees at 900 s and was killed
    # with nothing written), so the whole run is bounded: judging stops starting
    # new worktrees at --budget-s, removals stop at --budget-s + 90, and every
    # git call has its own timeout. What was not judged goes first next run.
    ap.add_argument("--budget-s", type=float, default=float(os.environ.get("AMUX_WT_REAPER_BUDGET_S", 150)))
    # The run ends itself here, with its report written; a large removal it cuts is finished by
    # the next run. The server gives its own (RUN_LIMIT in api/worktrees.rs).
    # A schedule's shell run is killed at 600 s with nothing said (SCHED-5558), so a run
    # nobody gave a limit ends before that; one somebody typed has an hour.
    ap.add_argument("--limit-s", type=float, default=float(os.environ.get("AMUX_REAPER_LIMIT_S") or (3600 if typed else 540)))
    ap.add_argument("--max-remove", type=int, default=40, help="removals per run; the rest wait for the next run")
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--sessions-json", default="")
    ap.add_argument("--no-sessions", action="store_true")
    ap.add_argument("--cwds-json", default="", help="test seam: JSON list of process cwds")
    ap.add_argument("--settings-json", default="", help="test seam: the settings the server would return")
    ap.add_argument("--lands-json", default="", help="test seam: the body GET /api/land would return")
    ap.add_argument("--full", action="store_true", help="read git status even when something cheaper already keeps a checkout")
    ap.add_argument("--clones", action="store_true", help="also list full clones in the scratch folders")
    ap.add_argument("--size-budget-s", type=float, default=0, help="seconds to spend measuring sizes not known yet")
    ap.add_argument("--file-cards", action="store_true", help="file one board card per handoff worktree")
    ap.add_argument("--max-cards", type=int, default=10)
    ap.add_argument("--card-session", default=os.environ.get("AMUX_WT_REAPER_SESSION") or os.environ.get("AMUX_SESSION") or "amux-frustrations")
    ap.add_argument("--state", default=str(AMUX_HOME / "state" / "worktree-reaper.json"))
    ap.add_argument("--json", default="", help="write every verdict to this file")
    ap.add_argument("--quiet", action="store_true", help="print only removals, handoffs and the summary")
    args = ap.parse_args(argv)
    # Line-buffered, so a run killed from outside still leaves its verdicts in the log.
    try:
        sys.stdout.reconfigure(line_buffering=True)
    except (AttributeError, ValueError):
        pass
    sys.stdout = Unheard(sys.stdout)
    Path(args.state).parent.mkdir(parents=True, exist_ok=True)
    lock = open(args.state + ".lock", "a+")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        who = load_state(args.state + ".lock")
        age = f" pid={who['pid']} running_s={int(time.time() - who['started'])}" if who.get("pid") and who.get("started") else ""
        print(f"worktree-reaper: verdict=already_running measured=no n_considered=0{age}")
        return 0
    now = time.time()
    # Who holds it and since when, so a server that did not start this run can end it.
    lock.truncate(0)
    lock.write(json.dumps({"pid": os.getpid(), "started": now, "limit_s": args.limit_s}))
    lock.flush()
    return run(args, typed, lock, now)


class Unheard:
    """stdout that outlives its reader. A server restart closes the pipe, and the next print
    would end the run with nothing written."""

    def __init__(self, out):
        self.out = out

    def write(self, text):
        try:
            return self.out.write(text)
        except (OSError, ValueError):
            self.out = open(os.devnull, "w")
            return len(text)

    def flush(self):
        try:
            self.out.flush()
        except (OSError, ValueError):
            self.out = open(os.devnull, "w")


def end_at_limit(args, lock, now, report):
    """A run past its limit stops what it is doing, writes what it has and ends, whatever it is
    waiting for. A removal cut here is finished or undone by the next run (its journal).

    The lock is never let go by hand: it goes with the process. A read the kernel will not give
    up can hold the process after this, and then the next run waits, because two runs would
    remove side by side. That costs a wait the server warns about each time; the other way
    could cost somebody's work."""
    def watch():
        time.sleep(max(0.1, now + args.limit_s - time.time()))
        try:
            with LIVE_LOCK:
                STOP.set()
                live = list(LIVE)
            for p in live:
                p.terminate()   # the rm of a removal first of all, before the report says what is left
            print(f"worktree-reaper: verdict=run_limit_reached limit_s={args.limit_s:g} children_ended={len(live)}")
            t = threading.Thread(target=report, args=("limit",), daemon=True)
            t.start()
            t.join(20)
            sys.stdout.flush()
            # The server starts a run as the leader of its own group: what a child started goes
            # too, and this process with it, by the same signal.
            if os.getpgrp() == os.getpid():
                os.killpg(os.getpid(), signal.SIGTERM)
        finally:
            os._exit(3)
    threading.Thread(target=watch, daemon=True).start()


def run(args, typed, lock, now):
    state_p = Path(args.state)
    state = load_state(state_p)
    judged_at, carded = state.get("judged_at", {}), state.get("carded", {})
    landed, sizes, saved = state.get("landed", {}), state.get("sizes", {}), state.get("saved", [])
    history, known = state.get("history", []), state.get("entries", {})
    today = [t for t in state.get("card_times", []) if t > now - 86400]
    volumes = Volumes()
    entries, unreadable, results = [], [], []
    # What the report says of this run, as far as it got.
    at = {"phase": "starting", "listed": False, "over": 0, "mode": "dry_run", "setting": "unread", "reported": False, "unfinished": {}}
    guard = threading.RLock()

    def merged():
        """Every checkout's last answer: this run's, else the one kept from before. One repository
        that could not be read, or a run cut before it had the list, keeps its last answers."""
        rows = list(results)
        present = {e["path"] for e in entries}

        def still(p, r):
            return not at["listed"] or p in present or r.get("repo") in unreadable or (
                r["verdict"] == "keep_clone" and not args.clones and os.path.isdir(p))
        out = {p: r for p, r in list(known.items()) if still(p, r)}
        for r in rows:
            if r["verdict"] == "removed":
                out.pop(r["path"], None)
            else:
                out[r["path"]] = r
        return out

    def report(ended):
        """Write what was measured and what was left out. Once: the end of the run or its limit."""
        with guard:
            if at["reported"]:
                return
            at["reported"] = True
            rows = list(results)
            for r in rows:
                if r["verdict"] == "remove":   # judged, and the run ended before its turn
                    r["verdict"] = "remove_deferred" if at["mode"] == "apply" else "would_remove"
            counts = {}
            for r in rows:
                counts[r["verdict"]] = counts.get(r["verdict"], 0) + 1
            drives = [{**v, "worktrees": sum(r.get("volume") == v["volume"] for r in rows)} for v in volumes.unreadable()]
            not_judged = max(at["over"], len(entries) - sum(r["verdict"] != "keep_clone" for r in rows))
            left = {"not_judged": not_judged, "not_answering": sum(bool(r.get("stuck")) for r in rows),
                    "on_unreadable_volumes": sum(v["worktrees"] for v in drives)}
            every = merged()
            present, heads = {e["path"] for e in entries}, {e["head"] for e in entries}
            t = totals(every, sizes)
            out = {"judged_at": {k: v for k, v in list(judged_at.items()) if not at["listed"] or k in present}, "carded": carded, "card_times": today,
                   "landed": {h: v for h, v in list(landed.items()) if not at["listed"] or h in heads},
                   "sizes": {p: v for p, v in list(sizes.items()) if p in every},
                   "saved": saved, "history": history[-HISTORY_MAX:], "entries": every, "totals": t, "why": WHY,
                   "last_run": int(now), "last_counts": counts, "last_judged": len(rows), "last_considered": len(entries),
                   "last_ended": ended, "last_phase": at["phase"], "last_secs": int(time.time() - now), "left_out": left, "volumes_unreadable": drives,
                   "mode": at["mode"], "setting": at["setting"], "repos_unreadable": unreadable, "repos_unfinished": at["unfinished"]}
            try:
                write_json(state_p, out)
                # mac-cleanup-tick.sh's own worktree arm stands down while this is fresh.
                if at["mode"] == "apply" and not typed:
                    state_p.with_name("worktree-clean.applying").write_text(str(int(now)))
            except OSError as ex:
                print(f"worktree-reaper: verdict=state_not_written error={ex}")
            if args.json:
                Path(args.json).write_text(json.dumps(rows, indent=1))
            probe = lambda k: "measured" if at.get(k) is not None else "UNMEASURED"  # noqa: E731
            print("worktree-reaper: summary measured=%s mode=%s repos=%d n_considered=%d judged=%d over_budget=%d "
                  "removed=%d remove_failed=%d cards_filed=%d owners=%s in_use_probe=%s lands=%s settings=%s reclaimable=%d reclaimable_gb=%.1f "
                  "ended=%s phase=%s not_answering=%d dead_volumes=%s repos_unfinished=%d counts=%s" % (
                      "yes" if at["listed"] else "no", at["mode"], len({e["repo"] for e in entries}) + len(unreadable), len(entries), len(rows), not_judged,
                      counts.get("removed", 0), counts.get("remove_failed", 0), at.get("cards", 0),
                      probe("sessions"), probe("cwds"), probe("lands"), probe("settings"), t["reclaimable_count"], t["reclaimable_kb"] / 1048576,
                      ended, at["phase"], left["not_answering"], ",".join("%s:%d" % (v["volume"], v["worktrees"]) for v in drives) or "none", len(at["unfinished"]),
                      json.dumps(dict(sorted(counts.items())), separators=(",", ":"))))

    end_at_limit(args, lock, now, report)
    settings = fetch_settings(args)
    mode = settings["mode"] if settings else "unreadable"
    # An unattended --apply (a schedule, the server job) does what the setting says.
    # Someone who typed `clean --apply` has decided.
    apply = args.apply and (typed or mode == "apply")
    at.update(mode="apply" if apply else "dry_run", setting=mode, settings=settings)
    if mode == "off" and not typed:
        print("worktree-reaper: verdict=off measured=no n_considered=0 (AMUX_WORKTREE_CLEAN=off)")
        return 0
    if args.apply and not apply:
        print(f"worktree-reaper: verdict=dry_run_by_setting mode={mode} (AMUX_WORKTREE_CLEAN=apply lets this run remove)")

    at["phase"] = "listing"
    sessions = at["sessions"] = fetch_sessions(args)
    tops = repo_tops(args.repo, sessions, volumes)

    def removed_row(r, refs):
        history.append({"path": r["path"], "repo": r["repo"], "at": int(time.time()), "head": r.get("head"), "owner": r.get("owner"),
                        "landed": r.get("landed"), "size_kb": sizes.get(r["path"], {}).get("size_kb"), "saved": refs,
                        "commit": r.get("commit")})

    for d in finish_interrupted(apply, lambda m: print("worktree-reaper: " + m)):
        removed_row({**d, "head": d["head"][:10], "commit": d["head"]}, d.get("refs", []))
        known.pop(d["path"], None)

    upstream, common, found = {}, {}, []
    for top in tops:
        lst = list_worktrees(top)
        if lst is None:
            print(f"worktree-reaper: verdict=repo_unreadable repo={top}")
            unreadable.append(top)
            continue
        upstream[top] = base_ref(top)
        if upstream[top] != "refs/remotes/origin/main":
            print(f"worktree-reaper: verdict=repo_base repo={top} base={upstream[top].removeprefix('refs/remotes/') or 'none'}")
        common[top] = common_dir(top)
        for i, e in enumerate(lst):
            if e["bare"]:
                continue
            e["repo"], e["main"] = top, i == 0
            found.append(e)
    # Least recently judged first, so a budget cut rotates instead of re-judging the same ones.
    found.sort(key=lambda e: judged_at.get(e["path"], 0))
    with guard:
        entries += found
        at.update(listed=True, phase="judging")
    ctx = {"now": now, "sessions": sessions, "upstream": upstream, "common": common, "settings": settings,
           "never": {real(p) for p in args.never + [str(HOME / "Dev" / "amux")]},
           "live_cwds": not args.cwds_json,
           "cwds": (set(map(real, json.loads(Path(args.cwds_json).read_text()))) if args.cwds_json else process_cwds()),
           "cmds": process_args(), "lands": fetch_lands(args), "landed": landed, "full": args.full,
           "grace_h": args.grace_h, "orphan_h": args.orphan_h, "volumes": volumes}
    at.update(cwds=ctx["cwds"], lands=ctx["lands"])

    # The budget covers judging, not the probes above: they took 100 s of 150 on
    # a loaded Mac, and the run then judged 15 of 520.
    deadline = time.time() + args.budget_s
    hard_deadline = deadline + 90
    by_path = {e["path"]: e for e in entries}

    def record(e, res):
        if STOP.is_set():
            park()   # a read the limit ended is no verdict
        judged_at[res["path"]] = res["judged_at"] = int(now)
        results.append(res)
    at["over"] = len(run_judges(entries, ctx, deadline, args.jobs, record))
    if args.clones:
        clones, all_seen = find_clones({real(e["path"]) for e in entries if not volumes.blocked(e["path"])}, 30)
        if not all_seen:
            print("worktree-reaper: verdict=clone_scan_incomplete")
        results += [{"path": c, "repo": c, "verdict": "keep_clone", "judged_at": int(now)} for c in clones]

    # Nothing goes from a repository until all of its checkouts have been judged, in this run or
    # the one before: what was not reached may name, or need, what would be removed.
    since, unfinished = state.get("last_run") or int(now), at["unfinished"]
    for e in entries:
        if judged_at.get(e["path"], 0) < since:
            unfinished[e["repo"]] = unfinished.get(e["repo"], 0) + 1
    for top, n in sorted(unfinished.items()):
        print(f"worktree-reaper: verdict=repo_unfinished repo={top} not_judged={n}")
    at["phase"] = "removing"
    only = real(args.only_under) if args.only_under else ""
    removed = failed = cards = 0
    for r in sorted(results, key=lambda r: r["path"]):
        if STOP.is_set():
            park()
        v, path = r["verdict"], r["path"]
        if v == "prune_missing_dir" and apply and not path.startswith("/Volumes/") and r["repo"] not in unfinished:
            # One record at a time and its commits first: `git worktree prune` drops
            # every missing one at once, with whatever only its HEAD still named.
            e = by_path[path]
            up = upstream.get(r["repo"])
            if e["locked"] or os.path.lexists(path) or not up:
                pass
            else:
                record = record_of(r["repo"], path)
                if record and save_everything(r["repo"], path, record, e["head"], up, saved) is not None:
                    git(r["repo"], "worktree", "remove", "--force", path)
        if v == "remove":
            if not apply:
                r["verdict"] = "would_remove"
            elif only and not (real(path) + "/").startswith(only.rstrip("/") + "/"):
                r["verdict"] = "would_remove_outside_scope"
            elif r["repo"] in unfinished:
                r.update(verdict="remove_deferred", reason=f"{unfinished[r['repo']]} checkouts of its repository have not been judged yet")
            elif removed + failed >= args.max_remove or time.time() >= hard_deadline:
                r["verdict"] = "remove_deferred"
                judged_at.pop(path, None)
            else:
                r["verdict"], why, refs = do_remove(r, by_path[path], ctx, saved)
                if why:
                    r["reason"] = why
                removed += r["verdict"] == "removed"
                failed += r["verdict"] == "remove_failed"
                if r["verdict"] == "removed":
                    removed_row(r, refs)
        if v in ("handoff_unlanded", "handoff_dirty"):
            key = f"{path}@{r['head']}"
            if key in carded:
                r["card"] = carded[key]
            elif args.file_cards and cards < args.max_cards and len(today) < CARDS_PER_DAY:
                code, cid, created = file_card(r, args)
                r["card"] = cid or f"refused:{code}"
                if cid and 200 <= code < 300:
                    carded[key] = cid
                    cards = at["cards"] = cards + 1
                    today.append(int(now))
        loud = r["verdict"] in ("removed", "remove_failed", "remove_deferred", "would_remove", "keep_changed", "handoff_unlanded", "handoff_dirty")
        if not args.quiet or loud:
            extra = " ".join(f"{k}={r[k]}" for k in ("owner", "owner_state", "mechanism", "landed", "idle_h",
                                                     "dirty_tracked", "untracked", "n_unlanded", "in_use", "card", "reason")
                             if r.get(k) not in (None, ""))
            print(f"worktree-reaper: verdict={r['verdict']} path={path} {extra}".rstrip())

    at["phase"] = "sizing"
    known_now = merged()
    size_until = time.time() + args.size_budget_s
    order = sorted(known_now, key=lambda p: (known_now[p]["verdict"] not in ("would_remove", "remove_deferred"), sizes.get(p, {}).get("at", 0)))
    for p in order:
        if time.time() >= size_until:
            break
        if sizes.get(p, {}).get("at", 0) < now - 86400 and not volumes.blocked(p) and os.path.isdir(p):
            m = measure_size(p, max(5, size_until - time.time()))
            if m:
                sizes[p] = m
    report("complete" if not at["over"] else "budget")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
