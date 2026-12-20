#!/usr/bin/env python3
"""The after-land vision review: each commit that reaches main, judged against its
repo's VISION.md by a fresh model with no tools, off the land's critical path.

Owner, 2026-12-19 (through mixpeek-vision): "build vision-adherence review into amux
land". A repo opts in by having ci/vision-review/ on main:

  prompt.md     how to judge one commit
  inputs.yaml   `inputs:` the fixed repo-relative globs to read; optional `notify:`,
                the worker told when a commit's author cannot be
  verdict.json  the JSON Schema of one verdict

`amux land` runs `enqueue --detach` once it has pushed. The drainer waits for that
land to exit (so its lease is gone), then reviews each new commit. One drainer runs
per repo; a land that finds one running leaves its commits in the queue for it.

TWO MODELS (mixpeek-vision, 2026-12-19). A cheap model reads every commit. Only what it
calls a violation goes to a stronger one, and that answer is the one logged and sent.
For the first COMPARE_N commits the stronger model also reads the whole commit, so
comparison.jsonl says which violations the cheap one missed. Both models stop at
DAILY_USD a day over all repos; a commit past it is logged `skipped: budget`.

Per repo, under ~/.amux/vision-review/<repo>/:
  verdicts.jsonl  one line per verdict, verdict.json's shape plus repo and ts
  review.log      one verdict= line per step, so a review that did not run says so
  reviewed.txt    commits already judged, so a model runs only on new ones

Over all repos, in ~/.amux/vision-review/:
  spend.jsonl       one line per model call with its cost, for the daily cap
  comparison.jsonl  one line per compared commit

A violation's `fix` goes to the lane named by the commit's Amux-Session trailer. A
pass or an unsure sends nothing.

  vision_review.py enqueue --repo DIR --tip SHA [--from SHA] [--after-pid PID] [--detach]
  vision_review.py drain --repo-name NAME
  vision_review.py compare     # what the cheap model missed, so far
"""
import argparse
import fcntl
import fnmatch
import json
import os
import re
import subprocess
import sys
import tempfile
import time

HOME = os.path.expanduser(os.environ.get("AMUX_VISION_REVIEW_HOME", "~/.amux/vision-review"))
MODEL = os.environ.get("AMUX_VISION_REVIEW_MODEL", "haiku")
CONFIRM_MODEL = os.environ.get("AMUX_VISION_REVIEW_CONFIRM_MODEL", "sonnet")
DAILY_USD = float(os.environ.get("AMUX_VISION_REVIEW_DAILY_USD", "10"))
COMPARE_N = int(os.environ.get("AMUX_VISION_REVIEW_COMPARE_N", "50"))
CLAUDE = os.environ.get("AMUX_VISION_REVIEW_CLAUDE", "claude")
AMUX = os.environ.get("AMUX_VISION_REVIEW_AMUX", "amux")
MAX_COMMITS = int(os.environ.get("AMUX_VISION_REVIEW_MAX_COMMITS", "40"))
DIFF_CAP = int(os.environ.get("AMUX_VISION_REVIEW_DIFF_CAP", "120000"))
UNKNOWN_CALL_USD = 0.10  # charged to the day for a call that ended without saying its cost
CALL_TIMEOUT_S = int(os.environ.get("AMUX_VISION_REVIEW_TIMEOUT_S", "600"))
WAIT_PID_MAX_S = 4 * 3600
CONTRACT = "ci/vision-review/"


def git(gd, *a, check=True):
    r = subprocess.run(["git", "--git-dir", gd, *a], capture_output=True, text=True, timeout=120)
    if check and r.returncode != 0:
        raise RuntimeError("git %s: %s" % (" ".join(a[:3]), r.stderr.strip()[-300:]))
    return r.stdout


