#!/usr/bin/env python3
"""Check a change on main-plus-the-change BEFORE it lands, and record a receipt.

amux checks after the fact: CI runs once a commit is already on main, and a red
main holds every lane's deploy. Two days to 2026-10-27 held 30 red `rust` runs.
The Rust failures were all sub-second contract tests (route_table,
timestamp_units_declared, system_jobs) and the e2e failures one spec at a time.
Both are cheap to catch before the push, on the composed tree, which is what a
merge queue buys.

    scripts/land_gate.py                       # gate HEAD against origin/main
    scripts/land_gate.py --resolve F2 "why"     # close a review finding with a reason
    scripts/land_gate.py --pre-push --remote R --local L   # what .git/hooks/pre-push runs

Legs, in order, each with a computed verdict:
  owner    a change to an [owner] path in scripts/review-tiers.txt needs the
           owner's approval of that exact diff (patch-id). The gate files the
           ask; he approves at #land-approve=<patch-id> in the dashboard.
  revert   every commit touching an [owner] or [deep] path, or a migration,
           carries `Revert: <how>`, because `git revert` alone does not undo a
           workflow, an installer or a schema.
  rust     cargo nextest on the composed tree: the unit tests of every changed
           module plus every integration test of a changed crate.
  e2e      the Playwright specs scripts/ci-affected.mjs selects, desktop and
           mobile, built from the composed tree.
  push_hooks  the pushed-commit checks scripts/git-hooks/pre-push runs
           (spa-gates suites, harness guard, checks.yml script tests), from
           the composed tree's hook, so a gate pass is not refused at the push.
  review   scripts/land_review.py, at the change's tier.

A test that fails, passes on one rerun, is flaky and does not block. A test
that also fails on origin/main is inherited and does not block. Either is
named in the receipt.

Receipt: ~/.amux/land-gate/receipts/<patch-id>.json, keyed by the patch-ids of
the change's commits, which survive a clean rebase. The pre-push hook refuses
an agent's push of commits no passing receipt covers (AMUX_LAND_GATE_REQUIRED=0
turns that off; AMUX_SKIP_LAND_GATE=1 with AMUX_SKIP_LAND_GATE_REASON skips it
once, logged). Log: ~/.amux/logs/land-gate.log.
"""
import argparse, collections, contextlib, fcntl, fnmatch, glob, hashlib, json, os, random, re, shutil, socket, ssl, subprocess, sys, tempfile, threading, time
import urllib.parse, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
HOME = os.path.expanduser(os.environ.get("AMUX_LAND_GATE_HOME", "~/.amux/land-gate"))
LOG = os.path.expanduser("~/.amux/logs/land-gate.log")
RECEIPT_TTL_S = 14 * 86400
RECEIPT_REUSE_LOOK_S = 86400   # how old a receipt may be and still be named in the log as too old to reuse
MAX_LOCAL_SPECS = int(os.environ.get("AMUX_LAND_GATE_MAX_SPECS", "12"))
# 5400, measured (GitHub #526): a full amux-server leg took 4087s on this
# host while it was strained, so 2400 read rust_unmeasured on changes that
# would have passed. A leg that finishes sooner is unaffected.
RUST_TIMEOUT_S = int(os.environ.get("AMUX_LAND_GATE_RUST_TIMEOUT_S", "5400"))
# How long a build may stand in the machine's build line before its leg gives up.
TURN_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_TURN_WAIT_S", "7200"))
TURN_ENV = "AMUX_CARGO_TURN_FILE"
E2E_TIMEOUT_S = int(os.environ.get("AMUX_LAND_GATE_E2E_TIMEOUT_S", "2400"))
MIGRATIONS = "crates/amux-server/migrations/"
SMOKE_FALLBACK = ["worker-toolbar-boot.spec.ts", "settings-layout.spec.ts"]


def start_meter():
    """What each leg uses (scripts/land_usage.py). A record: without it the gate runs the same."""
    try:
        import land_usage
        return land_usage.Meter().start()
    except Exception as e:
        log("verdict=land_usage_unmeasured why=%s" % str(e)[:200])
        return None


METER = None  # set by gate()


@contextlib.contextmanager
def metered(name):
    if METER is None:
        yield
        return
    # A rerun of a few failures must not replace the numbers of the real run.
    with METER.leg(name + "_again" if name in METER.legs else name):
        yield


def record_usage(legs):
    """Put each leg's use on it, and the Rust leg's build and test apart."""
    if METER is None:
        return
    METER.stop()
    for name in sorted(METER.legs):
        leg, _, part = name.partition(".")
        if leg not in legs or str(legs[leg].get("verdict", "")).endswith(("_skipped", "_none", "_not_affected", "_not_needed")):
            continue
        u = METER.usage(name)
        if part:
            u.pop("samples", None)  # the leg's own points cover it
            legs[leg].setdefault("steps", {})[part] = u
        else:
            legs[leg]["usage"] = u


def sh_from_turn(cmd, cwd, env, timeout):
    """`sh` for a safe-cargo build: `timeout` counts from when the build gets its
    turn, and the wait for one has its own limit.

    On 2026-12-23 a gate's own e2e server build held the target folder for 4805 s,
    so its Rust run had 18 of its 90 minutes, read rust_unmeasured, and threw away
    a five-hour place in line. 6 of the 89 Rust legs in the three days before
    ended at the time limit."""
    turn = env[TURN_ENV]
    if os.path.exists(turn):
        os.unlink(turn)
    t0 = time.time()
    p = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    began = None
    while True:
        try:
            out, err = p.communicate(timeout=min(5, timeout))
            break
        except subprocess.TimeoutExpired:
            now = time.time()
            if began is None and os.path.exists(turn):
                began = os.path.getmtime(turn)
            if (now - t0 <= TURN_WAIT_S) if began is None else (now - began <= timeout):
                continue
            p.kill()
            p.wait()
            e = subprocess.TimeoutExpired(cmd, timeout)
            e.waited_s, e.got_turn = round((began or now) - t0), began is not None
            log("verdict=%s waited_s=%d limit_s=%d" % (
                "gate_build_ran_out" if e.got_turn else "gate_build_no_turn", e.waited_s,
                timeout if e.got_turn else TURN_WAIT_S))
            raise e
    return subprocess.CompletedProcess(cmd, p.returncode, out, err)


def ran_out(e, timeout, note=""):
    """What a Rust run that hit a limit says: its own time, or the build line's."""
    if getattr(e, "got_turn", None) is False:
        return "nextest got no build turn in %ds%s" % (e.waited_s, note)
    waited = getattr(e, "waited_s", 0)
    return "nextest did not finish in %ds%s%s" % (
        timeout, " of its own turn, after waiting %ds for it" % waited if waited >= 30 else "", note)


def sh(cmd, cwd=None, env=None, timeout=600, check=False):
    if (env or {}).get(TURN_ENV):
        return sh_from_turn(cmd, cwd, env, timeout)
    r = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    if check and r.returncode != 0:
        raise RuntimeError("%s: %s" % (" ".join(cmd[:4]), (r.stderr or r.stdout).strip()[-400:]))
    return r


def git(repo, *a, check=True, timeout=120):
    return sh(["git", "-C", repo, *a], timeout=timeout, check=check).stdout


def log(line):
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a") as f:
        f.write("%s land_gate %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%S"), line))


def lane():
    for k in ("AMUX_SESSION", "AMUX_WORKER", "AMUX_ISOLATED_WORKER"):
        if os.environ.get(k, "").strip():
            return os.environ[k].strip()
    return ""


def patch_id(repo, *diff_args):
    d = git(repo, "diff", *diff_args, check=False)
    if not d.strip():
        return ""
    r = subprocess.run(["git", "-C", repo, "patch-id", "--stable"], input=d, capture_output=True, text=True)
    return (r.stdout.split() or [""])[0]


def commit_patch_ids(repo, base, head):
    out = {}
    for c in git(repo, "rev-list", "--reverse", "--no-merges", "%s..%s" % (base, head)).split():
        show = subprocess.run(["git", "-C", repo, "show", "--format=", c], capture_output=True, text=True)
        r = subprocess.run(["git", "-C", repo, "patch-id", "--stable"], input=show.stdout,
                           capture_output=True, text=True)
        pid = (r.stdout.split() or [""])[0]
        out[c] = pid or "empty:" + git(repo, "rev-parse", c + "^{tree}").strip()
    return out


# ---------- generated files ----------
#
# .amux/land.conf names files that are rendered from others (landRegenerable), what they are rendered
# from (landRegenerateInput) and how (landRegenerate). `amux land` replays a commit that conflicts in
# those files alone, keeps main's copy of them, and renders them again on the result. Without the same
# here, the gate refused such a change as a conflict, and the push refused it for want of a receipt:
# the commit no longer had the patch-id that was gated. A real change passed twice on 2026-12-25 and
# went back both times.

def regen_conf(repo, rev):
    """{"globs", "inputs", "cmds"} from the .amux/land.conf at `rev`; every list is empty without one."""
    def get(key):
        out = sh(["git", "-C", repo, "config", "--blob", rev + ":.amux/land.conf", "--get-all", "amux." + key], timeout=30)
        return [l for l in out.stdout.splitlines() if l.strip()] if out.returncode == 0 else []
    c = {"globs": get("landRegenerable"), "inputs": get("landRegenerateInput"), "cmds": get("landRegenerate")}
    return c if c["globs"] and c["cmds"] else {"globs": [], "inputs": [], "cmds": []}


def is_generated(path, conf):
    return any(fnmatch.fnmatchcase(path, g) for g in conf["globs"])


def written_patch_ids(repo, commits, conf):
    """{commit: the patch-id of what it changes besides generated files}; "" when that is nothing."""
    out = {}
    for c in commits:
        show = subprocess.run(["git", "-C", repo, "show", "--format=", c, "--", ".", *[":(exclude)" + g for g in conf["globs"]]],
                              capture_output=True).stdout
        r = subprocess.run(["git", "-C", repo, "patch-id", "--stable"], input=show, capture_output=True)
        pid = (r.stdout.split() or [b""])[0].decode()
        out[c] = "written:" + pid if pid else ""
    return out


def render_generated(repo, rev, conf):
    """({path: bytes}, "") as the declared commands render `rev`, or (None, why). They run in a plain
    copy of the declared inputs, as amux land runs them, so a checkout is never written to."""
    top = os.path.dirname(git(repo, "rev-parse", "--path-format=absolute", "--git-common-dir").strip())
    with tempfile.TemporaryDirectory(prefix="land-gate-render.") as d:
        have = [i for i in conf["inputs"] if git(repo, "ls-tree", "--name-only", rev, "--", i, check=False).strip()]
        r = subprocess.run(["bash", "-o", "pipefail", "-c", 'r=$1 v=$2 d=$3; shift 3; git -C "$r" archive "$v" -- "$@" | tar -x -C "$d"', "-",
                            repo, rev, d, *have], capture_output=True, text=True, timeout=300)
        if r.returncode:
            return None, "could not copy the inputs: " + r.stderr.strip()[-200:]
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        for cmd in conf["cmds"]:
            cmd = cmd.split(" :: ", 1)[1] if re.match(r"^(chain|inputs)=.* :: ", cmd) else cmd
            try:
                r = subprocess.run(["bash", "-c", cmd], cwd=d, env=dict(env, AMUX_LAND_REPO=top, AMUX_LAND_TREE=d),
                                   capture_output=True, text=True, timeout=300)
            except subprocess.TimeoutExpired:
                return None, "`%s` ran out of time" % cmd[:80]
            if r.returncode:
                return None, "`%s` exited %d: %s" % (cmd[:80], r.returncode, (r.stderr or r.stdout).strip()[-300:])
        out = {}
        for dp, dirs, fs in os.walk(d):
            dirs[:] = [x for x in dirs if not os.path.islink(os.path.join(dp, x))]
            for f in fs:
                p = os.path.relpath(os.path.join(dp, f), d)
                if is_generated(p, conf):
                    with open(os.path.join(dp, f), "rb") as fh:
                        out[p] = fh.read()
        return out, ""


def stale_generated(repo, rev, conf):
    """([paths whose committed copy at `rev` is not what its source renders], "") or (None, why)."""
    out, why = render_generated(repo, rev, conf)
    if out is None:
        return None, why
    return sorted(p for p, b in out.items()
                  if subprocess.run(["git", "-C", repo, "show", "%s:%s" % (rev, p)], capture_output=True).stdout != b), ""


# ---------- tiers ----------

def glob_re(g):
    out, i = "", 0
    while i < len(g):
        if g.startswith("**/", i):
            out += "(?:.*/)?"; i += 3
        elif g.startswith("**", i):
            out += ".*"; i += 2
        elif g[i] == "*":
            out += "[^/]*"; i += 1
        elif g[i] == "?":
            out += "[^/]"; i += 1
        else:
            out += re.escape(g[i]); i += 1
    return re.compile("^" + out + "$")


def parse_tiers(text):
    tiers, cur = {"owner": [], "deep": []}, None
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        m = re.match(r"^\[(\w+)\]$", line)
        if m:
            cur = m.group(1)
            tiers.setdefault(cur, [])
        elif cur:
            tiers[cur].append(glob_re(line))
    return tiers


def load_tiers(repo):
    """From origin/main, so the change under review cannot lower its own tier.
    Before this file has ever landed, the change's own copy is the only one."""
    text = git(repo, "show", "origin/main:scripts/review-tiers.txt", check=False)
    src = "origin/main"
    if not text:
        text = open(os.path.join(HERE, "review-tiers.txt")).read() if os.path.exists(
            os.path.join(HERE, "review-tiers.txt")) else ""
        src = "this change (not on origin/main yet)"
    return parse_tiers(text), src


def in_tier(tiers, name, path):
    return any(r.match(path) for r in tiers.get(name, []))


def tier_for(tiers, files, lines_changed):
    if any(in_tier(tiers, "owner", f) or in_tier(tiers, "deep", f) for f in files):
        return "deep"
    return "quick" if lines_changed < 80 and len(files) <= 3 else "standard"


# ---------- owner approvals (server: /api/land/approvals) ----------

def api_base():
    try:
        with open(os.path.expanduser("~/.amux/endpoint.json")) as f:
            ep = json.load(f)
        return (ep.get("url") or "https://localhost:%s" % ep.get("canonical_port", 8824)).rstrip("/")
    except (OSError, ValueError):
        return (os.environ.get("AMUX_URL") or "https://localhost:8824").rstrip("/")


def api(method, path, body=None):
    ctx = ssl.create_default_context()
    ctx.check_hostname, ctx.verify_mode = False, ssl.CERT_NONE
    headers = {"Content-Type": "application/json"}
    if lane():
        headers["X-Amux-Session"] = lane()
    req = urllib.request.Request(api_base() + path, method=method, headers=headers,
                                 data=json.dumps(body).encode() if body is not None else None)
    try:
        with urllib.request.urlopen(req, context=ctx, timeout=20) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        try:
            return e.code, json.loads(e.read() or b"{}")
        except ValueError:
            return e.code, {}
    except (OSError, ValueError) as e:
        return 0, {"error": str(e)}


# Owner approval of [owner]-tier diffs is on unless the owner turns it off.
# Ethan, 2026-11-13: "I dont want to approve PRs, thats not the purpose of
# amux", and "maybe you make that a group wide thing or even global wide".
# AMUX_LAND_OWNER_APPROVAL=0 in the Scope tab at global or group level turns
# it off. Only those two layers count: a worker may write its own worker layer
# and its own shell, so a value there would let it waive its own gate. Off
# covers every [owner] file (owner, 2026-12-25: "this workspace auto approve
# all"); boundaries.toml and its guard were an exception until then. Landing them
# does not put them in force here: the installed copies are the owner's to install.
OWNER_APPROVAL_KEY = "AMUX_LAND_OWNER_APPROVAL"
# From the account, never from $HOME or another variable: a worker sets its own
# environment, and a redirected home would let it write the "global" file
# itself (land review F1).
import pwd
SCOPE_HOME = os.path.join(pwd.getpwuid(os.getuid()).pw_dir, ".amux")
_OFF = ("0", "false", "off", "no")


def _env_value(path, key):
    try:
        lines = open(path).read().splitlines()
    except OSError:
        return None
    val = None
    for l in lines:
        l = l.strip()
        if l.startswith("export "):
            l = l[len("export "):].strip()
        if l.startswith(key + "="):
            val = l[len(key) + 1:].strip().strip("'\"")
    return val


def owner_approval_setting(worker):
    """(required, where it was decided). Worker, then group, then workspace
    (owner, 2026-12-24 15:51: "Land approvals should be configured
    workspace/group/worker level"). A worker's own scope can only REQUIRE
    approval: a lane can write its own scope, so a worker-level off would be a
    lane waiving its own owner gate, and it is logged and ignored. When the
    worker's groups disagree, required wins."""
    home = SCOPE_HOME
    groups = []
    if worker:
        wv = _env_value(os.path.join(home, "sessions", worker + ".env"), OWNER_APPROVAL_KEY)
        if wv not in (None, ""):
            if wv.lower() not in _OFF:
                return True, "worker:" + worker
            log("verdict=owner_approval_worker_off_ignored lane=%s value=%s" % (worker, wv))
        code, body = api("GET", "/api/scope?level=worker&name=" + urllib.parse.quote(worker))
        groups = (body.get("groups") or []) if code == 200 else []
    gv = {g: _env_value(os.path.join(home, "env", g + ".env"), OWNER_APPROVAL_KEY) for g in groups}
    gv = {g: v for g, v in gv.items() if v not in (None, "")}
    if gv:
        on = [g for g, v in gv.items() if v.lower() not in _OFF]
        if on:
            return True, "group:" + on[0]
        return False, "group:" + sorted(gv)[0]
    v = _env_value(os.path.join(home, "amux.env"), OWNER_APPROVAL_KEY)
    if v not in (None, ""):
        return v.lower() not in _OFF, "global"
    return True, "default"


def owner_leg(repo, base, head, tiers, request=True):
    files = [f for f in git(repo, "diff", "--name-only", base, head).splitlines() if in_tier(tiers, "owner", f)]
    if not files:
        return {"verdict": "owner_not_needed"}
    required, source = owner_approval_setting(lane())
    if not required:
        log("verdict=owner_approval_off source=%s waived=%s lane=%s" % (source, ",".join(files), lane() or "human"))
        return {"verdict": "owner_not_required", "source": source, "waived": files}
    pid = patch_id(repo, base, head, "--", *files)
    code, body = api("GET", "/api/land/approvals?patch_id=" + pid)
    if code == 200 and body.get("approved"):
        return {"verdict": "owner_approved", "patch_id": pid, "files": files,
                "approved_at": body.get("approved_at"), "by": body.get("by")}
    if code != 200:
        return {"verdict": "owner_unmeasured", "patch_id": pid, "files": files,
                "detail": "GET /api/land/approvals answered %s %s" % (code, body.get("error", ""))}
    out = {"verdict": "owner_pending", "patch_id": pid, "files": files}
    if request:
        stat = git(repo, "diff", "--stat", base, head, "--", *files)
        subj = git(repo, "log", "--format=%s", "%s..%s" % (base, head)).splitlines()
        c2, b2 = api("POST", "/api/land/approvals/request", {
            "patch_id": pid, "files": files, "diffstat": stat[-3000:], "subjects": subj[:20],
            "head": head, "lane": lane()})
        out["request"] = {"code": c2, "card": b2.get("card"), "link": b2.get("link"), "error": b2.get("error")}
    return out


# ---------- revert trailers ----------

def revert_blocks_first(legs):
    """The reason to skip the slow legs, or None. A missing `Revert:` trailer
    blocks the land whatever the tests say, and it was reported only after
    them: AF-1521's sixth attempt ran 1145 s of Rust, e2e and review before
    `blocked_by: revert` (12-01, AF-1537). An owner approval still pending is
    not a reason: the tests are done by the time the owner approves."""
    if (legs.get("revert") or {}).get("verdict") == "revert_missing":
        return "skipped: a missing Revert: trailer blocks this land whatever the tests say; add it and run again"
    if (legs.get("opportunity") or {}).get("verdict") in ("opportunity_refused", "opportunity_unmeasured"):
        return "skipped: this pipeline work changes tests in a way its rules refuse; see the opportunity lines"
    return None


def revert_leg(repo, base, head, tiers):
    missing = []
    for c in git(repo, "rev-list", "--no-merges", "%s..%s" % (base, head)).split():
        files = git(repo, "show", "--name-only", "--format=", c).split()
        hit = [f for f in files if f.startswith(MIGRATIONS) or in_tier(tiers, "owner", f) or in_tier(tiers, "deep", f)]
        if not hit:
            continue
        msg = git(repo, "show", "-s", "--format=%B", c)
        if re.search(r"^Revert:\s*\S", msg, re.M | re.I) or "This reverts commit" in msg:
            continue
        missing.append({"commit": c[:12], "subject": msg.splitlines()[0] if msg else "", "files": hit[:5]})
    return {"verdict": "revert_missing" if missing else "revert_ok", "missing": missing}


# ---------- work started from a pipeline opportunity ----------

def opportunity_leg(repo, base, head):
    """Refuse a worker that was started to cut CI/CD time and does it by removing, skipping or
    weakening a test (MSG-166909). None for every other lane: the server's record of what it
    started names the workers. The rule is cicd_opportunities.check_change."""
    path = os.path.expanduser("~/.amux/cicd-audit/opportunity-state.json")
    who = lane()
    if not who or not os.path.exists(path):
        return None
    try:
        with open(path) as f:
            items = json.load(f).get("items") or {}
        mine = [i for i, v in items.items() if (v.get("work") or {}).get("worker") == who]
        if not mine:
            return None
        import cicd_opportunities
        found = cicd_opportunities.check_change(git(repo, "diff", "-M", "%s...%s" % (base, head)), git(repo, "log", "--format=%B", "%s..%s" % (base, head)))
    except Exception as e:  # this lane's rule could not be read, which is not a pass
        return {"verdict": "opportunity_unmeasured", "why": "%s: %s" % (type(e).__name__, str(e)[:200])}
    log("verdict=%s lane=%s opportunity=%s findings=%d" % ("opportunity_refused" if found else "opportunity_ok", who, ",".join(mine), len(found)))
    return {"verdict": "opportunity_refused" if found else "opportunity_ok", "opportunity": mine, "findings": found}


# ---------- the composed tree ----------

def gate_tree(name, suffix=""):
    # AMUX_LAND_GATE_TREES: a runner keeps its checkouts on the warm volume, beside the target.
    # Written again by every new pod, each source had a new mtime and cargo compiled the whole
    # workspace for a one-line change (12-25).
    return os.path.join(os.path.expanduser(os.environ.get("AMUX_LAND_GATE_TREES") or "~/.amux/tmp/land-gate"), re.sub(r"[^\w.-]", "_", name or "human") + suffix)


_held = []  # open lock files: a gate holds its checkout until its process ends


def claim_tree(name):
    """The checkout name this gate alone uses: the lane's own, or a numbered one
    while another gate of the lane is running. Two gates of one lane shared a
    checkout, and the second reset it under the first: on 2026-12-18 a TLS
    change's tests ran in a tree that held a gateway change instead. That read
    rust_unmeasured; a filter both trees could run would have passed untested
    code. A numbered checkout builds cold, which costs time and no more."""
    for n in range(1, 10):
        claimed = name if n == 1 else "%s-%d" % (name or "human", n)
        path = gate_tree(claimed) + ".lock"
        os.makedirs(os.path.dirname(path), exist_ok=True)
        f = open(path, "w")
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            f.close()
            continue
        _held.append(f)
        if n > 1:
            log("verdict=land_gate_second_tree tree=%s" % claimed)
        return claimed
    raise RuntimeError("nine gates of %s are running; wait for one to end" % (name or "human"))


def is_sparse(tree):
    """Whether this checkout leaves part of the repository out."""
    return sh(["git", "-C", tree, "config", "--type=bool", "--get", "core.sparseCheckout"]).stdout.strip() == "true"


def need_whole(tree):
    """An error where files are left out: a leg that picks tests by reading the tree would find fewer, or
    none, and none reads as "not affected", which is a pass."""
    if is_sparse(tree):
        raise RuntimeError("%s is a sparse checkout, so the tests a change affects cannot be picked in it" % tree)


def checkout(repo, tree, ref):
    if not os.path.isdir(os.path.join(tree, ".git")) and not os.path.isfile(os.path.join(tree, ".git")):
        os.makedirs(os.path.dirname(tree), exist_ok=True)
        # -f: a cleanup that deleted this folder left git's registration of it
        # behind, and a plain add refused ("missing but already registered
        # worktree"), so the gate errored before checking anything
        # (2026-10-28). -f overrides only for this path.
        listed = sh(["git", "-C", repo, "worktree", "list", "--porcelain"]).stdout
        if ("worktree " + os.path.realpath(tree)) in listed or ("worktree " + tree) in listed:
            print("land gate: its scratch checkout %s had been deleted; re-created it" % tree, file=sys.stderr)
        git(repo, "worktree", "add", "-f", "-q", "--detach", tree, ref, timeout=600)
    git(tree, "reset", "-q", "--hard", ref, timeout=600)
    if is_sparse(tree):
        # `worktree add` copies the sparse patterns of the lane's checkout. On 2026-12-26 a
        # lane without crates/ and e2e/ got a gate tree without them, and the gate read
        # rust_not_affected for a change that selects Rust tests.
        git(tree, "sparse-checkout", "disable", timeout=600)
        git(tree, "reset", "-q", "--hard", ref, timeout=600)
        log("verdict=land_gate_tree_unsparsed tree=%s" % os.path.basename(tree))
    git(tree, "clean", "-fdq", "-e", "node_modules", "-e", "target", timeout=600)


def clear_unfinished(tree):
    """Drop what a gate killed while composing left in its checkout. `reset
    --hard` clears a stopped cherry-pick only when it was of one commit: of
    several, git keeps .git/sequencer, and every later pick there answers "a
    cherry-pick or revert is already in progress". On 2026-12-25 that was
    reported as a conflict of a 13-commit change that rebases cleanly. A git
    killed mid-write also leaves its lock file, which fails the reset itself.
    The caller has claimed the tree and compose's git holds the claim too
    (its inherited lock), so nothing alive owns what this removes."""
    if not os.path.exists(os.path.join(tree, ".git")):
        return []
    gd = git(tree, "rev-parse", "--absolute-git-dir").strip()
    found = [n for n in ("index.lock", "HEAD.lock", "CHERRY_PICK_HEAD", "sequencer") if os.path.exists(os.path.join(gd, n))]
    for n in found:
        if n.endswith(".lock"):
            os.unlink(os.path.join(gd, n))
    if "sequencer" in found or "CHERRY_PICK_HEAD" in found:
        sh(["git", "-C", tree, "cherry-pick", "--quit"])
        left = os.path.join(gd, "sequencer")
        if os.path.isdir(left):  # a folder killed before it was filled is not one --quit knows
            shutil.rmtree(left)
    if found:
        log("verdict=land_gate_compose_cleared left=%s tree=%s lane=%s" % (",".join(found), os.path.basename(tree), lane() or "human"))
    return found


def compose(repo, tree, base, head, main):
    """origin/main with the change's commits replayed on it, hooks off. The
    result's commits are new; their trees are what lands."""
    clear_unfinished(tree)
    if sh(["git", "-C", repo, "merge-base", "--is-ancestor", main, head]).returncode == 0:
        # Straight to head: by way of main, a file the last check left as it is in head was
        # written twice, and its new mtime made cargo compile it again.
        checkout(repo, tree, head)
        return head
    checkout(repo, tree, main)
    # Replay as `git rebase` does, which is how amux land itself replays: a
    # commit whose patch is already on main (landed under another sha, by a
    # batch or an earlier land of the same work) is dropped. A plain range
    # cherry-pick re-applied those and refused the land as "does not apply"
    # after hours in line, though the land's own rebase applies it cleanly
    # (set and forget, Stage 3 B).
    mine = set(git(repo, "rev-list", "--no-merges", "%s..%s" % (base, head)).split())
    picks = [c for c in git(repo, "rev-list", "--reverse", "--right-only", "--cherry-pick", "--no-merges",
                            "%s...%s" % (main, head)).split() if c in mine]
    if len(picks) < len(mine):
        log("verdict=land_gate_compose_dropped_upstream dropped=%d kept=%d main=%s lane=%s" % (
            len(mine) - len(picks), len(picks), main[:12], lane() or "human"))
    if not picks:
        return git(tree, "rev-parse", "HEAD").strip()

    def replay(*a):
        """One git command of the replay. It inherits this gate's claim on the tree: one that
        outlives a killed gate keeps the tree claimed, so the next gate takes another. No
        background maintenance, which would inherit it too; and git's own words, read below."""
        cmd = ["git", "-C", tree, "-c", "core.hooksPath=/dev/null", "-c", "core.editor=true", "-c", "gc.auto=0",
               "-c", "maintenance.auto=false", *a]
        try:
            return subprocess.run(cmd, capture_output=True, text=True, timeout=600, pass_fds=[f.fileno() for f in _held],
                                  env=dict(os.environ, LC_ALL="C"))
        except subprocess.TimeoutExpired:
            return subprocess.CompletedProcess(cmd, -1, "", "the replay did not end in 600 s")

    def under_way(what):
        return os.path.exists(os.path.join(git(tree, "rev-parse", "--absolute-git-dir").strip(), what))
    r = replay("cherry-pick", "--allow-empty", "--keep-redundant-commits", *picks)
    conf, kept, turns = regen_conf(repo, main), set(), 0
    while r.returncode != 0:
        turns += 1
        files = [f for f in git(tree, "diff", "--name-only", "--diff-filter=U", check=False).splitlines() if f]
        if r.returncode > 0 and files and all(is_generated(f, conf) for f in files) and turns <= len(picks):
            # Main's copy for now, as amux land's replay keeps; rendered from the whole result below.
            for f in files:
                if sh(["git", "-C", tree, "checkout", "--ours", "--", f]).returncode:
                    sh(["git", "-C", tree, "rm", "-q", "--cached", "--", f])
                else:
                    git(tree, "add", "--", f)
            kept |= set(files)
            r = replay("cherry-pick", "--continue")
            if r.returncode > 0 and not git(tree, "diff", "--name-only", "--diff-filter=U", check=False).strip() \
                    and under_way("CHERRY_PICK_HEAD"):
                # Nothing else was in that commit, so git asks whether to keep it empty.
                r = replay("commit", "-q", "--allow-empty", "--no-edit")
                if r.returncode == 0 and under_way("sequencer"):  # else that was the last one
                    r = replay("cherry-pick", "--continue")
            continue
        # Only a commit git tried to apply and could not is the change's conflict.
        if r.returncode < 0 or "could not apply" not in r.stderr:
            why = (r.stderr or r.stdout)[-600:]
            clear_unfinished(tree)
            log("verdict=land_gate_compose_unfinished rc=%d main=%s lane=%s error=%s" % (
                r.returncode, main[:12], lane() or "human", json.dumps(why[-300:])))
            raise RuntimeError("the gate could not replay the change on origin/main %s; this says nothing about the change. "
                               "Run it again.\n%s" % (main[:12], why))
        replay("cherry-pick", "--abort")
        log("verdict=land_gate_compose_conflict files=%s main=%s lane=%s" % (
            ",".join(files[:10]) or "-", main[:12], lane() or "human"))
        raise RuntimeError("the change conflicts with origin/main %s in %s; rebase and run again.\n%s"
                           % (main[:12], ", ".join(files[:10]) or "a commit that does not apply",
                              (r.stderr or r.stdout)[-600:]))
    if kept:
        out, why = render_generated(tree, "HEAD", conf)
        if out is None:
            raise RuntimeError("the change conflicts with origin/main %s only in generated files (%s), and they could not be "
                               "rendered again: %s" % (main[:12], ", ".join(sorted(kept)), why))
        for p, b in out.items():
            os.makedirs(os.path.dirname(os.path.join(tree, p)) or tree, exist_ok=True)
            with open(os.path.join(tree, p), "wb") as f:
                f.write(b)
            git(tree, "add", "--", p)
        if sh(["git", "-C", tree, "diff", "--cached", "--quiet"]).returncode:
            git(tree, "-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", "land gate: render generated files on the composed tree")
        log("verdict=land_gate_compose_regenerated files=%s main=%s lane=%s" % (",".join(sorted(kept)), main[:12], lane() or "human"))
    return git(tree, "rev-parse", "HEAD").strip()


