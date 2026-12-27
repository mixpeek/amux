#!/usr/bin/env python3
"""The review a change gets before it lands on main (scripts/land_gate.py).

amux had no review layer: everything goes straight to main, and CI only runs
after the push. This is the pre-merge review the Claude Code team describes in
"How the Claude Code team does code review" (2026-10-26), cut to what fits a
repo with no pull requests:

- Fresh-context hunters, in parallel, each with one focus (1 quick, 2
  standard, 3 deep). They read the diff, the commit messages (the intent) and
  REVIEW.md, and may read any file, but cannot edit.
- A verifier votes on every candidate. Only findings it confirms survive, and
  style is dropped. Severity is important, nit or pre-existing; only an
  important finding introduced by this change blocks.
- One answer per patch. The same patch on a newer main is not reviewed again,
  and a later round reads only the files whose own patch moved.
- Silence is no answer. A hunter or verifier that does not answer is asked once
  more; then the review is `review_unmeasured`, which says the change is not at
  fault, and the next run asks only the hunters that did not answer.
- Convergence. Their CLI repo saw one PR cycle more than fifty times overnight
  between an agent author and an agent reviewer, and ~59% of repeat flags were
  code from the first pass. So, per change: a finding is never reported twice,
  rounds 2 and 3 review only what changed since the last round, and after
  three rounds the review stops hunting and tells the author to rethink the
  approach. Open findings must still be fixed or resolved with a reason.

    scripts/land_review.py --repo DIR --base SHA --head SHA [--tier quick|standard|deep]
                           [--key KEY] [--model M] [--resolve ID REASON] [--json]
    scripts/land_review.py --ahead        # start it now, in the background, for the land to reuse

State: ~/.amux/land-gate/reviews/<key hash>.json. Log: ~/.amux/logs/land-gate.log.
The verdict line is computed from the run: `review_pass`, `review_blocking`,
`review_capped` or `review_unmeasured` (a hunter or the verifier did not run).
"""
import argparse, concurrent.futures, contextlib, fcntl, fnmatch, hashlib, json, os, re, shutil, signal, subprocess, sys, tempfile, threading, time

MAX_ROUNDS = 3
HUNTERS = {"quick": 1, "standard": 2, "deep": 3}
VOTERS = {"quick": 1, "standard": 1, "deep": 2}
TIERS = list(HUNTERS)
# (model, effort) per tier, always passed and written to the receipt. Until
# 2026-12-25 neither was passed, so a review ran whatever the checkout's project
# settings named. These are the values it was running then.
HUNT = {t: ("claude-opus-4-6", "high") for t in TIERS}
VOTE = {t: ("claude-opus-4-6", "high") for t in TIERS}
# One try at one part. At 900 s, 44 tries were cut off on 2026-12-26 while the slowest that did
# answer took 860 to 886 s. A try that sends nothing at all for QUIET_S is dead and ends then.
CALL_TIMEOUT_S = int(os.environ.get("AMUX_LAND_REVIEW_TIMEOUT_S", "1800"))
QUIET_S = int(os.environ.get("AMUX_LAND_REVIEW_QUIET_S", "600"))
# A try reads the CLI's events as they come. If a CLI update changed them, every review would end
# unmeasured, and so would the land that repairs this file. So a try that ended by itself without an
# answer is followed by one that asks for a single JSON result, as every try did before 2026-12-26.
# AMUX_LAND_REVIEW_STREAM=0, in the environment or in ~/.amux/amux.env (Scope tab, global), asks that way at once.
STREAM_KEY = "AMUX_LAND_REVIEW_STREAM"
SCOPE_ENV = os.path.expanduser("~/.amux/amux.env")
MAX_DIFF_CHARS = 180_000
STATE_DIR = os.path.expanduser(os.environ.get("AMUX_LAND_GATE_HOME", "~/.amux/land-gate"))
LOG = os.path.expanduser("~/.amux/logs/land-gate.log")
# Never reviewed: the same list REVIEW.md names under "Ignored paths".
IGNORED = ["frustrations.md", "frustrations-archive.md", "docs/**", "e2e/test-results/**",
           "**/*.snap", "crates/amux-dashboard/static/vendor/**"]

FOCUS = [
    "CORRECTNESS. Logic errors, wrong conditions, unhandled errors and edge cases, races, "
    "resource leaks, and the change failing to do what its commit message says it does.",
    "CONTRACTS AND BLAST RADIUS. Every failure class REVIEW.md names. Then follow the changed "
    "code outward: who calls it, what reads what it writes, which tree-wide contract or test "
    "it must still satisfy, and what other part of amux breaks.",
    "ROOT CAUSE AND INPUTS. For a bug fix, whether the root cause is fixed or only the symptom, "
    "and whether the fix surfaces in logs as CLAUDE.md requires. For new inputs, whether a "
    "worker, a remote browser or a malformed value can make it misbehave or leak.",
]