def repo_name(gd):
    url = git(gd, "config", "--get", "remote.origin.url", check=False).strip()
    name = re.sub(r"\.git$", "", re.split(r"[/:]", url.rstrip("/"))[-1]) if url else ""
    return re.sub(r"[^\w.-]", "_", name or os.path.basename(os.path.dirname(os.path.abspath(gd))))


def state_dir(repo):
    d = os.path.join(HOME, repo)
    os.makedirs(d, exist_ok=True)
    return d


def log(d, line):
    with open(os.path.join(d, "review.log"), "a") as f:
        f.write("%s %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%S"), line))


def locked(path, mode="a+"):
    f = open(path, mode)
    fcntl.flock(f, fcntl.LOCK_EX)
    return f


# ---------- the daily cap, over all repos ----------

class Budget(Exception):
    """The day's cap is reached: no model call was made."""


def rows(name):
    p = os.path.join(HOME, name)
    return [json.loads(l) for l in open(p) if l.strip()] if os.path.exists(p) else []


def add_row(name, row):
    with locked(os.path.join(HOME, name)) as f:
        f.write(json.dumps(row) + "\n")


def spent_today():
    day = time.strftime("%Y-%m-%d")
    return sum(r["usd"] for r in rows("spend.jsonl") if r["day"] == day)


# ---------- the queue ----------

def enqueue(a):
    gd = os.path.abspath(os.path.join(a.repo, subprocess.run(
        ["git", "-C", a.repo, "rev-parse", "--git-common-dir"], capture_output=True, text=True, check=True).stdout.strip()))
    tip = git(gd, "rev-parse", a.tip + "^{commit}").strip()
    repo = repo_name(gd)
    d = state_dir(repo)
    item = {"git_dir": gd, "tip": tip, "from": a.from_ or "", "after_pid": a.after_pid or 0,
            "lane": os.environ.get("AMUX_SESSION", ""), "at": time.time()}
    with locked(os.path.join(d, "queue.jsonl")) as q:
        q.write(json.dumps(item) + "\n")
    log(d, "verdict=vision_review_enqueued tip=%s from=%s after_pid=%s" % (tip[:12], (a.from_ or "-")[:12], a.after_pid or "-"))
    if not a.detach:
        return drain(repo)
    err = open(os.path.join(d, "drain.err"), "a")
    subprocess.Popen([sys.executable, os.path.abspath(__file__), "drain", "--repo-name", repo],
                     stdin=subprocess.DEVNULL, stdout=err, stderr=err, start_new_session=True)
    return 0


def take_queue(d):
    p = os.path.join(d, "queue.jsonl")
    with locked(p, "a+") as q:
        q.seek(0)
        lines = [l for l in q.read().splitlines() if l.strip()]
        q.seek(0)
        q.truncate()
    out = []
    for l in lines:
        try:
            out.append(json.loads(l))
        except ValueError:
            pass
    return out


def queue_empty(d):
    p = os.path.join(d, "queue.jsonl")
    return not os.path.exists(p) or os.path.getsize(p) == 0


def wait_pid(pid):
    t0 = time.time()
    while pid and time.time() - t0 < WAIT_PID_MAX_S:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        except PermissionError:
            pass
        time.sleep(1)