def link_node_modules(repo, tree):
    common = git(repo, "rev-parse", "--path-format=absolute", "--git-common-dir").strip()
    for c in (os.environ.get("AMUX_SPA_GATE_NODE_MODULES", ""), os.path.join(os.path.dirname(common), "node_modules")):
        if c and os.path.isdir(c):
            dst = os.path.join(tree, "node_modules")
            if os.path.islink(dst):
                os.unlink(dst)
            if not os.path.exists(dst):
                os.symlink(c, dst)
            return dst
    return ""


# ---------- rust ----------

def crate_pkgs(tree):
    need_whole(tree)
    out = {}
    for toml in glob.glob(os.path.join(tree, "crates", "*", "Cargo.toml")):
        m = re.search(r'^name\s*=\s*"([^"]+)"', open(toml).read(), re.M)
        if m:
            out[os.path.basename(os.path.dirname(toml))] = m.group(1)
    return out


# Integration binaries that took minutes of wall time in a full local run
# (2026-10-27, load ~70 on 28 cores: 49 minutes for 4817 tests). The gate
# leaves them to CI unless the change edits the binary itself, and says so.
SLOW_BINARIES = [b for b in os.environ.get(
    "AMUX_LAND_GATE_SLOW_BINARIES",
    "diagnostic_contract,restart_persistence,dead_pub_api,move_bundle,public_links,board_api").split(",") if b]


def readers(tree, pkgs, crate_dir, sub):
    """Test binaries and modules in OTHER crates whose source names
    `<crate_dir>/<sub>`, as nextest clauses. dashboard_assets.rs lives in
    amux-server and reads amux-dashboard/static, so a static/ change has to
    select it: 2eb8f94ce changed app.js, the gate ran amux-dashboard's tests
    only, and main's rust was red for 15h51m (velocity audit 2026-11-14)."""
    needle, out = "%s/%s" % (crate_dir, sub), set()
    for d, pkg in pkgs.items():
        if d == crate_dir:
            continue
        for path in glob.glob(os.path.join(tree, "crates", d, "tests", "*.rs")):
            if needle in open(path, errors="replace").read():
                out.add("(package(=%s) & binary(=%s))" % (pkg, os.path.basename(path)[:-3]))
        src = os.path.join(tree, "crates", d, "src")
        for path in glob.glob(os.path.join(src, "**", "*.rs"), recursive=True):
            if needle in open(path, errors="replace").read():
                parts = os.path.relpath(path, src)[:-3].split(os.sep)
                if parts[0] == "bin":
                    out.add("(package(=%s) & kind(bin))" % pkg)
                    continue
                if parts[-1] in ("mod", "lib", "main"):
                    # A module root's own tests, as rust_filter selects them.
                    parts = parts[:-1] + ["tests"]
                out.add("(package(=%s) & kind(lib) & test(/^%s::/))" % (pkg, "::".join(parts)))
    return out


_src_cache = {}
STRING_LITERAL = re.compile(r'"([^"\n]{1,400})"')


def _crate_sources(tree, pkgs):
    """(sources, index): (pkg, crate_dir, path, text) of every .rs file under
    the crates' src/ and tests/, read once per gate, and an index from each
    path part named in a string literal (`"../../amux"` gives `amux`) to the
    sources that name it. A 700-file change searched every source once per
    changed file, minutes of regex; the index narrows each to a few."""
    key = (tree, tuple(sorted(pkgs.items())))
    if key not in _src_cache:
        out, index = [], {}
        for d, pkg in sorted(pkgs.items()):
            for sub in ("src", "tests"):
                for path in glob.glob(os.path.join(tree, "crates", d, sub, "**", "*.rs"), recursive=True):
                    try:
                        with open(path, encoding="utf-8", errors="replace") as fh:
                            text = fh.read()
                    except OSError:
                        continue
                    i = len(out)
                    out.append((pkg, d, path, text))
                    for lit in set(STRING_LITERAL.findall(text)):
                        for part in lit.split("/"):
                            if part:
                                index.setdefault(part, set()).add(i)
        _src_cache[key] = (out, index)
    return _src_cache[key]


MOUNT = re.compile(r'^[ \t]*#\[path\s*=\s*"([^"]+)"\]\s*\n(?:[ \t]*(?:#\[[^\n]*\]|//[^\n]*)\n)*'
                   r"[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?mod[ \t]+(\w+)[ \t]*;", re.M)


def module_paths(tree, pkgs, f, seen=()):
    """The module paths (a::b) a file under a crate's src/ is compiled as. One
    is its place on disk, unless a `#[path = "f"] mod name;` mounts it: that is
    its real name, and a filter on the file's own name matches no test and says
    nothing. On 2026-12-23 a security fix passed with its ten independent tests
    never run (config_indep_sec1223b.rs, mounted as indep_sec1223b)."""
    d, rel = re.match(r"^crates/([^/]+)/src/(.*)\.rs$", f).groups()
    parts = rel.split("/")
    own = parts[:-1] if parts[-1] in ("mod", "lib", "main") else parts
    if not tree or f in seen:
        return ["::".join(own)]
    srcs, index = _crate_sources(tree, pkgs)
    found = set()
    for i in index.get(os.path.basename(f), ()):
        _pkg, cd, path, text = srcs[i]
        if cd != d or os.sep + "src" + os.sep not in path:
            continue
        for target, name in MOUNT.findall(text):
            if os.path.normpath(os.path.join(os.path.dirname(path), target)) != os.path.normpath(os.path.join(tree, f)):
                continue
            for parent in module_paths(tree, pkgs, os.path.relpath(path, tree), (*seen, f)):
                found.add("::".join(x for x in (parent, name) if x))
    if found:
        log("verdict=rust_module_mounted file=%s modules=%s" % (f, ",".join(sorted(found))))
    return sorted(found) or ["::".join(own)]


def path_needles(f):
    """Regexes a Rust source uses to name the repo file `f`: its whole path, a
    `../../f` or `join("f")` for a top-level file, the last two parts of a
    nested path, and a quoted file name with an extension."""
    base = os.path.basename(f)
    if "/" not in f:
        # A bare top-level name (`amux`) is a common word; only a path to it counts.
        pats = [r'join\(\s*"%s"\s*\)' % re.escape(f), r'/%s"' % re.escape(f)]
    else:
        pats = [re.escape(f), re.escape("/".join(f.split("/")[-2:]))]
    if "." in base.strip(".") and len(base) >= 5:
        pats.append('"%s"' % re.escape(base))
    return re.compile("|".join(pats))


def path_readers(tree, pkgs, f):
    """nextest clauses for the tests whose source names the non-Rust file `f`
    (a repo-relative path): an integration binary, or a unit module. A Rust
    test reads the `amux` script and its curl rule went red on main from a
    change that touched no Rust file, because nothing chose it (GitHub #570).
    Returns (clauses, binary names)."""
    pat, clauses, binaries = path_needles(f), set(), set()
    srcs, index = _crate_sources(tree, pkgs)
    for i in sorted(index.get(os.path.basename(f), ())):
        pkg, d, path, text = srcs[i]
        if os.path.relpath(path, tree) == f or not pat.search(text):
            continue
        tdir = os.path.join(tree, "crates", d, "tests")
        if path.startswith(tdir + os.sep):
            parts = os.path.relpath(path, tdir).split(os.sep)
            name = parts[0][:-3] if len(parts) == 1 else parts[0]
            if name in test_targets(tree, d):
                clauses.add("(package(=%s) & binary(=%s))" % (pkg, name))
                binaries.add(name)
            continue
        parts = os.path.relpath(path, os.path.join(tree, "crates", d, "src"))[:-3].split(os.sep)
        if parts[0] == "bin" or parts == ["main"]:
            clauses.add("(package(=%s) & kind(bin))" % pkg)
            continue
        mods = ["::".join(parts[:-1] + ["tests"])] if parts[-1] in ("mod", "lib", "main") \
            else module_paths(tree, pkgs, os.path.relpath(path, tree))
        clauses |= {"(package(=%s) & kind(lib) & test(/^%s::/))" % (pkg, m) for m in mods}
    return clauses, binaries


# A change past this many filter clauses runs its crates whole: 688 changed
# files made a filter nextest could not parse, and no test ran, twice (#570).
MAX_RUST_CLAUSES = int(os.environ.get("AMUX_LAND_GATE_MAX_RUST_CLAUSES", "300"))


def rust_filter(files, pkgs, tree=None):
    """Unit tests of each changed module, and the integration test binaries of
    each changed crate (the tree-walking contract tests that redden main live
    there and take under a second each), except SLOW_BINARIES. A changed test
    file always runs. A change to Cargo files or a build script runs the
    crate's whole unit suite. A change to a crate's non-Rust files (static/,
    templates) also runs the tests in other crates that read that directory,
    found by scanning `tree`. Returns (filterset, skipped binary names)."""
    clauses, crates, edited = set(), set(), set()
    # Crates whose tests/ changes were mapped to named binaries: with no src
    # change they run those and the contract binaries, not the whole suite.
    tests_scoped = set()
    # Per crate, the module names its changed src files declare, or None when
    # a change reaches the whole crate (a root, Cargo, a build script, an
    # asset nothing includes): then every integration binary runs, as before.
    stems = {}
    for f in files:
        m = re.match(r"^crates/([^/]+)/(.*)$", f)
        if not m or m.group(1) not in pkgs:
            if tree and not f.endswith(".rs"):
                found, names = path_readers(tree, pkgs, f)
                if found:
                    clauses |= found
                    edited |= names
                    log("verdict=rust_file_readers file=%s readers=%d" % (f, len(found)))
            continue
        pkg, rest = pkgs[m.group(1)], m.group(2)
        crates.add(pkg)
        sm = re.match(r"^src/(.*)\.rs$", rest)
        if sm and sm.group(1).split("/")[-1] not in ("mod", "lib", "main") and sm.group(1).split("/")[:1] != ["bin"]:
            if stems.get(pkg, set()) is not None:
                stems.setdefault(pkg, set()).add(sm.group(1).split("/")[-1])
        elif not rest.endswith(".md") and not re.match(r"^tests/", rest):
            stems[pkg] = None
        tm = re.match(r"^tests/([^/.]+)", rest)
        if sm:
            parts = sm.group(1).split("/")
            if parts[:1] == ["bin"]:
                clauses.add("(package(=%s) & kind(bin))" % pkg)
            elif parts[-1] in ("mod", "lib", "main"):
                # A module root mostly mounts and declares; its own tests run,
                # and the integration contract tests cover what it wires. Its
                # whole subtree would be most of the crate.
                prefix = "::".join(parts[:-1] + ["tests"])
                clauses.add("(package(=%s) & kind(lib) & test(/^%s::/))" % (pkg, prefix))
            else:
                for mod in module_paths(tree, pkgs, f):
                    clauses.add("(package(=%s) & kind(lib) & test(/^%s::/))" % (pkg, mod))
        elif tm and test_binary(rest) and tree and not os.path.exists(os.path.join(tree, f)):
            # The change deletes this test file, so there is no binary to run.
            # Naming it made nextest refuse the whole filter and no Rust test
            # ran (2026-12-25, tests/mdai_live_e2e.rs).
            tests_scoped.add(pkg)
            log("verdict=rust_test_file_deleted file=%s" % f)
        elif tm and test_binary(rest):
            edited.add(test_binary(rest))
            tests_scoped.add(pkg)
            clauses.add("(package(=%s) & binary(=%s))" % (pkg, test_binary(rest)))
        elif tm:
            # Data or a shared module under tests/ (tests/fixtures/...,
            # tests/common/mod.rs) is no binary. Naming it one made nextest
            # refuse the whole filter ("no binary names matched this"), so the
            # Rust leg read unmeasured after 27 minutes of building
            # (2026-12-23, tests/fixtures/boundary/live_recorded.json). Run
            # the binaries that name the file, or every one when none does.
            users = test_file_users(tree, m.group(1), rest) if tree else None
            if users:
                edited.update(users)
                tests_scoped.add(pkg)
                for b in users:
                    clauses.add("(package(=%s) & binary(=%s))" % (pkg, b))
            else:
                stems[pkg] = None
        elif rest.startswith("src/") and tree and (mods := includers(tree, m.group(1), rest)):
            # An asset compiled into the crate (include_str!/include_bytes!)
            # runs the tests of the modules that include it, not the crate's
            # whole unit suite (GitHub #526: a vault_fill.js edit ran it all).
            for mod in mods:
                clauses.add("(package(=%s) & kind(lib) & test(/^%s::/))" % (pkg, mod))
        elif not rest.endswith(".md"):
            clauses.add("(package(=%s) & kind(lib))" % pkg)
            if tree and "/" in rest and not rest.startswith("src/"):
                clauses |= readers(tree, pkgs, m.group(1), rest.split("/", 1)[0])
    skipped = sorted(b for b in SLOW_BINARIES if b not in edited)
    not_slow = "".join(" & !binary(=%s)" % b for b in skipped)
    dirs = {v: k for k, v in pkgs.items()}
    for pkg in crates:
        scope = stems.get(pkg, set() if pkg in tests_scoped else None)
        picked = integration_binaries(tree, dirs.get(pkg), scope) if tree and scope is not None and (scope or pkg in tests_scoped) else None
        if picked is None:
            clauses.add("(package(=%s) & kind(test)%s)" % (pkg, not_slow))
            continue
        for b in sorted(set(picked) - set(skipped)):
            clauses.add("(package(=%s) & binary(=%s))" % (pkg, b))
    if len(clauses) > MAX_RUST_CLAUSES:
        whole = set()
        named = sorted(set(re.findall(r"package\(=([^)]+)\)", " ".join(clauses))))
        dirs = {v: k for k, v in pkgs.items()}
        for pkg in named:
            if not tree or os.path.isfile(os.path.join(tree, "crates", dirs.get(pkg, ""), "src", "lib.rs")):
                whole.add("(package(=%s) & kind(lib))" % pkg)
            if "(package(=%s) & kind(bin))" % pkg in clauses:
                whole.add("(package(=%s) & kind(bin))" % pkg)
            whole.add("(package(=%s) & kind(test)%s)" % (pkg, not_slow))
        log("verdict=rust_filter_widened clauses=%d limit=%d packages=%s" % (
            len(clauses), MAX_RUST_CLAUSES, ",".join(named)))
        clauses = whole
        crates |= set(named)
    return " | ".join(sorted(clauses)), (skipped if crates else [])


# Integration binaries that guard the whole tree (they read source files or
# check every route), run for any change to their crate: they are what
# reddens main from an unrelated file, and each runs in about a second.
CONTRACT_BINARY = re.compile(os.environ.get(
    "AMUX_LAND_GATE_CONTRACT_BINARIES",
    r"guard|audit|contract|completeness|declared|exist|allowlist|route_table|legacy|dashboard_|schema_fixtures|inv_tags|"
    r"public_identifiers|dockerfile|method_not_allowed|trailing_slash|health_alias|timestamp_units"))


def integration_binaries(tree, crate_dir, stems):
    """The integration test binaries of one crate a change to the modules
    `stems` can reach: the contract binaries, and every binary whose source
    names one of the modules (as a word, an `api::` path or a `/api/` route).
    None when the crate has no tests/ dir. The Rust leg compiled and ran all
    127 of amux-server's for any change to it, 1100 tests in 20 min on
    2026-12-12 (owner, same day: "speed up the cicd"); CI on main runs them
    all, and the gate names how many it left to CI."""
    tdir = os.path.join(tree, "crates", crate_dir or "", "tests")
    if not crate_dir or not os.path.isdir(tdir):
        return None
    # Every module name counts, short ones too (land review: crm.rs, rt.rs and
    # why.rs ran none of crm_api, rt_rooms, why_api), and a binary named
    # after the module (crm_api, rt_rooms) always runs.
    words = sorted(w for w in stems if w)
    pat = re.compile(r"\b(?:%s)\b" % "|".join(re.escape(w) for w in words)) if words else None
    named = re.compile(r"^(?:%s)(?:_|$)" % "|".join(re.escape(w) for w in words)) if words else None
    picked, total = [], 0
    for fn in sorted(os.listdir(tdir)):
        if not fn.endswith(".rs"):
            continue
        total += 1
        name = fn[:-3]
        if CONTRACT_BINARY.search(name):
            picked.append(name)
            continue
        if pat is None:
            continue
        if named.search(name):
            picked.append(name)
            continue
        try:
            with open(os.path.join(tdir, fn), encoding="utf-8", errors="replace") as fh:
                text = fh.read()
        except OSError:
            continue
        if pat.search(text) or named.search(name):
            picked.append(name)
    log("verdict=rust_integration_scoped crate=%s modules=%s ran=%d of=%d left_to_ci=%d" % (
        crate_dir, ",".join(sorted(stems)), len(picked), total, total - len(picked)))
    return picked


def test_binary(rest):
    """The integration test binary a path under a crate's tests/ is, or None:
    `tests/<name>.rs` or `tests/<name>/main.rs`."""
    m = re.match(r"^tests/([^/.]+)\.rs$", rest) or re.match(r"^tests/([^/.]+)/main\.rs$", rest)
    return m.group(1) if m else None


def test_file_users(tree, crate_dir, rest):
    """The integration binaries of this crate whose source names the file
    `rest` (a path under tests/ that is no binary) by its file name, or by
    its directory for a shared module (tests/common/mod.rs -> `common`)."""
    tests = os.path.join(tree, "crates", crate_dir, "tests")
    name = os.path.basename(rest)
    if name == "mod.rs":
        name = os.path.basename(os.path.dirname(rest))
    stem = name.rsplit(".", 1)[0]
    pat = re.compile(r"\b" + re.escape(stem) + r"\b")
    users = []
    try:
        entries = sorted(os.listdir(tests))
    except OSError:
        return []
    for fn in entries:
        path = os.path.join(tests, fn, "main.rs") if os.path.isdir(os.path.join(tests, fn)) else os.path.join(tests, fn)
        if not path.endswith(".rs") or not os.path.isfile(path):
            continue
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                if pat.search(f.read()):
                    users.append(fn[:-3] if fn.endswith(".rs") else fn)
        except OSError:
            continue
    return users


def includers(tree, crate_dir, rest):
    """Module paths (a::b) of the .rs files in this crate that compile `rest`
    (a non-Rust file under src/) in with include_str!/include_bytes!. Empty
    when none does, and the caller then runs the crate's whole unit suite."""
    src = os.path.join(tree, "crates", crate_dir, "src")
    name = os.path.basename(rest)
    pat = re.compile(r"include_(?:str|bytes)!\s*\(\s*(?:concat!\s*\()?[^)]*" + re.escape(name) + r"\"")
    mods = []
    for root, _dirs, fnames in os.walk(src):
        for fn in fnames:
            if not fn.endswith(".rs"):
                continue
            path = os.path.join(root, fn)
            try:
                with open(path, encoding="utf-8", errors="replace") as f:
                    text = f.read()
            except OSError:
                continue
            if not pat.search(text):
                continue
            parts = os.path.relpath(path, src)[:-3].split(os.sep)
            if parts[-1] in ("mod", "lib", "main"):
                parts = parts[:-1] + ["tests"]
            mods.append("::".join(parts))
    if mods:
        log("verdict=rust_asset_scoped asset=%s includers=%s" % (rest, ",".join(sorted(mods))))
    return sorted(set(mods))


NEXTEST_FAIL = re.compile(r"^\s+(?:FAIL|SIGSEGV|SIGABRT|TIMEOUT) \[[^\]]*\] (?:\([^)]*\) )?(\S+) (\S+)\s*$", re.M)


SAFE_CARGO = os.path.join(HERE, "safe-cargo.sh")

# The gate's own target directory. Cargo allows one build per target directory
# at a time, and every lane's clippy and test run shared ~/.amux/rust-build-target:
# on 2026-12-14 four lane clippy runs queued 30 to 120 minutes on its lock and
# the gate's lib-harness prebuild waited 3492 s behind them with no compile
# running (docs/design/cicd-two-minutes.md). Seed a new one with
# `cp -c -R ~/.amux/rust-build-target ~/.amux/land-gate-target` (an APFS clone).
LAND_GATE_TARGET = "~/.amux/land-gate-target"

# A change that edits a Cargo manifest builds in its own copy of that target,
# dropped when the gate ends (Mac disk RCA 20261220-011357). A new dependency or
# feature changes the hash of every crate above it, so such a change built a
# second complete set of test binaries (31 GB: 147 stems at about 390 MB) beside
# main's in the shared target, and the set stayed while the change was gated,
# retried and for the cleanup tick's hour after. One change (tokio-tungstenite
# with rustls, f68524897) took free space from 115 GB to 65 GB; main's
# Cargo.lock changed ten times in the 30 days before. An APFS clone of the
# shared target took 4 s and 59 MB, so the copy starts warm and only the
# change's own builds take space.
DEP_MANIFEST = re.compile(r"(^|/)Cargo\.(toml|lock)$")
_variant = {}


_base_trees = set()  # checkouts of main itself, which may build in a target of their own


def target_dir(tree=None):
    """The cargo target for `tree`. Main's checkout has its own one when AMUX_LAND_GATE_BASE_TARGET
    names it: cargo tells two checkouts in one target apart by file time alone, so in a shared one
    each judged failure compiled the server again, and again for the next change."""
    base = os.environ.get("AMUX_LAND_GATE_BASE_TARGET")
    if base and tree in _base_trees:
        return os.path.expanduser(base)
    return os.path.expanduser(os.environ.get("AMUX_LAND_GATE_TARGET", LAND_GATE_TARGET))


def dep_variant_target(tree_name, files, lock_wait_s=900):
    """Point this gate's builds at a clone of the shared target when `files`
    edit a Cargo manifest. Returns the clone's path, or None when the change
    keeps the dependency graph or no clone was made (logged)."""
    manifests = sorted(f for f in files if DEP_MANIFEST.search(f))
    if not manifests:
        return None
    shared = target_dir()
    dst = gate_tree(tree_name, "-target")
    shutil.rmtree(dst, ignore_errors=True)  # left by a gate killed before its cleanup
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if sys.platform != "darwin":
        log("verdict=land_gate_dep_variant_shared reason=no_clonefile manifests=%s" % ",".join(manifests))
        return None
    lock = None
    if os.path.isdir(os.path.join(shared, "debug")):
        # Cargo holds this lock while it writes the target, so the clone never
        # copies an artifact half written.
        lock = open(os.path.join(shared, "debug", ".cargo-lock"), "a")
        deadline = time.time() + lock_wait_s
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.time() >= deadline:
                    lock.close()
                    log("verdict=land_gate_dep_variant_shared reason=lock_busy waited_s=%d manifests=%s"
                        % (lock_wait_s, ",".join(manifests)))
                    return None
                time.sleep(min(5, max(0.1, deadline - time.time())))
    t = time.time()
    try:
        if os.path.isdir(shared):
            r = sh(["cp", "-c", "-R", shared, dst], timeout=600)
            ok = r.returncode == 0
        else:
            os.makedirs(dst)
            ok, r = True, None
    except subprocess.TimeoutExpired:
        ok, r = False, None
    finally:
        if lock:
            lock.close()
    if not ok:
        shutil.rmtree(dst, ignore_errors=True)
        log("verdict=land_gate_dep_variant_shared reason=clone_failed detail=%s"
            % ((r.stderr if r else "timeout").strip()[-200:].replace("\n", " ")))
        return None
    _variant.update(path=dst, prev=os.environ.get("AMUX_LAND_GATE_TARGET"))
    os.environ["AMUX_LAND_GATE_TARGET"] = dst
    import atexit
    atexit.register(drop_variant_target)
    log("verdict=land_gate_dep_variant_target target=%s clone_s=%.1f manifests=%s"
        % (dst, time.time() - t, ",".join(manifests)))
    return dst