FINDINGS_SCHEMA = {
    "type": "object",
    "properties": {
        "findings": {"type": "array", "items": {"type": "object", "properties": {
            "file": {"type": "string"}, "line": {"type": "integer"},
            "severity": {"type": "string", "enum": ["important", "nit", "pre-existing"]},
            "title": {"type": "string"},
            "failure_scenario": {"type": "string"},
            "bug_class": {"type": "string"},
        }, "required": ["file", "line", "severity", "title", "failure_scenario", "bug_class"]}},
        "summary": {"type": "string"},
    },
    "required": ["findings", "summary"],
}
VOTE_SCHEMA = {
    "type": "object",
    "properties": {"votes": {"type": "array", "items": {"type": "object", "properties": {
        "id": {"type": "string"},
        "verdict": {"type": "string", "enum": ["real", "false_positive", "style", "fixed", "still_open"]},
        "why": {"type": "string"},
    }, "required": ["id", "verdict", "why"]}}},
    "required": ["votes"],
}


def git(repo, *a, check=True):
    r = subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True, timeout=120)
    if check and r.returncode != 0:
        raise RuntimeError("git %s: %s" % (" ".join(a), r.stderr.strip()[:300]))
    return r.stdout


def ignored(path):
    return any(fnmatch.fnmatch(path, g) or (g.endswith("/**") and path.startswith(g[:-2])) for g in IGNORED)


def log(line):
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a") as f:
        f.write("%s land_review %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%S"), line))


def change_key(repo, base, head):
    """One key per change, stable across rebases and fix-up commits: the
    Amux-Request ids it cites AND its first commit's subject.

    The request alone used to be the key (GitHub #473), so every change citing
    one long request shared three rounds: the fourth independent change landed
    `review_capped` with no review at all. A fix-up commit keeps the first
    commit's subject, so a change keeps its own rounds across fixes; a new
    change under the same request starts at round 1."""
    msgs = git(repo, "log", "--reverse", "--format=%B%x00", "%s..%s" % (base, head))
    reqs = sorted(set(re.findall(r"^Amux-Request:\s*(.+)$", msgs, re.M)))
    reqs = sorted({x.strip() for r in reqs for x in r.split(",") if x.strip()})
    first = msgs.split("\x00", 1)[0].strip().splitlines()
    subject = "subject:" + (first[0].strip().lower() if first else head)
    if reqs:
        return "req:" + ",".join(reqs) + "|" + subject
    return subject


def state_path(key):
    return os.path.join(STATE_DIR, "reviews", hashlib.sha1(key.encode()).hexdigest()[:16] + ".json")


def load_state(key):
    try:
        with open(state_path(key)) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {"key": key, "rounds": [], "findings": {}}


def save_state(st):
    p = state_path(st["key"])
    os.makedirs(os.path.dirname(p), exist_ok=True)
    tmp = p + ".tmp.%d" % os.getpid()
    with open(tmp, "w") as f:
        json.dump(st, f, indent=1)
    os.replace(tmp, p)


def fingerprint(f):
    words = re.findall(r"[a-z0-9_]+", f.get("title", "").lower())
    return f.get("file", ""), set(w for w in words if len(w) > 2)


def same_finding(a, b):
    """The same file, lines within 8 of each other, and at least half the
    title's words shared. Errs toward SAME: a re-report costs an agent author
    a whole cycle, a merged pair costs one line of output."""
    fa, wa = fingerprint(a)
    fb, wb = fingerprint(b)
    if fa != fb or abs(int(a.get("line", 0)) - int(b.get("line", 0))) > 8:
        return False
    if not wa or not wb:
        return True
    return len(wa & wb) / min(len(wa), len(wb)) >= 0.5


def review_md(repo, ref, files):
    """REVIEW.md at the root and the nearest one above each changed file,
    read from `ref` (origin/main), so a change cannot rewrite its own rubric."""
    seen, out = set(), []
    for f in [""] + sorted(files):
        d = os.path.dirname(f)
        while True:
            p = (d + "/REVIEW.md") if d else "REVIEW.md"
            if p not in seen:
                seen.add(p)
                body = git(repo, "show", "%s:%s" % (ref, p), check=False)
                if body:
                    out.append("## %s\n%s" % (p, body))
                    break
            if not d:
                break
            d = os.path.dirname(d)
    return "\n\n".join(out)


def stream_wanted():
    on = os.environ.get(STREAM_KEY, "")
    if not on:
        with contextlib.suppress(OSError), open(SCOPE_ENV) as f:
            for line in f:
                k, eq, val = line.strip().removeprefix("export ").partition("=")
                if eq and k.strip() == STREAM_KEY:
                    on = val.strip().strip("'\"")
    return on.lower() not in ("0", "off", "false", "no")


