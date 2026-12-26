#!/usr/bin/env python3
"""One land check that compiles nothing, on GitHub's hosted machines (.github/workflows/land-light.yml).

    light.py fetch   --url URL --base SHA --head SHA            clone, and check the change out
    light.py key                                                the cache key of main's server for this tree
    light.py run     --id ID --base SHA --head SHA --parts "checks e2e:1/2" --out DIR
    light.py collect --id ID --base SHA --head SHA --dir DIR --out land-verdict.json

The selection and every judgement are land_gate.py's own functions, from the BASE commit: this file only
divides them. A part is one leg or a numbered slice of one. Each part writes what the gate selected
(`population`) and what it ran (`ran`); collect passes a leg only when the slices agree on the selection
and together ran all of it. A part that is missing, unreadable, for another change or short is
land_unmeasured, never a pass. A change that needs a Rust test or a new server is land_unmeasured too.
The owner, revert, opportunity and review legs are the caller's, whose gate runs them in seconds.
"""
import argparse, glob, json, os, re, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.expanduser("~/land")
REPO, TREES = os.path.join(ROOT, "repo"), os.path.join(ROOT, "trees")
TREE, SERVER = os.path.join(TREES, "land"), os.path.join(ROOT, "server", "amux-server")
PART = re.compile(r"^(checks|hooks\.guard|hooks\.spa|hooks\.scripts|e2e)(?::([1-9]\d?)/([1-9]\d?))?$")
GATES = {"hooks.guard": "_harness_guard_gate", "hooks.spa": "_spa_gates", "hooks.scripts": "_script_tests_gate"}
SLICED = ("hooks.scripts", "e2e")
# What each part waits for. A part that waits for nothing starts at once.
NEEDS = {"checks": ("tools",), "hooks.guard": (), "hooks.spa": ("npm", "browser", "node"), "hooks.scripts": ("tools", "node"),
         "e2e": ("tools", "npm", "browser", "node")}
TOOLS = {"tmux": "tmux", "rg": "ripgrep", "zsh": "zsh", "lsof": "lsof", "sqlite3": "sqlite3", "shellcheck": "shellcheck",
         "jq": "jq", "rsync": "rsync", "zstd": "zstd", "unzip": "unzip"}
FINE = {"checks": ("checks_pass", "checks_none"), "e2e": ("e2e_pass", "e2e_not_affected"), "push_hooks": ("push_hooks_pass",)}
PART_TIMEOUT_S = 1500


def git(*a, cwd=REPO):
    r = subprocess.run(["git", "-C", cwd, *a], capture_output=True, text=True, timeout=600)
    if r.returncode:
        raise RuntimeError("git %s: %s" % (" ".join(a[:3]), (r.stderr or r.stdout).strip()[-300:]))
    return r.stdout.strip()


def say(line):
    print("%s %s" % (time.strftime("%H:%M:%S"), line), flush=True)


def driver():
    sys.path.insert(0, HERE)
    import run
    return run


def parse_part(p):
    """(leg, i, n) of one part name."""
    m = PART.match(p)
    if not m or (m.group(2) and m.group(1) not in SLICED):
        raise ValueError("no such part: %r" % p)
    i, n = int(m.group(2) or 1), int(m.group(3) or 1)
    if i > n:
        raise ValueError("no such slice: %r" % p)
    return m.group(1), i, n


def fetch(url, base, head):
    """Base and head with enough history to join them, and head checked out. `origin` is a local
    mirror whose main is `base`, as run.py makes it, so nothing here can reach GitHub by accident."""
    mirror = os.path.join(ROOT, "mirror.git")
    subprocess.run(["git", "init", "-q", "--bare", mirror], check=True)
    def joined():
        return subprocess.run(["git", "-C", mirror, "merge-base", "--is-ancestor", base, head], capture_output=True).returncode == 0
    for depth in ("4", "50", "2000"):
        if joined():   # the workflow fetched them already, to read this file from the base
            break
        git("fetch", "-q", "--no-tags", "--depth=" + depth, url, "+%s:refs/heads/main" % base,
            "+%s:refs/heads/change" % head, cwd=mirror)
    subprocess.run(["git", "clone", "-q", "--no-checkout", mirror, REPO], check=True)
    git("update-ref", "--no-deref", "HEAD", head)
    why = driver().refuse(REPO, base, head)
    if why:
        raise RuntimeError(why)
    git("worktree", "add", "-f", "-q", "--detach", TREE, head)