def drain(repo):
    d = state_dir(repo)
    while True:
        lk = open(os.path.join(d, "drain.lock"), "w")
        try:
            fcntl.flock(lk, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            lk.close()
            log(d, "verdict=vision_review_queued: a review of %s is running and takes these commits next" % repo)
            return 0
        try:
            while True:
                items = take_queue(d)
                if not items:
                    break
                for it in items:
                    wait_pid(int(it.get("after_pid") or 0))
                    review_range(repo, d, it)
        finally:
            lk.close()
        # A land that queued after the last read and before the unlock saw the lock held.
        if queue_empty(d):
            return 0


# ---------- one range, one commit ----------

def reviewed(d):
    p = os.path.join(d, "reviewed.txt")
    return set(open(p).read().split()) if os.path.exists(p) else set()


def mark(d, sha):
    with open(os.path.join(d, "reviewed.txt"), "a") as f:
        f.write(sha + "\n")


def review_range(repo, d, it):
    gd, tip, frm = it["git_dir"], it["tip"], it.get("from") or ""
    try:
        shas = git(gd, "rev-list", "--reverse", "--no-merges", tip, *(["^" + frm] if frm else ["-1"])).split()
    except RuntimeError as e:
        log(d, "verdict=vision_review_unmeasured tip=%s why=%s" % (tip[:12], json.dumps(str(e))))
        return
    done = reviewed(d)
    todo = [s for s in shas if s not in done]
    if len(todo) > MAX_COMMITS:
        log(d, "verdict=vision_review_capped tip=%s commits=%d reviewed=%d not_reviewed=%s" % (
            tip[:12], len(todo), MAX_COMMITS, ",".join(s[:12] for s in todo[:-MAX_COMMITS])))
        todo = todo[-MAX_COMMITS:]
    for sha in todo:
        try:
            review_commit(repo, d, gd, sha)
        except Budget:
            log(d, "verdict=vision_review_skipped skipped: budget sha=%s spent_usd=%.2f cap_usd=%.2f" % (sha, spent_today(), DAILY_USD))
        except Exception as e:  # one commit's failure never stops the queue
            log(d, "verdict=vision_review_unmeasured sha=%s why=%s" % (sha[:12], json.dumps(str(e)[:300])))
        mark(d, sha)


def author_of(msg):
    """The worker in a commit's Amux-Session trailer, or "". A commit made by hand
    carries `Amux-Session: (human)`, and sending to "(human)" only failed
    (8ec669098, 2026-12-20)."""
    m = re.search(r"^Amux-Session:\s*(\S+)", msg, re.M)
    return m.group(1) if m and re.match(r"^[A-Za-z0-9][A-Za-z0-9_.@-]*$", m.group(1)) else ""

def parse_inputs(text):
    globs, notify, in_list = [], "", False
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        m = re.match(r"^notify:\s*(\S+)", line)
        if m:
            notify, in_list = m.group(1).strip("'\""), False
            continue
        if re.match(r"^inputs:\s*$", line):
            in_list = True
            continue
        m = re.match(r"^\s+-\s*(\S.*)$", line)
        if in_list and m:
            globs.append(m.group(1).strip().strip("'\""))
        elif not line.startswith(" "):
            in_list = False
    return globs, notify


def item_schema(full):
    """verdict.json as a structured-output item: its conditionals are checked here."""
    return {k: v for k, v in full.items() if k not in ("$schema", "title", "allOf")}


def valid(v, schema):
    props = schema.get("properties", {})
    if not isinstance(v, dict) or any(k not in v or not isinstance(v[k], str) for k in schema.get("required", [])):
        return False
    if any(k not in props for k in v) and schema.get("additionalProperties") is False:
        return False
    for k, p in props.items():
        if k in v and "enum" in p and v[k] not in p["enum"]:
            return False
        if k in v and "pattern" in p and not re.search(p["pattern"], str(v[k])):
            return False
    need = {"violation": ("path", "line", "fix"), "unsure": ("needs",)}.get(v.get("verdict"), ())
    return all(str(v.get(k) or "").strip() for k in need)


def call_model(model, system, prompt, schema):
    """`system` is the part every commit of a repo shares, so it is a cached prefix and
    a burst of commits pays for it once. Returns (verdicts or None, error)."""
    if spent_today() >= DAILY_USD:
        raise Budget()
    env = {k: v for k, v in os.environ.items()
           if k not in ("AMUX_SESSION", "AMUX_WORKER", "TMUX", "TMUX_PANE", "CLAUDECODE")}
    cmd = [CLAUDE, "-p", prompt, "--system-prompt", system, "--setting-sources", "project",
           "--strict-mcp-config", "--no-session-persistence", "--tools", "", "--output-format", "json",
           "--json-schema", json.dumps(schema), "--model", model]
    unknown = {"day": time.strftime("%Y-%m-%d"), "model": model, "usd": UNKNOWN_CALL_USD, "assumed": True}
    with tempfile.TemporaryDirectory(prefix="vision-review-") as cwd:  # no project CLAUDE.md
        try:
            r = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=CALL_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            add_row("spend.jsonl", unknown)
            return None, "no answer in %d s" % CALL_TIMEOUT_S
    try:
        out = json.loads(r.stdout)
    except ValueError:
        add_row("spend.jsonl", unknown)
        return None, "claude printed no JSON (exit %d): %s" % (r.returncode, (r.stderr or r.stdout)[-300:])
    use = out.get("usage") or {}
    add_row("spend.jsonl", {
        "day": time.strftime("%Y-%m-%d"), "model": model, "usd": float(out.get("total_cost_usd") or 0),
        "tokens_in": int(use.get("input_tokens") or 0) + int(use.get("cache_creation_input_tokens") or 0),
        "cached": int(use.get("cache_read_input_tokens") or 0), "tokens_out": int(use.get("output_tokens") or 0)})
    so = out.get("structured_output")
    if out.get("is_error") or not isinstance(so, dict) or not isinstance(so.get("verdicts"), list):
        return None, "no structured result: %s" % str(out.get("result"))[:300]
    return so["verdicts"], None


def judge(d, sha, model, system, prompt, schema, full_schema):
    """One model's valid verdicts on one commit, asked twice at most."""
    verdicts, err = call_model(model, system, prompt, schema)
    if err:
        verdicts, err = call_model(model, system, prompt, schema)
    if err:
        raise RuntimeError("%s: %s" % (model, err))
    good = []
    for v in verdicts:
        if isinstance(v, dict):
            v["commit"] = sha[:12]
        if valid(v, full_schema):
            good.append(v)
        else:
            log(d, "verdict=vision_review_invalid sha=%s model=%s item=%s" % (sha[:12], model, json.dumps(v)[:300]))
    return good


def confirm(d, sha, flagged, system, prompt, schema, full_schema):
    """The stronger model's answer on each invariant the cheap one called broken."""
    ids = list(dict.fromkeys(v["invariant"] for v in flagged))
    ask = prompt + ("\nJudge only %s, one object each. A first reader called these violations, as below. It may be "
                    "wrong: decide from the diff and the rules.\n%s\n" % (
                        ", ".join(ids), json.dumps([{k: v.get(k) for k in ("invariant", "path", "line", "reason")} for v in flagged])))
    out = [v for v in judge(d, sha, CONFIRM_MODEL, system, ask, schema, full_schema) if v["invariant"] in ids]
    for i in ids:
        if not any(v["invariant"] == i for v in out):
            log(d, "verdict=vision_review_unmeasured sha=%s invariant=%s why=\"%s gave no answer on a flagged invariant\"" % (sha[:12], i, CONFIRM_MODEL))
    return out


def compare(repo, d, sha, screened, final, system, prompt, schema, full_schema):
    """While the comparison runs: what does the stronger model find that the cheap one did not?"""
    if len(rows("comparison.jsonl")) >= COMPARE_N:
        return
    try:
        strong = judge(d, sha, CONFIRM_MODEL, system, prompt, schema, full_schema)
    except Budget:
        log(d, "verdict=vision_review_not_compared skipped: budget sha=%s (the review itself is done)" % sha)
        return
    except RuntimeError as e:
        log(d, "verdict=vision_review_not_compared sha=%s why=%s (the review itself is done)" % (sha[:12], json.dumps(str(e)[:200])))
        return
    flagged = {v["invariant"] for v in screened if v["verdict"] == "violation"}
    missed = [v for v in strong if v["verdict"] == "violation" and v["invariant"] not in flagged]
    confirmed = {v["invariant"] for v in final if v["verdict"] == "violation"}
    # Confirmed when asked about it, not raised on its own full read: the weaker findings.
    unraised = sorted(confirmed - {v["invariant"] for v in strong if v["verdict"] == "violation"})
    add_row("comparison.jsonl", {"repo": repo, "commit": sha[:12], "screen": MODEL, "strong": CONFIRM_MODEL,
                                 "flagged": sorted(flagged), "confirmed": sorted(confirmed),
                                 "confirmed_only_when_asked": unraised, "missed": missed})
    log(d, "verdict=vision_review_compared sha=%s flagged=%d missed=%d" % (sha[:12], len(flagged), len(missed)))


def print_comparison():
    rs = rows("comparison.jsonl")
    print("%d of %d commits compared; %s flagged %d, %s confirmed %d; missed by %s: %d; spent today $%.2f of $%.2f" % (
        len(rs), COMPARE_N, MODEL, sum(len(r["flagged"]) for r in rs), CONFIRM_MODEL, sum(len(r["confirmed"]) for r in rs),
        MODEL, sum(len(r["missed"]) for r in rs), spent_today(), DAILY_USD))
    for r in rs:
        for i in r.get("confirmed_only_when_asked", []):
            print("- %s %s %s: confirmed when asked, not raised by %s on a full read" % (r["repo"], r["commit"], i, r["strong"]))
        for v in r["missed"]:
            print("- %s %s %s %s: %s\n    %s" % (r["repo"], r["commit"], v["invariant"], v["path"], v["line"], v["reason"]))
    return 0


def review_commit(repo, d, gd, sha):
    t0 = time.time()
    subject = git(gd, "show", "-s", "--format=%s", sha).strip()
    if subject.startswith("amux land: regenerate "):  # the land's own commit of derived files: no author, nothing to judge
        log(d, "verdict=vision_review_skipped sha=%s: a regenerated-files commit" % sha[:12])
        return
    if subprocess.run(["git", "--git-dir", gd, "cat-file", "-e", "%s:%sprompt.md" % (sha, CONTRACT)],
                      capture_output=True).returncode != 0:
        log(d, "verdict=vision_review_no_contract sha=%s: %sprompt.md is not in this commit" % (sha[:12], CONTRACT))
        return
    show = lambda p: git(gd, "show", "%s:%s" % (sha, p), check=False)
    prompt_md, full_schema = show(CONTRACT + "prompt.md"), json.loads(show(CONTRACT + "verdict.json"))
    globs, notify = parse_inputs(show(CONTRACT + "inputs.yaml"))
    tree = git(gd, "ls-tree", "-r", "--name-only", sha).splitlines()
    tree_set = set(tree)
    fixed = []
    for g in globs:
        fixed += [p for p in tree if fnmatch.fnmatchcase(p, g) and p not in fixed]
    changed = [p for p in git(gd, "diff-tree", "--no-commit-id", "--name-only", "-r", "--root", sha).splitlines() if p]
    rules = []
    for p in changed:
        parts = p.split("/")[:-1]
        for i in range(len(parts) + 1):
            c = "/".join(parts[:i] + ["CLAUDE.md"])
            if c in tree_set and c not in fixed and c not in rules:
                rules.append(c)
    msg = git(gd, "show", "-s", "--format=%B", sha)
    diff = git(gd, "show", "--format=", "--stat", "-p", "--no-color", sha)
    cut = len(diff) > DIFF_CAP
    if cut:
        diff = diff[:DIFF_CAP] + "\n[diff cut at %d of %d characters; judge only what is shown, and say unsure where the rest decides]\n" % (DIFF_CAP, len(diff))
    parts = [prompt_md, "\n# Inputs\n"]
    for p in fixed:
        parts.append("## %s\n\n````\n%s\n````\n" % (p, show(p)))
    system, parts = "\n".join(parts), []
    for p in rules:
        parts.append("## %s\n\n````\n%s\n````\n" % (p, show(p)))
    parts.append("## The commit %s\n\n````\n%s\n````\n\n## Its diff\n\n````diff\n%s\n````\n" % (sha, msg.strip(), diff))
    parts.append("\nAnswer with {\"verdicts\": [...]}, one object per invariant the diff touches, each in the shape of verdict.json, with commit %s." % sha[:12])
    item = item_schema(full_schema)
    schema = {"type": "object", "required": ["verdicts"], "additionalProperties": False,
              "properties": {"verdicts": {"type": "array", "items": item}}}
    prompt, before = "\n".join(parts), spent_today()
    screened = judge(d, sha, MODEL, system, prompt, schema, full_schema)
    flagged = [v for v in screened if v["verdict"] == "violation"]
    final = [v for v in screened if v["verdict"] != "violation"]
    if flagged:
        final += confirm(d, sha, flagged, system, prompt, schema, full_schema)
    author = author_of(msg)
    counts = {"pass": 0, "violation": 0, "unsure": 0}
    sends = []
    with open(os.path.join(d, "verdicts.jsonl"), "a") as out:
        for v in final:
            counts[v["verdict"]] += 1
            out.write(json.dumps(dict(v, repo=repo, ts=time.strftime("%Y-%m-%dT%H:%M:%S%z"))) + "\n")
            if v["verdict"] == "violation":
                sends.append(v)
    for v in sends:
        sent_to_author = False
        text = ("Vision review of %s (%s), landed on %s main: it breaks %s.\n\n%s: %s\n\nWhy: %s\n\n"
                "Fix forward: %s\n\nIf this is a false alarm, say so to the owner of %s's VISION.md. "
                "Log: %s" % (sha[:12], subject, repo, v["invariant"], v["path"], v["line"], v["reason"],
                             v["fix"], repo, os.path.join(d, "verdicts.jsonl")))
        # The author fixes it. notify hears only when the author cannot: a copy of
        # every peer's finding was noise to the review's owner (2026-12-20).
        for to in [author, notify]:
            if not to or to == notify and author and sent_to_author:
                continue
            r = subprocess.run([AMUX, "send", to, "--stdin"], input=text, capture_output=True, text=True, timeout=60)
            if to == author:
                sent_to_author = r.returncode == 0
            log(d, "verdict=%s sha=%s invariant=%s to=%s%s" % (
                "vision_review_sent" if r.returncode == 0 else "vision_review_send_failed", sha[:12], v["invariant"], to,
                "" if r.returncode == 0 else " why=%s" % json.dumps((r.stderr or r.stdout).strip()[-200:])))
        if not author:
            log(d, "verdict=vision_review_no_author sha=%s: no worker in its Amux-Session trailer, so notify (%s) was told instead" % (sha[:12], notify or "nobody"))
    log(d, "verdict=vision_review_done sha=%s pass=%d violation=%d unsure=%d flagged=%d inputs=%d diff_cut=%s cost_usd=%.3f secs=%.0f measured=true" % (
        sha[:12], counts["pass"], counts["violation"], counts["unsure"], len(flagged), len(fixed) + len(rules),
        str(cut).lower(), spent_today() - before, time.time() - t0))
    compare(repo, d, sha, screened, final, system, prompt, schema, full_schema)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    e = sub.add_parser("enqueue")
    e.add_argument("--repo", default=".")
    e.add_argument("--tip", required=True)
    e.add_argument("--from", dest="from_", default="")
    e.add_argument("--after-pid", type=int, default=0)
    e.add_argument("--detach", action="store_true")
    dr = sub.add_parser("drain")
    dr.add_argument("--repo-name", required=True)
    sub.add_parser("compare")
    a = ap.parse_args(argv)
    if a.cmd == "compare":
        return print_comparison()
    return enqueue(a) if a.cmd == "enqueue" else drain(a.repo_name)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