def names(xs):
    """Names of events and keys for the log: words only, so no text of a review can be among them."""
    return ",".join(sorted({x if re.fullmatch(r"[\w/-]{1,40}", x) else "?" for x in map(str, xs)})) or "-"


def claude(repo, prompt, schema, model, effort="", info=None):
    """One fresh-context, read-only Claude Code run. Returns (parsed or None,
    cost, error); `info`, a dict, receives what it took: start_s until the CLI
    said anything, first_s until the model did, quiet_s its longest silence, secs
    until the end, and cost_usd, None when it ended before it could say. info["stream"]
    False asks for one JSON result; info["unread"] says a stream ended with no answer in it. The child
    gets no amux session identity, so its hooks do not report as the lane that called it."""
    env = {k: v for k, v in os.environ.items()
           if k not in ("AMUX_SESSION", "AMUX_WORKER", "TMUX", "TMUX_PANE", "CLAUDECODE")}
    cmd = [os.environ.get("AMUX_LAND_REVIEW_CLAUDE", "claude"), "-p", prompt,
           "--setting-sources", "project", "--strict-mcp-config", "--no-session-persistence",
           "--allowedTools", "Read", "Grep", "Glob", "Bash(git diff:*)", "Bash(git show:*)",
           "Bash(git log:*)", "Bash(git blame:*)", "Bash(git grep:*)",
           "--disallowedTools", "Edit", "Write", "NotebookEdit",
           "--json-schema", json.dumps(schema)]
    if model:
        cmd += ["--model", model]
    if effort:
        cmd += ["--effort", effort]
    t0, info = time.time(), info if info is not None else {}
    stream = info.setdefault("stream", True)
    cmd += ["--output-format", "stream-json", "--verbose", "--include-partial-messages"] if stream else ["--output-format", "json"]
    info.update(model=model, effort=effort, cost_usd=0.0)
    try:
        # Its own process group: a timeout must end the CLI's children too.
        p = subprocess.Popen(cmd, cwd=repo, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=True)
    except OSError as e:
        return None, 0.0, "claude did not run: %s" % e
    info["cost_usd"] = None   # only the last event says it
    seen, events = {"at": t0, "tail": "", "err": ""}, set()

    def read_whole():
        said = p.stdout.read()
        seen["tail"] = said[-400:]
        with contextlib.suppress(ValueError):
            d = json.loads(said)
            if isinstance(d, dict):
                seen["result"] = d

    def read_events():
        for line in p.stdout:
            now = time.time()
            info["quiet_s"] = max(info.get("quiet_s", 0), round(now - seen["at"], 1))
            seen["at"], seen["tail"] = now, (seen["tail"] + line)[-400:]
            info.setdefault("start_s", round(now - t0, 1))
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if not isinstance(e, dict):
                continue
            events.add("/".join(str(e[k]) for k in ("type", "subtype") if e.get(k)))
            if e.get("type") != "system":
                info.setdefault("first_s", round(now - t0, 1))
            if e.get("type", "result") == "result":
                # Background work can start another turn after the answer; its result has the whole cost and no answer.
                was = seen.get("result") or {}
                if "structured_output" in was:
                    e.setdefault("structured_output", was["structured_output"])
                seen["result"] = e

    def read_errors():
        for line in p.stderr:
            seen["err"] = (seen["err"] + line)[-400:]
    readers = [threading.Thread(target=r, daemon=True) for r in (read_events if stream else read_whole, read_errors)]
    for r in readers:
        r.start()
    cut = ""
    while p.poll() is None and not cut:
        now = time.time()
        if now - t0 >= CALL_TIMEOUT_S:
            cut = "claude ran out of time after %d s" % CALL_TIMEOUT_S
        elif stream and now - seen["at"] >= QUIET_S:
            cut = "claude sent nothing for %d s" % QUIET_S
        else:
            with contextlib.suppress(subprocess.TimeoutExpired):
                p.wait(timeout=min(1, CALL_TIMEOUT_S, QUIET_S))
    if cut:
        with contextlib.suppress(OSError):
            os.killpg(p.pid, signal.SIGKILL)
        p.wait()
    for r in readers:
        r.join(60)
    info["secs"] = round(time.time() - t0, 1)
    info["quiet_s"] = max(info.get("quiet_s", 0), round(time.time() - seen["at"], 1)) if cut else info.get("quiet_s", 0)
    d = seen.get("result")
    if stream and not cut and not isinstance((d or {}).get("structured_output"), dict):
        info["unread"] = True
        log("verdict=review_stream_unread exit=%d events=%s result_keys=%s" % (p.returncode, names(events), names(d or {})))
    if d is None:
        return None, 0.0, cut or "claude printed no result (exit %d): %s" % (p.returncode, seen["err"] or seen["tail"])
    cost = float(d.get("total_cost_usd") or 0)
    info.update(turns=d.get("num_turns"), out_tokens=(d.get("usage") or {}).get("output_tokens"),
                cost_usd=round(cost, 4))
    if d.get("is_error") or not isinstance(d.get("structured_output"), dict):
        return None, cost, "claude returned no structured result: %s" % str(d.get("result") or d.get("subtype"))[:400]
    return d["structured_output"], cost, None