def drop_variant_target():
    """Delete the clone dep_variant_target made and point builds back at the
    shared target. Runs after the legs and again at exit; the second is a no-op."""
    path = _variant.pop("path", None)
    if not path:
        return
    prev = _variant.pop("prev", None)
    if prev is None:
        os.environ.pop("AMUX_LAND_GATE_TARGET", None)
    else:
        os.environ["AMUX_LAND_GATE_TARGET"] = prev
    before = shutil.disk_usage(os.path.dirname(path)).free
    shutil.rmtree(path, ignore_errors=True)
    freed = shutil.disk_usage(os.path.dirname(path)).free - before
    log("verdict=land_gate_dep_variant_dropped target=%s removed=%s free_delta_mb=%d (other writers move this too)"
        % (path, not os.path.exists(path), freed // 2**20))


PROGRAM = re.compile(r"^(.+)-[0-9a-f]{16}$")


def gate_target_user(tree=None):
    """A shared lock on the gate's target, held while a gate builds and runs
    tests there. Returns the open file, or None when it could not be taken."""
    try:
        os.makedirs(target_dir(tree), exist_ok=True)
        f = open(os.path.join(target_dir(tree), ".amux-gate-users"), "a")
        fcntl.flock(f, fcntl.LOCK_SH)
        return f
    except OSError as e:
        log("verdict=land_gate_programs_kept why=no_lock detail=%s" % e)
        return None


def drop_test_programs(user, tree):
    """Delete the integration-test programs from the gate's target when no
    other gate is using it. Each one links the whole server, up to 415 MB, so
    the full suite is 143 programs and about 35 GB, written again by the next
    change to the server and reused by none. The cleanup tick keeps this folder
    whole, so they stayed: free space went from 127 GB to 99 GB in half an hour
    on 2026-12-24 (disk RCA 20261224-011821). Libraries, the unit-test harness
    and the server program (hard-linked beside deps/) stay, so the next build
    is as warm as before. AMUX_LAND_GATE_KEEP_PROGRAMS=1 turns this off."""
    if user is None:
        return None
    if os.environ.get("AMUX_LAND_GATE_KEEP_PROGRAMS") == "1":
        user.close()
        return None
    target = target_dir(tree)
    deps = os.path.join(target, "debug", "deps")

    def kept(why):
        log("verdict=land_gate_programs_kept why=%s target=%s" % (why, target))
        return None
    cargo_lock = None
    try:
        # Alone here? The exclusive lock says no other gate holds the shared one;
        # cargo's own lock and a program running from the folder say the same of
        # a gate that is too old to take it.
        try:
            fcntl.flock(user, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return kept("another_gate")
        if not os.path.isdir(deps):
            return None
        cargo_lock = open(os.path.join(target, "debug", ".cargo-lock"), "a")
        try:
            fcntl.flock(cargo_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return kept("building")
        running = sh(["pgrep", "-f", re.escape(deps + os.sep)])
        if running.returncode != 1:
            return kept("running" if running.returncode == 0 else "unmeasured")
        crates = os.path.join(tree, "crates")
        names = {t.replace("-", "_") for d in os.listdir(crates) for t in test_targets(tree, d)}
        names -= {d.replace("-", "_") for d in os.listdir(crates)}
        n = size = 0
        for e in os.scandir(deps):
            m = PROGRAM.match(e.name)
            if not m or m.group(1) not in names or not e.is_file(follow_symlinks=False):
                continue
            st = e.stat(follow_symlinks=False)
            if st.st_nlink > 1:
                continue
            os.remove(e.path)
            n, size = n + 1, size + st.st_blocks * 512
        log("verdict=land_gate_programs_dropped n=%d gb=%.1f target=%s" % (n, size / 1e9, target))
        return n
    except OSError as e:
        return kept("error_%s" % type(e).__name__)
    finally:
        if cargo_lock:
            cargo_lock.close()
        user.close()


BINARY_ID = re.compile(r"\(binary_id\(=([^)]+)\) & test\(=[^)]*\)\)")


FILTER_CLAUSE = re.compile(r"\(package\(=([^)]+)\) & (?:binary\(=([^)]+)\)|kind\((lib|bin|test)\)"
                           r"((?: & test\(/[^/]*/\))?(?: & !binary\(=[^)]+\))*))\)")


def test_targets(tree, crate_dir):
    """The integration test target names cargo discovers in one crate."""
    tdir = os.path.join(tree, "crates", crate_dir, "tests")
    names = {os.path.basename(p)[:-3] for p in glob.glob(os.path.join(tdir, "*.rs"))}
    return names | {os.path.basename(os.path.dirname(p)) for p in glob.glob(os.path.join(tdir, "*", "main.rs"))}


def filter_scope(expr, tree):
    """build_scope for a first-pass filter (rust_filter's clauses): the
    packages it names, their library harness, bins and only the integration
    binaries it can run. `--workspace` compiled and linked all 127 of
    amux-server's (28 GB of executables) to run 5 to 32 of them
    (docs/design/cicd-two-minutes.md, 2026-12-14). None when unreadable."""
    clauses = [c.strip() for c in expr.split(" | ")]
    parsed = [FILTER_CLAUSE.fullmatch(c) for c in clauses]
    if not tree or not all(parsed):
        return None
    dirs = {v: k for k, v in crate_pkgs(tree).items()}
    pkgs, lib, bins, tests = set(), False, False, set()
    for m in parsed:
        pkg, binary, kind, rest = m.groups()
        if pkg not in dirs:
            return None
        pkgs.add(pkg)
        if binary:
            if binary not in test_targets(tree, dirs[pkg]):
                return None
            tests.add(binary)
        elif kind == "lib":
            if not os.path.isfile(os.path.join(tree, "crates", dirs[pkg], "src", "lib.rs")):
                return None
            lib = True
        elif kind == "bin":
            bins = True
        else:
            tests |= test_targets(tree, dirs[pkg]) - set(re.findall(r"!binary\(=([^)]+)\)", rest))
    if not (lib or bins or tests):
        return None
    out = [f for pkg in sorted(pkgs) for f in ("-p", pkg)]
    out += ["--lib"] if lib else []
    out += ["--bins"] if bins else []
    return out + [f for t in sorted(tests) for f in ("--test", t)]


def prune_unbuilt(expr, scope):
    """`expr` without the `!binary(=X)` exclusions of binaries `scope` does not
    build. filter_scope builds only the integration binaries a clause can run,
    so a crate-wide clause's exclusions of the slow binaries name binaries that
    are not in the build, and nextest refuses the whole filterset ("operator
    didn't match any binary names", exit 94): every change touching a module
    root (api/mod.rs) came back rust_unmeasured with no test run (12-15, the
    file-pins and HealthKit lands). An exclusion of an unbuilt binary excludes
    nothing, so dropping it changes no selection."""
    if "--workspace" in scope:
        return expr
    built = {scope[i + 1] for i, f in enumerate(scope[:-1]) if f == "--test"}
    return re.sub(r" & !binary\(=([^)]+)\)", lambda m: m.group(0) if m.group(1) in built else "", expr)


def build_scope(expr, tree=None):
    """Cargo target flags that build only the test binaries `expr` names.

    `nextest run --workspace` compiles every test target of every crate before
    the filter picks what runs. For a rerun of named failures (by_test_expr)
    that is waste, and for amux-server it is the memory peak: the library and
    its unit-test harness are two ~10 GB rustc processes in parallel, 19.3 GB
    together on 12-12 (Mac RCA 20261212-061124, family 20.1% of RAM against a
    15% share), when the base rerun needed two integration binaries and only
    the plain library under them. Returns ["--workspace"] for any expression it
    cannot read in full, or one that spans packages."""
    clauses = [c.strip() for c in expr.split(" | ")]
    ids = [m.group(1) for c in clauses if (m := BINARY_ID.fullmatch(c))]
    if not ids or len(ids) != len(clauses):
        return filter_scope(expr, tree) or ["--workspace"]
    pkgs, flags = set(), []
    for bid in ids:
        pkg, _, target = bid.partition("::")
        pkgs.add(pkg)
        if not target:
            flag = ("--lib",)
        elif target.startswith("bin/"):
            flag = ("--bin", target[4:])
        elif "/" in target:
            return ["--workspace"]
        else:
            flag = ("--test", target)
        if flag not in flags:
            flags.append(flag)
    if len(pkgs) != 1:
        return ["--workspace"]
    return ["-p", pkgs.pop(), *[f for flag in flags for f in flag]]


LIB_UNITS = re.compile(r"package\(=([^)]+)\) & kind\(lib\)")


def prebuild_lib_harnesses(cargo, tree, env, expr, timeout):
    """Build each selected package's unit-test harness on its own, before the run.

    A workspace build that wants a crate's unit tests AND its integration tests
    compiles the library and its unit-test harness side by side. For amux-server
    those are two ~10 GB rustc processes: 19.6 GB in amux-cloud's gate on 12-13
    (Mac RCA 20261213-001140, family 17% of RAM against a 15% share). Built first
    and alone, the harness is cached, and the run's own build then peaks at one
    whole-crate compile. The run reports any build error, so a failure here only
    loses the head start. Returns the packages it built."""
    pkgs = sorted(set(LIB_UNITS.findall(expr)))
    built = []
    for pkg in pkgs:
        try:
            r = sh([*cargo, "test", "--no-run", "-p", pkg, "--lib"], cwd=tree, env=env, timeout=timeout)
        except subprocess.TimeoutExpired:
            log("verdict=rust_lib_harness_prebuild_timeout package=%s" % pkg)
            continue
        if r.returncode == 0:
            built.append(pkg)
    if pkgs:
        log("verdict=rust_lib_harness_prebuilt packages=%s built=%s" % (",".join(pkgs), ",".join(built) or "-"))
    return built


# ---------- one build for a check that has its machine to itself ----------
#
# A check on a runner compiled amux-server's library three times (GKE run 51811058345, 12-25): the
# unit-test harness alone (271 s), the library for the integration tests (197 s), then the library
# again for the e2e server (250 s), because `cargo build -p amux-server` resolves features for other
# packages than the tests' `-p` list does. Each was one busy core of sixteen for most of its time.
# AMUX_LAND_GATE_ONE_BUILD=1 builds everything the check runs with one cargo command, always for the
# same packages, and the e2e leg starts the server that build made. Off by default: the two library
# compiles at once take about 20 GB, which a Mac shared by many workers does not have.

def one_build():
    return os.environ.get("AMUX_LAND_GATE_ONE_BUILD") == "1"


_server = {"ready": threading.Event(), "tree": None, "path": None}


def workspace_pkgs(tree):
    """The packages of the crates the root Cargo.toml lists as members."""
    try:
        with open(os.path.join(tree, "Cargo.toml")) as f:
            m = re.search(r"^members\s*=\s*\[(.*?)\]", f.read(), re.M | re.S)
    except OSError:
        return []
    pkgs = crate_pkgs(tree)
    return sorted(pkgs[d] for d in re.findall(r'"crates/([^"/]+)"', m.group(1) if m else "") if d in pkgs)


def steady_scope(scope, tree):
    """`scope` for every workspace package, so its features, and so the hash of every library, are
    the same whatever the change touches and for a rerun of one test too."""
    if "--workspace" in scope:
        return scope
    named = {scope[i + 1] for i, f in enumerate(scope[:-1]) if f == "-p"}
    targets, skip = [], False
    for f in scope:
        if skip or f == "-p":
            skip = not skip
            continue
        targets.append(f)
    return [x for p in sorted(named | set(workspace_pkgs(tree))) for x in ("-p", p)] + targets


UNITS_ROW = re.compile(r"<td>(Fresh|Dirty|Total) units:</td>\s*<td>(\d+)</td>")


def log_build(target, secs, rc, since):
    """How much of the build was reused, from cargo's own timing report."""
    try:
        page = max(glob.glob(os.path.join(target, "cargo-timings", "cargo-timing-2*.html")), key=os.path.getmtime)
        if os.path.getmtime(page) < since:
            raise ValueError("no report for this build")
        with open(page) as f:
            text = f.read()
        n = {k: int(v) for k, v in UNITS_ROW.findall(text)}
        m = re.search(r"const UNIT_DATA = (\[.*?\]);", text, re.S)
        slow = sorted(json.loads(m.group(1)) if m else [], key=lambda u: -u["duration"])[:6]
        log("verdict=rust_one_build measured=true rc=%d secs=%d fresh=%s dirty=%s total=%s slowest=%s" % (
            rc, secs, n.get("Fresh", "-"), n.get("Dirty", "-"), n.get("Total", "-"),
            ",".join("%s%s:%.0fs" % (u["name"], u["target"].replace(" ", ""), u["duration"]) for u in slow)))
        for old in sorted(glob.glob(os.path.join(target, "cargo-timings", "*.html")), key=os.path.getmtime)[:-4]:
            os.unlink(old)
    except (OSError, ValueError, KeyError) as e:
        log("verdict=rust_one_build measured=false rc=%d secs=%d why=%s" % (rc, secs, str(e)[:120]))


def compile_errors(text):
    """The compiler's first errors in cargo's output, each with its place, or []. Only for a build that
    stopped on them: a test run prints lines that begin with "error" too."""
    if "could not compile" not in text:
        return []
    blocks = re.findall(r"^error(?:\[E\d+\])?: .*(?:\n(?!error|warning|\s*$).*){0,6}", text, re.M)
    return [b.strip()[:700] for b in blocks if "could not compile" not in b.split("\n")[0]
            and not b.startswith("error: aborting")][:5]


class DoesNotCompile(str):
    """nextest's detail for a tree the compiler refused; `errors` holds its first errors."""
    def __new__(cls, errors):
        self = super().__new__(cls, "does not compile:\n" + "\n".join(errors))
        self.errors = errors
        return self


def main_compiles(btree):
    """(True, "") when main's own tests compile, (False, its first error), (None, why) when unknown."""
    cargo = [SAFE_CARGO] if os.path.isfile(SAFE_CARGO) else ["cargo"]
    cmd = [*cargo, "check", *[x for p in workspace_pkgs(btree) for x in ("-p", p)], "--tests"]
    try:
        r = sh(cmd, cwd=btree, env=dict(os.environ, CARGO_TARGET_DIR=target_dir(btree)), timeout=1800)
    except subprocess.TimeoutExpired:
        return None, "checking main ran out of time"
    if r.returncode == 0:
        return True, ""
    errs = compile_errors(r.stdout + r.stderr)
    return (False, errs[0]) if errs else (None, (r.stderr or r.stdout).strip()[-300:])


def judge_compile(out, detail, base_tree_fn):
    """The leg of a change whose tree does not compile. Every such run used to read "exited with code
    101" and a list of --test flags. It is the change's failure when main compiles; where that is not
    asked (a Mac many workers share) or not known, it stays unmeasured, and names the errors."""
    out["errors"] = list(detail.errors)
    if one_build():
        ok, why = main_compiles(base_tree_fn())
        if ok:
            log("verdict=rust_does_not_compile whose=change errors=%d" % len(detail.errors))
            return dict(out, verdict="rust_fail", failing=["does not compile: " + e for e in detail.errors])
        if ok is False:
            out["errors"] = ["main does not compile, so no change on it can be measured: " + why]
        out["base_unmeasured"] = why
        log("verdict=rust_does_not_compile whose=%s errors=%d" % ("main" if ok is False else "unknown", len(detail.errors)))
    return dict(out, verdict="rust_unmeasured", why_unmeasured=("does not compile: " + out["errors"][0])[:900], detail=str(detail))


def build_once(cargo, tree, env, scope, timeout):
    """Compile all of `scope` in one graph, and hand the server it links to the e2e leg. Returns the
    compiler's errors when it refused the tree, else []: the run that follows finds everything built."""
    t0 = time.time()
    # Where memory is short (AMUX_LAND_GATE_MEM_MB, the check's own limit), a heavy build compiles the
    # library, the server and the integration tests first and the unit tests after them, so the two
    # compiles never overlap. The browser tests still start as soon as the server is linked.
    tight = 0 < int(os.environ.get("AMUX_LAND_GATE_MEM_MB") or 0) < 40000
    rest = [f for f in scope if f != "--lib"]
    apart = "--lib" in scope and "--test" in scope
    heavy = heavy_build(tree, env["CARGO_TARGET_DIR"])
    steps = [rest, scope] if apart and tight and heavy else [scope]
    log("verdict=rust_build_plan steps=%d mem_mb=%s heavy=%s" % (len(steps), os.environ.get("AMUX_LAND_GATE_MEM_MB", "-"), heavy))
    with tempfile.TemporaryDirectory(prefix="land-gate-build.") as d:
        said, over = os.path.join(d, "artifacts"), threading.Event()
        open(said, "w").close()
        watch = threading.Thread(target=hand_over_server, args=(tree, said, over, t0), daemon=True)
        if tree not in _base_trees:
            watch.start()
        try:
            while steps:
                t_step = time.time()
                r = sh(["bash", "-c", 'out=$1; shift; exec "$@" >> "$out"', "-", said, *cargo, "test", "--no-run", "--timings",
                        "--message-format=json-render-diagnostics", *steps.pop(0)], cwd=tree, env=env,
                       timeout=max(60, timeout - (time.time() - t0)))
                log_build(env["CARGO_TARGET_DIR"], time.time() - t_step, r.returncode, t_step - 1)
                log_stop(r.stdout + r.stderr)
                if r.returncode and memory_stopped(r.stdout + r.stderr) and not steps and apart and tight:
                    # Whatever finished is kept, so this goes on from there, one compile at a time.
                    log("verdict=rust_build_memory_stop next=apart secs=%d" % (time.time() - t_step))
                    steps, apart = [rest, scope], False
                elif r.returncode:
                    break
        except subprocess.TimeoutExpired:
            log("verdict=rust_one_build_timeout secs=%d" % (time.time() - t0))
            return []
        finally:
            over.set()
            if watch.is_alive():
                watch.join()
    if r.returncode == 0 and "--lib" in scope and "--test" in scope:
        note_built(tree, env["CARGO_TARGET_DIR"])
    return compile_errors(r.stdout + r.stderr) if r.returncode else []


def log_stop(text):
    """Why cargo-budget stopped a build. Its exit code is 124 for time, memory and disk alike, and the
    gate kept only the code."""
    for l in text.splitlines():
        if '"cargo_budget_stopped"' in l:
            try:
                e = json.loads(l[l.index("{"):])
                log("verdict=rust_build_stopped reason=%s peak_mb=%s" % (e.get("reason"), (e.get("peak_rss_bytes") or 0) >> 20))
            except ValueError:
                log("verdict=rust_build_stopped reason=unread")


def memory_stopped(text):
    return '"cargo_budget_stopped"' in text and '"reason": "memory"' in text


BUILT = ".amux-built-manifests"


def manifest_key(tree):
    """One name for everything that decides our crates' identity to cargo: manifests, lock, toolchain."""
    h = hashlib.sha256()
    for f in ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml", *sorted(glob.glob(os.path.join(tree, "crates", "*", "Cargo.toml")))]:
        try:
            with open(os.path.join(tree, f), "rb") as fh:
                h.update(os.path.relpath(os.path.join(tree, f), tree).encode() + b"\0" + fh.read() + b"\0")
        except OSError:
            continue
    return h.hexdigest()[:20]


def heavy_build(tree, target):
    """Will the library and its unit tests compile from nothing? Reusing incremental data the pair needs
    about 20 GB; from nothing it needed 29.2 GB in a real check (12-25). Cargo files that data under the
    crate's identity, so it is there only when this target has built these same manifests before. A warm
    slot is not enough: that check followed one with another Cargo.lock."""
    try:
        with open(os.path.join(target, BUILT)) as f:
            return manifest_key(tree) not in f.read().split()
    except OSError:
        return True


def note_built(tree, target):
    if heavy_build(tree, target):
        with contextlib.suppress(OSError), open(os.path.join(target, BUILT), "a") as f:
            f.write(manifest_key(tree) + "\n")


def server_artifact(line):
    """The program cargo says it has linked for amux-server, or None."""
    if '"compiler-artifact"' not in line or '"amux-server"' not in line:
        return None
    try:
        a = json.loads(line)
    except ValueError:
        return None
    t = a.get("target") or {}
    if a.get("reason") == "compiler-artifact" and t.get("name") == "amux-server" and "bin" in (t.get("kind") or []) \
            and not (a.get("profile") or {}).get("test"):
        return a.get("executable")
    return None


def hand_over_server(tree, said, over, t0):
    """Give the e2e leg the server the moment cargo reports it linked. The unit-test harness of the
    same crate takes 25 to 50 s longer, and the browser tests need nothing from it. Cargo reports a
    program only once it is whole, and links it only when the package has an integration test to
    build. What this build never links, the e2e leg builds for itself."""
    with open(said, errors="replace") as f:
        part = ""
        while True:
            last = over.is_set()  # read once more after the build ends, for its final lines
            chunk = f.read()
            if chunk:
                *lines, part = (part + chunk).split("\n")
                for l in lines:
                    exe = server_artifact(l)
                    if exe and os.access(exe, os.X_OK):
                        _server.update(tree=tree, path=exe)
                        log("verdict=e2e_server_linked secs=%d" % (time.time() - t0))
                        _server["ready"].set()
                        return
            if last:
                return
            over.wait(0.5)


def nextest(tree, expr, extra=(), timeout=RUST_TIMEOUT_S):
    env = dict(os.environ, CARGO_TARGET_DIR=target_dir(tree))
    cargo = [SAFE_CARGO] if os.path.isfile(SAFE_CARGO) else ["cargo"]
    turns = tempfile.TemporaryDirectory(prefix="land-gate-turn.")   # removed with this call
    if cargo == [SAFE_CARGO]:
        env[TURN_ENV] = os.path.join(turns.name, "turn")
    # t0 starts BEFORE the prebuild: the leg's secs used to start after it, so a
    # land whose lib-harness prebuild took 20 minutes reported a 5-minute rust leg
    # while the gate's wall clock said 70 (2026-12-13, docs/design/cicd-two-minutes.md).
    t0 = time.time()
    scope = build_scope(expr, tree)
    if one_build():
        scope = steady_scope(scope, tree)
    if scope != ["--workspace"]:
        log("verdict=rust_build_scoped targets=%s" % " ".join(scope))
    if one_build():
        try:
            with metered("rust.build" if tree not in _base_trees else "rust.build_main"):
                errs = build_once(cargo, tree, env, scope, timeout)
        finally:
            _server["ready"].set()
        if errs:
            return None, DoesNotCompile(errs), time.time() - t0
    else:
        prebuild_lib_harnesses(cargo, tree, env, expr, timeout)
    prebuild_s = time.time() - t0
    if prebuild_s >= 5:
        log("verdict=rust_prebuild_secs prebuild_s=%d" % prebuild_s)
    pruned = prune_unbuilt(expr, scope)
    if pruned != expr:
        log("verdict=rust_filter_pruned dropped exclusions of binaries this scope does not build")
        expr = pruned
    cmd = [*cargo, "nextest", "run", *scope, "--no-fail-fast", "--no-tests=pass", "-E", expr, *extra]
    t_run = time.time()
    try:
        with metered("rust.tests"):
            r = sh(cmd, cwd=tree, env=env, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        return None, ran_out(e, timeout), time.time() - t0
    text = r.stdout + r.stderr
    # cargo-budget stops a run whose process group passes its RSS cap. The gate's
    # 12 build jobs and 8 test threads took an amux-server run past the cap
    # (26 GB against 24 GiB, AF-1620), so every Rust-touching land read
    # rust_unmeasured. Retry once at half the parallelism before giving up.
    if r.returncode != 0 and '"cargo_budget_stopped"' in text and '"reason": "memory"' in text:
        jobs = max(1, int(env.get("CARGO_BUILD_JOBS") or 12) // 2)
        threads = max(1, int(env.get("NEXTEST_TEST_THREADS") or 8) // 2)
        log("verdict=rust_memory_stop_retry_halved build_jobs=%d test_threads=%d" % (jobs, threads))
        sys.stderr.write("land gate: the Rust run passed the cargo memory cap; retrying once with %d build jobs "
                         "and %d test threads (verdict=rust_memory_stop_retry_halved)\n" % (jobs, threads))
        env.update(CARGO_BUILD_JOBS=str(jobs), NEXTEST_TEST_THREADS=str(threads))
        turn = env.get(TURN_ENV)
        began = os.path.getmtime(turn) if turn and os.path.exists(turn) else t_run
        left = max(60, timeout - (time.time() - began))
        try:
            r = sh(cmd, cwd=tree, env=env, timeout=left)
        except subprocess.TimeoutExpired as e:
            return None, ran_out(e, round(left), " after the halved retry"), time.time() - t0
        text = r.stdout + r.stderr
    fails = sorted({"%s %s" % m for m in NEXTEST_FAIL.findall(text)})
    summary = re.findall(r"^\s+Summary \[.*$", text, re.M)
    if r.returncode != 0 and not fails and (r.returncode == NEXTEST_INVALID_FILTERSET
                                            or re.search(r"failed to parse filterset|didn.t match any binary names", text)):
        why = filter_parse_message(text)
        log("verdict=rust_filter_invalid exit=%d filter_len=%d message=%s" % (r.returncode, len(expr), why[:300]))
        return None, "rust_filter_invalid: nextest refused the test filter (%d chars): %s" % (len(expr), why), \
            time.time() - t0
    if r.returncode != 0 and not fails:
        errs = compile_errors(text)
        return None, DoesNotCompile(errs) if errs else text[-2500:], time.time() - t0
    if r.returncode == 0 and not summary:
        return None, "nextest printed no Summary line:\n" + text[-1500:], time.time() - t0
    return fails, (summary[-1].strip() if summary else ""), time.time() - t0


NEXTEST_INVALID_FILTERSET = 94


def filter_parse_message(text):
    """nextest's reason for refusing a filterset, without the expression: for a
    long filter the receipt held only the parser's underline (#570)."""
    out = []
    for l in text.splitlines():
        l = l.rstrip()
        if re.match(r"^\s*error", l) and len(l) < 400:
            out.append(l.strip())
            continue
        m = re.search(r"[\^]+[\s\-─]*(\S.*)$", l)
        if m and len(m.group(1)) < 300:
            out.append(m.group(1).strip())
    return " | ".join(dict.fromkeys(out))[:800] or text[-400:].strip()


def by_test_expr(names):
    return " | ".join("(binary_id(=%s) & test(=%s))" % tuple(n.split(" ", 1)) for n in names)


def rust_leg(repo, tree, files, base_tree_fn):
    pkgs = crate_pkgs(tree)
    expr, skipped = rust_filter(files, pkgs, tree)
    if not expr:
        return {"verdict": "rust_not_affected"}
    user = gate_target_user()
    try:
        return rust_leg_run(tree, expr, skipped, base_tree_fn)
    finally:
        drop_test_programs(user, tree)
        for bt in sorted(_base_trees):
            if target_dir(bt) != target_dir(tree) and os.path.isdir(target_dir(bt)):
                drop_test_programs(gate_target_user(bt), bt)


def rust_leg_run(tree, expr, skipped, base_tree_fn):
    fails, detail, secs = nextest(tree, expr)
    out = {"filter": expr, "secs": round(secs)}
    if skipped:
        out["note"] = "not run here, CI runs them: " + ", ".join(skipped)
    if fails is None:
        if isinstance(detail, DoesNotCompile):
            return judge_compile(out, detail, base_tree_fn)
        if str(detail).startswith("rust_filter_invalid"):
            out["why_unmeasured"] = "rust_filter_invalid"
        return dict(out, verdict="rust_unmeasured", detail=detail)
    out["summary"] = detail
    if not fails:
        return dict(out, verdict="rust_pass")
    # A rerun that does not measure (no FAIL lines on a non-zero exit, or a
    # timeout) can judge nothing, and used to leave every failure blamed on the
    # change with flaky=[] and inherited=[] (AF-1629). Say which rerun it was.
    again, again_detail, _ = nextest(tree, by_test_expr(fails))
    if again is None:
        out["rerun_unmeasured"] = str(again_detail)[-600:]
    flaky = [f for f in fails if again is not None and f not in again]
    still = [f for f in fails if f not in flaky]
    inherited = []
    if still:
        try:
            btree = base_tree_fn()
        except MainUnasked as e:
            return dict(out, verdict="rust_unmeasured", why_unmeasured=str(e), failing_here=still, flaky=flaky, main_unasked=True)
        was, was_detail, _ = nextest(btree, by_test_expr(still))
        if was is None:
            out["base_unmeasured"] = str(was_detail)[-600:]
        inherited = [f for f in still if was is not None and f in was]
    mine = [f for f in still if f not in inherited]
    if mine and ("rerun_unmeasured" in out or "base_unmeasured" in out):
        log("verdict=rust_failures_unclassified failing=%d rerun_measured=%s base_measured=%s" % (
            len(mine), "rerun_unmeasured" not in out, "base_unmeasured" not in out))
    return dict(out, verdict="rust_fail" if mine else "rust_pass", failing=mine, flaky=flaky, inherited=inherited)


# ---------- the Rust leg handed to CI ----------
#
# On 2026-12-23 every gate ran at pressure=critical (load 110 to 186 on 28
# cores). 11 of 61 gates in 24 h failed as rust_unmeasured or e2e_unmeasured,
# 32 gate-hours, and four of them had e2e, push hooks and review all passing
# (AF-1920). The local Rust leg could not finish, so it said nothing about the
# code and the land started over at the back of the line.
#
# When the host is critical, or the local leg ends unmeasured, the gate pushes
# the composed commit (origin/main plus the change, the exact bytes it would
# land) to refs/heads/land-ci/<id>, dispatches rust.yml on that ref, and takes
# the run's `test` job (every Rust test shard) as the leg's verdict. The run is
# matched on the sha the gate pushed, so its tree IS the composed tree; the
# receipt records both and the run's url. The wait is bounded: no run, or no
# conclusion within AMUX_LAND_GATE_CI_RUST_WAIT_S, is rust_unmeasured with the
# reason, never a pass. The ref is the workflow's input only (the merge queue's
# mq/<id> does the same), so it skips the push hook, and it is deleted when the
# verdict is read, together with the rest of that run.
#
# AMUX_LAND_GATE_CI_RUST: auto (host critical or local unmeasured), always, off.
# Default (owner, 2026-12-24, cloud for every landing check): always where the
# cloud can take it, which is a repository whose main has the runner pool's
# workflow, on a machine holding the App key that starts one; auto anywhere
# else, so a contributor's clone still gates locally. Set in the Scope tab at global level it applies to the next gate
# of every worker, read from the file here: a worker's environment holds only
# what was set when it started. A value in the environment wins (the runner
# pool sets off, or it would hand its own checks back to itself).
CI_RUST_KEY = "AMUX_LAND_GATE_CI_RUST"


def ci_rust_mode():
    v = os.environ.get(CI_RUST_KEY) or _env_value(os.path.join(SCOPE_HOME, "amux.env"), CI_RUST_KEY)
    return (v or "").strip().lower() or ("always" if has_runner_pool() else "auto")


def has_runner_pool(repo="."):
    if not os.access(os.path.join(SCOPE_HOME, "github-app", "get-token.sh"), os.X_OK):
        return False
    try:
        return subprocess.run(["git", "-C", repo, "cat-file", "-e", "origin/main:.github/workflows/land.yml"],
                              capture_output=True, timeout=30).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


CI_RUST_MODE = ci_rust_mode()
CI_RUST_WORKFLOW = os.environ.get("AMUX_LAND_GATE_CI_RUST_WORKFLOW", "rust.yml")
CI_RUST_JOB = os.environ.get("AMUX_LAND_GATE_CI_RUST_JOB", "test")
CI_RUST_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_CI_RUST_WAIT_S", "3600"))
# One runs-list call (and one jobs call once the run exists) per poll, with a
# freshly minted App token: at 120 s that is at most ~60 calls an hour per gate.
CI_RUST_POLL_S = int(os.environ.get("AMUX_LAND_GATE_CI_RUST_POLL_S", "30"))
# A run still queued on GitHub is not late: the deadline above runs from the
# run's start (amux-cloud, 2026-12-23: one fixed runner, extra checks queue).
# Queue time has its own, longer bound.
CI_QUEUE_MAX_S = int(os.environ.get("AMUX_LAND_GATE_CI_QUEUE_MAX_S", str(6 * 3600)))
CI_QUEUED = ("queued", "waiting", "pending", "requested")


# ONE POLLER FOR EVERY GATE WAITING ON CI (2026-12-23, set-and-forget-landing.md,
# "Wake on events"). Each gate polled GitHub on its own, one runs-list and one
# jobs call per gate per interval. Now a gate registers its ref under
# ~/.amux/land-ci/out, and per interval one gate (whoever creates that
# interval's tick file) lists the workflow's runs once for every registered ref
# and writes each one's run and jobs to ~/.amux/land-ci/state. The others read.
# A gate whose state is missing or older than two intervals polls itself, so a
# poller that died holds nobody. Log: verdict=land_ci_poll outstanding= calls=.
def ci_poll_dir():
    return os.environ.get("AMUX_LAND_CI_DIR") or os.path.join(
        os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"), "land-ci")


def _ci_key(ref):
    return ref.replace("/", "_")


def ci_register(ref, slug, sha, workflow=None, name=None):
    d = ci_poll_dir()
    for sub in ("out", "state", "tick"):
        os.makedirs(os.path.join(d, sub), exist_ok=True)
    try:
        os.remove(os.path.join(d, "state", _ci_key(ref) + ".json"))
    except OSError:
        pass
    with open(os.path.join(d, "out", _ci_key(ref) + ".json"), "w") as f:
        json.dump({"ref": ref, "slug": slug, "sha": sha, "workflow": workflow or CI_RUST_WORKFLOW, "name": name,
                   "pid": os.getpid()}, f)
    slot_ci_wait(ref, True)


def ci_unregister(ref):
    d = ci_poll_dir()
    for sub in ("out", "state"):
        try:
            os.remove(os.path.join(d, sub, _ci_key(ref) + ".json"))
        except OSError:
            pass
    slot_ci_wait(ref, False)


# A GATE WAITING ON CI HOLDS NO LOCAL SLOT'S PLACE (2026-12-24, amux-cicd, the owner's
# 12:43 ask). The light line has one slot, and a light gate whose change touches CI
# config sends its tests to CI and waits up to CI_RUST_WAIT_S plus queue time: from
# 11:53 one such gate held that slot 50+ min at 0% CPU with 9 lands behind it, and the
# one before held it 3690 s. While a gate waits on CI it leaves ci-wait-<ref> in its
# slot (AMUX_LAND_GATE_SLOT, exported by the amux CLI's land_gate_run), and the light
# line counts that slot as not busy and opens one more, so local work stays bounded
# while CI waits stop blocking it. Log: verdict=land_gate_slot_ci_wait.
def slot_ci_wait(ref, waiting):
    slot = os.environ.get("AMUX_LAND_GATE_SLOT", "")
    if not slot or not os.path.isdir(slot):
        return
    mark = os.path.join(slot, "ci-wait-" + _ci_key(ref))
    try:
        if waiting:
            with open(mark, "w") as f:
                f.write("%d\n" % os.getpid())
            log("verdict=land_gate_slot_ci_wait state=waiting slot=%s ref=%s lane=%s" % (
                os.path.basename(slot), ref, lane() or "human"))
        elif os.path.exists(mark):
            os.remove(mark)
            log("verdict=land_gate_slot_ci_wait state=done slot=%s ref=%s lane=%s" % (
                os.path.basename(slot), ref, lane() or "human"))
    except OSError:
        pass


def _pid_alive(pid):
    try:
        os.kill(int(pid), 0)
        return True
    except (OSError, ValueError, TypeError):
        return False


def _ci_read(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def ci_poll_all(clock=time.time):
    """One runs-list call per repository for every registered ref, then one
    jobs call per matched run; each ref's state is written for its gate."""
    d = ci_poll_dir()
    outs, dropped = [], 0
    for n in sorted(os.listdir(os.path.join(d, "out"))):
        x = _ci_read(os.path.join(d, "out", n))
        if not x:
            continue
        # A gate that died never unregistered: on 12-24 the poller was still reading 14 refs,
        # one for a run cancelled 15 h before. A ref names its gate's pid since then.
        if x.get("pid") and not _pid_alive(x["pid"]):
            pool_cancel(x, "gate_gone")
            for sub in ("out", "state"):
                try:
                    os.remove(os.path.join(d, sub, n))
                except OSError:
                    pass
            dropped += 1
            continue
        outs.append(x)
    calls = 0
    for slug, wf in sorted({(o["slug"], o.get("workflow") or CI_RUST_WORKFLOW) for o in outs}):
        rc, body, _ = ci_gh(["api", "repos/%s/actions/workflows/%s/runs?event=workflow_dispatch&per_page=100" % (
            slug, wf)])
        calls += 1
        try:
            runs = json.loads(body).get("workflow_runs") or [] if rc == 0 else None
        except ValueError:
            runs = None
        for o in (o for o in outs if o["slug"] == slug and (o.get("workflow") or CI_RUST_WORKFLOW) == wf):
            # The exact sha the gate pushed: the run's tree is the composed tree.
            # A pool run is matched by its run name, "land <id>" (land.yml's run-name).
            was = _ci_read(os.path.join(d, "state", _ci_key(o["ref"]) + ".json")) or {}
            # GitHub not answering says nothing new: what is known of the run stays.
            run = was.get("run") if runs is None else next((r for r in sorted(runs, key=lambda r: r.get("id") or 0, reverse=True)
                        if r.get("head_sha") == o["sha"] and (not o.get("name") or o["name"] in (
                            r.get("display_title"), r.get("name")))), None)
            jobs_list, verdict, fetch = was.get("jobs") or [] if runs is None else [], None, {}
            if run is not None and o.get("name") and run.get("status") == "completed":
                same = (was.get("run") or {}).get("id") == run.get("id")
                verdict, fetch = (was.get("verdict"), was.get("fetch") or {}) if same else (None, {})
                if not verdict:
                    # One try a poll: this poller serves every gate, so it waits for no one's file.
                    verdict, what, detail = artifact_try(slug, run.get("id"))
                    calls += 1
                    why = "" if verdict else artifact_again(run.get("id"), fetch, what, detail, clock())
                    if why:
                        verdict = {"verdict": "land_unmeasured", "why": why}
            elif run is not None and not o.get("name") and run.get("status") not in CI_QUEUED:
                rc, body, _ = ci_gh(["api", "repos/%s/actions/runs/%s/jobs?per_page=100" % (slug, run.get("id"))])
                calls += 1
                try:
                    jobs_list = json.loads(body).get("jobs") or [] if rc == 0 else []
                except ValueError:
                    jobs_list = []
            tmp = os.path.join(d, "state", ".%s.%d" % (_ci_key(o["ref"]), os.getpid()))
            with open(tmp, "w") as f:
                json.dump({"run": run, "jobs": jobs_list, "verdict": verdict, "fetch": fetch, "at": clock()}, f)
            os.replace(tmp, os.path.join(d, "state", _ci_key(o["ref"]) + ".json"))
    log("verdict=land_ci_poll outstanding=%d calls=%d dropped_dead=%d lane=%s" % (len(outs), calls, dropped, lane() or "human"))


def ci_state(ref, clock=time.time):
    """This ref's latest (run, jobs), polling for everyone when this gate holds
    the interval's tick or its state has gone stale."""
    d = ci_poll_dir()
    now = clock()
    path = os.path.join(d, "state", _ci_key(ref) + ".json")
    st = _ci_read(path)
    claimed = False
    try:
        fd = os.open(os.path.join(d, "tick", str(int(now // max(CI_RUST_POLL_S, 1)))), os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        os.close(fd)
        claimed = True
    except OSError:
        pass
    if claimed or st is None or now - (st.get("at") or 0) > 2 * CI_RUST_POLL_S:
        ci_poll_all(clock)
        st = _ci_read(path)
        for n in os.listdir(os.path.join(d, "tick")):
            if n.isdigit() and int(n) < int(now // max(CI_RUST_POLL_S, 1)) - 10:
                try:
                    os.remove(os.path.join(d, "tick", n))
                except OSError:
                    pass
    st = st or {}
    return st.get("run"), st.get("jobs") or []


def ci_verdict(ref):
    """The land-verdict.json the poller read for a pool run, or None."""
    st = _ci_read(os.path.join(ci_poll_dir(), "state", _ci_key(ref) + ".json")) or {}
    return st.get("verdict")


# ---------- the runner pool (land.yml) ----------
# (2026-12-23, docs/design/land-runner-pool.md and set-and-forget-landing.md.)
# A gate in the CI line that may use the pool sends one land.yml check instead
# of its rust, e2e, checks and push-hook legs: the pool runs `land_gate.py
# --no-review` on base..head and answers land_pass, land_fail or
# land_unmeasured. Review stays here. Owner-tier changes stay local (the pool
# refuses them). land_unmeasured is never a pass: resubmitted at most
# AMUX_LAND_GATE_POOL_RESUBMITS (2) times. A run still queued past
# AMUX_LAND_GATE_CI_QUEUE_MAX_S, or a repository with no land.yml on main, falls
# back to the rust.yml CI legs. AMUX_LAND_GATE_POOL=off keeps the CI legs.
POOL_MODE = os.environ.get("AMUX_LAND_GATE_POOL", "auto").strip().lower() or "auto"
POOL_WORKFLOW = os.environ.get("AMUX_LAND_GATE_POOL_WORKFLOW", "land.yml")
POOL_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_POOL_WAIT_S", str(2 * 3600)))
POOL_RESUBMITS = int(os.environ.get("AMUX_LAND_GATE_POOL_RESUBMITS", "2"))


# A FINISHED ANSWER IS NOT DROPPED FOR A SLOW DOWNLOAD. On 2026-12-26 a hosted run passed a land in 13 min,
# one download failed on this Mac at load 180, and the gate said the run had no verdict and started over.
# A failed fetch is tried again for ARTIFACT_WAIT_S. Only a list from GitHub that names no such file ends it
# sooner, after ARTIFACT_MISSING_S: a file can be listed a little after its run ends, and a run that was
# cancelled never had one. Log: verdict=land_verdict_fetch, with what failed.
ARTIFACT_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_VERDICT_WAIT_S", "600"))
ARTIFACT_MISSING_S = 120


def artifact_try(slug, run_id):
    """One fetch of a finished run's land-verdict.json: (verdict, "", "") or (None, what failed, details). What
    failed is timeout, listing, missing, download or unreadable."""
    d = tempfile.mkdtemp(prefix="land-verdict-")
    try:
        rc, _, err = ci_gh(["run", "download", str(run_id), "--repo", slug, "-n", "land-verdict", "-D", d])
        if rc == 0:
            v = _ci_read(os.path.join(d, "land-verdict.json"))
            return (v, "", "") if v else (None, "unreadable", "land-verdict.json is empty or not JSON")
        if "timed out" in err:
            return None, "timeout", err.strip()[-200:]
        rc, body, lerr = ci_gh(["api", "repos/%s/actions/runs/%s/artifacts?per_page=100" % (slug, run_id)])
        try:
            names = [a.get("name") for a in json.loads(body)["artifacts"]] if rc == 0 else None
        except (ValueError, KeyError, TypeError, AttributeError):
            names = None
        if names is None:
            return None, "listing", (lerr or err).strip()[-200:]
        if "land-verdict" not in names:
            return None, "missing", "GitHub lists %d other artifact(s)" % len(names)
        return None, "download", err.strip()[-200:]
    finally:
        shutil.rmtree(d, ignore_errors=True)


def artifact_again(run_id, seen, what, detail, now):
    """Note a failed fetch in `seen`. "" to try again, else why this run reads unmeasured."""
    seen.setdefault("since", now)
    seen["tries"] = seen.get("tries", 0) + 1
    if what == "missing":
        seen.setdefault("missing_since", now)
    else:
        seen.pop("missing_since", None)
    secs = now - seen["since"]
    over = secs >= ARTIFACT_WAIT_S or (what == "missing" and now - seen["missing_since"] >= ARTIFACT_MISSING_S)
    log("verdict=land_verdict_fetch result=%s what=%s run=%s try=%d secs=%d why=%s lane=%s" % (
        "gave_up" if over else "retry", what, run_id, seen["tries"], secs, re.sub(r"\s+", "_", detail)[:200] or "-", lane() or "human"))
    return "the verdict of run %s could not be fetched in %d tries over %ds: %s (%s)" % (
        run_id, seen["tries"], secs, what, detail) if over else ""


def pool_artifact(slug, run_id, sleep=time.sleep, clock=time.time):
    """A finished run's land-verdict.json, asked for until it is here or artifact_again gives up."""
    seen = {}
    while True:
        v, what, detail = artifact_try(slug, run_id)
        if v:
            if seen:
                log("verdict=land_verdict_fetch result=got run=%s try=%d secs=%d lane=%s" % (
                    run_id, seen["tries"] + 1, clock() - seen["since"], lane() or "human"))
            return v
        why = artifact_again(run_id, seen, what, detail, clock())
        if why:
            return {"verdict": "land_unmeasured", "why": why}
        sleep(min(30, 5 * seen["tries"]))


def owner_settled(owner):
    """Whether this gate's own owner leg is answered: approved, or not required at this scope."""
    return (owner or {}).get("verdict") in ("owner_approved", "owner_not_required")


def pool_reason(repo, tiers, files, owner=None):
    """"" when this gate keeps its CI legs, else why the pool decides. An [owner] change goes to the
    pool once `owner`, this gate's own owner leg, is settled. Kept local whatever the answer, every
    change to the gate itself waited on this Mac: its push-hook checks timed out three times at
    1800 s on 2026-12-25 where a runner took 66 to 112 s on the same commit."""
    if POOL_MODE in ("off", "0", "false", "no") or not ci_line():
        return ""
    if any(in_tier(tiers, "owner", f) for f in files) and not owner_settled(owner):
        log("verdict=land_pool_skipped why=owner_tier lane=%s" % (lane() or "human"))
        return ""   # not approved: nothing of it runs elsewhere
    if sh(["git", "-C", repo, "cat-file", "-e", "origin/main:.github/workflows/%s" % POOL_WORKFLOW]).returncode != 0:
        log("verdict=land_pool_skipped why=no_workflow workflow=%s lane=%s" % (POOL_WORKFLOW, lane() or "human"))
        return ""
    return "ci_line"


def pool_legs_pass(v):
    """Whether every leg a runner measures passed or had nothing to do. A leg that is absent did not run."""
    good = {"rust": ("rust_pass", "rust_not_affected", "rust_none"), "e2e": ("e2e_pass", "e2e_none", "e2e_not_affected"),
            "checks": ("checks_pass", "checks_none"), "push_hooks": ("push_hooks_pass",)}
    legs = v.get("legs") or {}
    return all((legs.get(k) or {}).get("verdict") in ok for k, ok in good.items())


def pool_check(repo, base, composed, sleep=time.sleep, clock=time.time):
    """One land.yml check of base..composed, resubmitted on land_unmeasured.
    Returns pool_pass, pool_fail, pool_unmeasured, or pool_fallback (no run
    could be had: the caller uses the rust.yml legs)."""
    slug = ci_slug(repo)
    t0 = clock()
    last = {}
    for attempt in range(POOL_RESUBMITS + 1):
        lid = "%s-%d-%d" % (composed[:12], os.getpid(), attempt)
        ref = "land-ci/" + lid
        out = {"via": "pool", "pool_id": lid, "ci_commit": composed, "ci_base": base, "attempt": attempt}

        def done(verdict, result, **kw):
            out.update(kw, verdict=verdict, secs=round(clock() - t0))
            log("verdict=land_pool_check result=%s id=%s attempt=%d run=%s secs=%d lane=%s" % (
                result, lid, attempt, out.get("run_url") or "-", out["secs"], lane() or "human"))
            return out
        if not slug:
            return done("pool_fallback", "no_repo")
        ok, err = ci_push(repo, "%s:refs/heads/%s" % (composed, ref))
        if not ok:
            return done("pool_fallback", "push_failed", why=err)
        try:
            ok, err = ci_dispatch(slug, POOL_WORKFLOW, ref, composed, ("id=" + lid, "base=" + base, "head=" + composed), sleep, clock)
            if not ok:
                return done("pool_fallback", "dispatch_failed", why=err)
            ci_register(ref, slug, composed, workflow=POOL_WORKFLOW, name="land " + lid)
            started = None
            t_sub = clock()
            while True:
                run, _ = ci_state(ref, clock)
                v = ci_verdict(ref)
                if run is not None:
                    out["run_url"] = run.get("html_url") or ""
                    if started is None and run.get("status") not in CI_QUEUED:
                        started = clock()
                if v:
                    break
                if started is None and clock() - t_sub >= CI_QUEUE_MAX_S:
                    return done("pool_fallback", "queued", why="land.yml still queued after %ds" % CI_QUEUE_MAX_S)
                if started is not None and clock() - started >= POOL_WAIT_S:
                    last = done("pool_unmeasured", "no_verdict", why="no land-verdict in %ds from the run's start" % POOL_WAIT_S)
                    v = None
                    break
                sleep(CI_RUST_POLL_S)
        finally:
            if sys.exc_info()[0] is not None:
                pool_cancel({"ref": ref, "slug": slug, "name": "land " + lid}, "gate_ended")
            ci_unregister(ref)
            ci_push(repo, ":refs/heads/%s" % ref)
        if v is None:
            continue
        out.update({k: v.get(k) for k in ("blocked_by", "failing", "flaky", "inherited", "run_url", "legs") if v.get(k) is not None})
        if v.get("verdict") == "land_pass":
            return done("pool_pass", "pass")
        if v.get("blocked_by") == ["owner"] and pool_legs_pass(v):
            # A runner cannot ask this server who approved what. pool_reason let the change in because
            # this gate's owner leg is settled, and that leg still blocks the land by itself.
            return done("pool_pass", "pass_owner_judged_here")
        if v.get("verdict") == "land_fail":
            return done("pool_fail", "fail")
        last = done("pool_unmeasured", "unmeasured", why=v.get("why") or "the pool answered land_unmeasured")
        if "owner" in (v.get("blocked_by") or []):
            return last   # resubmitting cannot help
    return last or {"verdict": "pool_unmeasured", "why": "no attempt ran"}


# A LIGHT GATE ON GITHUB'S FREE MACHINES (owner, 2026-12-26, MSG-166772). A gate that compiles
# nothing ran its browser and script tests on this Mac, one gate at a time: on 12-26 one had its push
# checks cut at 1800 s that took a hosted machine 115 s. land-light.yml runs the same legs, chosen by the
# same functions, on two hosted machines (scripts/land-runner/light.py). A pass or a red there stands.
# Anything else is no answer, and this gate goes on as if the route did not exist: the setting off, a
# push or dispatch refused, a job GitHub has not started after LIGHT_START_S, a job lost, a part unmeasured.
# WHILE THIS HOST IS CRITICAL NOTHING OF IT RUNS HERE (2026-12-26). One gate gave GitHub up after 80 s and
# tested on this Mac at load 170: no server in 600 s, no test run, the push checks cut at 1800 s, and a red
# land after 3,702 s. So it waits for its hosted jobs up to LIGHT_CRITICAL_START_S, then joins the runner
# pool's line, and with no answer there it is unmeasured, with the reason (land_light_waits_host_critical).
# Log: verdict=land_light_check. On; AMUX_LAND_GATE_LIGHT_HOSTED=0 turns it off (Scope tab, or the environment).
LIGHT_KEY = "AMUX_LAND_GATE_LIGHT_HOSTED"
LIGHT_WORKFLOW = "land-light.yml"
LIGHT_START_S = int(os.environ.get("AMUX_LAND_GATE_LIGHT_START_S", "45"))
LIGHT_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_LIGHT_WAIT_S", "900"))
LIGHT_CRITICAL_START_S = int(os.environ.get("AMUX_LAND_GATE_LIGHT_CRITICAL_START_S", "1500"))
LIGHT_POLL_S = 5


def light_hosted(repo, tiers, files, owner=None):
    """Whether this gate's tests go to land-light.yml."""
    on = os.environ.get(LIGHT_KEY) or _env_value(os.path.join(SCOPE_HOME, "amux.env"), LIGHT_KEY) or "1"
    if on.strip().lower() not in ("1", "true", "yes", "on") or os.environ.get("AMUX_LAND_GATE_WEIGHT") != "light":
        return False
    why = ""
    if any(in_tier(tiers, "owner", f) for f in files) and not owner_settled(owner):
        why = "owner_tier"   # not approved: nothing of it runs elsewhere
    elif ".github/workflows/" + LIGHT_WORKFLOW in files:
        why = "changes_its_own_judge"   # GitHub reads the workflow from the change's branch
    elif sh(["git", "-C", repo, "cat-file", "-e", "origin/main:.github/workflows/" + LIGHT_WORKFLOW]).returncode != 0:
        why = "no_workflow"
    if why:
        log("verdict=land_light_skipped why=%s lane=%s" % (why, lane() or "human"))
    return not why


HOST_READ_S = 60
_host_read = {}


def host_critical():
    """(why this host is critical or "", load per core over 5 min). The server's host_guard rule: its load
    limit, read here, and the level `amux resources` reports. The load comes first because that command does
    not answer on a host this busy, and no answer is critical too. Read once a minute. A GitHub or pool
    runner is a machine of its own and never critical: there is nowhere else to send its check.
    AMUX_LAND_GATE_PRESSURE pins it (tests)."""
    if time.time() - _host_read.get("at", 0) < HOST_READ_S:
        return _host_read["got"]
    try:
        per = os.getloadavg()[1] / (os.cpu_count() or 1)
    except OSError:
        per = 0.0
    pin = os.environ.get("AMUX_LAND_GATE_PRESSURE")
    if not pin and (one_build() or os.environ.get("GITHUB_ACTIONS") == "true"):
        return "", per
    if not pin and per >= float(os.environ.get("AMUX_HOST_LOAD_CRITICAL") or 2.5):
        why = "load %.2f per core over 5 min" % per
    else:
        level = pin or memory_level()
        why = "host pressure critical" if level == "critical" else ""
        if level == "unmeasured" and shutil.which("amux"):
            why = "`amux resources` gave no reading"
    _host_read.update(at=time.time(), got=(why, per))
    return why, per


def host_level():
    """The pressure word every leg goes by: critical by host_critical's rule, else what memory_level says."""
    return os.environ.get("AMUX_LAND_GATE_PRESSURE") or ("critical" if host_critical()[0] else memory_level())


class MainUnasked(RuntimeError):
    """A leg failed here and this critical host does not run the same tests on main."""


def pool_or_say(repo, base, composed, why):
    """The runner pool's verdict on this land, or pool_unmeasured with `why` and what keeps it from the pool."""
    bar = "nothing of an [owner] change runs elsewhere before the owner approves it" if _owner_waits["files"] else pool_bar(repo)
    if not bar:
        return pool_wait(repo, base, composed)
    return {"verdict": "pool_unmeasured", "why": "this host is critical (%s), %s, and the runner pool cannot take it: %s" % (
        host_critical()[0], why, bar)}


def ask_main_elsewhere(repo, base, composed, legs):
    """Legs that failed here while the host was critical do not know whether main fails too. The pool runs the
    land and tells the two apart, so its answer replaces theirs. Without one they stay unmeasured."""
    asked = [k for k in ("rust", "e2e", "checks") if (legs.get(k) or {}).get("main_unasked")]
    if not asked:
        return
    print("land gate: %s failed here and this host is critical, so the runner pool decides" % ", ".join(asked), flush=True)
    v = pool_or_say(repo, base, composed, "so whether main fails the same tests is not asked here")
    log("verdict=land_main_asked_elsewhere legs=%s result=%s lane=%s" % (",".join(asked), v["verdict"], lane() or "human"))
    legs["pool"] = v
    if v["verdict"] in ("pool_pass", "pool_fail"):
        here = {k: legs[k].get("failing_here") for k in asked}
        legs.update(pool_side(v))
        for k in asked:
            legs[k]["failing_here"] = here[k]


def light_waits(where):
    """Whether a light gate must stay off this host, logged once for each place it waits in."""
    why, per = host_critical()
    if why and where not in _host_read.setdefault("said", set()):
        _host_read["said"].add(where)
        log("verdict=land_light_waits_host_critical where=%s load5_per_core=%.2f why=%s lane=%s" % (
            where, per, why.replace(" ", "_"), lane() or "human"))
        print("land gate: this host is critical (%s), so its tests wait for %s and do not run here" % (
            why, "GitHub's machines" if where == "hosted" else "the runner pool"), flush=True)
    return bool(why)


def light_route(repo, base, composed, light, legs):
    """Where a light gate's tests run: GitHub's machines when `light`, then the runner pool while this host
    is critical, else pool_fallback, which is here. A critical host is never `here`."""
    v = {"verdict": "pool_fallback", "why": (legs.get("light") or {}).get("why") or "the hosted route is not open to it"}
    if light:
        v = light_check(repo, base, composed)
        if v["verdict"] == "pool_fallback":
            legs["light"] = {"verdict": "light_no_answer", "why": v.get("why"), "run_url": v.get("run_url")}
    if v["verdict"] != "pool_fallback" or not light_waits("pool"):
        return v
    return pool_or_say(repo, base, composed, "GitHub's machines gave no answer (%s)" % v.get("why"))


# WHETHER MAIN KEEPS A SERVER, IN ONE FILE FOR EVERY LIGHT LAND ON THIS MAC. Asked for each land by itself
# it took 18 s at load 55 and 67 s on 2026-12-26 10:45, most of it reading the source tree twice. The file
# holds the newest server a run on main keeps. A light gate starts the lookup when it starts, unless the
# file is fresh, and by the time it needs the answer the file has it. It decides one thing, whether to
# dispatch: the hosted job chooses and judges the server itself, so a stale file costs a fallback at most.
LIGHT_SERVER_FRESH_S = 240
LIGHT_SERVER_STALE_S = 3600
LIGHT_SERVER_WAIT_S = 10
_light_lookup = {"thread": None}


def light_server_file():
    return os.path.join(ci_poll_dir(), "main-server.json")


def light_server_refresh(repo, clock=time.time):
    """Ask GitHub and write the file. One gate at a time; another's answer is as good."""
    t0, path = clock(), light_server_file()
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".lock", "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        if clock() - ((_ci_read(path) or {}).get("at") or 0) < LIGHT_SERVER_FRESH_S:
            return
        sys.path.insert(0, os.path.join(HERE, "land-runner"))
        import light
        failed = []

        def ask(p):
            rc, body, _ = ci_gh(["api", p])
            try:
                return json.loads(body) if rc == 0 else failed.append(p) or {}
            except ValueError:
                return failed.append(p) or {}
        run = light.newest_server(ci_slug(repo), ask)
        if failed and not run:   # GitHub did not answer, which is not "none": the last answer stays
            log("verdict=land_light_server_lookup result=unread secs=%d" % (clock() - t0))
            return
        _write_json(path, {"at": clock(), "run": run.get("id"), "commit": run.get("head_sha"), "head_commit": {"timestamp": (run.get("head_commit") or {}).get("timestamp")}})
        log("verdict=land_light_server_lookup result=%s commit=%s secs=%d" % (run.get("id") or "none", str(run.get("head_sha") or "-")[:12], clock() - t0))


def light_server_start(repo):
    """Begin the lookup beside whatever else the gate does first."""
    def quietly():
        try:
            light_server_refresh(repo)
        except Exception as e:  # noqa: BLE001 - light_server reads the file, or says there is none
            log("verdict=land_light_server_lookup result=error why=%s" % type(e).__name__)
    if time.time() - ((_ci_read(light_server_file()) or {}).get("at") or 0) >= LIGHT_SERVER_FRESH_S:
        _light_lookup["thread"] = threading.Thread(target=quietly, daemon=True)
        _light_lookup["thread"].start()


def light_server(repo, base, wait_s=None):
    """Why land-light.yml would find no server for this land's browser tests, or "". Waits for a lookup that
    is still running, LIGHT_SERVER_WAIT_S at most, and then takes the last answer if it is under an hour old.
    The bound is on the whole call, the git read included."""
    t0, th = time.time(), _light_lookup["thread"]
    end = t0 + (LIGHT_SERVER_WAIT_S if wait_s is None else wait_s)
    if th:
        th.join(max(0, end - t0 - 2))
    x = _ci_read(light_server_file()) or {}
    age = time.time() - (x.get("at") or 0)
    if not x or age > LIGHT_SERVER_STALE_S:
        why = "whether main keeps a server is not known yet"
    elif not x.get("run"):
        why = "no run on main keeps a server"
    else:
        sys.path.insert(0, os.path.join(HERE, "land-runner"))
        import light
        try:
            at = git(repo, "show", "-s", "--format=%ct", base, check=False, timeout=max(1, end - time.time())).strip()
        except subprocess.TimeoutExpired:
            at = ""
        behind = light.hours_behind(x, at) if at else None
        why = "git did not say in time how old this land's base is" if not at else "" if behind is not None and behind <= light.SERVER_MAX_BEHIND_H else "the newest server main keeps is %s hours behind this land's base" % behind
    log("verdict=land_light_server source=%s run=%s answer_age_s=%s secs=%.1f why=%s lane=%s" % (
        "none" if why else "artifact", x.get("run") or "-", round(age) if x else "-", time.time() - t0, re.sub(r"\s+", "_", why) or "-", lane() or "human"))
    return why


def light_check(repo, base, composed, sleep=time.sleep, clock=time.time):
    """One land-light.yml check of base..composed: pool_pass, pool_fail, or pool_fallback (no answer)."""
    return hosted_check(repo, base, composed, LIGHT_WORKFLOW, "light", LIGHT_WAIT_S, patient=lambda: light_waits("hosted"),
                        sleep=sleep, clock=clock)


CANCEL_S = 60
START_UNREAD_S = 300


def has_machine(job):
    """Whether a job left GitHub's queue: its status and its runner say so. Never its started_at, which GitHub
    fills with the time it was asked for: jobs cancelled in the queue all read as started 0 s later."""
    return job.get("status") not in CI_QUEUED or bool(job.get("runner_name"))


def cancel_for_certain(slug, find, run, sleep=time.sleep, clock=time.time):
    """End a run this gate gave up on, and read back that it ended. GitHub answers a cancel before it acts on
    it, and a cancel that timed out here did nothing: a run left alone takes three machines for up to 25 min.
    `find()` looks for one that was asked for and never listed. After half the time GitHub is asked to force it."""
    t0, n, state = clock(), 0, "unread"
    while True:
        run = run if run.get("id") else find()
        if run.get("id"):
            n += 1
            force = clock() - t0 >= CANCEL_S / 2
            ci_gh(["api", "-X", "POST", "repos/%s/actions/runs/%s/%s" % (slug, run["id"], "force-cancel" if force else "cancel")])
            rc, body, _ = ci_gh(["api", "repos/%s/actions/runs/%s" % (slug, run["id"])])
            try:
                now = json.loads(body) if rc == 0 else {}
            except ValueError:
                now = {}
            state = now.get("conclusion") or now.get("status") or "unread"
            if now.get("status") == "completed":
                break
        if clock() - t0 >= CANCEL_S:
            break
        sleep(5)
    ended = state not in ("unread", "queued", "in_progress", "waiting", "pending", "requested")
    log("verdict=land_hosted_cancel result=%s run=%s state=%s tries=%d secs=%d lane=%s" % (
        "ended" if ended else "not_confirmed" if run.get("id") else "never_listed", run.get("id") or "-", state, n, clock() - t0, lane() or "human"))


def hosted_check(repo, base, composed, workflow, tag, wait_s, inputs=(), leave=None, began=None, patient=None, start_s=None,
                 sleep=time.sleep, clock=time.time):
    """One check on GitHub's own machines. While its jobs wait for one, `leave()` is asked at every poll
    whether to give the request up, and past `start_s` (LIGHT_START_S) `patient()` whether to go on waiting, up to
    LIGHT_CRITICAL_START_S; `began()` is called once, when every job has started."""
    slug, t0 = ci_slug(repo), clock()
    start_s = LIGHT_START_S if start_s is None else start_s
    lid = "%s-%d-%s" % (composed[:12], os.getpid(), tag)
    ref, run, over = "land-ci/" + lid, {}, False
    out = {"via": tag, "pool_id": lid, "ci_commit": composed, "ci_base": base}

    def done(verdict, result, why="", **kw):
        out.update(kw, verdict=verdict, secs=round(clock() - t0), **({"why": why} if why else {}))
        log("verdict=land_%s_check result=%s id=%s run=%s secs=%d why=%s lane=%s" % (
            tag, result, lid, out.get("run_url") or "-", out["secs"], re.sub(r"\s+", "_", why)[:200] or "-", lane() or "human"))
        if verdict == "pool_fallback":
            print("land gate: GitHub's machines gave no answer (%s: %s); %s" % (
                result, why, "testing here" if tag == "light" and not host_critical()[0] else "the runner pool decides"), flush=True)
        return out

    def machines():
        """(whether every job has a machine, whether GitHub answered)."""
        nonlocal run
        if not run.get("id"):
            run, heard = started_run(slug, workflow, ref, composed)
            if not run:
                return False, heard
        rc, body, _ = ci_gh(["api", "repos/%s/actions/runs/%s/jobs?per_page=20" % (slug, run["id"])])
        try:
            jobs = json.loads(body)["jobs"] if rc == 0 else None
        except (ValueError, KeyError, TypeError):
            jobs = None
        return bool(jobs) and all(map(has_machine, jobs)), jobs is not None

    def find():
        # Not one that was cancelled: a land that tries again uses the same branch, and read its first try's run.
        return started_run(slug, workflow, ref, composed)[0]

    def ask(path):
        rc, body, _ = ci_gh(["api", "repos/%s/actions/%s" % (slug, path)])
        try:
            return json.loads(body) if rc == 0 else {}
        except ValueError:
            return {}

    if not slug:
        return done("pool_fallback", "no_repo", "origin is not on GitHub")
    ok, err = ci_push(repo, "%s:refs/heads/%s" % (composed, ref))
    if not ok:
        return done("pool_fallback", "push_failed", err)
    slot_ci_wait(ref, True)   # nothing runs here while it waits, so the light line opens another slot
    try:
        ok, err = ci_dispatch(slug, workflow, ref, composed, ("id=" + lid, "base=" + base, "head=" + composed, *inputs), sleep, clock)
        if not ok:
            over = ref not in _unsure   # one it may have started is looked for once more, and cancelled, below
            return done("pool_fallback", "dispatch_failed", err)
        t_sub, started, queued = clock(), False, 0
        while True:
            run = (ask("runs/%s" % run["id"]) or run) if run.get("id") else find()
            out["run_url"] = run.get("html_url") or ""
            if run.get("status") == "completed":
                over = True
                break
            if not started:
                started, _ = machines()
                if started and began:
                    began()
            if not started and leave and leave():
                return done("pool_fallback", "pool_first", "a pool runner came free before its jobs had started")
            waited = clock() - t_sub
            if not started:
                queued = waited if start_s > LIGHT_START_S else max(0, waited - LIGHT_START_S)   # a wait for a machine is not the check's time
            if not started and waited >= start_s and not (patient and waited < LIGHT_CRITICAL_START_S and patient()):
                # Under load one question takes 10 to 20 s, so the look above may have been asked before the time was
                # up. Only a look asked now, and answered, says that a job has not started.
                started, heard = machines()
                if started:
                    if began:
                        began()
                    continue
                if heard:
                    return done("pool_fallback", "not_started", "a job had not started after %ds" % waited)
                if waited >= start_s + START_UNREAD_S:
                    return done("pool_fallback", "start_unread", "GitHub did not say in %ds whether its jobs had started" % waited)
            if waited - queued >= wait_s:
                return done("pool_fallback", "no_verdict", "no answer in %ds" % waited)
            sleep(LIGHT_POLL_S)
        v = pool_artifact(slug, run["id"], sleep, clock)
        if (v.get("base"), v.get("head")) != (base, composed):
            return done("pool_fallback", "unmeasured", v.get("why") or "the verdict is for another change")
        kept = {k: v[k] for k in ("blocked_by", "failing", "flaky", "inherited", "legs") if v.get(k) is not None}
        for p in ((v.get("legs") or {}).get("e2e") or {}).get("parts") or []:
            s = p.get("main_server") or {}
            if s:   # a hosted Rust land tests its own server
                log("verdict=land_light_server_used commit=%s exact=%s hours_behind=%s source=%s id=%s" % (
                    str(s.get("commit") or "-")[:12], s.get("exact"), s.get("hours_behind", "-"), str(s.get("source")).replace(" ", "_"), lid))
        if v.get("verdict") == "land_pass" and pool_legs_pass(v):
            return done("pool_pass", "pass", **kept)
        if v.get("verdict") == "land_fail":
            return done("pool_fail", "fail", **kept)
        return done("pool_fallback", "unmeasured", "; ".join(map(str, v.get("failing") or [])) or str(v.get("verdict")))
    finally:
        if not over:
            cancel_for_certain(slug, find, run, sleep, clock)
        slot_ci_wait(ref, False)
        dropped, _ = ci_push(repo, ":refs/heads/%s" % ref)
        if not dropped:
            log("verdict=land_light_ref_drop_failed ref=%s" % ref)


# A RUST LAND THAT WAITS FOR THE POOL MAY START ON GITHUB'S MACHINES (2026-12-26, MSG-166772). The
# pool's wait was 2,200 s at the median that day, and a hosted check of a Rust change takes about 330 to
# 440 s once it starts. So while a land stands in the pool's line it may also ask for hosted machines, and
# whichever STARTS first runs it: a runner that comes free cancels the hosted run while that still waits,
# and a hosted run whose jobs have all started takes the land out of the line. No land is checked twice.
# A hosted run that gives no answer puts the land back in line at the place it had, and it does not
# try again. Off unless AMUX_LAND_GATE_HOSTED_RUST=1.
#
# land-hosted.yml starts from the build of main that land-warm.yml keeps; the gate names the run, and the
# land's jobs ask GitHub whether it was land-warm.yml's own on main before they use it.
HOSTED_KEY = "AMUX_LAND_GATE_HOSTED_RUST"
HOSTED_WORKFLOW, WARM_WORKFLOW = "land-hosted.yml", "land-warm.yml"
HOSTED_WAIT_S = int(os.environ.get("AMUX_LAND_GATE_HOSTED_WAIT_S", "1500"))
# How long a land's three jobs may wait for a machine. Of 50 jobs nobody gives up on, 70% had one within 45 s and
# all within 279 s (2026-12-26 15:29 to 17:32); 13 of 26 lands gave up at 45 s, and each start they dropped was
# asked for again. The land keeps its place in the pool's line meanwhile, and whichever starts first runs it.
HOSTED_START_S = int(os.environ.get("AMUX_LAND_GATE_HOSTED_START_S", "300"))
HOSTED_RETRY_S = int(os.environ.get("AMUX_LAND_GATE_HOSTED_RETRY_S", "300"))
# Three machines a land. Two lands leave the rest of the 20 to main's own runs and the light lands.
HOSTED_MAX = int(os.environ.get("AMUX_LAND_GATE_HOSTED_MAX", "2"))


def warm_run(repo, base):
    """The newest run of land-warm.yml on main that built an ancestor of `base`, or "". """
    rc, body, _ = ci_gh(["api", "repos/%s/actions/workflows/%s/runs?branch=main&event=push&status=success&per_page=10" % (ci_slug(repo), WARM_WORKFLOW)])
    try:
        runs = json.loads(body).get("workflow_runs") or [] if rc == 0 else []
    except ValueError:
        runs = []
    for r in runs:
        if re.fullmatch(r"[0-9a-f]{40}", str(r.get("head_sha"))) and is_ancestor(repo, r["head_sha"], base):
            return str(r.get("id") or "")
    return ""


def hosted_slot():
    """An open, locked file while fewer than HOSTED_MAX lands use hosted machines, else None."""
    for n in range(HOSTED_MAX):
        f = open(os.path.join(pool_queue_dir(), "hosted-%d.lock" % n), "a")
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return f
        except OSError:
            f.close()
    return None


def hosted_rust_on(repo, base, composed):
    """Whether a land in the pool's line may ask for hosted machines too."""
    on = os.environ.get(HOSTED_KEY) or _env_value(os.path.join(SCOPE_HOME, "amux.env"), HOSTED_KEY) or ""
    if on.strip().lower() not in ("1", "true", "yes", "on"):
        return False
    why = ""
    if ".github/workflows/" + HOSTED_WORKFLOW in git(repo, "diff", "--name-only", base, composed).splitlines():
        why = "changes_its_own_judge"   # GitHub reads the workflow from the change's branch
    elif sh(["git", "-C", repo, "cat-file", "-e", "origin/main:.github/workflows/" + HOSTED_WORKFLOW]).returncode != 0:
        why = "no_workflow"
    if why:
        log("verdict=land_hosted_skipped why=%s lane=%s" % (why, lane() or "human"))
    return not why


def hosted_try(repo, base, composed, claim, withdraw, sleep=time.sleep, clock=time.time):
    """One attempt at hosted machines for a land in line. ("claimed", None) when a pool runner came first,
    ("answer", verdict), ("none", why) when nothing started, ("lost", why) when it started and gave no answer."""
    slot = hosted_slot()
    if slot is None:
        return "none", "%d lands use hosted machines already" % HOSTED_MAX
    try:
        warm = warm_run(repo, base)
        if not warm:
            return "none", "land-warm.yml has no build of main for it"
        got, began = [], []

        def leave():
            if claim():
                got.append(1)
            return bool(got)
        v = hosted_check(repo, base, composed, HOSTED_WORKFLOW, "hosted", HOSTED_WAIT_S, inputs=("warm=" + warm,), leave=leave,
                         began=lambda: (began.append(1), withdraw()), start_s=HOSTED_START_S, sleep=sleep, clock=clock)
        if got:
            return "claimed", None
        if v["verdict"] != "pool_fallback":
            return "answer", v
        return ("lost" if began else "none"), str(v.get("why") or "")
    finally:
        slot.close()


# Batching. The pool is one box running one check at a time, so lands that
# wait in the CI line together are checked together: each gate files a
# request, and whichever gate holds the queue lock stacks every waiting
# request on one base into one chain (base, base+A, base+A+B, ...), checks
# the chain's tip once, and on red bisects the chain's prefixes with further
# checks. A request before the first red prefix passes, the one that turns it
# red fails, and the ones after it wait for the next round. A request that
# does not merge onto the stack is left for the next round too, where it
# leads its own stack.
POOL_BATCH_MAX = int(os.environ.get("AMUX_LAND_GATE_POOL_BATCH_MAX", "12"))
# Probes run at once in a red round's search, one per land runner (Hetzner and
# the GKE scale set, 2 on 2026-12-25). The first wave checks the stack's tip and
# a split point together. On 12-25 every red round of 9 to 11 lands ran 5 probes
# one after another, 30 min each, while the second runner sat idle.
POOL_PARALLEL = max(1, int(os.environ.get("AMUX_LAND_GATE_POOL_PARALLEL", "2")))


def pool_points(lo, hi, k):
    """Up to k probe indexes splitting [lo, hi) into k+1 parts, ascending."""
    return sorted({lo + (hi - lo) * j // (k + 1) for j in range(1, k + 1)} & set(range(lo, hi)))


def pool_wave(repo, base, chain, idxs, check):
    """Check each chain[i] for i in idxs, at once when there are several."""
    if len(idxs) == 1:
        return {idxs[0]: check(repo, base, chain[idxs[0]][1])}
    import concurrent.futures
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(idxs)) as ex:
        futs = {i: ex.submit(check, repo, base, chain[i][1]) for i in idxs}
        return {i: f.result() for i, f in futs.items()}


def pool_cancel(x, why):
    """Cancel the pool run a registered ref names, unless it has ended. Nobody
    reads its answer once its gate is gone, and it holds a runner about 25 min."""
    if not x.get("name"):
        return   # a rust.yml run: its branch's own concurrency group ends it
    run = (_ci_read(os.path.join(ci_poll_dir(), "state", _ci_key(x["ref"]) + ".json")) or {}).get("run") or {}
    if not run.get("id") or run.get("status") == "completed":
        return
    rc, _, _ = ci_gh(["run", "cancel", str(run["id"]), "--repo", x["slug"]])
    log("verdict=land_pool_run_cancelled run=%s rc=%d why=%s" % (run["id"], rc, why))


# ONE CHECK PER LAND, ON THE NEXT FREE RUNNER (owner, 2026-12-25: "Ensure one slow or
# failed land cannot unnecessarily block unrelated lands"). The batch round above holds
# one queue lock while it bisects, so every waiting land waited for every other's red:
# 45 checks decided 39 lands in 24 h, and one round ran from 05:09 to past 11:00. Over
# those 36 h 14 of 50 lands were red. At that rate a batch of 10 costs 1.23 checks a
# land and a batch of one costs 1, so a land now has a check of its own, and starts it
# when a runner is free: at most AMUX_LAND_GATE_POOL_RUNNERS out at once, oldest first.
# The lock covers only that choice. A claim names its gate's pid, so a gate that dies
# gives its runner back at the next choice. AMUX_LAND_GATE_POOL_ONE=0 is the batch round.
POOL_ONE = os.environ.get("AMUX_LAND_GATE_POOL_ONE", "1").strip().lower() not in ("0", "false", "no", "off")
POOL_RUNNERS = max(1, int(os.environ.get("AMUX_LAND_GATE_POOL_RUNNERS", "4")))


def pool_runners():
    """How many land checks may run at once: the number in ~/.amux/land-ci/pool/runners when there is one,
    read at every poll, else POOL_RUNNERS. A gate reads its environment once, at its start, so a runner set
    that grew at 21:40 on 2026-12-25 stayed idle while lands waited 13 minutes for one of the first four."""
    try:
        with open(os.path.join(pool_queue_dir(), "runners")) as f:
            n = int(f.read().strip())
        return n if 1 <= n <= 32 else POOL_RUNNERS
    except (OSError, ValueError):
        return POOL_RUNNERS


# A land that waited this long is put on today's main before a machine takes it (onto_now).
ONTO_NOW_S = int(os.environ.get("AMUX_LAND_GATE_ONTO_NOW_S", "120"))


def release_priority():
    """scripts/release_priority.py, or None where it is not beside this file."""
    try:
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        import release_priority as rp
        return rp
    except ImportError as e:
        log("verdict=land_pool_priority_unread why=%s" % str(e).replace(" ", "_")[:120])
        return None
    finally:
        sys.path.pop(0)


_PRIORITY_SAID = {}   # key -> when its mismatch was last logged: the line is read every few seconds


def pool_settings():
    """The settings in force, each raise confirmed by the server. Read before the line is locked.
    (None, {}) is the order of arrival: no reader beside this file, or AMUX_RELEASE_PRIORITY=0."""
    rp = release_priority()
    if rp is None or rp.off():
        return None, {}

    def ask(keys):
        code, d = api("GET", "/api/pipelines/priority?keys=" + ",".join(keys))
        return d.get("set") if code == 200 and isinstance(d.get("set"), dict) else None
    every = rp.read()
    kept = rp.confirmed(every, ask)
    for k in sorted(set(every) - set(kept)):
        if time.time() - _PRIORITY_SAID.get(k, 0) < 300:
            continue
        _PRIORITY_SAID[k] = time.time()
        log("verdict=land_pool_priority_mismatch key=%s state=%s: no head start without the server's word" % (k, every[k]["state"]))
    return rp, kept


def pool_order(waiting, settings=None):
    """Waiting requests, `{id: record}`, in the order they get a runner: a change's own priority,
    else its worker's, then arrival. Read on every poll, so a change of mind moves a check that is
    already waiting. It is order only: every request still gets the same check."""
    rp, every = settings or pool_settings()
    if rp is None:
        return sorted(waiting, key=lambda n: (float(waiting[n].get("at") or 0), n))

    def place(n):
        r = waiting[n]
        keys = list(r.get("requests") or []) + list(r.get("patches") or [])
        return (float(r.get("at") or 0) - rp.head_start(every, keys, r.get("lane") or "")[1], n)
    return sorted(waiting, key=place)


# How long a runner may stay free while everybody waiting puts somebody else first. Gates of different
# ages order the line differently (arrival only, before priorities), so two could each wait for the
# other, and all behind them, until CI_QUEUE_MAX_S. Whoever is first claims within one 5 s poll.
POOL_IDLE_S = 30


def pool_idle(d, claimed, clock=time.time):
    """Seconds a runner has been free with these claims out. Called with the line locked."""
    path = os.path.join(d, ".idle")
    was = _ci_read(path) or {}
    if was.get("claimed") != claimed or not isinstance(was.get("at"), (int, float)):
        was = {"claimed": claimed, "at": clock()}
        _write_json(path, was)
    return clock() - was["at"]


def pool_claim(rid, runners=None):
    """Try to take a runner for waiting request `rid`. (claimed, place, why)."""
    d = os.path.join(pool_queue_dir(), "one")
    os.makedirs(d, exist_ok=True)
    limit = runners or pool_runners()
    settings = pool_settings()
    with open(os.path.join(d, ".lock"), "a") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        waiting, busy = {}, []
        for n in sorted(x for x in os.listdir(d) if not x.startswith(".")):
            r = _ci_read(os.path.join(d, n))
            if not r or not shell_pid_alive(r.get("pid")):
                try:
                    os.remove(os.path.join(d, n))
                except OSError:
                    pass
                log("verdict=land_pool_claim_reclaimed id=%s claimed=%s why=gate_gone" % (n, bool((r or {}).get("claimed"))))
                continue
            if r.get("claimed"):
                busy.append(n)
            else:
                waiting[n] = r
        out, order = len(busy), pool_order(waiting, settings)
        place = order.index(rid) + 1 if rid in waiting else 0
        # A runner nobody takes: seen again at every poll, and forgotten when a claim comes or goes.
        idle = pool_idle(d, busy) if place and out < limit else 0
        if not place or (place > limit - out and idle < POOL_IDLE_S):
            return False, place, "%d of %d runners in use" % (out, limit)
        if place > limit - out:
            log("verdict=land_pool_order_disagreed id=%s place=%d idle_s=%d first=%s: nobody ahead took a free runner" % (rid, place, idle, order[0]))
        r = _ci_read(os.path.join(d, rid))
        _write_json(os.path.join(d, rid), dict(r, claimed=time.time()))
        came = sorted(waiting).index(rid) + 1
        if came != place:
            log("verdict=land_pool_priority id=%s lane=%s place=%d arrived=%d of=%d" % (rid, r.get("lane") or "human", place, came, len(order)))
        return True, place, ""


def _write_json(path, x):
    tmp = os.path.join(os.path.dirname(path), ".%s.%d" % (os.path.basename(path), os.getpid()))
    with open(tmp, "w") as f:
        json.dump(x, f)
    os.replace(tmp, path)


def onto_now(repo, base, composed):
    """(base, head, why it cannot land): the change on main as it is now that a machine is free for it.

    A land used to be checked on the main it saw when it joined the line. On 2026-12-27 that was up to six hours old:
    each machine compiled everything main had changed since, 345 to 530 s against about 70 s for a near base, two spent
    over an hour showing that main's CRM tests were broken back then, and 7 of 29 waiting changes no longer merged,
    which each would have learned after its check. Commits are replayed one by one, with their own messages, and no
    working tree is touched. What this cannot tell is left as it was."""
    try:
        sh(["git", "-C", repo, "fetch", "-q", "origin", "main"], timeout=300, check=True)
        main = git(repo, "rev-parse", "origin/main").strip()
        if main == base or not is_ancestor(repo, base, main):
            return base, composed, ""
        tip = main
        for c in git(repo, "rev-list", "--reverse", "--first-parent", "%s..%s" % (base, composed)).split():
            r = sh(["git", "-C", repo, "merge-tree", "--write-tree", "--name-only", "--no-messages", "--merge-base", c + "^", tip, c])
            out = [l for l in r.stdout.splitlines() if l]
            if r.returncode == 1:
                files, conf = sorted(set(out[1:])), regen_conf(repo, main)
                if files and all(is_generated(f, conf) for f in files):
                    return base, composed, ""   # amux land renders these again when it lands
                return main, composed, "it no longer merges with main: " + ", ".join(files[:8])
            if r.returncode != 0 or not out:
                raise RuntimeError((r.stderr or "merge-tree said nothing").strip()[-200:])
            if out[0] == git(repo, "rev-parse", tip + "^{tree}").strip():
                continue   # main has it already
            who = git(repo, "show", "-s", "--format=%an%x00%ae%x00%aI%x00%B", c).split("\0", 3)
            env = dict(os.environ, GIT_AUTHOR_NAME=who[0], GIT_AUTHOR_EMAIL=who[1], GIT_AUTHOR_DATE=who[2])
            r = subprocess.run(["git", "-C", repo, "commit-tree", out[0], "-p", tip], input=who[3], env=env, capture_output=True, text=True, timeout=120)
            if r.returncode != 0:
                raise RuntimeError(r.stderr.strip()[-200:])
            tip = r.stdout.strip()
        return main, tip, ""
    except (RuntimeError, OSError, subprocess.SubprocessError, IndexError) as e:
        log("verdict=land_pool_onto_now result=unmeasured why=%s lane=%s" % (re.sub(r"\s+", "_", str(e))[:200], lane() or "human"))
        return base, composed, ""


def pool_one(repo, base, composed, sleep=time.sleep, clock=time.time, check=None, asked=None):
    """This land's own check: wait for a free runner, run it, return its verdict."""
    d = os.path.join(pool_queue_dir(), "one")
    os.makedirs(d, exist_ok=True)
    rid = "%d-%d-%s" % (int((asked or clock()) * 1000), os.getpid(), composed[:12])   # its place is when it first asked
    path, t0, said = os.path.join(d, rid), clock(), 0
    # What a rebase leaves alone, so a priority set on the message or on the patch finds this check.
    rp = release_priority()
    keys = rp.keys_of(repo, "%s..%s" % (base, composed)) if rp else []
    ask = {"base": base, "head": composed, "pid": os.getpid(), "lane": lane(), "at": t0,
           "requests": [k for k in keys if k.startswith("MSG-")], "patches": [k for k in keys if not k.startswith("MSG-")]}
    _write_json(path, ask)
    slot_ci_wait("pool-" + rid, True)
    hosted, next_try = hosted_rust_on(repo, base, composed), t0
    try:
        while True:
            ok, place, why = pool_claim(rid)
            if ok:
                break
            if clock() - t0 >= CI_QUEUE_MAX_S:
                log("verdict=land_pool_one id=%s result=no_runner waited_s=%d lane=%s" % (rid, clock() - t0, lane() or "human"))
                return {"verdict": "pool_fallback", "why": "no free runner in %ds" % (clock() - t0)}
            if hosted and clock() >= next_try:
                how, v = hosted_try(repo, base, composed, lambda: pool_claim(rid)[0], lambda: os.remove(path), sleep, clock)
                if how == "claimed":
                    break
                if how == "answer":
                    log("verdict=land_pool_one id=%s result=%s waited_s=%d secs=%s via=hosted lane=%s" % (
                        rid, v["verdict"], clock() - t0 - v.get("secs", 0), v.get("secs", "-"), lane() or "human"))
                    return dict(v, batch=1, queue_s=round(clock() - t0 - v.get("secs", 0)))
                log("verdict=land_hosted_no_start how=%s why=%s id=%s lane=%s" % (how, re.sub(r"\s+", "_", v)[:200], rid, lane() or "human"))
                if how == "lost":   # it left the line when its jobs started: back to the same place
                    _write_json(path, ask)
                    hosted = False
                next_try = clock() + HOSTED_RETRY_S
                continue
            if clock() - said >= 300:
                said = clock()
                print("land gate: waiting for a land runner at place %d (%s), %ds so far" % (place, why, clock() - t0), flush=True)
            sleep(min(5, CI_RUST_POLL_S))
        waited = round(clock() - t0)
        if waited >= ONTO_NOW_S:
            was, (base, composed, stale) = base, onto_now(repo, base, composed)
            log("verdict=land_pool_onto_now result=%s was=%s now=%s waited_s=%d lane=%s" % (
                "conflict" if stale else "on_main" if base == composed else "same" if base == was else "moved", was[:12], base[:12], waited, lane() or "human"))
            if stale:
                return {"verdict": "pool_fail", "failing": [stale], "why": stale, "ci_base": base, "batch": 1, "queue_s": waited, "secs": 0}
            if base == composed:
                return {"verdict": "pool_pass", "why": "main has this change already", "ci_base": base, "batch": 1, "queue_s": waited, "secs": 0}
        res = dict((check or pool_check)(repo, base, composed), batch=1, queue_s=waited)
        log("verdict=land_pool_one id=%s result=%s waited_s=%d secs=%s lane=%s" % (
            rid, res["verdict"], waited, res.get("secs", "-"), lane() or "human"))
        return res
    finally:
        slot_ci_wait("pool-" + rid, False)
        try:
            os.remove(path)
        except OSError:
            pass


def pool_queue_dir():
    d = os.path.join(ci_poll_dir(), "pool")
    for sub in ("req", "res"):
        os.makedirs(os.path.join(d, sub), exist_ok=True)
    return d


def pool_batch_message(repo, base, head, tiers):
    """The stack commit's message. It squashes the change, so the pool's
    revert check reads only this message: carry each squashed commit's own
    Revert: line, and only when every [deep], [owner] or migration commit in
    the change has one, so a change missing one is still refused. Without it
    every [deep] change came back revert_missing (land b8bb28762d60-73253-0)."""
    msg = "land batch: %s" % head[:12]
    if tiers is None:
        return msg
    if revert_leg(repo, base, head, tiers)["missing"]:
        return msg
    lines = []
    for c in git(repo, "rev-list", "--reverse", "--no-merges", "%s..%s" % (base, head)).split():
        body = git(repo, "show", "-s", "--format=%B", c)
        for m in re.finditer(r"^Revert:\s*(\S.*)$", body, re.M | re.I):
            lines.append("Revert: %s %s" % (c[:12], m.group(1).strip()))
    return msg + ("\n\n" + "\n".join(lines) if lines else "")


def pool_stack(repo, base, heads, tiers=None):
    """Chain each head's change (its own base..head) onto base in order with
    merge-tree, no worktree. A head is a sha, whose change is base..head, or a
    (head, head_base) pair for a request composed on an older base.
    Returns ([(head, stack commit)], [heads left out])."""
    tip, chain, left = base, [], []
    for h in heads:
        h, hb = h if isinstance(h, tuple) else (h, base)
        r = sh(["git", "-C", repo, "merge-tree", "--write-tree", "--merge-base", hb, tip, h])
        if r.returncode != 0:
            left.append(h)
            continue
        tree = r.stdout.split()[0]
        c = sh(["git", "-C", repo, "commit-tree", tree, "-p", tip, "-m", pool_batch_message(repo, base, h, tiers)],
               env=dict(os.environ, GIT_AUTHOR_NAME="amux land", GIT_AUTHOR_EMAIL="land@amux.local",
                        GIT_COMMITTER_NAME="amux land", GIT_COMMITTER_EMAIL="land@amux.local"))
        if c.returncode != 0:
            left.append(h)
            continue
        tip = c.stdout.strip()
        chain.append((h, tip))
    return chain, left


def is_ancestor(repo, a, b):
    return sh(["git", "-C", repo, "merge-base", "--is-ancestor", a, b]).returncode == 0


def pool_newest_base(repo, reqs):
    """The base every other waiting request's base is an ancestor of, if one is;
    else the first request's base (bases on diverged lines batch separately)."""
    bases = list(dict.fromkeys(r["base"] for r in reqs))
    for b in reversed(bases):
        if all(o == b or is_ancestor(repo, o, b) for o in bases):
            return b
    first = reqs[0]["base"]
    return max((b for b in bases if b == first or is_ancestor(repo, first, b)),
               key=lambda b: sum(1 for o in bases if o == b or is_ancestor(repo, o, b)))


def pool_round(repo, check=None):
    """One leader round over the waiting requests. Writes a result for every
    request it decides; the rest stay queued."""
    check = check or pool_check
    d = pool_queue_dir()
    reqs = []
    for n in sorted(os.listdir(os.path.join(d, "req"))):
        r = _ci_read(os.path.join(d, "req", n))
        if not r:
            continue
        if not shell_pid_alive(r.get("pid")):
            os.remove(os.path.join(d, "req", n))
            log("verdict=land_pool_request_dropped id=%s why=gate_gone" % n)
            continue
        r["id"] = n
        reqs.append(r)
    if not reqs:
        return 0
    base = pool_newest_base(repo, reqs)
    # Every request whose base main has since moved past rides the same round,
    # replayed onto the newest base: 12-24, 14 requests with 11 different bases
    # ran one 17-31 min check each on the single runner, about 5 h of queue,
    # while their gates each held a ci line slot.
    batch = [r for r in reqs if r["base"] == base or is_ancestor(repo, r["base"], base)][:POOL_BATCH_MAX]
    chain, left = pool_stack(repo, base, [(r["head"], r["base"]) for r in batch], load_tiers(repo)[0])
    by_head = {}
    for r in batch:
        by_head.setdefault(r["head"], []).append(r)

    def decide(head, res):
        for r in by_head.get(head, []):
            tmp = os.path.join(d, "res", ".%s.%d" % (r["id"], os.getpid()))
            with open(tmp, "w") as f:
                json.dump(res, f)
            os.replace(tmp, os.path.join(d, "res", r["id"]))
            try:
                os.remove(os.path.join(d, "req", r["id"]))
            except OSError:
                pass
    if not chain:
        return 0
    n = len(chain)
    k = POOL_PARALLEL
    lo, hi = 0, n - 1                 # chain[lo-1] is known green (or base); chain[hi] is red once seen
    probes = waves = 0
    res, red = None, False
    idxs = [n - 1] + (pool_points(0, n - 1, k - 1) if k > 1 else [])
    while True:
        got = pool_wave(repo, base, chain, sorted(idxs), check)
        probes += len(got)
        waves += 1
        stop = False
        if waves == 1 and got[n - 1]["verdict"] != "pool_fail":
            # Only a red tip starts a search. A green tip clears the whole stack and
            # an unmeasured or fallback tip decides it, as the lone first check
            # always did; what the split point beside it read changes neither.
            got = {n - 1: got[n - 1]}
        for i in sorted(got):
            r = got[i]
            if i < lo:
                continue
            if r["verdict"] == "pool_pass":
                # Known good now, so its gates are told now: on 12-24 five
                # passed requests sat through a further 30-minute probe that
                # was only looking for somebody else's red.
                meta = {"batch": n, "batch_left": len(left)} if i == n - 1 else {"batch": n, "bisected": True}
                for h, _ in chain[lo:i + 1]:
                    decide(h, dict(r, **meta))
                lo = i + 1
                continue
            if r["verdict"] == "pool_fail":
                hi, res, red = i, r, True
                break
            # Unmeasured or no run: the tip decides every member left with it, as
            # a single check always has; a split point decides nothing past it.
            if i == n - 1 and not red:
                for h, _ in chain[lo:]:
                    decide(h, dict(r, batch=n, batch_left=len(left)))
                lo = n
            else:
                hi, res = i, r
            stop = True
            break
        if stop or lo >= n or lo >= hi:
            break
        idxs = pool_points(lo, hi, k)
    if red and res is not None and res["verdict"] == "pool_fail" and lo >= hi:
        decide(chain[hi][0], dict(res, batch=n, bisected=n > 1))
        decided = hi + 1
    else:
        decided = lo
    log("verdict=land_pool_round batch=%d left_out=%d decided=%d probes=%d waves=%d parallel=%d base=%s lane=%s" % (
        len(chain), len(left), decided, probes, waves, k, base[:12], lane() or "human"))
    return decided


def shell_pid_alive(pid):
    try:
        os.kill(int(pid), 0)
        return True
    except (OSError, TypeError, ValueError):
        return False


def pool_side(pool):
    """The legs a pool round decided, as this gate's receipt records them. The
    push checks keep the verdict the runner measured: the pre-push hook skips
    them only for a receipt that says they passed, and read as "skipped" every
    push ran them again on this Mac, over 20 min on 2026-12-24, while main
    moved and refused it (reading-time change, three pushes)."""
    why = "decided by the runner pool: %s" % (pool.get("run_url") or pool.get("pool_id"))
    side = {leg: {"verdict": "%s_skipped" % leg, "why": why} for leg in ("rust", "e2e", "checks", "push_hooks")}
    ran = ((pool.get("legs") or {}).get("push_hooks") or {}).get("verdict")
    if pool.get("verdict") == "pool_pass" and ran == "push_hooks_pass":
        side["push_hooks"] = {"verdict": ran, "measured": True, "via": "pool", "why": why}
    return side


def pool_leg(repo, base, composed, sleep=time.sleep, clock=time.time, check=None, asked=None):
    """File this gate's request and wait for its verdict, leading a round
    whenever no other gate holds the queue."""
    if POOL_ONE:
        return pool_one(repo, base, composed, sleep, clock, check, asked)
    d = pool_queue_dir()
    rid = "%d-%d-%s" % (int(clock() * 1000), os.getpid(), composed[:12])
    with open(os.path.join(d, "req", ".tmp-" + rid), "w") as f:
        json.dump({"base": base, "head": composed, "pid": os.getpid(), "lane": lane(), "at": clock()}, f)
    os.replace(os.path.join(d, "req", ".tmp-" + rid), os.path.join(d, "req", rid))
    t0 = clock()
    # Waiting on the pool runs nothing here and holds no GitHub runner, so the slot says so
    # (12-24: two gates held ci line slots 3 h and 3.5 h in this wait while 5 lands queued).
    slot_ci_wait("pool-" + rid, True)
    try:
        while True:
            res = _ci_read(os.path.join(d, "res", rid))
            if res:
                return res
            lk = open(os.path.join(d, ".lock"), "a")
            try:
                fcntl.flock(lk, fcntl.LOCK_EX | fcntl.LOCK_NB)
                try:
                    pool_round(repo, check)
                finally:
                    fcntl.flock(lk, fcntl.LOCK_UN)
            except OSError:
                pass
            finally:
                lk.close()
            if _ci_read(os.path.join(d, "res", rid)):
                continue
            if clock() - t0 >= CI_QUEUE_MAX_S + POOL_WAIT_S:
                return {"verdict": "pool_fallback", "why": "no pool verdict in %ds" % (clock() - t0)}
            sleep(CI_RUST_POLL_S)
    finally:
        slot_ci_wait("pool-" + rid, False)
        for sub in ("req", "res"):
            try:
                os.remove(os.path.join(d, sub, rid))
            except OSError:
                pass



def ci_gh(args):
    """gh with a per-call App token (a wait outlives one token). Returns
    (returncode, stdout, stderr). Replaced in tests."""
    env = dict(os.environ)
    mint = os.path.expanduser("~/.amux/github-app/get-token.sh")
    if os.access(mint, os.X_OK):
        try:
            tok = subprocess.run([mint, "--min-remaining", "600", "--raw"], capture_output=True,
                                 text=True, timeout=60).stdout.strip()
        except (OSError, subprocess.TimeoutExpired):
            tok = ""
        if tok:
            env["GH_TOKEN"] = tok
    try:
        r = subprocess.run(["gh", *args], capture_output=True, text=True, timeout=120, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        return 1, "", str(e)
    return r.returncode, r.stdout, r.stderr


# A REQUEST THAT TIMED OUT MAY HAVE STARTED A RUN (2026-12-26). On a busy Mac `gh workflow run` can end with an
# error after GitHub took the request, and the gate then asked for a second run. Each land has a branch of its
# own (land-ci/<its id>), so a run listed on that branch at the land's commit is the one it asked for, and is
# adopted. Before it asks again for a branch whose last request ended that way, the gate looks there first.
DISPATCH_LOOK_S = 60
_unsure = set()   # branches whose last request may have started a run


def started_run(slug, workflow, ref, sha):
    """(the newest run on `ref` at `sha` that nobody cancelled, or {}; whether GitHub answered)."""
    rc, body, _ = ci_gh(["api", "repos/%s/actions/workflows/%s/runs?event=workflow_dispatch&branch=%s&per_page=10" % (slug, workflow, ref)])
    try:
        runs = json.loads(body)["workflow_runs"] if rc == 0 else None
        return ({}, False) if runs is None else (
            next((r for r in runs if r.get("head_sha") == sha and r.get("conclusion") != "cancelled"), {}), True)
    except (ValueError, KeyError, TypeError, AttributeError):
        return {}, False


def ci_dispatch(slug, workflow, ref, sha, inputs=(), sleep=time.sleep, clock=time.time):
    """Ask GitHub for one run of `workflow` on `ref`. (True, "") when there is one, asked for now or adopted,
    else (False, why). One line in the log for each look: adopted, none_found or listing_failed."""
    t0 = clock()

    def looked(result, run=None):
        log("verdict=land_dispatch_lookup result=%s workflow=%s ref=%s run=%s secs=%d lane=%s" % (
            result, workflow, ref, (run or {}).get("id") or "-", clock() - t0, lane() or "human"))
        if run:
            _unsure.discard(ref)
    if ref in _unsure:
        run, heard = started_run(slug, workflow, ref, sha)
        if run or not heard:
            looked("adopted" if run else "listing_failed", run)
            return bool(run), "" if run else "an earlier request may have started a run, and GitHub did not say, so none was asked for"
    rc, _, err = ci_gh(["workflow", "run", workflow, "--repo", slug, "--ref", ref, *[x for i in inputs for x in ("-f", i)]])
    if rc == 0:
        _unsure.discard(ref)
        return True, ""
    if re.search(r"\bHTTP 4\d\d\b", err):   # GitHub refused it, so it started nothing
        return False, err.strip()[-300:]
    _unsure.add(ref)
    while True:
        run, heard = started_run(slug, workflow, ref, sha)
        if run or clock() - t0 >= DISPATCH_LOOK_S:
            looked("adopted" if run else "none_found" if heard else "listing_failed", run)
            return bool(run), "" if run else err.strip()[-300:] or "gh gave no reason"
        sleep(5)


def ci_push(repo, refspec):
    """Push one refspec to origin without the push hook. Returns (ok, why)."""
    try:
        r = sh(["git", "-C", repo, "push", "--no-verify", "-q", "origin", refspec], timeout=300)
    except subprocess.TimeoutExpired:
        return False, "git push timed out"
    return r.returncode == 0, (r.stderr or r.stdout).strip()[-300:]


def ci_slug(repo):
    url = git(repo, "remote", "get-url", "origin", check=False).strip()
    m = re.search(r"github\.com[:/]+([^/]+/[^/]+?)(?:\.git)?/?$", url)
    return m.group(1) if m else ""


def ci_line():
    """Was this gate queued in the CI line (land_gate_weight.py printed `ci`)?
    Then it compiles nothing here, whatever the load reads by the time it runs:
    it was let past the compile slots on that promise."""
    return os.environ.get("AMUX_LAND_GATE_WEIGHT") == "ci" and CI_RUST_MODE not in ("off", "0", "false", "no")


def owner_tier_mode(repo, files, tiers=None, owner=None):
    """The pool refuses unapproved [owner] files, and rust.yml, the other way to CI, cannot
    pass while main is red. So `always` reads as auto for them: they build here
    unless the host is critical."""
    global CI_RUST_MODE
    if CI_RUST_MODE != "always":
        return
    tiers = tiers if tiers is not None else load_tiers(repo)[0]
    if any(in_tier(tiers, "owner", f) for f in files) and not owner_settled(owner):
        CI_RUST_MODE = "auto"
        log("verdict=land_ci_always_waived why=owner_tier lane=%s" % (lane() or "human"))


def join_ci_line(tree, main, files, pressure):
    """A gate that reached here without the CI line's word joins it when it
    would compile: one started by hand (`scripts/land_gate.py`, no `amux land`
    to weigh it) built its e2e server on this Mac at any load (2026-12-24), and
    a `light` one can still need Rust tests that read a script. Without this
    either one's Rust goes to rust.yml, whose whole job must pass, instead of
    to the pool, which tells a red it inherited from main apart. One weighed
    `build` joins too, when its Rust would not run here either: the weight could
    not be worked out, or found no built server, or an approval came after it."""
    if os.environ.get("AMUX_LAND_GATE_WEIGHT") == "ci":
        return False
    why = ci_rust_reason({"pressure": pressure}, None)
    if not why or not (rust_filter(files, crate_pkgs(tree), tree)[0] or server_compiles(tree, main)):
        return False
    was = os.environ.get("AMUX_LAND_GATE_WEIGHT") or "by_hand"
    os.environ["AMUX_LAND_GATE_WEIGHT"] = "ci"
    log("verdict=land_gate_joined_ci_line was=%s reason=%s pressure=%s lane=%s" % (was, why, pressure, lane() or "human"))
    print("land gate: its Rust and e2e server tests run in the cloud; nothing compiles here")
    return True


def ci_rust_reason(load, local):
    """Why the Rust verdict goes to CI, or "" to keep the local one."""
    if CI_RUST_MODE in ("off", "0", "false", "no"):
        return ""
    if CI_RUST_MODE == "always":
        return "always"
    if local is None and ci_line():
        return "ci_line"
    if local is None:
        return "host_critical" if (load or {}).get("pressure") == "critical" else ""
    return "local_unmeasured" if local.get("verdict") == "rust_unmeasured" else ""


def pool_bar(repo):
    """Why the runner pool cannot take a check of this repository at all, or ""."""
    if POOL_MODE in ("off", "0", "false", "no"):
        return "pool_off"
    if not ci_slug(repo):
        return "no_repo"
    if sh(["git", "-C", repo, "cat-file", "-e", "origin/main:.github/workflows/%s" % POOL_WORKFLOW]).returncode != 0:
        return "no_workflow"
    return ""


def pool_wait(repo, base, composed, sleep=time.sleep, clock=time.time, check=None):
    """pool_leg, asked again from the same place in line while it gets no check. It used to give up to
    rust.yml: 23 times on 2026-12-26 GitHub refused a dispatch for two minutes, and each of those lands
    then asked for a whole rust.yml run, about 30 hosted machines, unannounced."""
    t0, n = clock(), 0
    while True:
        v = pool_leg(repo, base, composed, sleep, clock, check, asked=t0)
        if v["verdict"] != "pool_fallback":
            return v
        n, waited = n + 1, clock() - t0
        why = re.sub(r"\s+", " ", str(v.get("why") or "no reason given"))[:300]
        if waited >= CI_QUEUE_MAX_S:
            log("verdict=land_pool_gave_up tries=%d waited_s=%d why=%s lane=%s" % (n, waited, why.replace(" ", "_"), lane() or "human"))
            return dict(v, verdict="pool_unmeasured", why="no check from the runner pool in %ds; the last try: %s" % (waited, why))
        log("verdict=land_pool_retry try=%d waited_s=%d why=%s lane=%s" % (n, waited, why.replace(" ", "_"), lane() or "human"))
        print("land gate: the runner pool took no check (%s); asking again, from the same place in line" % why, flush=True)
        sleep(min(300, 30 * n))


_owner_waits = {"files": False}   # set by gate(): an [owner] change nobody has approved


def cloud_rust_leg(repo, composed, why, jobs=(CI_RUST_JOB,), **kw):
    """The Rust verdict (and the e2e one, when asked for) from another machine: the one door out of this
    Mac for a leg that was to run here. The runner pool, or rust.yml where there is no pool."""
    bar = pool_bar(repo)
    if bar:
        log("verdict=land_rust_yml_run reason=%s pool=%s commit=%s lane=%s" % (why, bar, composed[:12], lane() or "human"))
        return ci_rust_leg(repo, composed, why, jobs=jobs, **kw)
    out = {"via": "ci", "ci_reason": why, "ci_workflow": POOL_WORKFLOW, "ci_job": "land", "ci_commit": composed,
           "ci_tree": git(repo, "rev-parse", composed + "^{tree}", check=False).strip(), "ci_jobs": {}}
    if _owner_waits["files"]:
        log("verdict=land_rust_not_sent reason=%s why=owner_pending commit=%s lane=%s" % (why, composed[:12], lane() or "human"))
        return dict(out, verdict="rust_unmeasured", why_unmeasured="this Mac cannot run it (%s) and nothing of an [owner] change runs "
                    "elsewhere before the owner approves it, which this land waits for anyway" % why)
    log("verdict=land_rust_to_pool reason=%s commit=%s lane=%s" % (why, composed[:12], lane() or "human"))
    v = pool_wait(repo, git(repo, "merge-base", "origin/main", composed).strip(), composed, **kw)
    legs, url = v.get("legs") or {}, v.get("run_url") or ""
    out.update(ci_run_url=url, secs=v.get("secs"))
    e2e = str((legs.get("e2e") or {}).get("verdict") or "")
    if CI_E2E_JOB in jobs and v["verdict"] in ("pool_pass", "pool_fail"):
        done = "success" if e2e in ("e2e_pass", "e2e_none", "e2e_not_affected") else "failure" if e2e == "e2e_fail" else ""
        if done:
            out["ci_jobs"][CI_E2E_JOB] = {"conclusion": done, "url": url}
    rust = legs.get("rust") or {}
    said = str(rust.get("verdict") or "")
    if v["verdict"] in ("pool_pass", "pool_fail") and said in ("rust_pass", "rust_not_affected"):
        return dict(out, verdict=said, summary=rust.get("summary") or "the runner pool passed it")
    if v["verdict"] == "pool_fail" and said == "rust_fail":
        return dict(out, verdict="rust_fail", failing=[x[len("rust: "):] for x in v.get("failing") or [] if str(x).startswith("rust: ")]
                    or ["the runner pool: %s" % url])
    return dict(out, verdict="rust_unmeasured", why_unmeasured=str(v.get("why") or "the runner pool gave no Rust verdict: %s" % (said or v["verdict"])))


def ci_rust_leg(repo, composed, why, sleep=time.sleep, clock=time.time, jobs=None):
    """The Rust verdict from CI's run on the composed commit. Bounded by
    CI_RUST_WAIT_S; every way it ends is logged with verdict=rust_leg_ci_offload.
    `jobs` names every job of that one run to wait for (the CI line also takes
    `e2e`); each one's conclusion is in out["ci_jobs"]. The verdict is the
    Rust job's, or, when it is not asked for, rust_not_affected."""
    jobs = tuple(jobs or (CI_RUST_JOB,))
    t0 = clock()
    tree = git(repo, "rev-parse", composed + "^{tree}", check=False).strip()
    slug = ci_slug(repo)
    ref = "land-ci/%s-%d" % (composed[:12], os.getpid())
    out = {"via": "ci", "ci_reason": why, "ci_workflow": CI_RUST_WORKFLOW, "ci_job": CI_RUST_JOB,
           "ci_commit": composed, "ci_tree": tree, "ci_ref": ref, "ci_jobs": {}}

    def done(verdict, result, **kw):
        out.update(kw, verdict=verdict, secs=round(clock() - t0))
        log("verdict=rust_leg_ci_offload result=%s reason=%s commit=%s tree=%s run=%s secs=%d lane=%s" % (
            result, why, composed[:12], tree[:12], out.get("ci_run_url", "-"), out["secs"], lane() or "human"))
        return out

    def rust_from(rj):
        co = rj["conclusion"]
        out["ci_job_url"] = rj["url"]
        if co == "success":
            return done("rust_pass", "pass", summary="CI %s job passed on the composed tree" % CI_RUST_JOB)
        if co == "failure":
            return done("rust_fail", "fail", failing=["CI %s job failed: %s" % (
                CI_RUST_JOB, out["ci_job_url"] or out.get("ci_run_url", ""))])
        return done("rust_unmeasured", "job_" + co, why_unmeasured="CI %s job ended %s" % (CI_RUST_JOB, co))

    if not slug:
        return done("rust_unmeasured", "no_repo", why_unmeasured="origin is not a GitHub repository; CI cannot be asked")
    ok, err = ci_push(repo, "%s:refs/heads/%s" % (composed, ref))
    if not ok:
        return done("rust_unmeasured", "push_failed", why_unmeasured="could not push %s for CI: %s" % (ref, err))
    run = None
    started = None   # when the run left GitHub's queue: the deadline counts from here
    try:
        ok, err = ci_dispatch(slug, CI_RUST_WORKFLOW, ref, composed, (), sleep, clock)
        if not ok:
            return done("rust_unmeasured", "dispatch_failed",
                        why_unmeasured="could not dispatch %s on %s: %s" % (CI_RUST_WORKFLOW, ref, err))
        ci_register(ref, slug, composed)
        while True:
            seen, jobs_list = ci_state(ref, clock)
            if seen is not None:
                run = seen
                out.update(ci_run_id=run.get("id"), ci_run_url=run.get("html_url") or "")
                if started is None and run.get("status") not in CI_QUEUED:
                    started = clock()
            if run is not None:
                for name in jobs:
                    job = next((j for j in jobs_list if j.get("name") == name), None)
                    if job and job.get("status") == "completed" and name not in out["ci_jobs"]:
                        out["ci_jobs"][name] = {"conclusion": job.get("conclusion") or "-", "url": job.get("html_url") or ""}
                finished = all(n in out["ci_jobs"] for n in jobs)
                red = any(v["conclusion"] == "failure" for v in out["ci_jobs"].values())
                if finished or red:
                    if CI_RUST_JOB not in jobs:
                        return done("rust_not_affected", "jobs_" + ("red" if red else "done"))
                    rj = out["ci_jobs"].get(CI_RUST_JOB)
                    if rj is None:   # another job went red first; the Rust job was not waited for
                        return done("rust_unmeasured", "not_waited",
                                    why_unmeasured="CI's %s job went red first, so %s was not waited for" % (
                                        ",".join(n for n, v in out["ci_jobs"].items() if v["conclusion"] == "failure"), CI_RUST_JOB))
                    return rust_from(rj)
                # A completed run's jobs are final (the poller reads them in the same pass as the run), so a
                # job it never ran will not come: 20 of 36 offloads on 12-24 read no_conclusion only after
                # waiting out CI_RUST_WAIT_S, some an hour past their run's end.
                if run.get("status") == "completed":
                    if CI_RUST_JOB in out["ci_jobs"]:
                        out["why_unmeasured"] = "CI's run ended without %s" % ",".join(n for n in jobs if n not in out["ci_jobs"])
                        return rust_from(out["ci_jobs"][CI_RUST_JOB])
                    return done("rust_unmeasured", "run_ended_without_job",
                                why_unmeasured="CI's run of %s ended %s without a %s job" % (
                                    composed[:12], run.get("conclusion") or "-", CI_RUST_JOB))
            if run is not None and started is None:
                if clock() - t0 >= CI_QUEUE_MAX_S:
                    return done("rust_unmeasured", "queued",
                                why_unmeasured="CI's run of %s was still queued after %ds" % (composed[:12], CI_QUEUE_MAX_S))
                sleep(CI_RUST_POLL_S)
                continue
            if clock() - (started if started is not None else t0) >= CI_RUST_WAIT_S:
                if CI_RUST_JOB in out["ci_jobs"]:   # Rust concluded; another job asked for did not
                    out["why_unmeasured"] = "CI's %s job did not finish in %ds" % (
                        ",".join(n for n in jobs if n not in out["ci_jobs"]), CI_RUST_WAIT_S)
                    return rust_from(out["ci_jobs"][CI_RUST_JOB])
                if run is None:
                    return done("rust_unmeasured", "no_run",
                                why_unmeasured="CI had no %s run for commit %s (tree %s) after %ds" % (
                                    CI_RUST_WORKFLOW, composed[:12], tree[:12], CI_RUST_WAIT_S))
                return done("rust_unmeasured", "no_conclusion",
                            why_unmeasured="CI's %s job did not finish in %ds" % (CI_RUST_JOB, CI_RUST_WAIT_S))
            sleep(CI_RUST_POLL_S)
    finally:
        ci_unregister(ref)
        if run is not None and run.get("id"):
            ci_gh(["run", "cancel", str(run["id"]), "--repo", slug])
        dropped, _ = ci_push(repo, ":refs/heads/%s" % ref)
        if not dropped:
            log("verdict=rust_leg_ci_ref_drop_failed ref=%s" % ref)


def rust_verdict(repo, tree, files, base_tree_fn, composed, load, e2e_ci=False):
    """The Rust leg: local, unless the host is critical or the local run ends
    unmeasured, when CI's run on the composed commit decides (see above).
    e2e_ci: the e2e leg is decided by the same run's e2e job (the CI line), so
    the run is asked for even when no Rust test is affected."""
    why = ci_rust_reason(load, None)
    if why:
        expr, _ = rust_filter(files, crate_pkgs(tree), tree)
        if not expr and not e2e_ci:
            return {"verdict": "rust_not_affected"}
        jobs = ((CI_RUST_JOB,) if expr else ()) + ((CI_E2E_JOB,) if e2e_ci else ())
        out = cloud_rust_leg(repo, composed, why, jobs=jobs)
        if not expr:   # asked for the e2e job alone: no Rust test is affected, however the run ended
            out["verdict"] = "rust_not_affected"
        return out
    local = rust_leg(repo, tree, files, base_tree_fn)
    why = ci_rust_reason(load, local)
    if not why:
        return local
    out = cloud_rust_leg(repo, composed, why)
    out["local"] = {k: (str(v)[-600:] if k == "detail" else v) for k, v in local.items()}
    return out


# ---------- e2e ----------

# THE CI LINE'S E2E (2026-12-23, docs/design/set-and-forget-landing.md). A gate
# in the CI line builds no server: the e2e of a change that would need one is
# the `e2e` job of the same rust.yml run the Rust leg dispatched (one gate's
# local server prebuild took 7904 s that day). Red or missing blocks.
CI_E2E_JOB = os.environ.get("AMUX_LAND_GATE_CI_E2E_JOB", "e2e")


def server_compiles(tree, base):
    """Would the e2e leg build a server for this change? The e2e_server rule."""
    changed = [f for f in git(tree, "diff", "--name-only", base, "HEAD").splitlines() if f]
    return any(SERVER_INPUT.match(f) and not f.endswith(".md") for f in changed) or not os.access(PREBUILT_SERVER, os.X_OK)


def ci_e2e_verdict(ci, pending):
    """The e2e leg from the CI run's e2e job (ci: the Rust leg's output)."""
    j = (ci or {}).get("ci_jobs", {}).get(CI_E2E_JOB)
    out = dict(pending, via="ci", ci_run_url=(ci or {}).get("ci_run_url", ""), ci_commit=(ci or {}).get("ci_commit", ""))
    if j is None:
        v, result = "e2e_unmeasured", "no_conclusion"
        out["detail"] = "CI's %s job gave no conclusion: %s" % (CI_E2E_JOB, (ci or {}).get("why_unmeasured") or "not waited for")
    elif j["conclusion"] == "success":
        v, result = "e2e_pass", "pass"
    elif j["conclusion"] == "failure":
        v, result = "e2e_fail", "fail"
        out["failing"] = ["CI %s job failed: %s" % (CI_E2E_JOB, j["url"] or out["ci_run_url"])]
    else:
        v, result = "e2e_unmeasured", "job_" + j["conclusion"]
        out["detail"] = "CI %s job ended %s" % (CI_E2E_JOB, j["conclusion"])
    log("verdict=e2e_leg_ci_offload result=%s commit=%s run=%s lane=%s" % (
        result, out["ci_commit"][:12] or "-", out["ci_run_url"] or "-", lane() or "human"))
    return dict(out, verdict=v)


def affected(tree, base):
    need_whole(tree)
    r = sh(["node", "scripts/ci-affected.mjs", "--event", "pull_request", "--base", base, "--head", "HEAD"],
           cwd=tree, timeout=180)
    try:
        return json.loads(r.stdout)
    except ValueError:
        return None


def rank_specs(tree, base, specs, min_score=0):
    """Order specs by how many of the change's own identifiers they name.

    The local run keeps only MAX_LOCAL_SPECS, and the rest first run on main
    after the push. Selection order put the spec that would have failed past
    the cut twice on 2026-11-25 (49fbf33b3: settings-layout 17th of 23;
    25b70cf05: local-multiplayer outside a smoke-only run of 45 route matches).
    Tokens are string literals and identifiers of six or more characters from
    the diff's changed lines; a token found in more than a quarter of the
    candidates says nothing about any one of them and is not counted. With
    min_score, a spec that names fewer of them is dropped."""
    diff = git(tree, "diff", base, "HEAD", "--", "crates", "e2e")
    toks = set()
    for ln in diff.splitlines():
        if ln[:1] not in "+-" or ln.startswith(("+++", "---")):
            continue
        ln = ln[1:]
        if re.match(r"\s*(//|#|\*|/\*)", ln):
            continue
        toks.update(re.findall(r"[\"'`]([^\"'`\s]{4,80})[\"'`]", ln))
        toks.update(re.findall(r"[#.]?[A-Za-z_][\w-]{5,}", ln))
    texts = {}
    for sp in specs:
        try:
            with open(os.path.join(tree, "e2e", sp)) as f:
                texts[sp] = f.read()
        except OSError:
            texts[sp] = ""
    common = max(3, len(specs) // 4)
    hits = {t: sum(1 for sp in specs if t in texts[sp]) for t in toks}
    score = {sp: sum(1 for t in toks if hits[t] <= common and t in texts[sp]) for sp in specs}
    return sorted((sp for sp in specs if score[sp] >= min_score), key=lambda sp: -score[sp])


# What the e2e server is built from. A change with nothing the server binary
# compiles (Rust, Cargo files, build scripts, migrations, templates) is served
# by the server already built from main, reading the change's dashboard from
# disk (AMUX_DASHBOARD_DIR): serve-head.sh built a debug amux-server for every
# land, minutes of the e2e leg's 185 s median (owner, 2026-12-12: "speed up
# the cicd ... until its e2e less than 2 mins").
SERVER_INPUT = re.compile(r"^(crates/(?!amux-dashboard/static/)[^/]+/.*|Cargo\.(toml|lock)|\.cargo/.*|rust-toolchain.*)$")
PREBUILT_SERVER = os.path.expanduser(os.environ.get("AMUX_LAND_GATE_PREBUILT_SERVER", "~/.local/bin/amux-server-rs"))


def e2e_server(tree, base):
    """(env additions, how) for the e2e server of the composed tree."""
    changed = [f for f in git(tree, "diff", "--name-only", base, "HEAD").splitlines() if f] if base else []
    compiled = [f for f in changed if SERVER_INPUT.match(f) and not f.endswith(".md")]
    if base and not compiled and os.access(PREBUILT_SERVER, os.X_OK):
        return ({"AMUX_E2E_SERVER_BIN": PREBUILT_SERVER,
                 "AMUX_DASHBOARD_DIR": os.path.join(tree, "crates", "amux-dashboard", "static")}, "prebuilt")
    # Built once, in the composed tree with the Rust leg's target dir, so the
    # library the Rust leg compiles is reused (same paths, same fingerprints).
    target = target_dir(tree)
    cargo = [SAFE_CARGO] if os.path.isfile(SAFE_CARGO) else ["cargo"]
    t0 = time.time()
    if one_build() and base:
        _server["ready"].wait(E2E_TIMEOUT_S)
        if _server["tree"] == tree and _server["path"]:
            log("verdict=e2e_server_shared waited_s=%d" % (time.time() - t0))
            return {"AMUX_E2E_SERVER_BIN": _server["path"]}, "shared"
    try:
        r = sh([*cargo, "build", "-p", "amux-server"], cwd=tree, env=dict(os.environ, CARGO_TARGET_DIR=target),
               timeout=E2E_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        return {}, "build_timeout"
    binp = os.path.join(target, "debug", "amux-server")
    if r.returncode != 0 or not os.access(binp, os.X_OK):
        log("verdict=e2e_server_build_failed rc=%s" % r.returncode)
        return {}, "build_failed"
    log("verdict=e2e_server_built secs=%d" % (time.time() - t0))
    return {"AMUX_E2E_SERVER_BIN": binp}, "built"


# One e2e run takes a server port every 10 from 18823 (e2e/playwright.config.ts
# TARGETS), each with its apps on the nine above it and a stub 5000 higher.
E2E_BASE_PORT, E2E_TARGET_PORTS = 18823, 3


def port_free(port):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) != 0


def e2e_port_offset():
    """An offset whose whole block is free. Blocks do not overlap: offsets 10
    apart shared two of their three ports, and a run that met another's server
    ran no tests and cost the land its whole gate (twice on 2026-12-18)."""
    blocks = [n * 10 for n in range(30, 90, E2E_TARGET_PORTS)]
    random.shuffle(blocks)
    for off in blocks:
        ports = [E2E_BASE_PORT + off + 10 * t for t in range(E2E_TARGET_PORTS)]
        if all(port_free(p) and port_free(p + 5000) for p in ports):
            return off
    log("verdict=e2e_ports_all_taken blocks=%d" % len(blocks))
    return blocks[0]


# A failed run's Playwright output folder (screenshots, traces, error
# contexts) is kept this long under HOME/e2e-output, then pruned by the next run.
E2E_OUTPUT_KEEP_S = int(os.environ.get("AMUX_LAND_GATE_E2E_OUTPUT_KEEP_S", str(3 * 86400)))
ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")


def e2e_output_dir():
    """A fresh output folder for one Playwright run, after pruning old ones."""
    root = os.path.join(HOME, "e2e-output")
    os.makedirs(root, exist_ok=True)
    for p in glob.glob(os.path.join(root, "*")):
        try:
            if time.time() - os.path.getmtime(p) > E2E_OUTPUT_KEEP_S:
                shutil.rmtree(p, ignore_errors=True)
        except OSError:
            pass
    return tempfile.mkdtemp(prefix=time.strftime("%Y%m%d-%H%M%S-"), dir=root)


def pw_failure(tree, spec, t):
    """The first error line of a failed Playwright test and where it failed
    (spec:line), from its last result. The gate used to keep only the test's
    name and delete the report, so the message, the line and the screenshot
    were gone (GitHub #569: one spec failed in 13 of 14 gates and nobody could
    see why)."""
    first, where, shots = "", "", []
    for res in reversed(t.get("results") or []):
        errs = list(res.get("errors") or []) or ([res["error"]] if res.get("error") else [])
        for e in errs:
            msg = ANSI.sub("", e.get("message") or e.get("value") or "")
            line = next((l.strip() for l in msg.splitlines() if l.strip()), "")
            loc = e.get("location") or {}
            if line and not first:
                first = line
            if loc.get("file") and not where:
                f = loc["file"]
                if os.path.isabs(f):
                    e2e = os.path.join(tree, "e2e")
                    f = os.path.relpath(f, e2e) if f.startswith(e2e + os.sep) else os.path.basename(f)
                where = "%s:%s" % (f, loc.get("line", "?"))
        shots = [a.get("path") for a in res.get("attachments") or [] if a.get("path")]
        if first:
            break
    if not where and spec.get("file"):
        where = "%s:%s" % (spec["file"], spec.get("line", "?"))
    text = "%s (at %s)" % (first[:300] or "no error message in the report", where or "unknown line")
    return text + ("; output: " + shots[0] if shots else "")


def playwright(tree, specs, timeout=E2E_TIMEOUT_S, server_env=None):
    """Run the specs; again on other ports when another run took these first,
    which is before any test has run."""
    out = None
    for attempt in range(3):
        out = playwright_once(tree, specs, timeout, server_env)
        if out[0] is not None or "is already used" not in str(out[1]):
            return out
        log("verdict=e2e_port_taken attempt=%d" % (attempt + 1))
    return out


def pin_node(tree, env):
    """Run the browser specs on the Node CI runs them on, when it is installed.
    22.24.0 drops fresh localhost connections, more often the busier the host is:
    `request.post` fails with "socket hang up" before anything reaches the server
    (e2e/playwright.config.ts). It refused two script-only lands on 2026-12-23
    and read as load. The pin is CI's own, from rust.yml."""
    try:
        pin = re.search(r"node-version: '(\d+\.\d+\.\d+)'", open(os.path.join(tree, ".github/workflows/rust.yml")).read())
    except OSError:
        pin = None
    if not pin:
        log("verdict=e2e_node_unpinned why=no_pin_in_rust_yml")
        return env
    want = pin.group(1)
    now = sh(["node", "--version"], env=env, timeout=30).stdout.strip().lstrip("v")
    if now == want:
        return env
    nvm = env.get("NVM_DIR") or os.path.join(env.get("HOME", os.path.expanduser("~")), ".nvm")
    bin_dir = os.path.join(nvm, "versions", "node", "v" + want, "bin")
    if not os.access(os.path.join(bin_dir, "node"), os.X_OK):
        log("verdict=e2e_node_unpinned have=%s want=%s why=not_installed" % (now, want))
        return env
    log("verdict=e2e_node_pinned was=%s now=%s" % (now, want))
    return dict(env, PATH=bin_dir + os.pathsep + env.get("PATH", ""))


def playwright_once(tree, specs, timeout, server_env):
    nm = os.path.join(tree, "node_modules")
    if not os.path.isdir(nm):
        return None, "no node_modules for the composed tree", 0
    rep = tempfile.mktemp(prefix="land-gate-pw-", suffix=".json")
    env = dict(os.environ, AMUX_E2E_SPECS=json.dumps(specs), PLAYWRIGHT_JSON_OUTPUT_NAME=rep,
               AMUX_E2E_PORT_OFFSET=str(e2e_port_offset()))
    for k in ("AMUX_SESSION", "AMUX_WORKER", "TMUX", "TMUX_PANE"):
        env.pop(k, None)
    # A worker pane inherits AMUX_DASHBOARD_DIR from server.env and the shared
    # tmux environment (the live or trial dashboard). e2e/serve-head.sh honours
    # it, so the gate served THAT dashboard instead of the commit under test:
    # a new spec failed on missing functions and a regression passed unseen
    # (frustrations, 2026-11-23). The composed tree's own copy is the truth.
    leaked = env.pop("AMUX_DASHBOARD_DIR", None)
    if leaked:
        log("verdict=e2e_dashboard_dir_dropped inherited=%s served=composed_tree" % leaked)
    # The gate's own choice (e2e_server): the composed tree's dashboard, never an inherited one.
    env.update(server_env or {})
    env = pin_node(tree, env)
    t0 = time.time()
    outdir = e2e_output_dir()
    try:
        r = sh(["npx", "playwright", "test", "-c", "e2e/playwright.config.ts", "--project=desktop",
                "--project=mobile", "--retries=1", "--reporter=json", "--output=" + outdir],
               cwd=tree, env=env, timeout=timeout)
    except subprocess.TimeoutExpired:
        return None, "playwright did not finish in %ds (output kept: %s)" % (timeout, outdir), time.time() - t0
    try:
        data = json.load(open(rep))
    except (OSError, ValueError):
        return None, (r.stderr or r.stdout)[-2500:] + "\n(output kept: %s)" % outdir, time.time() - t0
    finally:
        if os.path.exists(rep):
            os.unlink(rep)
    res = {"expected": 0, "flaky": [], "unexpected": [], "errors": {}}

    def walk(suite, path):
        for s in suite.get("suites", []):
            walk(s, path + [s.get("title", "")])
        for sp in suite.get("specs", []):
            for t in sp.get("tests", []):
                name = "[%s] %s > %s" % (t.get("projectName"), sp.get("file"), sp.get("title"))
                st = t.get("status")
                if st == "expected":
                    res["expected"] += 1
                elif st == "flaky":
                    res["flaky"].append(name)
                elif st == "unexpected":
                    res["unexpected"].append(name)
                    res["errors"][name] = pw_failure(tree, sp, t)
    for s in data.get("suites", []):
        walk(s, [])
    stats = data.get("stats", {})
    if res["unexpected"]:
        res["output_dir"] = outdir
        log("verdict=e2e_failure_kept failing=%d with_error=%d output_dir=%s" % (
            len(res["unexpected"]), sum(1 for v in res["errors"].values() if not v.startswith("no error")), outdir))
    else:
        shutil.rmtree(outdir, ignore_errors=True)
    if not res["expected"] and not res["unexpected"] and not res["flaky"]:
        # Say WHY: a run of zero tests is usually a web server that never came
        # up or a config error, and the stats alone ("expected": 0) said
        # neither (2026-10-28: 358 s, no tests, no reason).
        errs = [((e.get("message") or "") + " " + (e.get("location", {}) or {}).get("file", "")).strip()
                for e in data.get("errors", [])][:3]
        tail = (r.stderr or r.stdout or "")[-800:]
        return None, "playwright ran no tests: %s%s%s" % (json.dumps(stats), (" errors: " + " | ".join(errs)) if errs else "",
                                                          (" output: " + tail) if not errs and tail.strip() else ""), time.time() - t0
    return res, stats, time.time() - t0


def e2e_leg(repo, tree, base, base_tree_fn):
    if not link_node_modules(repo, tree):
        return {"verdict": "e2e_unmeasured", "detail": "no node_modules to link"}
    sel = affected(tree, base)
    if not sel:
        return {"verdict": "e2e_unmeasured", "detail": "scripts/ci-affected.mjs gave no verdict"}
    e = sel.get("e2e") or {}
    if not e.get("run"):
        return {"verdict": "e2e_not_affected"}
    if ci_line() and server_compiles(tree, base):
        return {"verdict": "e2e_via_ci", "detail": "the CI line builds no server here; CI's %s job decides" % CI_E2E_JOB}
    specs = list(e.get("specs") or [])
    note = ""
    changed = [sp for sp, why in (e.get("selected") or {}).items() if why == "changed spec"]
    changed += [f[len("e2e/"):] for f in git(tree, "diff", "--name-only", base, "HEAD").splitlines()
                if f.startswith("e2e/") and f.endswith(".spec.ts") and os.path.exists(os.path.join(tree, f))]
    changed = list(dict.fromkeys(changed))
    # A full CI run still names the specs that touch the change (a route of the
    # changed API module, a changed file); run the closest of those here
    # rather than only the smoke set.
    matched = [sp for sp, why in (e.get("selected") or {}).items() if why != "smoke"]
    n_selected = len(specs) if specs else len(matched)
    if e.get("full") or not specs:
        ranked = rank_specs(tree, base, [sp for sp in matched if sp not in changed], min_score=1)
        keep = max(MAX_LOCAL_SPECS, len(changed) + len(SMOKE_FALLBACK))
        specs = list(dict.fromkeys(changed + SMOKE_FALLBACK + ranked))[:keep]
        note = ("CI runs every spec for this change; this runs its changed specs, the smoke set "
                "and the %d of %d matched specs that name the most of the change"
                % (len([sp for sp in specs if sp in ranked]), len(ranked)))
    elif len(specs) > MAX_LOCAL_SPECS:
        ranked = rank_specs(tree, base, [sp for sp in specs if sp not in changed])
        specs = (changed + ranked)[:max(MAX_LOCAL_SPECS, len(changed))]
        note = "%d specs selected; the %d that name the most of the change run here (changed specs first), CI runs the rest" % (
            n_selected, len(specs))
    t_srv = time.time()
    server_env, server_how = e2e_server(tree, base)
    srv_secs = time.time() - t_srv
    log("verdict=e2e_server how=%s secs=%d" % (server_how, srv_secs))
    res, stats, secs = playwright(tree, specs, server_env=server_env)
    secs += srv_secs
    out = {"specs": specs, "secs": round(secs), "note": note, "server": server_how,
           "n_selected": n_selected, "n_run": len(specs)}
    if res is None:
        return dict(out, verdict="e2e_unmeasured", detail=stats)
    out.update(passed=res["expected"], flaky=res["flaky"])
    if not res["unexpected"]:
        return dict(out, verdict="e2e_pass")
    files = sorted({re.sub(r"^\[[^\]]+\] ", "", n).split(" > ")[0] for n in res["unexpected"]})
    try:
        btree = base_tree_fn()
    except MainUnasked as e:
        return dict(out, verdict="e2e_unmeasured", detail=str(e), failing_here=res["unexpected"], main_unasked=True)
    link_node_modules(repo, btree)
    base_env = {}
    if server_how == "prebuilt":
        # main's own dashboard, served by main's server.
        base_env = dict(server_env, AMUX_DASHBOARD_DIR=os.path.join(btree, "crates", "amux-dashboard", "static"))
    elif one_build():
        # Main's server from main's own warm target. serve-head.sh built it from nothing in the pod's
        # home, beside the Rust leg (seen on GKE, 12-25). With no server it still does.
        base_env = e2e_server(btree, None)[0]
    was, _, _ = playwright(btree, files, server_env=base_env)
    inherited = [n for n in res["unexpected"] if was is not None and n in was["unexpected"]]
    mine = [n for n in res["unexpected"] if n not in inherited]
    errors = {n: res["errors"][n] for n in res["unexpected"] if (res.get("errors") or {}).get(n)}
    if errors:
        out.update(errors=errors, output_dir=res.get("output_dir"))
    return dict(out, verdict="e2e_fail" if mine else "e2e_pass", failing=mine, inherited=inherited)


# ---------- machine pressure ----------

# ---------- checks ----------
# The repo-wide checks of checks.yml's catalogue that no changed path points
# to, so select-checks-cells.sh cannot pick them (AF-1821). Each runs only when
# the change touches what it guards. Two passed this gate and held main's
# checks red for hours on 2026-12-11 and 12-12: a3e4dbcfa changed the header on
# 445 site pages and not scripts/site-header.html, and 6679c1a66 added a
# scripts/test-* file that nothing invoked.
CHECKS_LEG = (
    ("site header is the same on every page",
     lambda f, added: f.startswith("site/") or f.startswith("scripts/site-header")),
    ("no harness is written and then never invoked (AF-346)",
     lambda f, added: f in added and f.startswith("scripts/") and os.path.basename(f).startswith("test")),
    ("every test harness fails a cell that never ran (AF-561)",
     lambda f, added: f in added and f.startswith("scripts/") and os.path.basename(f).startswith("test")),
    ("the checks shards run the whole catalogue (scripts/ci-checks.py)",
     lambda f, added: f.startswith(".github/workflows/") or f.startswith("scripts/ci-checks")),
    # `amux` is at the root, so no rule about scripts/ or a path with a folder ever chose a
    # check for it: 4ea58ee18, 466b12411, b5b1158c3 and 0d94ed73f each reddened one of these.
    ("shellcheck the amux CLI (new classes only; NOT the AMUX-3145 scope shape)",
     lambda f, added: f == "amux"),
    ("verbs the docs and access ladder name exist in the shipped CLI",
     lambda f, added: f == "amux"),
    # Both read the workflows, and both were red on main on 12-25 after lands no gate ran them on.
    ("no self-hosted job is reachable from a pull request",
     lambda f, added: f.startswith(".github/workflows/") or f == "scripts/ci-self-hosted-guard.py"),
    ("the affected-test selector picks what a change can break (scripts/ci-affected.mjs)",
     lambda f, added: f in ("scripts/ci-affected.mjs", "tests/ci-affected.test.mjs") or f.startswith("crates/") and "/tests/" in f and f in added),
    # Two seconds, and any Rust file can add the include it refuses (ac29dbfdd, 12-26).
    ("Rust-input cache key (scripts/ci-rust-key.mjs)",
     lambda f, added: f.endswith(".rs") or f in ("scripts/ci-rust-key.mjs", "tests/ci-rust-key.test.mjs")),
)
CHECKS_STEP_TIMEOUT_S = 600


def checks_selected(files, added):
    """[(catalogue step name, the changed file that selected it)], in CHECKS_LEG order."""
    out = []
    for name, wants in CHECKS_LEG:
        hit = next((f for f in files if wants(f, added)), None)
        if hit:
            out.append((name, hit))
    return out


def catalogue_runs(tree):
    """{step name: run} from the tree's own checks.yml, or None when it cannot be read."""
    import importlib.util
    try:
        spec = importlib.util.spec_from_file_location("ci_checks_leg", os.path.join(tree, "scripts", "ci-checks.py"))
        cc = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cc)
        return {c["name"]: c["run"] for c in cc.catalogue(os.path.join(tree, ".github", "workflows", "checks.yml"))}
    except Exception as e:  # noqa: BLE001 - an unreadable catalogue is unmeasured, said below
        log("verdict=checks_catalogue_unreadable tree=%s error=%s" % (tree, str(e)[:200]))
        return None


# What a failing check says is wrong: a failed cell, a shellcheck finding, or a file it lists.
_CHECK_SAYS = re.compile(r"^\s*(?:(?:FAIL|ERROR|not ok)\b.*|.*\bSC\d{4} \(\w+\).*|[\w.-]+(?:/[\w.-]+)+)$", re.M)


def new_complaints(out, base_out, trees=()):
    """What a failing check says here and not on origin/main. Main failing the same check
    used to excuse everything in it: AF-561's guard was red for one harness from
    2026-12-24, and four more passed this gate behind it."""
    def said(text):
        for t in trees:
            text = text.replace(t, "")
        text = re.sub(r"(?:/private)?/(?:var/folders|tmp)/\S+", "<tmp>", text)
        lines = [re.sub(r"\s+", " ", re.sub(r"[\^-]{2,}|\^", "", l)).strip() for l in _CHECK_SAYS.findall(text)]
        return collections.Counter(re.sub(r"(?<![A-Z\d])\d+", "N", l) for l in lines)
    return sorted((said(out) - said(base_out)).elements())


def run_check(tree, run):
    """(passed, what it printed) for one catalogue step, as GitHub runs a `run:` step."""
    try:
        r = sh(["bash", "-e", "-c", run], cwd=tree, timeout=CHECKS_STEP_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        return False, "timed out after %ds" % CHECKS_STEP_TIMEOUT_S
    return r.returncode == 0, (r.stdout or "") + (r.stderr or "")


def checks_leg(tree, files, added, base_tree_fn):
    picked = checks_selected(files, added)
    if not picked:
        return {"verdict": "checks_none", "measured": True, "n_considered": len(CHECKS_LEG), "ran": []}
    runs = catalogue_runs(tree)
    if runs is None:
        return {"verdict": "checks_unmeasured", "measured": False, "why_unmeasured": "checks.yml catalogue unreadable"}
    t0 = time.time()
    ran, failing, inherited, details = [], [], [], {}
    for name, why in picked:
        run = runs.get(name)
        if run is None:
            # A renamed catalogue step: say so rather than skip it quietly.
            failing.append(name)
            details[name] = "no catalogue step named this in checks.yml (CHECKS_LEG in land_gate.py names it)"
            continue
        ok, said = run_check(tree, run)
        ran.append({"name": name, "selected_by": why, "pass": ok})
        if ok:
            continue
        try:
            # Asked once: a second ask reads the host again, and may refuse where this one did not.
            btree = base_tree_fn()
            base = catalogue_runs(btree) or {}
        except MainUnasked as e:
            return {"verdict": "checks_unmeasured", "measured": False, "why_unmeasured": str(e), "ran": ran, "failing_here": [name],
                    "main_unasked": True, "secs": round(time.time() - t0)}
        base_ok, base_said = run_check(btree, base[name]) if base.get(name) is not None else (True, "")
        new = [] if base_ok else new_complaints(said, base_said, (tree, btree))
        if not base_ok and not new:
            inherited.append(name)
        else:
            failing.append(name)
            details[name] = (("origin/main fails this check too, but not for:\n  " + "\n  ".join(new[:20]) + "\n") if new else "") + said[-1200:]
    verdict = "checks_fail" if failing else "checks_pass"
    log("verdict=%s ran=%d failing=%d inherited=%d" % (verdict, len(ran), len(failing), len(inherited)))
    return {"verdict": verdict, "measured": True, "n_considered": len(picked), "ran": ran,
            "failing": failing, "inherited": inherited, "details": details, "secs": round(time.time() - t0)}


# The pushed-commit checks scripts/git-hooks/pre-push runs: rust.yml's
# spa-gates suites, AF-561's harness guard and the checks.yml script tests a
# changed script selects. The gate did not run them, so a gate pass could still
# be refused at the push (owner, 2026-12-14, after a dashboard land passed the
# gate and the push failed 14 outage-recovery tests). They run from the
# composed tree's own hook, so the gate and the push read one definition, and
# a failure the remote's tip shares stays inherited there as it does at push.
PUSH_HOOK_GATES = ("_spa_gates", "_harness_guard_gate", "_script_tests_gate")
# The pre-push checks under the land gate. 900 s ran out on 2026-12-22 at 5.8
# load per core, after the Rust and e2e legs had passed, and the land failed
# as unmeasured. The push runs these again; this keeps a loaded Mac from
# failing a green land on time alone.
PUSH_HOOKS_TIMEOUT_S = int(os.environ.get("AMUX_LAND_GATE_PUSH_HOOKS_TIMEOUT_S", "1800"))
_PUSH_HOOKS_RUNNER = r"""
import importlib.machinery, importlib.util, json, sys
hook, composed, main, files, names = sys.argv[1], sys.argv[2], sys.argv[3], json.loads(sys.argv[4]), sys.argv[5:]
loader = importlib.machinery.SourceFileLoader("amux_pre_push", hook)
spec = importlib.util.spec_from_loader("amux_pre_push", loader)
m = importlib.util.module_from_spec(spec)
loader.exec_module(m)
refs = [(composed, main, files)]
out, errs = dict.fromkeys(names), {}
def one(n):
    f = getattr(m, n, None)
    if f is None:
        out[n] = "missing"
        return
    try:
        out[n] = "fail" if f(refs) else "pass"
    except BaseException as e:  # SystemExit too: one check must not swallow the others' results
        import traceback
        out[n] = "error"
        errs[n] = (type(e).__name__ + ": " + str(e))[:300] + " | " + traceback.format_exc()[-900:]
import os
from concurrent.futures import ThreadPoolExecutor
# Each gate works on its own copy of the tree, so on a machine of its own they run at once.
with ThreadPoolExecutor(len(names) or 1 if os.environ.get("AMUX_LAND_GATE_ONE_BUILD") == "1" else 1) as pool:
    list(pool.map(one, names))
print("PUSH_HOOKS " + json.dumps(out))
if errs:
    print("PUSH_HOOKS_ERRORS " + json.dumps(errs))
"""


# Leg verdicts that stop a land. Every leg's "unmeasured" is here: a check that did not run is
# not a pass (review F1, 2026-12-14: push_hooks_unmeasured was missing).
BLOCKING = frozenset({"owner_pending", "owner_unmeasured", "revert_missing", "opportunity_refused", "opportunity_unmeasured", "rust_fail", "rust_unmeasured",
                      "e2e_fail", "e2e_unmeasured", "e2e_via_ci", "pool_fail", "pool_unmeasured", "checks_fail", "checks_unmeasured", "push_hooks_fail",
                      "push_hooks_unmeasured", "review_blocking", "review_unmeasured"})


def push_hooks_leg(repo, tree, composed, main, files):
    hook = os.path.join(tree, "scripts", "git-hooks", "pre-push")
    if not os.path.exists(hook):
        return {"verdict": "push_hooks_unmeasured", "measured": False, "why_unmeasured": "no scripts/git-hooks/pre-push in the composed tree"}
    env = dict(os.environ)
    nm = os.path.join(repo, "node_modules")
    if not env.get("AMUX_SPA_GATE_NODE_MODULES") and os.path.isdir(nm):
        env["AMUX_SPA_GATE_NODE_MODULES"] = nm
    t0 = time.time()
    # One retry when a run measured nothing or a check errored: an unmeasured leg blocks every
    # lane's land, so a transient crash (load, a peer rewriting node_modules) must not (2026-12-15).
    for attempt in (1, 2):
        try:
            r = subprocess.run([sys.executable, "-c", _PUSH_HOOKS_RUNNER, hook, composed, main, json.dumps(files)]
                               + list(PUSH_HOOK_GATES), cwd=tree, env=env, capture_output=True, text=True,
                               timeout=PUSH_HOOKS_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            return {"verdict": "push_hooks_unmeasured", "measured": False,
                    "why_unmeasured": "timed out after %ds" % PUSH_HOOKS_TIMEOUT_S}
        line = next((l for l in r.stdout.splitlines() if l.startswith("PUSH_HOOKS ")), None)
        errs = next((json.loads(l[len("PUSH_HOOKS_ERRORS "):]) for l in r.stdout.splitlines()
                     if l.startswith("PUSH_HOOKS_ERRORS ")), {})
        if line is not None and not errs:
            break
        log("verdict=push_hooks_retry attempt=%d exit=%d errors=%s" % (attempt, r.returncode, ",".join(errs) or "no result line"))
    if line is None:
        return {"verdict": "push_hooks_unmeasured", "measured": False,
                "why_unmeasured": "the hook's checks printed no result (exit %d): %s"
                % (r.returncode, ((r.stderr or "") + (r.stdout or "")).strip()[-600:])}
    ran = json.loads(line[len("PUSH_HOOKS "):])
    if errs:
        return {"verdict": "push_hooks_unmeasured", "measured": False, "ran": ran, "errors": errs,
                "why_unmeasured": "check(s) raised twice: " + "; ".join("%s: %s" % kv for kv in errs.items())[:900]}
    failing = [n for n, v in ran.items() if v == "fail"]
    missing = [n for n, v in ran.items() if v == "missing"]
    verdict = "push_hooks_fail" if failing else "push_hooks_pass"
    log("verdict=%s ran=%s secs=%d" % (verdict, ",".join("%s=%s" % kv for kv in ran.items()), time.time() - t0))
    out = {"verdict": verdict, "measured": True, "n_considered": len(ran), "ran": ran,
           "failing": failing, "secs": round(time.time() - t0),
           # The hook's own lines: what failed, what was inherited, how to reproduce.
           "detail": "\n".join(l for l in (r.stderr or "").splitlines() if l.strip())[-3000:]}
    if missing:
        out["missing"] = missing
    return out


def wait_for_load():
    """The same pressure the resources boundary refuses heavy commands on:
    wait (bounded, said out loud) while load per core is over the limit, then
    run anyway and record that it ran loaded, since a gate that never runs
    holds the lane forever."""
    limit = float(os.environ.get("AMUX_LAND_GATE_MAX_LOAD_PER_CORE", "2.0"))
    # 60 s, was 300 (2026-12-24, docs/design/cicd-two-minutes.md): in 24 h, 36
    # gates waited the full 300 s and ran anyway (10800 s that bought nothing)
    # and 9 found the load ok. Before that 300, was 1200 (2026-12-13): 26 of 46
    # lands that waited past 5 minutes ran anyway after the full 1200 s.
    budget = int(os.environ.get("AMUX_LAND_GATE_LOAD_WAIT_S", "60"))
    cores = os.cpu_count() or 1
    t0 = time.time()
    told = False
    while True:
        per = os.getloadavg()[0] / cores
        # Memory too (GitHub #526): the runs that could not finish sat at
        # 85-94% memory with swap nearly full while load per core stayed
        # under the limit. The level is the one `amux resources` reports.
        level = host_level()
        if per <= limit and level not in ("strained", "critical"):
            return {"verdict": "load_ok", "per_core": round(per, 2), "pressure": level,
                    "waited_s": round(time.time() - t0)}
        if time.time() - t0 >= budget:
            log("verdict=land_gate_ran_loaded per_core=%.2f pressure=%s waited_s=%d lane=%s" % (
                per, level, budget, lane() or "human"))
            return {"verdict": "load_ran_anyway", "per_core": round(per, 2), "pressure": level, "waited_s": budget}
        if not told:
            print("land gate: load %.2f per core (limit %.1f), host pressure %s; waiting up to %ds before building"
                  % (per, limit, level, budget))
            log("verdict=land_gate_waits_for_host per_core=%.2f pressure=%s budget_s=%d" % (per, level, budget))
            told = True
        time.sleep(30)


def memory_level():
    """`amux resources --json` pressure.level (ok, strained, critical), or
    "unmeasured" when the CLI is missing or does not answer; unmeasured never
    holds the gate."""
    try:
        r = subprocess.run(["amux", "resources", "--json"], capture_output=True, text=True, timeout=30)
        d = json.loads(r.stdout)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return "unmeasured"
    p = d.get("pressure") if isinstance(d, dict) else None
    if not isinstance(p, dict) or not p.get("measured") or not isinstance(p.get("level"), str):
        return "unmeasured"
    return p["level"]


# ---------- receipts ----------

def receipts_dir():
    d = os.path.join(HOME, "receipts")
    os.makedirs(d, exist_ok=True)
    return d


def write_receipt(rec):
    d = receipts_dir()
    for p in glob.glob(os.path.join(d, "*.json")):
        try:
            if time.time() - os.path.getmtime(p) > RECEIPT_TTL_S:
                os.unlink(p)
        except OSError:
            pass
    p = os.path.join(d, rec["patch_id"] + ".json")
    tmp = p + ".tmp.%d" % os.getpid()
    with open(tmp, "w") as f:
        json.dump(rec, f, indent=1)
    os.replace(tmp, p)
    return p


def covered_commits():
    """{patch-id: the passing receipt that holds it}. An index beside the receipts keeps what each file said
    at its size and time, so only new and changed ones are opened: on 2026-12-26 opening all 1,070 took 19 s
    of a push that held main."""
    index = os.path.join(HOME, "receipts-index.json")
    was, now = _ci_read(index), {}
    was = was if isinstance(was, dict) else {}
    for e in os.scandir(receipts_dir()):
        if not e.name.endswith(".json"):
            continue
        try:
            st = e.stat()
            key = [st.st_mtime_ns, st.st_size]
            old = was.get(e.name)
            if old and old[0] == key:
                now[e.name] = old
                continue
            with open(e.path) as f:
                rec = json.load(f)
        except (OSError, ValueError):
            continue
        now[e.name] = [key, rec.get("commit_patch_ids", []) if rec.get("pass") else []]
    if now != was:
        try:
            with open(index + ".tmp.%d" % os.getpid(), "w") as f:
                json.dump(now, f)
            os.replace(f.name, index)
        except OSError:
            pass   # the next reader opens the files again
    return {pid: os.path.join(receipts_dir(), n) for n, (_, pids) in now.items() for pid in pids}


def note_covered(path, pids):
    """Add patch-ids to a receipt: the hook's later checks look commits up by patch-id too."""
    rec = _ci_read(path)
    if rec:
        rec["commit_patch_ids"] = sorted(set(rec["commit_patch_ids"]) | set(pids))
        with open(path + ".tmp.%d" % os.getpid(), "w") as f:
            json.dump(rec, f, indent=1)
        os.replace(f.name, path)


def exact_lines(repo, commit, without=()):
    """A digest of the lines a commit adds and removes, to the byte, with their files, modes and order.
    Only where they sit and what surrounds them is left out. "" when git could not say."""
    r = subprocess.run(["git", "-C", repo, "show", "--format=", "-U0", "--binary", "--full-index", "--no-renames", "--no-color",
                        "--no-ext-diff", "--no-textconv", commit, "--", ".", *[":(exclude)" + g for g in without]], capture_output=True)
    if r.returncode or not r.stdout.strip():
        return ""
    keep = [b"@@" if l.startswith(b"@@ ") else l for l in r.stdout.split(b"\n") if not l.startswith(b"index ")]
    return hashlib.sha256(b"\n".join(keep)).hexdigest()


def replays():
    """{replayed commit: the commit it came from}, as `amux land` wrote them down (_land_replay_commit)."""
    path = os.path.join(HOME, "replays")
    try:
        with open(path) as f:
            lines = f.read().splitlines()
    except OSError:
        return {}
    if len(lines) > 40000:   # months of them; a replay is asked about within the hour
        with open(path + ".tmp.%d" % os.getpid(), "w") as f:
            f.write("\n".join(lines[-10000:]) + "\n")
        os.replace(f.name, path)
    return {p[0]: p[1] for p in (l.split() for l in lines) if len(p) == 3}


def gated_source(repo, commit, made_from, cov, conf):
    """(source, its covered patch-id, whether the replay changes the same lines) for a commit `amux land`
    replayed from one a receipt covers, or None. The gate ran the same edit on an older main: the same trust
    a rebase gets today when the lines around each edit happen not to have moved."""
    src, seen = made_from.get(commit), set()
    while src and src not in seen:
        seen.add(src)
        ids = commit_patch_ids(repo, src + "^", src) if git(repo, "cat-file", "-t", src, check=False).strip() == "commit" else {}
        pid = next(iter(ids.values()), "")
        if pid not in cov and conf["globs"] and ids:
            pid = written_patch_ids(repo, [src], conf)[src]
        if pid and pid in cov:
            mine = exact_lines(repo, commit, conf["globs"])
            return src, pid, bool(mine) and mine == exact_lines(repo, src, conf["globs"])
        src = made_from.get(src)
    return None


def covered_by_replay(repo, uncovered, cov, conf):
    """({commit: (source, patch-id)} a receipt covers through a replay, {commit: source} whose lines changed in one).
    A commit that touches generated files is in the first by its written lines alone; those files are rendered
    and compared by the caller."""
    ok, changed, made_from = {}, {}, replays() if uncovered else {}
    for c in uncovered:
        got = gated_source(repo, c, made_from, cov, conf)
        if got and got[2]:
            ok[c] = got[:2]
        elif got:
            changed[c] = got[0]
    return ok, changed


def replay_of(a):
    """`--replay-of SHA`: each commit `amux land` says SHA replays, nearest first, while the lines each adds and
    removes are the same. The push hook asks it whose change a replayed commit is."""
    repo, made_from = git(".", "rev-parse", "--show-toplevel").strip(), replays()
    mine, src, seen = exact_lines(repo, a.replay_of), made_from.get(a.replay_of), set()
    while mine and src and src not in seen and exact_lines(repo, src) == mine:
        print(src)
        seen.add(src)
        src = made_from.get(src)
    return 0


def touches_generated(repo, commit, conf):
    return any(is_generated(f, conf) for f in git(repo, "show", "--format=", "--name-only", "--no-renames", commit).splitlines())


# ---------- a runner's pass, kept past a review nobody finished ----------
# (2026-12-26.) Two gates whose tests had passed on the runners ended on a review that ran out of time,
# and the next try of each ran every test again, over an hour. The next gate of the same lane takes
# that pass. Log: verdict=land_pool_reuse. AMUX_LAND_GATE_POOL_REUSE_H=0 turns it off.
POOL_REUSE_H = float(os.environ.get("AMUX_LAND_GATE_POOL_REUSE_H", "4"))
POOL_RULES = ("scripts/land_gate.py", "scripts/land-runner", "scripts/ci-affected.mjs", "scripts/review-tiers.txt",
              "scripts/git-hooks", *(".github/workflows/" + w for w in (POOL_WORKFLOW, "land-light.yml", "land-hosted.yml")))


def gate_rules(repo, main):
    """A digest of what decides a runner's verdict, as main has it. "" when git could not say."""
    r = sh(["git", "-C", repo, "ls-tree", main, "--", *POOL_RULES], timeout=60)
    return hashlib.sha256(r.stdout.encode()).hexdigest() if r.returncode == 0 and r.stdout.strip() else ""


def change_lines(repo, cpids, conf):
    """exact_lines of each commit, in order. A patch-id leaves whitespace out, and Python does not."""
    return [exact_lines(repo, c, conf["globs"]) for c in cpids]


def pool_pass_stands(repo, rec, main, cpids, conf, now):
    """"" when the pass in receipt `rec` answers for these commits on `main`, else why it does not."""
    pool, review = ((rec.get("legs") or {}).get(k) or {} for k in ("pool", "review"))
    if pool.get("verdict") != "pool_pass":
        return "not_a_pass"
    if rec.get("blocked_by") != ["review"] or review.get("verdict") != "review_unmeasured":
        return "more_than_the_review_was_missing"
    if now - (pool.get("measured_at") or 0) > POOL_REUSE_H * 3600:
        return "too_old"
    if not rec.get("rules") or rec["rules"] != gate_rules(repo, main):
        return "gate_rules_changed"
    lines = change_lines(repo, cpids, conf)
    if not lines or not all(lines) or lines != rec.get("lines"):
        return "other_lines"
    if rec.get("main") == main:
        return ""
    # Main moved: each commit is the gated one by the receipts' own rule.
    cov = {pid: "" for pid in rec.get("commit_patch_ids") or []}
    left = [c for c, pid in cpids.items() if pid not in cov]
    return "main_changed_around_it" if set(left) - set(covered_by_replay(repo, left, cov, conf)[0]) else ""


def kept_pool_pass(repo, main, cpids, conf, now=None):
    """The runners' pass from this lane's last gate of the same commits, or None. Only the newest
    receipt that could be this change's is asked; the log says why it was not taken."""
    now, me, found = now or time.time(), lane(), []
    if POOL_REUSE_H <= 0 or not me:
        return None
    lines = set(change_lines(repo, cpids, conf)) - {""}
    for e in os.scandir(receipts_dir()):
        try:
            if e.name.endswith(".json") and now - e.stat().st_mtime <= RECEIPT_REUSE_LOOK_S:
                rec = _ci_read(e.path) or {}
                if rec.get("lane") == me and (rec.get("legs") or {}).get("pool") and lines & set(rec.get("lines") or []):
                    found.append(rec)
        except OSError:
            continue
    if not found:
        return None
    rec = max(found, key=lambda r: r.get("at") or 0)
    why, pool = pool_pass_stands(repo, rec, main, cpids, conf, now), (rec.get("legs") or {}).get("pool") or {}
    log("verdict=land_pool_reuse result=%s why=%s run=%s age_s=%d main=%s was_main=%s lane=%s" % (
        "no" if why else "reused", why or ("same_main" if rec.get("main") == main else "main_moved_beside_it"),
        pool.get("run_url") or "-", now - (pool.get("measured_at") or 0), main[:12], str(rec.get("main"))[:12], me))
    if why:
        return None
    print("land gate: the runners passed this change %d min ago and only its review was missing, so that pass stands: %s"
          % ((now - pool["measured_at"]) / 60, pool.get("run_url") or ""), flush=True)
    return dict(pool, reused_from=rec.get("head"))


# ---------- the two entry points ----------

# ---------- flaky quarantine ----------
# (2026-12-23, docs/design/set-and-forget-landing.md, "Flaky quarantine".) A
# test a leg names as flaky (failed, then passed on rerun) or inherited (fails
# on main too) already does not block a land. It also goes on a quarantine
# list, ~/.amux/land-gate/quarantine.json beside the receipts, with one board
# card when it first arrives, so somebody fixes it rather than everybody
# stepping around it. Nothing is skipped: the suite keeps running it and the
# gate keeps reporting it. It leaves the list after AMUX_LAND_GATE_QUARANTINE_CLEAN_N
# (5) gates in a row ran its leg and did not name it. The runner pool's
# land-verdict.json `flaky` and `inherited` lists ([{leg, test}]) feed the same
# function. Log: verdict=land_quarantine_added / _released.
QUARANTINE_CLEAN_N = int(os.environ.get("AMUX_LAND_GATE_QUARANTINE_CLEAN_N", "5"))
QUARANTINE_LEGS = ("rust", "e2e", "checks")


def quarantine_path():
    return os.environ.get("AMUX_LAND_GATE_QUARANTINE") or os.path.join(
        os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"), "land-gate", "quarantine.json")


def quarantine_card(leg, test, why):
    """One board card for a newly quarantined test; returns its id or ""."""
    title = "land_flaky: %s %s (%s)" % (leg, test[:160], why)
    try:
        r = subprocess.run(["amux", "board", "add", "--stdin"], input=title, capture_output=True, text=True, timeout=60)
        m = re.search(r"\b([A-Z]+-\d+)\b", r.stdout + r.stderr)
        return m.group(1) if m else ""
    except (OSError, subprocess.TimeoutExpired):
        return ""


def quarantine_update(legs, extra=(), card=quarantine_card, now=time.time):
    """legs: the gate's legs; extra: [{leg, test, why}] from a pool verdict.
    Returns (added, released) as lists of "leg::test"."""
    path = quarantine_path()
    try:
        with open(path) as f:
            q = json.load(f)
    except (OSError, ValueError):
        q = {}
    named = {}
    for leg in QUARANTINE_LEGS:
        v = legs.get(leg) or {}
        for why in ("flaky", "inherited"):
            for t in v.get(why) or []:
                named.setdefault("%s::%s" % (leg, t), (leg, t, why))
    for e in extra:
        if e.get("leg") and e.get("test"):
            named.setdefault("%s::%s" % (e["leg"], e["test"]), (e["leg"], e["test"], e.get("why") or "flaky"))
    added, released = [], []
    for key, (leg, t, why) in named.items():
        if key in q:
            q[key]["clean"] = 0
            continue
        q[key] = {"leg": leg, "test": t, "why": why, "since": now(), "clean": 0, "card": card(leg, t, why)}
        added.append(key)
        log("verdict=land_quarantine_added leg=%s why=%s card=%s test=%s" % (leg, why, q[key]["card"] or "-", t[:200]))
    for key, e in list(q.items()):
        if key in named:
            continue
        v = legs.get(e["leg"]) or {}
        # Only a leg that ran and judged counts as a clean run of its tests.
        if v.get("verdict") in ("%s_pass" % e["leg"], "%s_fail" % e["leg"]) and e["test"] not in (v.get("failing") or []):
            e["clean"] = e.get("clean", 0) + 1
            if e["clean"] >= QUARANTINE_CLEAN_N:
                del q[key]
                released.append(key)
                log("verdict=land_quarantine_released leg=%s clean=%d card=%s test=%s" % (
                    e["leg"], e["clean"], e.get("card") or "-", e["test"][:200]))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".%d" % os.getpid()
    with open(tmp, "w") as f:
        json.dump(q, f, indent=1, sort_keys=True)
    os.replace(tmp, path)
    return added, released


def oom_kills(path="/sys/fs/cgroup/memory.events"):
    """Processes the kernel has killed here for memory, or None where that cannot be read."""
    try:
        with open(path) as f:
            return int(dict(l.split() for l in f)["oom_kill"])
    except (OSError, ValueError, KeyError):
        return None


def out_of_memory(legs, before, after):
    """A process killed for memory looks like a compile error, a failed test or a dead browser. When the
    kernel killed any during this check, a leg that failed measured the machine and not the change."""
    if before is None or after is None or after <= before:
        return False
    for leg in legs.values():
        v = str(leg.get("verdict") or "")
        if v.endswith("_fail") and leg.get("secs") is not None:
            leg.update(verdict=v[:-5] + "_unmeasured", was=v, measured=False,
                       why_unmeasured="out_of_memory: the kernel killed %d process(es) of this check for memory" % (after - before))
    log("verdict=land_gate_out_of_memory kills=%d" % (after - before))
    return True


def gate(a):
    global METER
    METER = start_meter()
    oom_before = oom_kills()
    repo = git(".", "rev-parse", "--show-toplevel").strip()
    sh(["git", "-C", repo, "fetch", "-q", "origin", "main"], timeout=300)
    main = git(repo, "rev-parse", "origin/main").strip()
    if os.environ.get("AMUX_LAND_GATE_WEIGHT") == "light":
        light_server_start(repo)
    head = git(repo, "rev-parse", a.head).strip()
    base = git(repo, "merge-base", main, head).strip()
    if base == head:
        print("land gate: %s is already on origin/main; nothing to gate" % head[:12])
        return 0
    t0 = time.time()
    files = [f for f in git(repo, "diff", "--name-only", base, head).splitlines() if f]
    numstat = git(repo, "diff", "--numstat", base, head)
    lines_changed = sum(int(x) for l in numstat.splitlines() for x in l.split()[:2] if x.isdigit())
    tiers, tiers_src = load_tiers(repo)
    tier = tier_for(tiers, files, lines_changed)
    cpids = commit_patch_ids(repo, base, head)
    conf = regen_conf(repo, main)
    written = {p for p in written_patch_ids(repo, cpids, conf).values() if p} if conf["globs"] else set()
    whole = patch_id(repo, base, head)
    print("land gate: %d commit(s), %d file(s), %d lines, tier %s (tiers from %s)"
          % (len(cpids), len(files), lines_changed, tier, tiers_src))
    legs = {}
    legs["owner"] = owner_leg(repo, base, head, tiers)
    legs["revert"] = revert_leg(repo, base, head, tiers)
    opportunity = opportunity_leg(repo, base, head)
    if opportunity:
        legs["opportunity"] = opportunity
    skip = revert_blocks_first(legs)
    if skip:
        a.no_rust = a.no_e2e = a.no_review = skip
        log("verdict=land_gate_revert_first head=%s lane=%s: %s" % (head[:12], lane() or "human", skip))
    tree_name = claim_tree(lane())
    tree = gate_tree(tree_name)
    composed = compose(repo, tree, base, head, main)
    owner_tier_mode(repo, files, tiers, legs["owner"])
    _owner_waits["files"] = any(in_tier(tiers, "owner", f) for f in files) and not owner_settled(legs["owner"])
    if not skip and not a.no_rust and not a.no_e2e:
        join_ci_line(tree, main, files, host_level())
    dep_variant_target(tree_name, files)
    base_cache = {}

    import threading
    base_lock = threading.Lock()

    def base_tree():
        why, _ = host_critical()
        if why:
            raise MainUnasked("it failed here, and whether main fails too is not asked on a critical host (%s)" % why)
        # The Rust leg and the e2e leg run at once and may both ask.
        with base_lock:
            if "t" not in base_cache:
                bt = gate_tree(tree_name, "-base")
                checkout(repo, bt, main)
                _base_trees.add(bt)
                base_cache["t"] = bt
            return base_cache["t"]

    light = not (skip or a.no_rust or a.no_e2e) and light_hosted(repo, tiers, files, legs["owner"])
    kept = None if skip or a.no_rust or a.no_e2e else kept_pool_pass(repo, main, cpids, conf)
    if light and not kept:
        why = light_server(repo, main)
        if why:
            light = False
            legs["light"] = {"verdict": "light_no_server", "why": why}
            print("land gate: %s, so GitHub's machines are not asked" % why, flush=True)
    # One weighed `build` that did not join the CI line above compiles nothing after all: the same rule.
    weights = ("light",) if CI_RUST_MODE in ("off", "0", "false", "no") else ("light", "build")
    may_run_here = skip or a.no_rust or a.no_e2e or os.environ.get("AMUX_LAND_GATE_WEIGHT") not in weights or one_build()
    away = kept or light or (not may_run_here and light_waits("pool"))
    # The CI line compiles nothing here, so it does not wait for the host.
    legs["load"] = ({"verdict": "load_skipped", "why": skip or "its tests go to other machines"} if skip or away
                    else {"verdict": "load_ci_line", "pressure": "critical"} if ci_line() else wait_for_load())
    # Decided before the legs start, so the Rust leg asks CI for the e2e job too.
    e2e_ci = bool(not skip and not a.no_e2e and ci_line() and server_compiles(tree, main))
    review_out = {}

    def do_review():
        if a.no_review:
            review_out["r"] = {"verdict": "review_skipped", "why": a.no_review}
            return
        import land_review
        with metered("review"):
            review_out["r"] = review_twice(lambda: land_review.run(
                tree, main, composed, tier, land_review.change_key(repo, base, head), a.model, "origin/main"))
    th = threading.Thread(target=do_review)
    th.start()
    # The e2e and checks legs run beside the Rust leg (owner, 2026-12-12:
    # "speed up the cicd"): one after the other they added the e2e leg's
    # median 185 s to every land that had both. Each leg's own secs stays in
    # its receipt, and the gate's wall time is logged as legs_wall_s.
    side = {}

    def do_e2e():
        with metered("e2e"):
            side["e2e"] = {"verdict": "e2e_skipped", "why": a.no_e2e} if a.no_e2e else e2e_leg(repo, tree, main, base_tree)

    def do_scripts():
        added = {f for f in git(repo, "diff", "--name-only", "--diff-filter=AR", base, head).splitlines() if f}
        with metered("checks"):
            side["checks"] = {"verdict": "checks_skipped", "why": skip} if skip else checks_leg(tree, files, added, base_tree)
        with metered("push_hooks"):
            side["push_hooks"] = ({"verdict": "push_hooks_skipped", "why": skip} if skip
                                  else push_hooks_leg(repo, tree, composed, main, files))

    def do_side():
        # On a machine of its own, the script legs run while the build does. They need no server, a
        # build keeps two cores of sixteen busy, and behind the e2e leg they were the last 155 s of
        # every dashboard change on GKE (receipts of 12-25). On a shared Mac they still take turns.
        beside = threading.Thread(target=guarded, args=(do_scripts, ("checks", "push_hooks"))) if one_build() else None
        if beside:
            beside.start()
        guarded(do_e2e, ("e2e",))
        if beside:
            beside.join()
        else:
            guarded(do_scripts, ("checks", "push_hooks"))

    def guarded(run, names):
        try:
            run()
        except Exception as e:  # a leg is never the gate's crash
            for n in names:
                side.setdefault(n, {"verdict": n + "_unmeasured", "detail": str(e)})
    t_legs = time.time()
    pool = {"verdict": "pool_fallback"}
    if kept:
        pool = kept
    elif not may_run_here:
        pool = light_route(repo, main, composed, light, legs)
    elif not skip and not a.no_rust and pool_reason(repo, tiers, files, legs["owner"]):
        pool = pool_wait(repo, main, composed)
    if pool["verdict"] != "pool_fallback":
        if not kept:
            pool["measured_at"] = time.time()
        legs["pool"] = pool
        side.update(pool_side(pool))
        legs["rust"] = side.pop("rust")
        ts = threading.Thread(target=lambda: None)
    else:
        ts = threading.Thread(target=do_side)
    ts.start()
    if "rust" not in legs:
        with metered("rust"):
            legs["rust"] = {"verdict": "rust_skipped", "why": a.no_rust} if a.no_rust else rust_verdict(
                repo, tree, files, base_tree, composed, legs["load"], e2e_ci=e2e_ci)
    _server["ready"].set()  # no Rust test was affected, or the leg never built: e2e builds its own
    ts.join()
    legs["e2e"] = side.get("e2e") or {"verdict": "e2e_unmeasured"}
    if legs["e2e"].get("verdict") == "e2e_via_ci":
        ci = legs["rust"] if legs["rust"].get("via") == "ci" else (
            cloud_rust_leg(repo, composed, "ci_line", jobs=(CI_E2E_JOB,)) if e2e_ci or ci_line() else None)
        legs["e2e"] = ci_e2e_verdict(ci, legs["e2e"])
    legs["checks"] = side.get("checks") or {"verdict": "checks_unmeasured"}
    legs["push_hooks"] = side.get("push_hooks") or {"verdict": "push_hooks_unmeasured"}
    ask_main_elsewhere(repo, main, composed, legs)
    th.join()
    drop_variant_target()
    log("verdict=land_gate_legs_wall legs_wall_s=%d rust_s=%s e2e_s=%s review_s=%s" % (
        time.time() - t_legs, legs["rust"].get("secs", "-"), legs["e2e"].get("secs", "-"),
        (review_out.get("r") or {}).get("secs", "-")))
    legs["review"] = review_out.get("r") or {"verdict": "review_unmeasured"}
    record_usage(legs)
    oom = out_of_memory(legs, oom_before, oom_kills())
    blocking = BLOCKING
    bad = [k for k, v in legs.items() if v.get("verdict") in blocking]
    rec = {"patch_id": whole, "commit_patch_ids": sorted(set(cpids.values()) | written), "head": head, "base": base,
           "main": main, "composed": composed, "files": files, "tier": tier, "lane": lane(),
           "at": time.time(), "secs": round(time.time() - t0), "legs": legs, "pass": not bad, "blocked_by": bad, "out_of_memory": oom,
           "rules": gate_rules(repo, main), "lines": change_lines(repo, cpids, conf)}
    path = write_receipt(rec)
    try:
        pool_named = [dict(e, why=why) for why in ("flaky", "inherited")
                      for e in ((not kept and legs.get("pool") or {}).get(why) or []) if isinstance(e, dict)]
        rec["quarantine"] = dict(zip(("added", "released"), quarantine_update(legs, extra=pool_named)))
    except Exception as e:  # the list is a record, never the gate's crash
        log("verdict=land_quarantine_unmeasured error=%s" % str(e)[:200])
    verdict = "land_gate_pass" if not bad else "land_gate_fail"
    log("verdict=%s head=%s patch_id=%s tier=%s blocked_by=%s %s secs=%d lane=%s" % (
        verdict, head[:12], whole[:12], tier, ",".join(bad) or "-",
        " ".join("%s=%s" % (k, v.get("verdict")) for k, v in legs.items()), rec["secs"], lane() or "human"))
    print(render(legs) if not a.json else json.dumps(rec, indent=1))
    print("receipt: %s\nverdict=%s" % (path, verdict))
    return 0 if not bad else 1


def review_twice(review):
    """review(), and once more when it broke. A reviewer that gave no answer was asked
    twice inside it already, so that review is not run again. Unmeasured still blocks the land:
    nobody has read that part."""
    secs = cost = 0.0
    calls = []
    for n in (1, 2):
        try:
            r = review()
        except Exception as e:  # the review is a leg, never the gate's crash
            r = {"verdict": "review_unmeasured", "errors": [str(e)], "open": [], "blocking": []}
        secs, cost = secs + (r.get("secs") or 0), cost + (r.get("cost_usd") or 0)
        calls += r.get("calls") or []
        if r.get("verdict") != "review_unmeasured":
            break
        log("verdict=land_review_unmeasured_try try=%d of=2 errors=%s" % (n, json.dumps(r.get("errors") or [])[:300]))
        if r.get("missing_parts"):
            break
    r.update(gate_tries=n, secs=round(secs, 1), cost_usd=round(cost, 4), calls=calls,
             cost_unknown=sum(1 for c in calls if isinstance(c, dict) and c.get("cost_usd", 0) is None))
    return r


def render(legs):
    import land_review
    out = []
    o = legs["owner"]
    if o["verdict"] == "owner_pending":
        req = o.get("request") or {}
        out.append("owner: PENDING. %s change(s) need the owner's approval of this exact diff (patch-id %s).\n"
                   "  Ask filed: %s\n  He approves at: %s" % (
                       ", ".join(o["files"]), o["patch_id"][:12], req.get("card") or req.get("error") or req.get("code"),
                       req.get("link") or "#land-approve=" + o["patch_id"]))
    else:
        out.append("owner: %s%s" % (o["verdict"], " " + str(o.get("detail", "")) if o.get("detail") else ""))
        if o.get("waived"):
            out.append("  %s=0 (%s): %s land without the owner" % (OWNER_APPROVAL_KEY, o["source"], ", ".join(o["waived"])))
    r = legs["revert"]
    out.append("revert: %s" % r["verdict"])
    for m in r.get("missing", []):
        out.append("  %s %s touches %s and has no `Revert: <how to undo it>` trailer" % (
            m["commit"], m["subject"][:60], ", ".join(m["files"])))
    op = legs.get("opportunity")
    if op:
        out.append("opportunity: %s %s" % (op["verdict"], op.get("why") or ""))
        out += ["  " + f for f in op.get("findings", [])]
    pl = legs.get("pool") or legs.get("light") or {}
    if pl:
        out.append("%s: %s %s" % ("on GitHub's machines" if pl.get("via") in ("light", "hosted") or "light" in legs else "runner pool", pl["verdict"], pl.get("run_url") or ""))
        if pl.get("reused_from"):
            out.append("  that run was for this change's last gate, which only lacked a review")
        out += ["  FAIL      " + str(x) for x in pl.get("failing") or []]
        for k, l in sorted((pl.get("legs") or {}).items()):
            if str(l.get("verdict") or "").endswith("_fail") and l.get("detail"):
                out += ["  " + x for x in str(l["detail"]).splitlines()[-25:]]
        if pl.get("why"):
            out.append("  " + str(pl["why"])[-600:])
    ld = legs.get("load") or {}
    if ld.get("waited_s"):
        out.append("load: %s, %.2f per core, waited %ds" % (ld["verdict"], ld["per_core"], ld["waited_s"]))
    for k in ("rust", "e2e"):
        v = legs[k]
        out.append("%s: %s %s %s" % (k, v["verdict"], v.get("summary", ""), ("(%ss)" % v["secs"]) if "secs" in v else ""))
        if v.get("note"):
            out.append("  note: " + v["note"])
        # e2e keeps one error per test, by name. Rust keeps the compiler's own, as a list, when the change does
        # not compile; read as the first kind it crashed the gate, and the lane got a traceback in place of its
        # compile error (three checks on 2026-12-25).
        errs = v.get("errors") or {}
        by_test, plain = (errs, []) if isinstance(errs, dict) else ({}, [str(e) for e in errs])
        for n in v.get("failing", []):
            out.append("  FAIL      " + n)
            if by_test.get(n):
                out.append("            " + by_test[n])
        out += ["            " + e[:900] for e in plain[:5]]
        if v.get("failing") and v.get("output_dir"):
            out.append("  output kept %dd: %s" % (E2E_OUTPUT_KEEP_S // 86400, v["output_dir"]))
        for n in v.get("flaky", []):
            out.append("  flaky     " + n + " (passed on rerun, does not block)")
        for n in v.get("inherited", []):
            out.append("  inherited " + n + " (also fails on origin/main, does not block)")
        if v.get("rerun_unmeasured"):
            out.append("  unclassified: the rerun on this change did not measure, so no failure could be judged flaky: "
                       + v["rerun_unmeasured"][-300:])
        if v.get("base_unmeasured"):
            out.append("  unclassified: the run on origin/main did not measure, so no failure could be judged inherited: "
                       + v["base_unmeasured"][-300:])
        if v.get("detail") and v["verdict"].endswith("unmeasured"):
            out.append("  " + str(v["detail"])[-1500:])
        if v.get("via") == "ci":
            out.append("  decided by CI (%s): %s job of %s on commit %s, tree %s: %s" % (
                v.get("ci_reason"), v.get("ci_job"), v.get("ci_workflow"), str(v.get("ci_commit"))[:12],
                str(v.get("ci_tree"))[:12], v.get("ci_run_url") or "no run"))
            if v.get("why_unmeasured"):
                out.append("  unmeasured: " + v["why_unmeasured"])
            if (v.get("local") or {}).get("detail"):
                out.append("  local run first: %s %s" % (v["local"].get("verdict"), v["local"]["detail"][-300:]))
    ck = legs.get("checks") or {}
    if ck:
        out.append("checks: %s %s" % (ck["verdict"], " ".join("%s=%s" % (x["name"], "pass" if x["pass"] else "FAIL")
                                                          for x in ck.get("ran", []))))
        for n in ck.get("failing", []):
            out.append("  FAIL      %s\n%s" % (n, "\n".join("    " + l for l in str(ck["details"].get(n, "")).splitlines()[-12:])))
        for n in ck.get("inherited", []):
            out.append("  inherited %s (also fails on origin/main, does not block)" % n)
        if ck.get("why_unmeasured"):
            out.append("  unmeasured: " + ck["why_unmeasured"])
    ph = legs.get("push_hooks") or {}
    if ph:
        out.append("push hooks: %s %s" % (ph["verdict"], " ".join("%s=%s" % kv for kv in (ph.get("ran") or {}).items())))
        if ph.get("failing") and ph.get("detail"):
            out.append("\n".join("  " + l for l in ph["detail"].splitlines()[-25:]))
        if ph.get("why_unmeasured"):
            out.append("  unmeasured (the push hook still runs these): " + ph["why_unmeasured"])
    rv = legs["review"]
    if "round" in rv:
        out.append(land_review.render(rv))
    else:
        out.append("review: %s %s" % (rv["verdict"], " ".join(rv.get("errors", [])) or rv.get("why", "")))
    return "\n".join(out)


def may_be_rendered(repo, conf, uncovered, cpids, cov):
    """(each commit's patch-id without generated files, the commits a receipt covers that way)."""
    ids = written_patch_ids(repo, uncovered, conf)
    ids.update({c: pid for c, (_, pid) in covered_by_replay(repo, uncovered, cov, conf)[0].items()})
    return ids, [c for c in uncovered if not ids[c] and not cpids[c].startswith("empty:") or ids[c] in cov]


def receipt_wanted():
    """Whether a push from here needs receipts: an agent's does, unless the check is off or skipped with a reason."""
    if not lane() or os.environ.get("AMUX_LAND_GATE_REQUIRED", "1").strip().lower() in ("0", "false", "off", "no"):
        return False
    return not (os.environ.get("AMUX_SKIP_LAND_GATE", "").strip().lower() in ("1", "true", "yes", "on")
                and os.environ.get("AMUX_SKIP_LAND_GATE_REASON", "").strip())


def say_no_receipt(repo, uncovered, n, what="this push", changed=()):
    sys.stderr.write("\nBLOCKED: %d of %d commit(s) in %s have no passing land-gate receipt:\n" % (len(uncovered), n, what))
    for c in uncovered[:10]:
        sys.stderr.write("  %s %s\n" % (c[:12], git(repo, "show", "-s", "--format=%s", c).strip()[:70]))
        if c in changed:
            sys.stderr.write("    it was gated as %s, and replaying that on today's main changes other lines\n" % changed[c][:12])
    sys.stderr.write("\nRun the checks main runs, on origin/main plus your change, before it lands:\n"
                     "  scripts/land_gate.py\n"
                     "then push again. A rebase keeps the receipt while the lines around each edit stay as they were; "
                     "amux land keeps it for every clean replay that changes the same lines.\n"
                     "Skip once, logged: AMUX_SKIP_LAND_GATE=1 AMUX_SKIP_LAND_GATE_REASON=\"<why>\" git push ...\n")


def receipts(a):
    """`--receipts REV --remote BASE`: whether the push hook would find a receipt for each commit of BASE..REV,
    asked before a batch is built on them. The hook's own rule and words, by patch-id, so a clean replay does
    not matter. A commit a render could settle is left to the hook, which renders. 3: one has none, and is
    named on stdout. Never 1, which is also how Python ends when it breaks."""
    repo = git(".", "rev-parse", "--show-toplevel", check=False).strip() or "."
    if not receipt_wanted():
        return 0
    head = git(repo, "rev-parse", a.receipts + "^{commit}").strip()
    base = git(repo, "merge-base", a.remote or "origin/main", head).strip()
    cpids, cov = commit_patch_ids(repo, base, head), covered_commits()
    uncovered = [c for c, pid in cpids.items() if pid not in cov]
    changed = {}
    if uncovered:
        conf = regen_conf(repo, a.remote or "origin/main")
        ok, changed = covered_by_replay(repo, uncovered, cov, conf)
        ok = [*ok, *(may_be_rendered(repo, conf, uncovered, cpids, cov)[1] if conf["globs"] else [])]
        uncovered = [c for c in uncovered if c not in ok]
    if not uncovered:
        return 0
    say_no_receipt(repo, uncovered, len(cpids), "this land", changed)
    made_from = replays()
    for c in uncovered:
        print(*(("%s replay_changed_lines" % changed[c],) if c in changed else ("%s not_gated" % made_from.get(c, c),)))
    return 3


def covered_by_render(repo, base, local, uncovered, cpids, cov):
    """(still uncovered, cpids): commits a receipt covers once generated files are set aside. Such a
    commit was gated, then replayed over a conflict in those files, or it only renders them. It counts
    only when the generated files in the pushed tree are what their source renders, so nothing written
    by hand passes this way. How to render is read from the remote's side of the push."""
    conf = regen_conf(repo, base)
    if not conf["globs"]:
        return uncovered, cpids
    ids, ok = may_be_rendered(repo, conf, uncovered, cpids, cov)
    if not ok or not any(pid in cov for pid in [*cpids.values(), *ids.values()]):
        return uncovered, cpids
    stale, why = stale_generated(repo, local, conf)
    if stale is None or stale:
        said = "could not be rendered to check them (%s)" % why if stale is None else "are not what their source renders: " + ", ".join(stale)
        sys.stderr.write("amux pre-push: %d commit(s) were gated before a conflict in generated files, and those files %s "
                         "verdict=pre_push_generated_stale\n" % (len(ok), said))
        log("verdict=pre_push_generated_stale files=%s why=%s lane=%s" % (",".join(stale or []) or "-", why[:200] or "-", lane()))
        return uncovered, cpids
    # The hook's later checks look commits up by patch-id too; the receipt that covers them says so.
    for p in {cov[ids[c]] for c in ok if ids[c] in cov} or {next(cov[x] for x in cpids.values() if x in cov)}:
        note_covered(p, {cpids[c] for c in ok})
    log("verdict=pre_push_receipt_ok_rendered commits=%d lane=%s" % (len(ok), lane()))
    return [c for c in uncovered if c not in ok], dict(cpids, **{c: ids[c] for c in ok})


def pre_push(a):
    """What the pre-push hook runs, from origin/main's copy of this file. Cheap:
    no build. Returns 1 to refuse the push."""
    repo = git(".", "rev-parse", "--show-toplevel").strip()
    local, remote = a.local, a.remote
    base = remote if remote and remote.strip("0") else git(repo, "merge-base", "origin/main", local, check=False).strip()
    if not base:
        return 0
    files = [f for f in git(repo, "diff", "--name-only", base, local).splitlines() if f]
    if not files:
        return 0
    tiers, _ = load_tiers(repo)
    agent = bool(lane())
    rc = 0
    o = owner_leg(repo, base, local, tiers, request=agent)
    if o["verdict"] in ("owner_pending", "owner_unmeasured") and agent:
        sys.stderr.write("\nBLOCKED: this push changes %s, which needs the owner's approval of this exact "
                         "diff (patch-id %s). %s\nAsk filed: %s. He approves at %s in the dashboard.\n" % (
                             ", ".join(o["files"]), o["patch_id"][:12], o.get("detail", ""),
                             (o.get("request") or {}).get("card") or "(could not file: %s)" % (o.get("request") or {}).get("error"),
                             (o.get("request") or {}).get("link") or "#land-approve=" + o["patch_id"]))
        log("verdict=pre_push_owner_refused patch_id=%s lane=%s" % (o["patch_id"][:12], lane()))
        rc = 1
    r = revert_leg(repo, base, local, tiers)
    if r["missing"] and agent:
        sys.stderr.write("\nBLOCKED: these commits change a workflow, installer, guard or schema and do not say "
                         "how to undo it:\n")
        for m in r["missing"]:
            sys.stderr.write("  %s %s (%s)\n" % (m["commit"], m["subject"][:70], ", ".join(m["files"])))
        sys.stderr.write("Add a trailer like `Revert: git revert, then run scripts/install-hooks.sh` "
                         "(git commit --amend, or a fixup and rebase).\n")
        log("verdict=pre_push_revert_refused n=%d lane=%s" % (len(r["missing"]), lane()))
        rc = 1
    if not agent or os.environ.get("AMUX_LAND_GATE_REQUIRED", "1").strip().lower() in ("0", "false", "off", "no"):
        return rc
    cpids = commit_patch_ids(repo, base, local)
    cov = covered_commits()
    uncovered = [c for c, pid in cpids.items() if pid not in cov]
    changed = {}
    if uncovered:
        conf = regen_conf(repo, base)
        ok, changed = covered_by_replay(repo, uncovered, cov, conf)
        ok = {c: v for c, v in ok.items() if not touches_generated(repo, c, conf)}
        for c, (src, pid) in ok.items():
            note_covered(cov[pid], {cpids[c]})
            log("verdict=pre_push_receipt_ok_replayed commit=%s source=%s receipt=%s lane=%s" % (
                c[:12], src[:12], os.path.basename(cov[pid])[:16], lane()))
        cpids.update({c: pid for c, (_, pid) in ok.items()})
        uncovered = [c for c in uncovered if c not in ok]
    if uncovered:
        uncovered, cpids = covered_by_render(repo, base, local, uncovered, cpids, cov)
    if not uncovered:
        recs = [_ci_read(p) or {} for p in {cov[pid] for pid in cpids.values() if pid in cov}]
        started = [int(r["at"] - r["secs"]) for r in recs if r.get("secs")]
        log("verdict=pre_push_receipt_ok commits=%d lane=%s head=%s gate_started=%s" % (
            len(cpids), lane(), local, min(started) if started else "-"))
        return rc
    skip = os.environ.get("AMUX_SKIP_LAND_GATE", "").strip().lower() in ("1", "true", "yes", "on")
    reason = os.environ.get("AMUX_SKIP_LAND_GATE_REASON", "").strip()
    if skip and reason:
        log("verdict=pre_push_receipt_skipped commits=%d uncovered=%d lane=%s reason=%s" % (
            len(cpids), len(uncovered), lane(), json.dumps(reason)))
        sys.stderr.write("amux pre-push: land gate skipped for %d commit(s): %s verdict=pre_push_receipt_skipped\n"
                         % (len(uncovered), reason))
        return rc
    say_no_receipt(repo, uncovered, len(cpids), changed=changed)
    log("verdict=pre_push_receipt_missing commits=%d uncovered=%d lane=%s" % (len(cpids), len(uncovered), lane()))
    return 1


def main_lease(repo):
    """The live lease another land holds on main: {holder, lane, taken_at, ...}, or None. None too for a lease that
    has expired, one this machine's own dead process left, and the one the push itself runs under. `amux land`
    writes it (_land_rl_commit) and renews it every 300 s, so its sha changes and its holder does not."""
    ref = "refs/amux/land-lock/main"
    seen = "refs/amux/land-lock-seen/main-%d" % os.getpid()
    if not git(repo, "ls-remote", "origin", ref, check=False, timeout=30).strip():
        return None
    try:
        git(repo, "fetch", "-q", "--no-tags", "origin", "+%s:%s" % (ref, seen), check=False, timeout=30)
        body = git(repo, "log", "-1", "--format=%B", seen, check=False)
    finally:
        git(repo, "update-ref", "-d", seen, check=False)
    got = dict(l.split("=", 1) for l in body.splitlines() if "=" in l)
    if not got.get("expires_at", "").isdigit() or int(got["expires_at"]) <= time.time():
        return None
    host, _, pid = got.get("holder", "").rpartition(":")
    if host == socket.gethostname().split(".")[0] and pid.isdigit():
        started = sh(["ps", "-o", "lstart=", "-p", pid], check=False).stdout.split()
        if not started or got.get("holder_start") and started != got["holder_start"].split():
            return None
        up = os.getpid()   # a push started by the holder must never wait for the holder
        while up > 1:
            if up == int(pid):
                return None
            up = int(sh(["ps", "-o", "ppid=", "-p", str(up)], check=False).stdout.strip() or 0)
    return got


def wait_for_lease(a):
    """A direct push to main lets a land that holds the lease finish first, for AMUX_LAND_LEASE_WAIT_S (120) at
    most, then goes on. On 2026-12-26 one landed under a batch's lease: four lands composed, regenerated and
    prechecked again, about 5 minutes. It waits for that one land and not for the next. A land's own push, a
    revert and a push made while main's `gate` is red do not wait."""
    if os.environ.get("AMUX_LAND_HOLDER_PID"):
        return
    try:
        most = min(240.0, float(os.environ.get("AMUX_LAND_LEASE_WAIT_S") or 120))
    except ValueError:
        most = 120.0
    if most <= 0:
        return
    t0, first, why = time.time(), None, "released"
    try:
        repo = git(".", "rev-parse", "--show-toplevel").strip()
        first = main_lease(repo)
        if not first:
            return
        said = git(repo, "log", "--format=%s%n%b", "%s..%s" % (a.remote, a.local), check=False) if a.remote.strip("0") else ""
        if re.search(r"^(Revert \"|This reverts commit )", said, re.M):
            why = "revert"
        elif main_gate_red(repo):
            why = "main_red"
        else:
            sys.stderr.write("amux pre-push: %s is landing on main; this push waits for it, %d s at most "
                             "(AMUX_LAND_LEASE_WAIT_S=0 does not wait)\n" % (first.get("lane") or first.get("holder"), most))
            who = (first.get("holder"), first.get("taken_at"))
            while True:
                left = most - (time.time() - t0)
                if left <= 0:
                    why = "bound"
                    break
                time.sleep(min(left, 5))
                now = main_lease(repo)
                if not now or (now.get("holder"), now.get("taken_at")) != who:
                    break
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as e:
        why = "unmeasured:%s" % type(e).__name__
    line = "verdict=push_waited_for_lease secs=%d ended=%s holder=%s lane=%s" % (
        time.time() - t0, why, (first or {}).get("holder", "-"), (first or {}).get("lane", "-"))
    log(line)
    sys.stderr.write("amux pre-push: the wait for the land on main is over (%s). If main moved, git refuses this push: "
                     "fetch, rebase and push again\n" % line)


def main_gate_red(repo):
    """Whether the newest finished `gate` run on main failed. Unreadable is no: the wait is short and bounded."""
    slug = re.search(r"github\.com[:/]([^/]+/[^/]+?)(?:\.git)?$", git(repo, "remote", "get-url", "origin", check=False).strip())
    if not slug:
        return False
    r = sh(["gh", "api", "repos/%s/actions/workflows/gate.yml/runs?branch=main&status=completed&per_page=1" % slug.group(1),
            "-q", ".workflow_runs[0].conclusion"], check=False, timeout=15)
    return r.returncode == 0 and r.stdout.strip() == "failure"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--head", default="HEAD")
    ap.add_argument("--no-review", metavar="REASON")
    ap.add_argument("--no-rust", metavar="REASON")
    ap.add_argument("--no-e2e", metavar="REASON")
    ap.add_argument("--model", default=os.environ.get("AMUX_LAND_REVIEW_MODEL", ""))
    ap.add_argument("--resolve", nargs=2, metavar=("ID", "REASON"))
    ap.add_argument("--pre-push", action="store_true")
    ap.add_argument("--receipts", metavar="REV", help="only: does every commit of --remote..REV have a passing receipt")
    ap.add_argument("--replay-of", metavar="SHA", help="only: the commits this one replays, as amux land recorded them")
    ap.add_argument("--local")
    ap.add_argument("--remote")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args()
    if a.pre_push:
        rc = pre_push(a)
        if rc == 0:
            wait_for_lease(a)
        return rc
    if a.receipts:
        return receipts(a)
    if a.replay_of:
        return replay_of(a)
    if a.resolve:
        import land_review
        repo = git(".", "rev-parse", "--show-toplevel").strip()
        head = git(repo, "rev-parse", a.head).strip()
        base = git(repo, "merge-base", "origin/main", head).strip()
        land_review.resolve(land_review.change_key(repo, base, head), *a.resolve)
        print("resolved %s; run scripts/land_gate.py again" % a.resolve[0])
        return 0
    try:
        return gate(a)
    except RuntimeError as e:
        print("land gate: %s\nverdict=land_gate_error" % e)
        log("verdict=land_gate_error error=%s lane=%s" % (json.dumps(str(e)[:300]), lane() or "human"))
        return 2


if __name__ == "__main__":
    sys.exit(main())