def rustc_version(tree, get):
    """What `rustc -V` prints for the pinned toolchain, from Rust's own release list: installing it only to
    ask takes longer than some of these checks."""
    with open(os.path.join(tree, "rust-toolchain.toml")) as f:
        pin = re.search(r'^channel = "([\d.]+)"', f.read(), re.M).group(1)
    said = get("https://static.rust-lang.org/dist/channel-rust-%s.toml" % pin).decode()
    return "rustc " + re.search(r'^\[pkg\.rustc\]\nversion = "([^"]+)"', said, re.M).group(1)


def setup_steps():
    """{name: function}: what a hosted machine lacks. They run beside each other."""
    def cmd(*a, **kw):
        r = subprocess.run(list(a), capture_output=True, text=True, timeout=600, **kw)
        if r.returncode:
            raise RuntimeError("%s: %s" % (" ".join(a[:4]), (r.stderr or r.stdout).strip()[-300:]))

    def tools():
        lack = [p for t, p in TOOLS.items() if not shutil.which(t)]
        if lack:
            cmd("sudo", "rm", "-f", "/var/lib/man-db/auto-update")   # rebuilding the manual's index is most of a small install
            install = ["sudo", "apt-get", "-o", "Acquire::Retries=3", "install", "-yq", "--no-install-recommends", *lack]
            try:
                cmd(*install)   # with the image's own package lists, days old at most
            except RuntimeError:
                cmd("sudo", "apt-get", "-o", "Acquire::Retries=3", "update", "-q")
                cmd(*install)

    def node():
        said = driver().ensure_node(TREE, ROOT)
        say(said)
        if "unpinned" in said:
            raise RuntimeError(said)

    def npm():
        for f in ("package.json", "package-lock.json"):
            shutil.copy(os.path.join(TREE, f), os.path.join(REPO, f))
        cmd("npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline", cwd=REPO)

    def browser():
        with open(os.path.join(TREE, "package-lock.json")) as f:
            v = json.load(f)["packages"]["node_modules/playwright"]["version"]
        cmd("npx", "-y", "playwright@" + v, "install", "chromium", cwd=ROOT)
    return {"tools": tools, "node": node, "npm": npm, "browser": browser}


def load_gate():
    sys.path.insert(0, os.path.dirname(HERE))
    import land_gate
    return land_gate


def needs_rust(g, tree, files):
    """Why this change is not light, or "". land_gate_weight.py asks the same two questions."""
    expr = g.rust_filter(files, g.crate_pkgs(tree), tree)[0]
    if expr:
        return "it selects Rust tests: %s" % expr[:200]
    hit = [f for f in files if g.SERVER_INPUT.match(f)]
    return "it changes what the server is built from: %s" % hit[0] if hit else ""