def ask(repo, prompt, schema, pin, label):
    """claude(), and once more when it did not answer. Returns (parsed or None,
    cost, error, [what each try took])."""
    calls, total, err, stream = [], 0.0, None, stream_wanted()
    for n in (1, 2):
        info = {"part": label, "try": n, "stream": stream}
        parsed, cost, err = claude(repo, prompt, schema, pin[0], pin[1], info)
        total += cost
        info["ok"] = err is None
        calls.append(info)
        spent, stream = info.get("cost_usd", cost), stream and not info.get("unread")
        log("verdict=review_try part=%s try=%d call=%s ok=%s start_s=%s first_s=%s quiet_s=%s secs=%s cost_usd=%s" % (
            label.replace(" ", "_"), n, "stream" if info["stream"] else "json", str(err is None).lower(), *(info.get(k, "-") for k in ("start_s", "first_s", "quiet_s", "secs")),
            "unknown" if spent is None else spent))
        if err is None:
            return parsed, total, None, calls
        log("verdict=review_part_retry part=%s try=%d error=%s" % (label, n, json.dumps(err[:200])))
    return None, total, "%s: %s" % (label, err), calls


# Lines a blocking finding may sit from a changed hunk and still count as the
# change's own (a call site, the line above an edit).
NEAR_CHANGE = 5


def changed_ranges(repo, base, head):
    """{path: [(first, last), ...]} of the lines `head` added or changed
    against `base`, from `git diff -U0`. A pure deletion counts as the line
    it left behind. None when the diff could not be read: demoting against
    an empty map would wave every finding through (land review F1)."""
    out, path = {}, None
    r = subprocess.run(["git", "-C", repo, "diff", "-U0", "--no-color", base, head], capture_output=True, text=True)
    if r.returncode != 0:
        log("verdict=review_outside_diff_unmeasured base=%s head=%s rc=%d" % (base[:12], head[:12], r.returncode))
        return None
    for line in r.stdout.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
        elif line.startswith("@@") and path:
            m = re.search(r"\+(\d+)(?:,(\d+))?", line)
            if m:
                start, n = int(m.group(1)), int(m.group(2) or 1)
                out.setdefault(path, []).append((start, start + max(n, 1) - 1))
    return out


def near_change(ranges, f):
    """True when finding `f` sits on or within NEAR_CHANGE lines of a hunk."""
    try:
        line = int(f["line"])
    except (KeyError, TypeError, ValueError):
        return True  # no usable line, or none at all: do not overrule the reviewer
    return any(a - NEAR_CHANGE <= line <= b + NEAR_CHANGE for a, b in ranges.get(f.get("file", ""), []))


def demote_outside_diff(ranges, cands):
    """AF-1798: an important finding in code this change did not touch is
    pre-existing, whatever the hunter labelled it. Measured 2026-12-11: PR
    #535's land (2 commits, 6 files) was blocked on three findings about
    _nativeConverseStatus in app.js, code its diff never touches. Such a
    finding is still reported, and still opens, but it does not block.
    Returns how many were demoted."""
    if ranges is None:
        return 0  # the diff could not be read: the reviewer's labels stand
    n = 0
    for c in cands:
        if c.get("severity") == "important" and not near_change(ranges, c):
            c["severity"] = "pre-existing"
            c["demoted"] = "outside_diff"
            n += 1
    return n


def hunt_prompt(focus, ctx):
    return (
        "You are reviewing a change to amux before it lands on main. Fresh context: you did not "
        "write it. Your one focus:\n\n" + focus + "\n\n"
        "Report only real defects that this change introduces or exposes, each with a file and "
        "line that exist, the concrete input or state that goes wrong, and the wrong result. "
        "Read the code the diff calls and the code that calls it before claiming anything; do not "
        "guess filenames. Style, naming, comments and refactors are not findings. A bug that was "
        "already there before this change is severity pre-existing. Zero findings is a normal "
        "answer: say \"no issues\" in the summary.\n\n" + ctx)


