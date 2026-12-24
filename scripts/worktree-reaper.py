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

  remove            every commit is on origin/main (same sha, or a patch-equivalent
                    or same-author-time-and-subject replay), nothing uncommitted,
                    no process has its cwd inside, and idle past the grace period
                    (24h when the owning worker is running, 6h otherwise).
                    Removal is `git worktree remove` WITHOUT --force, so git
                    re-checks cleanliness itself; branches are never deleted, and a
                    replayed commit is first kept under refs/amux/retired/.
  handoff_unlanded  commits not on main and the owner is gone, archived, or stopped
                    and idle 48h: never deleted; one card per worktree on the board
                    (deduped by path@head) so the work gets landed or discarded.
  keep_*            dirty, in use, active, unlanded with a live owner, locked,
                    unmeasured. A dirty orphan is reported the same way as an
                    unlanded one.
  skip_*            the repo's main checkout (the shared checkout), server-owned
                    trees (e2e-worktree, activation-source, deploy-build-src), a
                    Claude session scratchpad.

Every line carries verdict=; the summary carries measured=, n_considered= and the
counts, and says which probes did not run (owners, in-use) instead of reading them
as "none". Dry-run by default; --apply removes.

Owner attribution, best first: the marker file `amux-owner` in the worktree's git
admin dir (written at creation by scripts/git-hooks/post-checkout), a session whose
worktree_path is this path, then the path's shape.
"""
from __future__ import annotations

import argparse
import concurrent.futures as cf
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

HOME = Path.home()
AMUX_HOME = Path(os.environ.get("CC_HOME") or os.environ.get("AMUX_HOME") or HOME / ".amux")
PROTECTED_NAMES = ("e2e-worktree", "activation-source", "deploy-build-src")
GIT_TIMEOUT = 30
# `git worktree remove` deletes file by file. On 2026-12-24 two mixpeek
# worktrees of 24k and 82k files were killed at a 60 s limit part way through,
# left half deleted, and the next run would have read the deletions as work.
REMOVE_TIMEOUT = int(os.environ.get("AMUX_REAPER_REMOVE_TIMEOUT_S", "900"))


def git(cwd, *args, timeout=GIT_TIMEOUT):
    """(rc, stdout). rc 124 on timeout, 127 when git could not run."""
    try:
        p = subprocess.run(["git", "-C", str(cwd), *args], capture_output=True, text=True,
                           timeout=timeout, stdin=subprocess.DEVNULL)
        return p.returncode, p.stdout
    except subprocess.TimeoutExpired:
        return 124, ""
    except OSError:
        return 127, ""


def real(p):
    try:
        return os.path.realpath(p)
    except OSError:
        return str(p)


def list_worktrees(repo):
    rc, out = git(repo, "worktree", "list", "--porcelain")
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
    rc, out = git(path, "rev-parse", "--path-format=absolute", "--git-common-dir", timeout=10)
    return real(out.strip()) if rc == 0 and out.strip() else None


def repo_toplevel_of_common(cd):
    # <toplevel>/.git -> <toplevel>; a bare repo is its own dir.
    return str(Path(cd).parent) if Path(cd).name == ".git" else cd


def fetch_sessions(args):
    """{name: {running, archived, worktree_path, dir}} or None when unmeasured."""
    raw = None
    if args.sessions_json:
        try:
            raw = json.loads(Path(args.sessions_json).read_text())
        except (OSError, ValueError):
            return None
    elif not args.no_sessions:
        try:
            url = subprocess.run(["amux", "url"], capture_output=True, text=True, timeout=10).stdout.strip()
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            with urllib.request.urlopen(url + "/api/sessions", context=ctx, timeout=30) as r:
                raw = json.load(r)
        except Exception:  # noqa: BLE001 - any failure is "unmeasured", said in the summary
            return None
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
        p = subprocess.run([exe, "-n", "-P", "-w", "-d", "cwd", "-Fn"], capture_output=True, text=True, timeout=45)
    except (OSError, subprocess.TimeoutExpired):
        return None
    cwds = {line[1:] for line in p.stdout.splitlines() if line.startswith("n/")}
    return {real(c) for c in cwds} if cwds else None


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


def owner_state(owner, sessions):
    if sessions is None:
        return "unmeasured"
    if not owner or owner not in sessions:
        return "gone" if owner else "unknown"
    s = sessions[owner]
    if s["archived"]:
        return "archived"
    return "running" if s["running"] else "stopped"


def idle_seconds(gitdir, now):
    ts = [os.stat(p).st_mtime for p in (Path(gitdir) / "HEAD", Path(gitdir) / "logs" / "HEAD") if p.exists()]
    return now - max(ts) if ts else None


_landed_ids = {}


def landed_ids(top, up):
    key = (top, up)
    if key not in _landed_ids:
        rc, out = git(top, "log", "--since=60 days ago", "--format=%at%x09%s", up, timeout=30)
        _landed_ids[key] = set(out.splitlines()) if rc == 0 else None
    return _landed_ids[key]


def landed_state(top, path, head, up):
    """('merged'|'patch_equivalent'|'rewritten'|'unlanded'|'unmeasured', [unlanded 'sha subject'])."""
    rc, _ = git(top, "merge-base", "--is-ancestor", head, up)
    if rc == 0:
        return "merged", []
    if rc not in (0, 1):
        return "unmeasured", []
    rc, out = git(path, "cherry", up, head, timeout=25)
    if rc != 0:
        return "unmeasured", []
    plus = [l[2:] for l in out.splitlines() if l.startswith("+ ")]
    if not plus:
        return "patch_equivalent", []
    rc, out = git(top, "log", "--no-walk=unsorted", "--format=%H%x09%at%x09%s", *plus)
    ids = landed_ids(top, up)
    commits, missing = [], []
    for line in out.splitlines():
        sha, at, subj = (line.split("\t", 2) + ["", ""])[:3]
        commits.append(f"{sha[:10]} {subj}")
        if ids is None or f"{at}\t{subj}" not in ids:
            missing.append(f"{sha[:10]} {subj}")
    if rc == 0 and commits and not missing:
        return "rewritten", []
    return "unlanded", missing or commits


def judge(e, ctx):
    path, now = e["path"], ctx["now"]
    rp = real(path)
    r = {"path": path, "repo": e["repo"], "head": e["head"][:10], "branch": e["branch"]}
    if e["main"] or rp in ctx["never"]:
        return {**r, "verdict": "skip_shared_checkout"}
    if Path(rp).name in PROTECTED_NAMES and Path(rp).parent == Path(real(AMUX_HOME)):
        return {**r, "verdict": "skip_server_owned"}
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
    marker = read_marker(gitdir)
    owner, mech, src = attribute(path, marker, ctx["sessions"])
    ostate = owner_state(owner, ctx["sessions"])
    idle = idle_seconds(gitdir, now)
    r.update(owner=owner or "-", mechanism=mech, owner_source=src, owner_state=ostate,
             idle_h=round(idle / 3600, 1) if idle is not None else None,
             created=int(os.stat(gitfile).st_mtime))
    if e["locked"]:
        return {**r, "verdict": "keep_locked"}
    cwds = ctx["cwds"]
    in_use = None if cwds is None else any(c == rp or c.startswith(rp + "/") for c in cwds)
    r["in_use"] = in_use
    up = ctx["upstream"].get(e["repo"])
    if not up or not e["head"]:
        return {**r, "verdict": "keep_unmeasured", "reason": "no origin/main in repo"}
    land, unlanded = landed_state(e["repo"], path, e["head"], up)
    r["landed"] = land
    if unlanded:
        r["unlanded"] = unlanded[:40]
        r["n_unlanded"] = len(unlanded)
    rc, out = git(path, "status", "--porcelain", "--untracked-files=normal", timeout=25)
    if rc != 0:
        return {**r, "verdict": "keep_unmeasured", "reason": f"git status rc={rc}"}
    lines = [l for l in out.splitlines() if l.strip()]
    r["dirty_tracked"] = sum(1 for l in lines if not l.startswith("??"))
    r["untracked"] = sum(1 for l in lines if l.startswith("??"))
    # An interrupted removal leaves only unstaged deletions of committed files.
    # On a landed HEAD nothing is lost by finishing it, so it is judged as
    # clean and removed with --force below. A staged deletion, an edit or an
    # untracked file is someone's change and keeps the old rules.
    if lines and land not in ("unlanded", "unmeasured") and all(l.startswith(" D ") for l in lines):
        r["half_removed"] = len(lines)
        lines = []
    if ctx["size"]:
        try:
            du = subprocess.run(["du", "-sk", path], capture_output=True, text=True, timeout=20).stdout.split()
            r["size_mb"] = int(du[0]) // 1024 if du else None
        except (OSError, subprocess.TimeoutExpired, ValueError):
            r["size_mb"] = None
    # Orphaned: no live owner AND nobody has moved its HEAD for a while. An
    # unattributed checkout touched minutes ago belongs to someone mid-task.
    orphan = idle is not None and (
        (ostate in ("gone", "archived", "unknown") and idle >= ctx["grace_h"] * 3600)
        or (ostate == "stopped" and idle >= ctx["orphan_h"] * 3600))
    if land == "unmeasured":
        return {**r, "verdict": "keep_unmeasured", "reason": "landed check did not run"}
    if land == "unlanded":
        if orphan:
            return {**r, "verdict": "handoff_unlanded"}
        return {**r, "verdict": "keep_unlanded"}
    if lines:
        if orphan and r["dirty_tracked"]:
            return {**r, "verdict": "handoff_dirty"}
        return {**r, "verdict": "keep_dirty"}
    if in_use is None:
        return {**r, "verdict": "keep_unmeasured", "reason": "in-use probe (lsof) produced nothing"}
    if in_use:
        return {**r, "verdict": "keep_in_use"}
    grace_h = ctx["grace_running_h"] if ostate == "running" else ctx["grace_h"]
    if idle is None or idle < grace_h * 3600:
        return {**r, "verdict": "keep_active", "reason": f"idle under {grace_h}h"}
    return {**r, "verdict": "remove", "gitdir": gitdir}


def do_remove(r):
    top, path = r["repo"], r["path"]
    if r.get("landed") == "rewritten":
        rc, head = git(path, "rev-parse", "HEAD")
        name = re.sub(r"[^A-Za-z0-9._-]", "_", Path(path).name)
        if rc != 0 or git(top, "update-ref", f"refs/amux/retired/{name}-{head.strip()[:9]}", head.strip())[0] != 0:
            return "remove_failed", "could not keep the replayed commit under refs/amux/retired"
    force = ["--force"] if r.get("half_removed") else []
    rc, _ = git(top, "worktree", "remove", *force, path, timeout=REMOVE_TIMEOUT)
    if rc == 124:
        return "remove_failed", f"git worktree remove timed out after {REMOVE_TIMEOUT}s; the next run finishes it"
    if rc != 0:
        return "remove_failed", "git worktree remove refused (changed since judged, or untracked files)"
    return "removed", "finished an interrupted removal" if force else ""


def file_card(r, args):
    title = (f"Worktree with {'unlanded commits' if r['verdict'] == 'handoff_unlanded' else 'uncommitted changes'}"
             f" and no live owner: {r['path']}")
    commits = "\n".join(f"- {c}" for c in r.get("unlanded", []))
    desc = (f"Found by scripts/worktree-reaper.py (verdict={r['verdict']}). It is never deleted while this holds.\n\n"
            f"repo: {r['repo']}\nhead: {r['head']}\nowner: {r['owner']} ({r['owner_state']}, from {r['owner_source']})\n"
            f"idle: {r.get('idle_h')}h\ndirty tracked files: {r.get('dirty_tracked')}\n\n"
            + (f"Commits not on origin/main ({r.get('n_unlanded', 0)}):\n{commits}\n\n" if commits else "")
            + f"Land it: cd {r['path']} && git fetch origin main && git rebase origin/main && amux land\n"
            f"Or discard it on purpose: git -C {r['repo']} worktree remove --force {r['path']}\n")
    try:
        url = subprocess.run(["amux", "url"], capture_output=True, text=True, timeout=10).stdout.strip()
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


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--apply", action="store_true", help="remove what is judged removable (default: dry run)")
    ap.add_argument("--repo", action="append", default=[], help="repo to read (repeatable)")
    ap.add_argument("--only-under", default="", help="remove only worktrees under this path")
    ap.add_argument("--never", action="append", default=[], help="path never touched (repeatable)")
    ap.add_argument("--grace-h", type=float, default=float(os.environ.get("AMUX_WT_REAPER_GRACE_H", 6)))
    ap.add_argument("--grace-running-h", type=float, default=float(os.environ.get("AMUX_WT_REAPER_GRACE_RUNNING_H", 24)))
    ap.add_argument("--orphan-h", type=float, default=48, help="a stopped owner idle this long counts as gone")
    # The judging budget. A schedule's shell run is killed at 600 s (SCHED-5558's
    # first run, 16:10 on 2026-12-23, judged 518 worktrees at 900 s and was killed
    # with nothing written), so the whole run is bounded: judging stops starting
    # new worktrees at --budget-s, removals stop at --budget-s + 90, and every
    # git call has its own timeout. What was not judged goes first next run.
    ap.add_argument("--budget-s", type=float, default=float(os.environ.get("AMUX_WT_REAPER_BUDGET_S", 150)))
    ap.add_argument("--max-remove", type=int, default=40, help="removals per run; the rest wait for the next run")
    ap.add_argument("--jobs", type=int, default=4)
    ap.add_argument("--sessions-json", default="")
    ap.add_argument("--no-sessions", action="store_true")
    ap.add_argument("--cwds-json", default="", help="test seam: JSON list of process cwds")
    ap.add_argument("--file-cards", action="store_true", help="file one board card per handoff worktree")
    ap.add_argument("--max-cards", type=int, default=10)
    ap.add_argument("--card-session", default=os.environ.get("AMUX_WT_REAPER_SESSION") or os.environ.get("AMUX_SESSION") or "amux-frustrations")
    ap.add_argument("--state", default=str(AMUX_HOME / "state" / "worktree-reaper.json"))
    ap.add_argument("--size", action="store_true", help="measure du -sk per worktree (slow)")
    ap.add_argument("--json", default="", help="write every verdict to this file")
    ap.add_argument("--quiet", action="store_true", help="print only removals, handoffs and the summary")
    args = ap.parse_args(argv)
    # Line-buffered, so a run killed from outside still leaves its verdicts in the log.
    try:
        sys.stdout.reconfigure(line_buffering=True)
    except (AttributeError, ValueError):
        pass
    now = time.time()

    sessions = fetch_sessions(args)
    repos = list(args.repo)
    if not repos:
        env = os.environ.get("AMUX_WT_REAPER_REPOS")
        repos = env.split(":") if env else [str(HOME / "Dev" / "amux"), str(HOME / "Dev" / "mixpeek")]
        for s in (sessions or {}).values():
            for p in (s["worktree_repo"], s["dir"]):
                if p and Path(p).is_dir():
                    repos.append(p)
    tops, seen = [], set()
    for p in repos:
        cd = common_dir(p) if Path(p).is_dir() else None
        if cd and cd not in seen:
            seen.add(cd)
            tops.append(repo_toplevel_of_common(cd))

    state_p = Path(args.state)
    try:
        state = json.loads(state_p.read_text())
    except (OSError, ValueError):
        state = {}
    judged_at, carded = state.get("judged_at", {}), state.get("carded", {})

    entries, upstream = [], {}
    for top in tops:
        lst = list_worktrees(top)
        if lst is None:
            print(f"worktree-reaper: verdict=repo_unreadable repo={top}")
            continue
        rc, _ = git(top, "rev-parse", "--verify", "-q", "refs/remotes/origin/main")
        upstream[top] = "refs/remotes/origin/main" if rc == 0 else ""
        for i, e in enumerate(lst):
            if e["bare"]:
                continue
            e["repo"], e["main"] = top, i == 0
            entries.append(e)
    # Least recently judged first, so a budget cut rotates instead of re-judging the same ones.
    entries.sort(key=lambda e: judged_at.get(e["path"], 0))
    ctx = {"now": now, "sessions": sessions, "upstream": upstream,
           "never": {real(p) for p in args.never + [str(HOME / "Dev" / "amux")]},
           "cwds": (set(map(real, json.loads(Path(args.cwds_json).read_text()))) if args.cwds_json else process_cwds()),
           "grace_h": args.grace_h, "grace_running_h": args.grace_running_h,
           "orphan_h": args.orphan_h, "size": args.size}

    results, over = [], 0
    deadline = now + args.budget_s
    hard_deadline = deadline + 90
    with cf.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futs = {}
        for e in entries:
            futs[pool.submit(lambda e=e: judge(e, ctx) if time.time() < deadline else None)] = e
        for f in cf.as_completed(futs):
            try:
                res = f.result()
            except Exception as ex:  # noqa: BLE001
                res = {"path": futs[f]["path"], "repo": futs[f]["repo"], "verdict": "keep_unmeasured", "reason": repr(ex)[:200]}
            if res is None:
                over += 1
                continue
            judged_at[res["path"]] = int(now)
            results.append(res)

    only = real(args.only_under) if args.only_under else ""
    removed = failed = cards = 0
    pruned_repos = set()
    for r in sorted(results, key=lambda r: r["path"]):
        v = r["verdict"]
        if v == "prune_missing_dir" and args.apply and r["repo"] not in pruned_repos:
            git(r["repo"], "worktree", "prune")
            pruned_repos.add(r["repo"])
        if v == "remove":
            if not args.apply:
                r["verdict"] = "would_remove"
            elif only and not (real(r["path"]) + "/").startswith(only.rstrip("/") + "/"):
                r["verdict"] = "would_remove_outside_scope"
            elif removed + failed >= args.max_remove or time.time() >= hard_deadline:
                r["verdict"] = "remove_deferred"
                judged_at.pop(r["path"], None)
            else:
                r["verdict"], why = do_remove(r)
                if why:
                    r["reason"] = why
                removed += r["verdict"] == "removed"
                failed += r["verdict"] == "remove_failed"
        if v in ("handoff_unlanded", "handoff_dirty"):
            key = f"{r['path']}@{r['head']}"
            if key in carded:
                r["card"] = carded[key]
            elif args.file_cards and cards < args.max_cards:
                code, cid, created = file_card(r, args)
                r["card"] = cid or f"refused:{code}"
                if cid and 200 <= code < 300:
                    carded[key] = cid
                    cards += 1
        loud = r["verdict"] in ("removed", "remove_failed", "remove_deferred", "would_remove", "handoff_unlanded", "handoff_dirty")
        if not args.quiet or loud:
            extra = " ".join(f"{k}={r[k]}" for k in ("owner", "owner_state", "mechanism", "landed", "idle_h",
                                                     "dirty_tracked", "untracked", "n_unlanded", "in_use", "card", "reason")
                             if r.get(k) not in (None, ""))
            print(f"worktree-reaper: verdict={r['verdict']} path={r['path']} {extra}".rstrip())

    counts = {}
    for r in results:
        counts[r["verdict"]] = counts.get(r["verdict"], 0) + 1
    present = {e["path"] for e in entries}
    state = {"judged_at": {k: v for k, v in judged_at.items() if k in present}, "carded": carded,
             "last_run": int(now), "last_counts": counts}
    try:
        state_p.parent.mkdir(parents=True, exist_ok=True)
        tmp = state_p.with_suffix(".tmp")
        tmp.write_text(json.dumps(state))
        os.replace(tmp, state_p)
    except OSError:
        pass
    if args.json:
        Path(args.json).write_text(json.dumps(results, indent=1))
    print("worktree-reaper: summary measured=yes mode=%s repos=%d n_considered=%d judged=%d over_budget=%d "
          "removed=%d remove_failed=%d cards_filed=%d owners=%s in_use_probe=%s counts=%s" % (
              "apply" if args.apply else "dry_run", len(tops), len(entries), len(results), over, removed, failed,
              cards, "measured" if sessions is not None else "UNMEASURED",
              "measured" if ctx["cwds"] is not None else "UNMEASURED",
              json.dumps(dict(sorted(counts.items())), separators=(",", ":"))))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