def serves_the_change(tree, server):
    """"" when `server` answers with the files AMUX_DASHBOARD_DIR names, else why not. Main's program has
    main's dashboard inside it. The probe asks for this tree's app.css with a random line added, so an answer
    that ends with that line can only have come from the directory."""
    import ssl, urllib.request
    with tempfile.TemporaryDirectory() as d:
        static = os.path.join(d, "static")
        shutil.copytree(os.path.join(tree, "crates", "amux-dashboard", "static"), static)
        mark = "\n/* land-light %s */\n" % os.urandom(8).hex()
        with open(os.path.join(static, "app.css"), "a") as f:
            f.write(mark)
        env = {k: v for k, v in os.environ.items() if not k.startswith("AMUX_")}
        env.update(AMUX_HOME=os.path.join(d, "home"), HOME=os.path.join(d, "user"), AMUX_RS_PORT="18790",
                   AMUX_RS_BIND="127.0.0.1", AMUX_ISOLATED="1", AMUX_NO_SELF_ADOPT="1", AMUX_DASHBOARD_DIR=static)
        for p in ("home", "user"):
            os.mkdir(os.path.join(d, p))
        p = subprocess.Popen([server], env=env, cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            ctx, got, last = ssl._create_unverified_context(), None, ""
            for _ in range(120):
                if p.poll() is not None:
                    return "the server ended with %s before it answered" % p.returncode
                try:
                    got = urllib.request.urlopen("https://127.0.0.1:18790/app.css", context=ctx, timeout=5).read()
                    break
                except OSError as e:
                    last = str(e)
                    time.sleep(0.25)
            if got is None:
                return "the server did not answer: " + last[:200]
            return "" if got.endswith(mark.encode()) else "the server answered app.css from somewhere else (%d bytes)" % len(got)
        finally:
            p.kill()
            p.wait()


# Put into land_gate.py's push-hook runner: the hook picks its tests once per push, and gets this
# machine's share of the ones it would have run.
SLICE_SCRIPTS = r"""
def _divide(pick, i, n, told, secs):
    def f(sha, touched):
        tests, wired = pick(sha, touched)
        whole = tests[:m._SCRIPT_TESTS_MAX]   # the hook's own limit, before the division
        mine = divide(whole, secs, n)[i - 1]
        with open(told, "w") as out:
            json.dump({"population": whole, "ran": mine, "over_the_limit": tests[m._SCRIPT_TESTS_MAX:]}, out)
        return mine, wired
    return f
sys.path.insert(0, %r)
from light import divide
m._script_tests_for = _divide(m._script_tests_for, %d, %d, %r, %r)
"""


def divide(tests, secs, n, late=30):
    """`tests` in n lists of about equal seconds, each longest first. The last machine also has the browser
    tests, which count as `late` seconds. One test sets the pace (test-land-gate-slots.sh, about 95 s on 4
    cores), so what matters is how little runs beside it. A test nobody timed counts 10 s."""
    load, out = [[late if k == n - 1 and n > 1 else 0, k] for k in range(n)], [[] for _ in range(n)]
    for t in sorted(tests, key=lambda t: (-secs.get(t, 10), t)):
        least = min(load)
        least[0] += secs.get(t, 10)
        out[least[1]].append(t)
    return out


def script_seconds(tree):
    """{script test: seconds}, from what checks.yml's steps took on GitHub's machines. A step that runs
    several counts whole for the one it is named after, else each has an equal share. It balances the machines and decides nothing else."""
    secs = {}
    try:
        with open(os.path.join(tree, "scripts", "ci-checks-durations.json")) as f:
            took = json.load(f)["seconds"]
        for name, run in (load_gate().catalogue_runs(tree) or {}).items():
            names = set(re.findall(r"scripts/test-[\w.-]+\.(?:sh|py|mjs|js)\b", run))
            for t in names:
                named = re.sub(r"\.\w+$", "", t.split("/")[1]) in name
                secs[t] = secs.get(t, 0) + took.get(name, 10) / (1 if named else len(names))
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as e:
        say("no recorded times (%s); the tests are divided by count" % e)
    return secs


def run_part(name, base, head):
    """One part in this process: {"part", "population", "ran", "leg", ...}."""
    leg, i, n = parse_part(name)
    g = load_gate()
    btree = TREE + "-base-" + re.sub(r"\W", "_", name)
    g._base_trees.add(btree)
    files = [f for f in g.git(REPO, "diff", "--name-only", base, head).splitlines() if f]
    out = {"part": name, "population": [], "ran": [], "leg": {}}
    why = needs_rust(g, TREE, files)
    if why:
        out["leg"] = {"verdict": "rust_unmeasured", "why_unmeasured": "not a light change: " + why}
        return out
    made = []

    def base_tree():
        if not made:
            g.checkout(REPO, btree, base)
            made.append(1)
        return btree

    if leg == "checks":
        added = {f for f in g.git(REPO, "diff", "--name-only", "--diff-filter=AR", base, head).splitlines() if f}
        out["population"] = [c[0] for c in g.checks_selected(files, added)]
        out["leg"] = g.checks_leg(TREE, files, added, base_tree)
        out["ran"] = [r["name"] for r in out["leg"].get("ran") or []]
    elif leg == "e2e":
        real, first = g.playwright, []

        def sliced(tree, specs, timeout=g.E2E_TIMEOUT_S, server_env=None):
            if tree != TREE:
                return real(tree, specs, timeout, server_env)   # judging a failure on main
            if first:
                raise RuntimeError("the gate ran its browser tests twice; this file divides one run")
            first.append(1)
            out["population"], mine = list(specs), list(specs)[i - 1::n]
            if not mine:
                return {"expected": 0, "flaky": [], "unexpected": [], "errors": {}}, {}, 0
            res = real(tree, mine, timeout, server_env)
            if res[0] is not None:
                out["ran"] = mine
            return res
        g.playwright = sliced
        t = time.time()
        why = serves_the_change(TREE, SERVER) if os.path.exists(SERVER) else "no server of main's was restored"
        out["server_probe"], out["probe_s"] = why or "serves the change's files", round(time.time() - t, 1)
        out["leg"] = {"verdict": "e2e_unmeasured", "detail": why} if why else g.e2e_leg(REPO, TREE, base, base_tree)
        if out["leg"].get("server") not in (None, "prebuilt"):
            out["leg"] = {"verdict": "e2e_unmeasured", "detail": "the gate built a server here (%s)" % out["leg"].get("server")}
    else:
        g.PUSH_HOOK_GATES = (GATES[leg],)
        with tempfile.TemporaryDirectory() as d:
            told = os.path.join(d, "slice.json")
            if leg == "hooks.scripts":
                at = "loader.exec_module(m)\n"
                if g._PUSH_HOOKS_RUNNER.count(at) != 1:
                    raise RuntimeError("land_gate.py's push-hook runner changed; this file no longer divides it")
                g._PUSH_HOOKS_RUNNER = g._PUSH_HOOKS_RUNNER.replace(at, at + SLICE_SCRIPTS % (HERE, i, n, told, script_seconds(TREE)))
            out["leg"] = g.push_hooks_leg(REPO, TREE, head, base, files)
            if leg == "hooks.scripts":
                with open(told) as f:
                    out.update(json.load(f))
            else:
                out["population"] = [leg]
                out["ran"] = [leg] if (out["leg"].get("ran") or {}).get(GATES[leg]) in ("pass", "fail") else []
        # The hook lets a push through when it could not measure, since CI runs the check later. Here
        # that must not read as a pass.
        m = re.search(r"verdict=((?:spa_gates|script_tests|harness_guard)_unmeasured)", out["leg"].get("detail") or "")
        if m:
            out["leg"] = dict(out["leg"], verdict="push_hooks_unmeasured", why_unmeasured=m.group(1))
    return out


def part_env():
    env = {k: v for k, v in os.environ.items() if not re.search(r"TOKEN|SECRET", k)}
    env.update(AMUX_LAND_GATE_TREES=TREES, AMUX_LAND_GATE_HOME=os.path.join(ROOT, "gate"), AMUX_LAND_GATE_PREBUILT_SERVER=SERVER,
               AMUX_LAND_GATE_ONE_BUILD="1", AMUX_LAND_GATE_CI_RUST="off", AMUX_LAND_GATE_LOAD_WAIT_S="0", AMUX_SESSION="land",
               AMUX_REQUIRE_TMUX="1", NVM_DIR=os.path.join(ROOT, ".nvm"), AMUX_SPA_GATE_NODE_MODULES=os.path.join(REPO, "node_modules"))
    nodes = glob.glob(os.path.join(ROOT, ".nvm/versions/node/*/bin"))
    return dict(env, PATH=os.pathsep.join(nodes + [env["PATH"]]))


def run_parts(a):
    os.makedirs(a.out, exist_ok=True)
    t0, parts, broken = time.time(), a.parts.split(), {}
    wanted = {s for p in parts for s in NEEDS[parse_part(p)[0]]}
    ready, steps = {s: threading.Event() for s in wanted}, setup_steps()

    def do(name):
        t = time.time()
        try:
            steps[name]()
        except Exception as e:
            broken[name] = "setup %s: %s" % (name, str(e)[-400:])
        say(broken.get(name) or "setup %s: %.0fs" % (name, time.time() - t))
        ready[name].set()

    def one(p):
        needs = NEEDS[parse_part(p)[0]]
        for s in needs:
            ready[s].wait()
        t, bad = time.time(), [broken[s] for s in needs if s in broken]
        got = {"part": p, "population": [], "ran": [], "leg": {"verdict": "part_unmeasured", "why_unmeasured": "; ".join(bad)}}
        if not bad:
            try:
                r = subprocess.run([sys.executable, os.path.abspath(__file__), "part", "--parts", p, "--base", a.base, "--head", a.head],
                                   env=part_env(), cwd=TREE, capture_output=True, text=True, timeout=PART_TIMEOUT_S)
                say("part %s printed:\n%s" % (p, (r.stdout + r.stderr)[-6000:]))
                m = re.search(r"^PART (\{.*\})$", r.stdout, re.M)
                if m:
                    got = json.loads(m.group(1))
                else:
                    got["leg"]["why_unmeasured"] = "ended with %d and no result: %s" % (r.returncode, (r.stderr or r.stdout).strip()[-600:])
            except subprocess.TimeoutExpired:
                got["leg"]["why_unmeasured"] = "did not finish in %ds" % PART_TIMEOUT_S
        got.update(id=a.id, base=a.base, head=a.head, job=a.job, server_key=os.environ.get("LIGHT_SERVER_KEY", ""), secs=round(time.time() - t, 1), started_s=round(t - t0, 1))
        with open(os.path.join(a.out, re.sub(r"[^\w.]", "_", p) + ".json"), "w") as f:
            json.dump(got, f, indent=1)
        say("part %s: %s in %ss, started at %ss" % (p, got["leg"].get("verdict"), got["secs"], got["started_s"]))
    ts = [threading.Thread(target=do, args=(s,)) for s in wanted] + [threading.Thread(target=one, args=(p,)) for p in parts]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


def said_by(l):
    """What a leg printed about its failures, whichever field the gate put it in."""
    named = [("%s: %s" % kv)[-1500:] for f in ("errors", "details") for kv in (l.get(f) or {}).items() if isinstance(l.get(f), dict)]
    return "\n".join(named + [str(l.get("detail") or "")[-2500:]]).strip()


def short_of(leg, mine):
    """Why the reports of one leg do not add up to all of it, or ""."""
    if not mine:
        return "%s did not report" % leg
    slices, whole = [parse_part(p["part"])[1:] for p in mine], mine[0].get("population")
    n = slices[0][1]
    if sorted(slices) != [(i, n) for i in range(1, n + 1)]:
        return "%s: slices reported: %s" % (leg, ", ".join("%d/%d" % s for s in sorted(slices)))
    if not isinstance(whole, list) or any(p.get("population") != whole for p in mine):
        return "%s: the slices do not agree on what the gate selected" % leg
    ran = sorted(str(x) for p in mine for x in p.get("ran") or [])
    if ran != sorted(map(str, whole)):
        return "%s: selected and not run: %s" % (leg, ", ".join(sorted(set(map(str, whole)) - set(ran))[:8]) or "none, but a test ran twice")
    return ""


def collect(parts, rid, base, head):
    """land-verdict.json from the parts' files. A leg is a pass only when all of it ran and passed."""
    good, gaps, failing, flaky, inherited = {}, [], [], [], []
    for p in parts:
        try:
            if (p["id"], p["base"], p["head"]) != (rid, base, head):
                raise ValueError("it answers for another check")
            good.setdefault(parse_part(p["part"])[0], []).append(p)
        except (KeyError, TypeError, ValueError) as e:
            gaps.append("a report was refused: %s" % str(e)[:200])
    legs = {"rust": {"verdict": "rust_not_affected"}}
    for name in ("e2e", "checks", "push_hooks"):
        seen, bad, red, mine = [], False, False, []
        for leg in (l for l in NEEDS if (l.split(".")[0] == "hooks") == (name == "push_hooks") and (name == "push_hooks" or l == name)):
            short = short_of(leg, good.get(leg) or [])
            if short:
                gaps.append(short)
                bad = True
            mine += good.get(leg) or []
        for p in mine:
            l = p.get("leg") or {}
            v = str(l.get("verdict") or "no_verdict")
            seen.append(v)
            flaky += [{"leg": name, "test": str(x)} for x in l.get("flaky") or []]
            inherited += [{"leg": name, "test": str(x)} for x in l.get("inherited") or []]
            if v.endswith("_fail"):
                red = True
                failing += ["%s: %s" % (name, x) for x in l.get("failing") or [v]]
            elif v not in FINE[name]:
                bad = True
                gaps.append("%s: %s %s" % (p["part"], v, str(l.get("why_unmeasured") or l.get("detail") or "")[-500:]))
        legs[name] = {
            "verdict": name + "_fail" if red else name + "_unmeasured" if bad else FINE[name][0] if FINE[name][0] in seen else seen[0],
            "secs": max([p.get("secs") or 0 for p in mine] or [0]),
            "detail": "\n".join(filter(None, (said_by(p.get("leg") or {}) for p in mine)))[-6000:],
            "parts": [{k: p[k] for k in ("part", "population", "ran", "over_the_limit", "secs", "started_s", "server_probe", "probe_s", "server_key", "job")
                       if k in p} for p in mine]}
    blocked = [k for k, l in legs.items() if l["verdict"].endswith(("_fail", "_unmeasured"))]
    if gaps and not blocked:
        blocked = ["collect"]
    return {"id": rid, "base": base, "head": head, "blocked_by": blocked, "failing": failing + gaps, "flaky": flaky, "inherited": inherited,
            "verdict": "land_fail" if failing else "land_unmeasured" if blocked else "land_pass", "legs": legs,
            "caller_judges": ["owner", "revert", "opportunity", "review"], "run_url": os.environ.get("LAND_RUN_URL", "")}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("verb", choices=("fetch", "key", "run", "part", "collect"))
    for k in ("id", "base", "head", "parts", "out", "dir", "url", "job", "jobs"):
        ap.add_argument("--" + k, default="")
    a = ap.parse_args()
    if a.verb == "fetch":
        t = time.time()
        fetch(a.url, a.base, a.head)
        say("fetched and checked out in %.0fs" % (time.time() - t))
    elif a.verb == "key":
        r = subprocess.run(["node", "scripts/ci-rust-key.mjs", "--rustc", rustc_version(TREE, driver().fetch)],
                           cwd=TREE, capture_output=True, text=True)
        say(r.stderr.strip())
        with open(os.environ.get("GITHUB_OUTPUT", os.devnull), "a") as f:
            f.write("key=%s\n" % (r.stdout.strip() or "none"))
        say("key=%s" % (r.stdout.strip() or "none"))
    elif a.verb == "part":
        print("PART " + json.dumps(run_part(a.parts, a.base, a.head)), flush=True)
    elif a.verb == "run":
        run_parts(a)
    else:
        parts = []
        for p in sorted(glob.glob(os.path.join(a.dir, "**", "*.json"), recursive=True)):
            try:
                with open(p) as f:
                    parts.append(json.load(f))
            except (OSError, ValueError) as e:
                parts.append({"part": os.path.basename(p), "id": "unreadable: %s" % e})
        if len({p.get("job") for p in parts}) < int(a.jobs or 1):
            say("%d of %s jobs have reported; the last one writes the verdict" % (len({p.get("job") for p in parts}), a.jobs))
            return 0
        v = collect(parts, a.id, a.base, a.head)
        with open(a.out, "w") as f:
            json.dump(v, f, indent=1)
        print(json.dumps(v, indent=1))
        print("verdict=%s id=%s" % (v["verdict"], a.id))
        return 0 if v["verdict"] == "land_pass" else 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