def vote_prompt(cands, prior, ctx):
    lines = ["You are verifying review findings on a change to amux before it lands. For each "
             "NEW finding, read the code and vote: real (a defect this change introduces, as "
             "described), false_positive (the code does not behave that way), or style (true but "
             "only style, naming or cleanup). For each PRIOR finding, vote fixed (the current code "
             "no longer has it) or still_open. Be strict: a finding you cannot confirm from the "
             "code is a false_positive.", "", "NEW findings:"]
    for c in cands:
        lines.append("- id %s: %s:%s [%s] %s. Failure: %s" % (
            c["id"], c["file"], c["line"], c["severity"], c["title"], c["failure_scenario"]))
    if prior:
        lines += ["", "PRIOR findings (reported in an earlier round, still open):"]
        for c in prior:
            lines.append("- id %s: %s:%s %s. Failure: %s" % (
                c["id"], c["file"], c["line"], c["title"], c["failure_scenario"]))
    return "\n".join(lines) + "\n\n" + ctx


def patches(repo, base, head, paths):
    """{path: its diff text}."""
    if not paths:
        return {}
    text = git(repo, "diff", "--no-color", "--no-ext-diff", "--no-renames", base, head, "--", *paths)
    out = {}
    for piece in re.split(r"(?m)^(?=diff --git )", text):
        m = re.match(r"diff --git a/(.*) b/\1\n", piece)
        if m:
            out[m.group(1)] = piece
    return out


def patch_key(text):
    """A file's change with no line numbers or blob ids, so a rebase keeps it."""
    body = re.sub(r"(?m)^index .*\n", "", text)
    return hashlib.sha1(re.sub(r"(?m)^@@ .*$", "@@", body).encode()).hexdigest()


def moved_since(repo, base, head, prev, paths):
    """The files whose own change differs from the one reviewed at `prev`. Each
    round's head is composed on that day's main, so `git diff prev head` is
    mostly other people's commits: a 5-file change's round 2 read those too
    (12.66 USD and 503 s on 2026-12-25). Compares the two patches instead."""
    prev_base = git(repo, "merge-base", base, prev).strip()
    was = patches(repo, prev_base, prev, [f for f in git(repo, "diff", "--name-only", "--no-renames", prev_base, prev).splitlines() if f])
    now = patches(repo, base, head, paths)
    # A file the change no longer touches moved too: taking it out can be the fix.
    gone = [f for f in was if f not in now and not ignored(f)]
    return [f for f in paths if patch_key(now.get(f, "")) != patch_key(was.get(f, ""))] + gone, prev_base


def context(repo, base, head, files, since, rubric_ref, moved=(), prev_base=""):
    log_text = git(repo, "log", "--format=commit %h%n%B", "%s..%s" % (base, head))
    paths = [f for f in files if not ignored(f)]
    diff = git(repo, "diff", "--stat", "-p", base, head, "--", *paths) if paths else ""
    parts = ["# Commit messages (the author's stated intent)\n" + log_text.strip()]
    if since:
        # Only where main did not touch the file is since..head this change's own.
        own = [f for f in moved if not git(repo, "diff", "--name-only", prev_base, base, "--", f, check=False).strip()]
        inc = git(repo, "diff", since, head, "--", *own, check=False) if own else ""
        both = [f for f in moved if f not in own]
        if both:
            inc += "\n(main also changed these since, so read their part of the whole change: %s)" % ", ".join(both)
        parts.append("# This is review round 2 or 3. Review ONLY what changed since the last "
                     "round (below), in: " + ", ".join(moved) + ". The whole change is given after it for reference; do not "
                     "re-review unchanged code.\n```diff\n" + inc[:MAX_DIFF_CHARS // 2] + "\n```")
    if len(diff) > MAX_DIFF_CHARS:
        diff = diff[:MAX_DIFF_CHARS] + "\n... (diff truncated at %d characters; read the files)" % MAX_DIFF_CHARS
    parts.append("# The change: git diff %s %s\n```diff\n%s\n```" % (base[:12], head[:12], diff))
    rubric = review_md(repo, rubric_ref, paths)
    if rubric:
        parts.append("# REVIEW.md (what counts as a failure here)\n" + rubric)
    return "\n\n".join(parts)


def counted(rounds):
    """The rounds that reviewed the change. One whose every reviewer timed out
    looked at nothing, yet it used to count: the next round then read only what
    had moved since its head and passed a change nobody had reviewed
    (wt-amux-coedit, 2026-12-24). An incremental round counts only when the one
    just before it did, since it starts from that head."""
    out, prev_ok = [], False
    for r in rounds:
        ok = r.get("measured", True) and (r.get("mode") != "incremental" or prev_ok)
        if ok:
            out.append(r)
        prev_ok = ok
    return out


def pin_for(table, tier, model):
    m, e = table[tier]
    return model or m, e


@contextlib.contextmanager
def key_lock(key):
    """One review of a change at a time. A second caller waits, then reuses the
    first one's answer, so a review started at commit time is not paid twice."""
    p = state_path(key) + ".lock"
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        yield


def run(repo, base, head, tier, key, model, rubric_ref):
    t0 = time.time()
    with key_lock(key):
        return _run(repo, base, head, tier, key, model, rubric_ref, t0)


def _run(repo, base, head, tier, key, model, rubric_ref, t0):
    files = [f for f in git(repo, "diff", "--name-only", "--no-renames", base, head).splitlines() if f]
    st = load_state(key)
    done = counted(st["rounds"])
    if len(done) != len(st["rounds"]):
        log("verdict=review_round_not_counted key=%s rounds=%d counted=%d" % (key, len(st["rounds"]), len(done)))
    rnd = len(done) + 1
    prior_open = [f for f in st["findings"].values() if f["status"] == "open"]
    hunt, vote = pin_for(HUNT, tier, model), pin_for(VOTE, tier, model)
    out = {"key": key, "round": rnd, "tier": tier, "files": len(files), "cost_usd": 0.0,
           "waited_s": round(time.time() - t0, 1), "hunter": "%s/%s" % hunt, "verifier": "%s/%s" % vote,
           "calls": [], "measured": True, "errors": [], "new": [], "closed": []}
    reviewable = [f for f in files if not ignored(f)]
    if not reviewable:
        out.update(mode="nothing_to_review")
        return finish(st, out, head, t0)
    since, moved, prev_base = None, [], ""
    prev = done[-1].get("head") if done else None
    if prev and git(repo, "cat-file", "-t", prev, check=False).strip() == "commit":
        moved, prev_base = moved_since(repo, base, head, prev, reviewable)
        # A round read at a lighter tier is not this tier's answer, and one kept
        # before rounds named their tier may have been the lightest.
        if not moved and TIERS.index(done[-1].get("tier", TIERS[0])) >= TIERS.index(tier):
            out.update(mode="reused", round=len(done), reused_from=prev, was=done[-1].get("mode"))
            return finish(st, out, head, t0)
        if moved and rnd <= MAX_ROUNDS:
            since = prev
    ctx = context(repo, base, head, files, since, rubric_ref, moved, prev_base)
    cands, missing = [], 0
    if rnd > MAX_ROUNDS:
        out["mode"] = "capped"
    else:
        out["mode"] = "incremental" if since else "full"
        n = HUNTERS[tier]
        focuses = [FOCUS[0] + "\n\n" + FOCUS[1]] if n == 1 else FOCUS[:n]
        now = patches(repo, base, head, reviewable)
        cache, silent = st.setdefault("parts", {}), st.setdefault("silent", {})

        def hunt_one(k):
            pk = hashlib.sha1("|".join([focuses[k], "%s/%s" % hunt, since or ""] + sorted(
                f + patch_key(now.get(f, "")) for f in reviewable)).encode()).hexdigest()
            if pk in cache:  # answered in a round whose other hunters did not
                return pk, cache[pk], 0.0, None, []
            if silent.get(pk, 0) >= t0:  # asked twice, for nothing, while this call waited for that review
                return pk, None, 0.0, "hunt %d: no answer in the review this one waited for" % (k + 1), []
            return (pk,) + ask(repo, hunt_prompt(focuses[k], ctx), FINDINGS_SCHEMA, hunt, "hunt %d" % (k + 1))
        with concurrent.futures.ThreadPoolExecutor(len(focuses)) as ex:
            results = list(ex.map(hunt_one, range(len(focuses))))
        for pk, parsed, cost, err, calls in results:
            out["cost_usd"] += cost
            out["calls"] += calls
            if err:
                missing += 1
                out["errors"].append(err)
                if calls:
                    silent[pk] = time.time()
                continue
            cache[pk] = parsed
            out.setdefault("summaries", []).append(str(parsed.get("summary", ""))[:600])
            for f in parsed.get("findings", []):
                if ignored(f.get("file", "")):
                    continue
                known = [p for p in st["findings"].values() if same_finding(f, p)]
                dup = [c for c in cands if same_finding(f, c)]
                if not known and not dup:
                    cands.append(dict(f))
    if missing:
        # Silence is no answer. The hunters that did answer are kept in the
        # state, so the next run asks only the rest.
        out["measured"] = False
        out["missing_parts"] = missing
        return finish(st, out, head, t0)
    out["outside_diff"] = demote_outside_diff(changed_ranges(repo, base, head), cands)
    base_id = len(st["findings"])
    for i, c in enumerate(cands):
        c["id"] = "F%d" % (base_id + i + 1)
    votes, need = {}, 0
    if cands or prior_open:
        prompt = vote_prompt(cands, prior_open, ctx)
        need = VOTERS[tier]
        with concurrent.futures.ThreadPoolExecutor(need) as ex:
            results = list(ex.map(lambda v: ask(repo, prompt, VOTE_SCHEMA, vote, "verify %d" % (v + 1)), range(need)))
        for parsed, cost, err, calls in results:
            out["cost_usd"] += cost
            out["calls"] += calls
            if err:
                missing += 1
                out["errors"].append(err)
                continue
            for v in parsed.get("votes", []):
                votes.setdefault(v["id"], []).append(v)
        if missing:
            out["measured"] = False
            out["missing_parts"] = missing
            return finish(st, out, head, t0)
    st.pop("parts", None)
    st.pop("silent", None)
    for c in cands:
        vs = votes.get(c["id"], [])
        # A verifier that answered and skipped this id has not refuted it.
        vs = vs + [{"id": c["id"], "verdict": "real", "why": "no vote; the hunter's report stands"}] * (need - len(vs))
        real = sum(1 for v in vs if v["verdict"] == "real")
        c["votes"] = ["%s: %s" % (v["verdict"], v["why"][:200]) for v in vs]
        if real >= need:
            c.update(status="open", round=rnd)
            st["findings"][c["id"]] = c
            out["new"].append(c)
        else:
            st.setdefault("rejected", []).append({"title": c["title"], "file": c["file"],
                                                  "line": c["line"], "votes": c["votes"], "round": rnd})
    for p in prior_open:
        vs = votes.get(p["id"], [])
        if vs and all(v["verdict"] == "fixed" for v in vs):
            p.update(status="fixed", fixed_round=rnd)
            out["closed"].append(p["id"])
    return finish(st, out, head, t0)


def finish(st, out, head, t0):
    out["secs"] = round(time.time() - t0, 1)
    out["cost_usd"] = round(out["cost_usd"], 4)
    out["cost_unknown"] = sum(1 for c in out.get("calls", []) if c.get("cost_usd", 0) is None)
    if out.get("mode") not in ("nothing_to_review", "reused"):
        st["rounds"].append({"head": head, "at": time.time(), "mode": out.get("mode"), "tier": out["tier"],
                             "new": len(out["new"]), "measured": out["measured"]})
    save_state(st)
    open_ = [f for f in st["findings"].values() if f["status"] == "open"]
    out["open"] = open_
    out["blocking"] = [f for f in open_ if f.get("severity") == "important"]
    if not out["measured"]:
        out["verdict"] = "review_unmeasured"
    elif out["blocking"]:
        out["verdict"] = "review_blocking"
    elif "capped" in (out.get("mode"), out.get("was")):
        out["verdict"] = "review_capped"
    else:
        out["verdict"] = "review_pass"
    log("verdict=%s key=%s round=%d mode=%s new=%d open=%d blocking=%d closed=%d outside_diff=%d cost_usd=%.2f secs=%.0f measured=%s "
        "hunter=%s verifier=%s calls=%d retries=%d waited_s=%s cost_unknown=%d"
        % (out["verdict"], st["key"], out["round"], out.get("mode"), len(out["new"]), len(open_),
           len(out["blocking"]), len(out["closed"]), out.get("outside_diff", 0), out["cost_usd"], out["secs"],
           str(out["measured"]).lower(), out.get("hunter"), out.get("verifier"),
           len(out.get("calls", [])), sum(1 for c in out.get("calls", []) if not c.get("ok")), out.get("waited_s", 0), out["cost_unknown"]))
    return out


def resolve(key, fid, reason):
    st = load_state(key)
    f = st["findings"].get(fid)
    if not f:
        raise SystemExit("no finding %s for %s (open: %s)" % (
            fid, key, ", ".join(k for k, v in st["findings"].items() if v["status"] == "open") or "none"))
    f.update(status="resolved", reason=reason, resolved_at=time.time())
    save_state(st)
    log("verdict=review_resolved key=%s id=%s reason=%s" % (key, fid, json.dumps(reason)))


def render(out):
    lines = []
    mode = out.get("mode")
    if mode == "capped":
        lines.append("review: round %d. Three rounds are done, so it no longer hunts. Re-evaluate the "
                     "approach rather than patching finding by finding." % out["round"])
    elif mode == "reused":
        lines.append("review: this change is the same as in round %d (%s), so that answer stands" % (
            out["round"], out["reused_from"][:12]))
    elif mode == "nothing_to_review":
        lines.append("review: nothing reviewable changed (only ignored paths)")
    else:
        lines.append("review: round %d (%s, %s tier), %d new, %d closed as fixed, $%.2f%s, %.0fs"
                     % (out["round"], mode, out["tier"], len(out["new"]), len(out["closed"]),
                        out["cost_usd"], " and %d tries of unknown cost" % out["cost_unknown"] if out.get("cost_unknown") else "",
                        out["secs"]))
    for e in out["errors"]:
        lines.append("  UNMEASURED  %s" % e)
    if not out["measured"]:
        lines.append("  The review did not finish; the change is not at fault. Land again: only the hunters "
                     "with no answer are asked again.")
    for f in out["open"]:
        lines.append("  %s %-12s %s:%s %s\n      %s" % (f["id"], f["severity"], f["file"], f["line"],
                                                       f["title"], f["failure_scenario"]))
    if out["blocking"]:
        lines.append("  Fix each important finding, or close it with a reason:\n"
                     "    scripts/land_gate.py --resolve <id> \"<why it is not a bug>\"")
    if not out["open"] and out["measured"]:
        lines.append("  no open findings")
    lines.append("verdict=%s" % out["verdict"])
    return "\n".join(lines)


def change_tier(repo, base, head):
    """The tier land_gate.py gives this change."""
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import land_gate
    files = [f for f in git(repo, "diff", "--name-only", base, head).splitlines() if f]
    lines = sum(int(x) for l in git(repo, "diff", "--numstat", base, head).splitlines()
                for x in l.split()[:2] if x.isdigit())
    return land_gate.tier_for(land_gate.load_tiers(repo)[0], files, lines)


def start_ahead(repo, base, head, rubric_ref, tier, key, model):
    """Review `head` in a process of its own, which outlives the caller, so the
    land gate finds the answer or waits for it. It reads its own clean checkout:
    the caller's may hold other work, and changes while the review runs. The
    scripts are copied beside it, since the caller may delete its copy."""
    d = tempfile.mkdtemp(prefix="amux-land-review-")
    shutil.copy(os.path.abspath(__file__), os.path.join(d, "land_review.py"))
    subprocess.Popen([sys.executable, os.path.join(d, "land_review.py"), "--ahead-in", d, "--repo", os.path.abspath(repo),
                      "--base", base, "--head", head, "--rubric-ref", rubric_ref, "--tier", tier, "--key", key,
                      "--model", model], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                     stderr=subprocess.DEVNULL, start_new_session=True)
    log("verdict=review_started_ahead key=%s head=%s tier=%s" % (key, head[:12], tier))


def run_ahead(d, a, base, head, key):
    """The process start_ahead() started. It removes only what that made."""
    tree = os.path.join(d, "tree")
    try:
        # The lock first, so a gate that arrives during the checkout waits for this review.
        with key_lock(key):
            git(a.repo, "worktree", "add", "-q", "--detach", tree, head)
            _run(tree, base, head, a.tier, key, a.model, a.rubric_ref, time.time())
    except Exception as e:  # the gate reviews the change itself
        log("verdict=review_ahead_failed key=%s head=%s error=%s" % (key, head[:12], json.dumps(str(e)[:200])))
    finally:
        git(a.repo, "worktree", "remove", "--force", tree, check=False)
        shutil.rmtree(d, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", default=".")
    ap.add_argument("--base")
    ap.add_argument("--head", default="HEAD")
    ap.add_argument("--rubric-ref", default="origin/main")
    ap.add_argument("--tier", choices=list(HUNTERS), default="standard")
    ap.add_argument("--ahead", action="store_true",
                    help="review in the background at the change's own tier; the land waits for it and reuses it")
    ap.add_argument("--ahead-in", help=argparse.SUPPRESS)
    ap.add_argument("--key")
    ap.add_argument("--model", default=os.environ.get("AMUX_LAND_REVIEW_MODEL", ""))
    ap.add_argument("--resolve", nargs=2, metavar=("ID", "REASON"))
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args()
    head = git(a.repo, "rev-parse", a.head).strip()
    base = a.base or git(a.repo, "merge-base", "origin/main", head).strip()
    key = a.key or change_key(a.repo, base, head)
    if a.resolve:
        resolve(key, *a.resolve)
        return 0
    if a.ahead_in:
        run_ahead(a.ahead_in, a, base, head, key)
        return 0
    if a.ahead:
        tier = change_tier(a.repo, base, head)
        start_ahead(a.repo, base, head, a.rubric_ref, tier, key, a.model)
        print("review started for %s (%s tier); the land reuses its answer" % (head[:12], tier))
        return 0
    out = run(a.repo, base, head, a.tier, key, a.model, a.rubric_ref)
    print(json.dumps(out, indent=1) if a.json else render(out))
    return {"review_pass": 0, "review_capped": 0, "review_blocking": 1}.get(out["verdict"], 2)


if __name__ == "__main__":
    sys.exit(main())
