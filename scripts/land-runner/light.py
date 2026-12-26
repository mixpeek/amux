#!/usr/bin/env python3
"""One land check on GitHub's hosted machines: land-light.yml, where nothing compiles, and land-hosted.yml,
where Rust does, from the build of main that land-warm.yml keeps.

    light.py fetch   --url URL --base SHA --head SHA            clone, and check the change out
    light.py key                                                the cache key of main's server for this tree
    light.py server  --key KEY --base SHA                       that server, or the newest a rust.yml run on main keeps
    light.py run     --id ID --base SHA --head SHA --parts "checks e2e:1/2" --out DIR
    light.py warm    --kind unit|rest --out DIR                 on main only: build main and pack it for the lands
    light.py build-server --out DIR                             the change's server, for the jobs that test it
    light.py collect --id ID --base SHA --head SHA --dir DIR --out land-verdict.json

The selection and every judgement are land_gate.py's own functions, from the BASE commit: this file only
divides them. A part is one leg or a numbered slice of one. Each part writes what the gate selected
(`population`) and what it ran (`ran`); collect passes a leg only when the slices agree on the selection
and together ran all of it. A part that is missing, unreadable, for another change or short is
land_unmeasured, never a pass. So is a change that needs a Rust test or a new server, in land-light.yml.
The owner, revert, opportunity and review legs are the caller's, whose gate runs them in seconds.
"""
import argparse, concurrent.futures, contextlib, datetime, glob, hashlib, json, os, re, shutil, signal, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.expanduser("~/land")
REPO, TREES = os.path.join(ROOT, "repo"), os.path.join(ROOT, "trees")
TREE, SERVER = os.path.join(TREES, "land"), os.path.join(ROOT, "server", "amux-server")
PART = re.compile(r"^(checks|hooks\.guard|hooks\.spa|hooks\.scripts|e2e|rust\.unit|rust\.rest)(?::([1-9]\d?)/([1-9]\d?))?$")
GATES = {"hooks.guard": "_harness_guard_gate", "hooks.spa": "_spa_gates", "hooks.scripts": "_script_tests_gate"}
SLICED = ("hooks.scripts", "e2e")
# What each part waits for. A part that waits for nothing starts at once.
NEEDS = {"checks": ("tools",), "hooks.guard": (), "hooks.spa": ("npm", "browser", "node"), "hooks.scripts": ("tools", "node"),
         "e2e": ("tools", "npm", "browser", "node", "server"), "rust.unit": ("tools", "rust", "warm"), "rust.rest": ("tools", "rust", "warm")}
RUST = ("rust.unit", "rust.rest")
TARGET, WARM = os.path.join(ROOT, "target"), os.path.join(ROOT, "warm")
MAIN = os.path.join(ROOT, "main-server")   # main's own server, from the run that made WARM
SERVER_WAIT_S = 1200
MOLD = ("3.1.0", {"aarch64": "0d909d590c4e4bdba49722cf7a6c5afabc1475823d27e5af677eb58bb8f4118e"})
TOOLS = {"tmux": "tmux", "rg": "ripgrep", "zsh": "zsh", "lsof": "lsof", "sqlite3": "sqlite3", "shellcheck": "shellcheck",
         "jq": "jq", "rsync": "rsync", "zstd": "zstd", "unzip": "unzip"}
FINE = {"checks": ("checks_pass", "checks_none"), "e2e": ("e2e_pass", "e2e_not_affected"), "push_hooks": ("push_hooks_pass",),
        "rust": ("rust_pass", "rust_not_affected")}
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


def fetch(url, base, head, warm=""):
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
    if warm:   # only to compare with: which files changed since main was built
        git("fetch", "-q", "--no-tags", "--depth=1", url, "+%s:refs/heads/warm" % warm, cwd=mirror)
    subprocess.run(["git", "clone", "-q", "--no-checkout", mirror, REPO], check=True)
    git("update-ref", "--no-deref", "HEAD", head)
    why = driver().refuse(REPO, base, head)
    if why:
        raise RuntimeError(why)
    git("worktree", "add", "-f", "-q", "--detach", TREE, head)


def fetch_main(url, sha, since):
    """One commit of main checked out where a land's tree goes, since cargo's record of a build names paths."""
    subprocess.run(["git", "init", "-q", REPO], check=True)
    for ref, c in (("main", sha), ("warm", since)):
        if c:
            git("fetch", "-q", "--no-tags", "--depth=1", url, "+%s:refs/remotes/origin/%s" % (c, ref))
    git("worktree", "add", "-f", "-q", "--detach", TREE, sha)


def rustc_version(tree, get):
    """What `rustc -V` prints for the pinned toolchain, from Rust's own release list: installing it only to
    ask takes longer than some of these checks."""
    with open(os.path.join(tree, "rust-toolchain.toml")) as f:
        pin = re.search(r'^channel = "([\d.]+)"', f.read(), re.M).group(1)
    said = get("https://static.rust-lang.org/dist/channel-rust-%s.toml" % pin).decode()
    return "rustc " + re.search(r'^\[pkg\.rustc\]\nversion = "([^"]+)"', said, re.M).group(1)


def tree_key(tree):
    """One hash of every file a Rust compile of `tree` reads (scripts/ci-rust-key.mjs), or "". Two trees
    with one key make the same server."""
    r = subprocess.run(["node", "scripts/ci-rust-key.mjs", "--rustc", rustc_version(tree, driver().fetch)], cwd=tree,
                       capture_output=True, text=True, timeout=120)
    say(r.stderr.strip()[-300:])
    return r.stdout.strip()


SERVER_ARTIFACT = "main-server-"   # and the key: rust.yml's server-bin job keeps it under this name, on main


def refuse_server(run, repo):
    """Why `run` (GitHub's own record of it) may not supply main's server, or "". GitHub writes these
    fields: push or schedule on the branch main is a run of main's own workflow file. A land's run is a
    workflow_dispatch on land-ci/<id>. The run's conclusion is not asked for: other jobs of it may be red
    or still running, and the server-bin job keeps the program only once it has built it."""
    for k, ok in (("path", (".github/workflows/rust.yml",)), ("event", ("push", "schedule")), ("head_branch", ("main",))):
        if run.get(k) not in ok:
            return "its %s is %r" % (k, run.get(k))
    for k in ("repository", "head_repository"):
        if (run.get(k) or {}).get("full_name") != repo:
            return "its %s is not %s" % (k, repo)
    return ""


def kept_server(repo, run, ask):
    """The name of the server artifact a run keeps, or ""."""
    kept = ask("repos/%s/actions/runs/%s/artifacts?per_page=100" % (repo, run.get("id"))).get("artifacts") or []
    return next((x["name"] for x in kept if str(x.get("name")).startswith(SERVER_ARTIFACT) and not x.get("expired")), "")


SERVER_MAX_BEHIND_H = 3.0


def hours_behind(run, base_time):
    """How long before the land's base (`base_time`, its commit time in seconds) the commit of `run` was
    made, in hours, or None when GitHub's record does not say. That record holds the committer's time."""
    try:
        at = datetime.datetime.fromisoformat(str((run.get("head_commit") or {})["timestamp"]).replace("Z", "+00:00"))
        return round((float(base_time) - at.timestamp()) / 3600, 2)
    except (KeyError, TypeError, ValueError):
        return None


def newest_server(repo, ask):
    """The run on main that keeps the newest server by commit time, as GitHub records it, or {}."""
    runs = ask("repos/%s/actions/workflows/rust.yml/runs?branch=main&per_page=40" % repo).get("workflow_runs") or []
    # Only a pending run has surely built nothing. One with a job left to start reads "queued" although its
    # server is there (run 51969930668), and a cancelled one may have got that far.
    runs = [r for r in runs if not refuse_server(r, repo) and r.get("status") != "pending"]
    runs = sorted(runs, key=lambda r: str((r.get("head_commit") or {}).get("timestamp") or ""), reverse=True)[:16]
    pool = concurrent.futures.ThreadPoolExecutor(8)
    try:   # newest first; the first that has one is the answer, whatever the older ones still say
        return next((r for r, name in zip(runs, pool.map(lambda r: kept_server(repo, r, ask), runs)) if name), {})
    finally:
        pool.shutdown(wait=False, cancel_futures=True)


def find_server(repo, key, ask, base_time):
    """(the run on main whose server this land should use, "") or ({}, why). One built from these Rust files
    if there is one, else the newest by commit time, when that commit is at most SERVER_MAX_BEHIND_H behind
    the land's base: a pass from a server of any age would say too little."""
    exact = re.fullmatch(r"[0-9a-f]{64}", key or "") is not None
    for x in ask("repos/%s/actions/artifacts?name=%s%s&per_page=20" % (repo, SERVER_ARTIFACT, key)).get("artifacts") or [] if exact else []:
        run_id = (x.get("workflow_run") or {}).get("id")
        run = ask("repos/%s/actions/runs/%s" % (repo, run_id)) if run_id and not x.get("expired") else {}
        if run and not refuse_server(run, repo):
            return run, ""
    run = newest_server(repo, ask)
    behind = hours_behind(run, base_time)
    if not run:
        return {}, "no run on main keeps a server"
    if behind is None or behind > SERVER_MAX_BEHIND_H:
        return {}, "the newest server main keeps is %s hours behind this land's base, and %g is the most" % (behind, SERVER_MAX_BEHIND_H)
    return run, ""


def ask_github(path):
    r = subprocess.run(["gh", "api", path], capture_output=True, text=True, timeout=60)
    try:
        return json.loads(r.stdout) if r.returncode == 0 else {}
    except ValueError:
        return {}


def get_server(key, base_time):
    """Main's server at SERVER, with a note beside it: which commit of main built it, and whether from this
    land's own Rust files. The cache holds none but exact ones and was asked first. What the Mac knew when it
    dispatched is not used: the run is chosen and judged here, from GitHub's record."""
    repo, note = os.environ["GITHUB_REPOSITORY"], {"exact": True, "commit": "", "source": "cache"}
    if not os.path.exists(SERVER):
        run, why = find_server(repo, key, ask_github, base_time)
        name = kept_server(repo, run, ask_github) if run else ""
        if name:
            r = subprocess.run(["gh", "run", "download", str(run["id"]), "-R", repo, "-n", name, "-D", os.path.dirname(SERVER)],
                               capture_output=True, text=True, timeout=300)
            why = "" if r.returncode == 0 and os.path.exists(SERVER) else (r.stderr or "no program in the artifact").strip()[-200:]
        if why or not name:
            say("no server: %s (verdict=land_light_server source=none)" % (why or "the run keeps none any more"))
            return
        note = {"exact": name == SERVER_ARTIFACT + key, "commit": str(run.get("head_sha")), "hours_behind": hours_behind(run, base_time),
                "source": "run %s" % run["id"]}
    os.chmod(SERVER, 0o755)
    with open(SERVER + ".json", "w") as f:
        json.dump(note, f)
    say("main's server, commit %s, %s h behind, exact=%s (verdict=land_light_server source=%s)" % (
        note["commit"][:12] or "-", note.get("hours_behind", "-"), note["exact"], note["source"].split()[0]))


def server_note():
    try:
        with open(SERVER + ".json") as f:
            return json.load(f)
    except (OSError, ValueError):
        return {"exact": False, "commit": "", "source": "unknown"}


def only_a_pass_counts(leg, note):
    """With a server from other Rust files than this land's, a pass stands and a red is no answer: the
    failure may be the old server's. The Mac then tests the land, as it did before this route."""
    if note.get("exact") or not str(leg.get("verdict") or "").endswith("_fail"):
        return leg
    return dict(leg, verdict="e2e_unmeasured", failing=[], failed_here=leg.get("failing") or [],
                why_unmeasured="failed on main's server of %s, %s hours behind and not built from this land's Rust files: %s" % (
                    note.get("commit", "")[:12] or "an unknown commit", note.get("hours_behind", "?"), ", ".join(map(str, leg.get("failing") or []))[:300]))


def without_a_server(g, base):
    """The browser leg's answer when no server was restored. A land that selects no browser test needs none,
    and land_gate.light_server names none for it. Calling that unmeasured threw away a run whose every other
    part had passed, and the land was tested again on a loaded Mac (run 51978756020, 2026-12-26)."""
    sel = g.affected(TREE, base) if g.link_node_modules(REPO, TREE) else None
    if sel and not (sel.get("e2e") or {}).get("run"):
        return {"verdict": "e2e_not_affected"}
    return {"verdict": "e2e_unmeasured", "detail": "no server of main's was restored"}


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

    def rust():
        with open(os.path.join(TREE, "rust-toolchain.toml")) as f:
            pin = re.search(r'^channel = "([\d.]+)"', f.read(), re.M).group(1)
        arch, bins = os.uname().machine, os.path.expanduser("~/.cargo/bin")
        cmd("rustup", "toolchain", "install", pin, "--profile", "minimal", "--no-self-update")
        cmd("bash", "-c", "set -o pipefail; curl -fsSL https://get.nexte.st/latest/linux%s | tar xz -C %s" % ("-arm" if arch == "aarch64" else "", bins))
        # A cold compile of amux-server's unit tests was killed at 13.9 GB on a 16 GB machine (2026-12-26).
        cmd("bash", "-c", "sudo fallocate -l 20G /swap-land && sudo chmod 600 /swap-land && sudo mkswap /swap-land && sudo swapon /swap-land")
        # mold takes ld's place, so no build flag changes and what main compiled still counts as compiled.
        if arch in MOLD[1]:
            blob = driver().fetch("https://github.com/rui314/mold/releases/download/v%s/mold-%s-%s-linux.tar.gz" % (MOLD[0], MOLD[0], arch))
            if hashlib.sha256(blob).hexdigest() != MOLD[1][arch]:
                raise RuntimeError("mold's checksum is not the pinned one")
            subprocess.run(["sudo", "tar", "xz", "-C", "/usr/local", "--strip-components=1"], input=blob, check=True)
            cmd("sudo", "ln", "-sf", "/usr/local/bin/mold", os.path.realpath("/usr/bin/ld"))

    def warm():
        unpack(TARGET, TREE)

    def server():
        """In land-hosted.yml one job links the change's server and the browser tests of every job wait
        for it here. In land-light.yml it is main's, restored before this file ran."""
        if not elsewhere() or os.path.exists(SERVER):
            return
        repo, run_id, into = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_RUN_ID"], os.path.dirname(SERVER)
        t = time.time()
        while time.time() - t < SERVER_WAIT_S:
            r = subprocess.run(["gh", "api", "repos/%s/actions/runs/%s/artifacts?name=land-server" % (repo, run_id), "--jq", ".total_count"],
                               capture_output=True, text=True, timeout=60)
            if r.returncode == 0 and r.stdout.strip() not in ("", "0"):
                cmd("gh", "run", "download", run_id, "-R", repo, "-n", "land-server", "-D", into)
                if not os.path.exists(SERVER):
                    raise RuntimeError("the change's server did not build")
                os.chmod(SERVER, 0o755)
                return
            time.sleep(4)
        raise RuntimeError("the job that builds the change's server gave none in %ds" % SERVER_WAIT_S)

    def once(name, fn):
        def f():
            done = os.path.join(ROOT, "setup-" + name)
            if not os.path.exists(done):
                fn()
                open(done, "w").close()
        return f
    return {k: once(k, f) for k, f in dict(tools=tools, node=node, npm=npm, browser=browser, rust=rust, warm=warm, server=server).items()}


def elsewhere():
    """Whether the change's Rust is built and tested by other parts of this check (land-hosted.yml)."""
    return os.environ.get("LIGHT_RUST_ELSEWHERE") == "1"


def build_server(out):
    """The change's server into `out`, or nothing there but a note. A change that does not compile is told
    so by the Rust part, which builds the same thing next."""
    os.makedirs(out, exist_ok=True)
    try:
        steps = setup_steps()
        ts = [threading.Thread(target=steps["rust"]), threading.Thread(target=steps["warm"])]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
        if not os.path.exists(os.path.join(ROOT, "setup-warm")) or not os.path.exists(os.path.join(ROOT, "setup-rust")):
            raise RuntimeError("the machine is not ready to build")
        g = load_gate()
        t = time.time()
        rc, _ = stream([g.SAFE_CARGO, "test", "--no-run", *g.steady_scope(["-p", "amux-server", "--test", "route_table"], TREE)],
                       dict(part_env(rust=True), CARGO_TARGET_DIR=TARGET), TREE, PART_TIMEOUT_S)
        say("the change's server: exit %d in %.0fs" % (rc, time.time() - t))
        if rc == 0:
            shutil.copy(os.path.join(TARGET, "debug", "amux-server"), os.path.join(out, "amux-server"))
    except (RuntimeError, OSError, subprocess.SubprocessError) as e:
        say("no server of the change's: %s" % str(e)[-300:])
    with open(os.path.join(out, "built.txt"), "w") as f:
        f.write("%s\n" % os.path.exists(os.path.join(out, "amux-server")))


def server_of_main(btree):
    """What e2e_server answers when it judges a failure on main: main's own program, when the warm run built
    these same Rust files, serving main's dashboard. To build it here took 400 s (run 51941875472)."""
    try:
        with open(os.path.join(MAIN, "warm.json")) as f:
            key = json.load(f)["key"]
    except (OSError, ValueError, KeyError):
        key = ""
    if not key or key != tree_key(btree):
        raise RuntimeError("a browser test failed, and main's own server is not here to ask whether main fails it too")
    path = os.path.join(MAIN, "amux-server")
    os.chmod(path, 0o755)
    return {"AMUX_E2E_SERVER_BIN": path, "AMUX_DASHBOARD_DIR": os.path.join(btree, "crates", "amux-dashboard", "static")}, "prebuilt"


def warm_sha():
    try:
        with open(os.path.join(WARM, "warm.json")) as f:
            sha = json.load(f)["sha"]
    except (OSError, ValueError, KeyError):
        return ""
    return sha if re.fullmatch(r"[0-9a-f]{40}", str(sha)) else ""


def refuse_warm(run, repo):
    """Why the run `run` (GitHub's own record of it) may not supply a build, or "". GitHub writes these
    fields: a run says push and main only when main was pushed, and then its workflow file is main's.
    A land runs on its own branch by workflow_dispatch, and its token cannot write to another run."""
    want = {"path": ".github/workflows/land-warm.yml", "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success"}
    for k, v in want.items():
        if run.get(k) != v:
            return "its %s is %r, not %r" % (k, run.get(k), v)
    for k in ("repository", "head_repository"):
        if (run.get(k) or {}).get("full_name") != repo:
            return "its %s is not %s" % (k, repo)
    return "" if re.fullmatch(r"[0-9a-f]{40}", str(run.get("head_sha"))) else "it names no commit"


def get_warm(run_id, kind, into=WARM):
    """(the commit it was built at, a function that waits for the download). Raises when the run is not
    land-warm.yml's own on main, before a byte of it is fetched."""
    repo = os.environ["GITHUB_REPOSITORY"]
    if not re.fullmatch(r"\d{1,20}", run_id):
        raise RuntimeError("no run of land-warm.yml was named")
    r = subprocess.run(["gh", "api", "repos/%s/actions/runs/%s" % (repo, run_id)], capture_output=True, text=True, timeout=60)
    if r.returncode:
        raise RuntimeError("run %s cannot be read: %s" % (run_id, r.stderr.strip()[-200:]))
    run = json.loads(r.stdout)
    why = refuse_warm(run, repo)
    if why:
        raise RuntimeError("run %s may not supply a build of main: %s (verdict=land_warm_refused)" % (run_id, why))
    p = subprocess.Popen(["gh", "run", "download", run_id, "-R", repo, "-n", "land-warm-" + kind, "-D", into],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

    def wait():
        said = p.communicate(timeout=600)[0]
        if p.returncode:
            raise RuntimeError("the build of main was not downloaded: " + said.strip()[-300:])
        with open(os.path.join(into, "warm.json")) as f:
            got = json.load(f)
        if (got.get("sha"), got.get("kind"), got.get("arch")) != (run["head_sha"], kind, os.uname().machine):
            raise RuntimeError("the build says it is %s, the run %s for %s" % (got, run["head_sha"], kind))
        say("main's build of %s (%s), made by run %s on main (verdict=land_warm_trusted)" % (run["head_sha"][:12], kind, run_id))
    return run["head_sha"], wait


def unpack(target, tree):
    """main's build into `target`, and `tree`'s file times set so that cargo compiles what changed since
    and nothing else. Cargo compares times: every file gets one old time, and each file that differs from
    the commit main was built at gets the present one, with its folder, since a build script may watch that."""
    sha = warm_sha()
    if not sha:
        raise RuntimeError("no build of main was fetched")
    t = time.time()
    os.makedirs(target, exist_ok=True)
    subprocess.run(["tar", "-I", "zstd -T0", "-xf", os.path.join(WARM, "target.tar.zst"), "-C", target], check=True, timeout=600)
    changed = [f for f in git("diff", "--name-only", "--no-renames", sha, "HEAD", cwd=tree).splitlines() if f]
    subprocess.run("find crates -type d -print0 | xargs -0 touch -d 2020-01-01 && git ls-files -z | xargs -0 touch -h -d 2020-01-01",
                   shell=True, cwd=tree, check=True)
    now = time.time()
    for f in changed:
        for p in (os.path.join(tree, f), os.path.dirname(os.path.join(tree, f))):
            if os.path.lexists(p):
                os.utime(p, (now, now), follow_symlinks=False)
    subprocess.run(["git", "-C", tree, "update-index", "-q", "--refresh"], stdout=subprocess.DEVNULL)
    say("main's build of %s unpacked in %.0fs; %d files differ from it" % (sha[:12], time.time() - t, len(changed)))


def warm(kind, out, sha):
    """Build main's tree for `kind` and pack what a land's compile reads. Runs in land-warm.yml, on main."""
    steps = setup_steps()
    for s in ("tools", "rust"):
        steps[s]()
    os.environ.update(part_env(rust=True))
    if warm_sha():
        try:
            steps["warm"]()
        except (RuntimeError, OSError, subprocess.SubprocessError) as e:
            say("the last build is not usable, so this one is cold: %s" % str(e)[:300])
            shutil.rmtree(TARGET, ignore_errors=True)
    g = load_gate()
    scope = g.steady_scope(["-p", "amux-server"] + (["--lib"] if kind == "unit" else ["--bins", "--test", "route_table"]), TREE)

    def build():
        t = time.time()
        r = subprocess.run([g.SAFE_CARGO, "test", "--no-run", *scope], cwd=TREE, env=dict(os.environ, CARGO_TARGET_DIR=TARGET))
        say("built in %.0fs, exit %d" % (time.time() - t, r.returncode))
        return r.returncode == 0

    def gb():
        return int(subprocess.run(["du", "-sm", TARGET], capture_output=True, text=True).stdout.split()[0]) / 1024
    ok = build()
    if not ok or gb() > 14:   # what each build leaves behind adds up; start over rather than hand it on
        shutil.rmtree(TARGET, ignore_errors=True)
        ok = build()
    if not ok:
        raise RuntimeError("main does not build")
    for d in glob.glob(os.path.join(TARGET, "debug", "incremental", "*")):   # cargo keeps superseded sessions
        for old in sorted((x for x in glob.glob(d + "/s-*") if not x.endswith(".lock")), key=os.path.getmtime)[:-1]:
            shutil.rmtree(old, ignore_errors=True)
    # A linked program is no use to a land: it links its own.
    skip = [os.path.relpath(p, TARGET) for d in ("deps", "") for p in glob.glob(os.path.join(TARGET, "debug", d, "*"))
            if os.path.isfile(p) and os.access(p, os.X_OK) and not p.endswith(".so") and os.path.getsize(p) > 2**20]
    os.makedirs(out, exist_ok=True)
    with tempfile.NamedTemporaryFile("w") as f:
        f.write("\n".join(skip))
        f.flush()
        subprocess.run(["tar", "--exclude-from=" + f.name, "-I", "zstd -T0 -3", "-cf", os.path.join(out, "target.tar.zst"), "debug", ".rustc_info.json"],
                       cwd=TARGET, check=True)
    with open(os.path.join(out, "warm.json"), "w") as f:
        json.dump({"sha": sha, "kind": kind, "arch": os.uname().machine}, f)
    say("packed %d MB" % (os.path.getsize(os.path.join(out, "target.tar.zst")) >> 20))
    if kind == "rest":
        os.makedirs(out + "-server", exist_ok=True)
        shutil.copy(os.path.join(TARGET, "debug", "amux-server"), os.path.join(out + "-server", "amux-server"))
        with open(os.path.join(out + "-server", "warm.json"), "w") as f:
            json.dump({"sha": sha, "kind": "server", "arch": os.uname().machine, "key": tree_key(TREE)}, f)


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


def probe_rule():
    """(a style rule, its name) no page has. The server sends app.css without its comments since 2026-12-26
    (api/asset_slim.rs), so a comment, the first form of this mark, never came back."""
    name = "land-light-" + os.urandom(8).hex()
    return "\n.%s { top: 0; }\n" % name, name


def serves_the_change(tree, server):
    """"" when `server` answers with the files AMUX_DASHBOARD_DIR names, else why not. Main's program has
    main's dashboard inside it. The probe asks for this tree's app.css with a rule of a random name added, so an
    answer that holds that name can only have come from the directory."""
    import ssl, urllib.request
    with tempfile.TemporaryDirectory() as d:
        static = os.path.join(d, "static")
        shutil.copytree(os.path.join(tree, "crates", "amux-dashboard", "static"), static)
        rule, name = probe_rule()
        with open(os.path.join(static, "app.css"), "a") as f:
            f.write(rule)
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
            return "" if name.encode() in got else "the server answered app.css from somewhere else (%d bytes)" % len(got)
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


def spec_seconds(tree):
    """{spec: seconds} for the browser tests, as measured on GitHub's machines. It balances and no more."""
    try:
        with open(os.path.join(tree, "e2e", "durations.json")) as f:
            took = json.load(f)
        secs = {}
        for k, v in took.items():
            project, _, spec = k.partition("|")
            if project in ("desktop", "mobile"):   # the two the gate runs
                secs[spec] = secs.get(spec, 0) + float(v)
        return secs
    except (OSError, ValueError, TypeError, AttributeError):
        return {}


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


_base_lock = threading.Lock()


def judge(name, base, head):
    """run_part, and what may not be read as the change's failure. A part that raises is unmeasured."""
    before = killed_for_memory()
    try:
        x = run_part(name, base, head)
    except Exception as e:
        x = {"part": name, "population": [], "ran": [],
             "leg": {"verdict": "part_unmeasured", "why_unmeasured": "%s: %s" % (type(e).__name__, str(e)[-600:])}}
    killed, v = killed_for_memory() - before, str(x["leg"].get("verdict") or "")
    if killed and v.endswith("_fail"):
        # A compiler, a test or a browser the kernel kills looks like one that failed. It says how big
        # this machine is and nothing about the change.
        x["leg"] = dict(x["leg"], verdict=v[:-5] + "_unmeasured", failing=[],
                        why_unmeasured="the machine ran out of memory and swap (%d processes killed)" % killed)
    return x


def killed_for_memory():
    """How many processes the kernel has killed on this machine for want of memory. It is this check's alone."""
    try:
        with open("/proc/vmstat") as f:
            return int(re.search(r"^oom_kill (\d+)$", f.read(), re.M).group(1))
    except (OSError, AttributeError):
        return 0


def main_compiles(g, expr, btree):
    """land_gate.main_compiles, for the targets of `expr` alone and from the warm build: (True, ""), (False,
    main's first error) or (None, why). The gate's own checks every target of main from nothing, which took
    9 to 11 minutes here (run 51966188901). What the change does not build cannot be why it failed."""
    keep, it = [], iter(g.steady_scope(g.build_scope(expr, TREE), TREE))
    for flag in it:
        if flag == "--test":
            t = next(it)   # one the change adds is not main's to compile
            if glob.glob(os.path.join(btree, "crates", "*", "tests", t + ".rs")) + glob.glob(os.path.join(btree, "crates", "*", "tests", t, "main.rs")):
                keep += [flag, t]
        else:
            keep.append(flag)
    if not {"--lib", "--bins", "--test", "--workspace"} & set(keep):
        return True, ""
    r = subprocess.run([g.SAFE_CARGO, "test", "--no-run", *keep], cwd=btree, env=dict(os.environ, CARGO_TARGET_DIR=g.target_dir(btree)),
                       capture_output=True, text=True, timeout=PART_TIMEOUT_S)
    if r.returncode == 0:
        return True, ""
    errs = g.compile_errors(r.stdout + r.stderr)
    return (False, errs[0]) if errs else (None, (r.stderr or r.stdout).strip()[-300:])


def rust_part(g, leg, files, base_tree, out):
    """The unit tests, or all the others, of the tests the gate selects. Its filter is a list of clauses
    joined by |, so the two halves together are the whole of it."""
    expr, skipped = g.rust_filter(files, g.crate_pkgs(TREE), TREE)
    out["population"] = expr.split(" | ") if expr else []
    mine = [c for c in out["population"] if ("kind(lib)" in c) == (leg == "rust.unit")]
    if not mine:
        return {"verdict": "rust_not_affected"}
    g.main_compiles = lambda btree: main_compiles(g, " | ".join(mine), btree)
    said = g.rust_leg_run(TREE, " | ".join(mine), skipped, base_tree)
    if said.get("verdict") in ("rust_pass", "rust_fail"):
        out["ran"] = mine
    return said


def run_part(name, base, head):
    """One part in this process: {"part", "population", "ran", "leg", ...}."""
    leg, i, n = parse_part(name)
    g, rust = load_gate(), leg in RUST
    btree = TREE + "-base" + ("" if rust else "-" + re.sub(r"\W", "_", name))
    g._base_trees.add(btree)
    files = [f for f in g.git(REPO, "diff", "--name-only", base, head).splitlines() if f]
    out = {"part": name, "population": [], "ran": [], "leg": {}}
    # In land-hosted.yml the Rust tests have jobs of their own, and collect wants their reports.
    why = "" if elsewhere() else needs_rust(g, TREE, files)
    if why:
        out["leg"] = {"verdict": "rust_unmeasured", "why_unmeasured": "not a light change: " + why}
        return out

    def base_tree():
        with _base_lock:
            if not os.path.exists(btree + ".ready"):
                g.checkout(REPO, btree, base)
                if rust:   # main's side of a failure compiles from main's build too
                    unpack(TARGET + "-base", btree)
                open(btree + ".ready", "w").close()
        return btree

    if leg in RUST:
        out["leg"] = rust_part(g, leg, files, base_tree, out)
    elif leg == "checks":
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
            out["population"], mine = list(specs), divide(list(specs), spec_seconds(TREE), n, late=0)[i - 1]
            if not mine:
                return {"expected": 0, "flaky": [], "unexpected": [], "errors": {}}, {}, 0
            res = real(tree, mine, timeout, server_env)
            if res[0] is not None:
                out["ran"] = mine
            return res
        g.playwright = sliced
        why, restored = "", True
        if elsewhere():   # the change's own server, with its own dashboard inside it
            g._server.update(tree=TREE, path=SERVER)
            g._server["ready"].set()
            mine_of = g.e2e_server
            g.e2e_server = lambda tree, main: server_of_main(tree) if main is None else mine_of(tree, main)
        else:
            t = time.time()
            restored = os.path.exists(SERVER)
            why = serves_the_change(TREE, SERVER) if restored else "no server of main's was restored"
            out["server_probe"], out["probe_s"] = why or "serves the change's files", round(time.time() - t, 1)
            out["main_server"] = server_note()
        out["leg"] = (without_a_server(g, base) if not restored else {"verdict": "e2e_unmeasured", "detail": why} if why
                      else g.e2e_leg(REPO, TREE, base, base_tree))
        if "main_server" in out:
            out["leg"] = only_a_pass_counts(out["leg"], out["main_server"])
        if out["leg"].get("server") not in (None, "shared" if elsewhere() else "prebuilt"):
            out["leg"] = {"verdict": "e2e_unmeasured", "detail": "the browser tests' server was not the one meant for them (%s)" % out["leg"].get("server")}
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


def part_env(rust=False, jobs=0):
    env = {k: v for k, v in os.environ.items() if not re.search(r"TOKEN|SECRET", k)}
    env.update(AMUX_LAND_GATE_TREES=TREES, AMUX_LAND_GATE_HOME=os.path.join(ROOT, "gate"), AMUX_LAND_GATE_PREBUILT_SERVER=SERVER,
               AMUX_LAND_GATE_ONE_BUILD="1", AMUX_LAND_GATE_CI_RUST="off", AMUX_LAND_GATE_LOAD_WAIT_S="0", AMUX_SESSION="land",
               AMUX_REQUIRE_TMUX="1", NVM_DIR=os.path.join(ROOT, ".nvm"), AMUX_SPA_GATE_NODE_MODULES=os.path.join(REPO, "node_modules"))
    if rust:   # the flags of run.py, which main's build has too: another flag would compile everything again
        env.update(AMUX_LAND_GATE_TARGET=TARGET, AMUX_LAND_GATE_BASE_TARGET=TARGET + "-base", AMUX_CARGO_SPLIT_LIB_TESTS="0",
                   CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0", CARGO_INCREMENTAL="1", CARGO_PROFILE_DEV_STRIP="symbols",
                   CARGO_PROFILE_TEST_STRIP="symbols", AMUX_CARGO_CRITICAL_LOAD_PER_CORE="1000", AMUX_LAND_GATE_MEM_MB="16000",
                   AMUX_CARGO_MAX_RSS_MB="28000", AMUX_CARGO_COUNT_ANON="1", CARGO_TERM_COLOR="never",
                   # safe-cargo.sh gives a build two jobs at nice 10 to spare a Mac many share. This machine has one build.
                   CARGO_BUILD_JOBS=str(jobs or os.cpu_count() or 4), AMUX_CARGO_NICE="0")
    if elsewhere():   # the gate takes a program it finds here for main's; the change's is handed to it
        env["AMUX_LAND_GATE_PREBUILT_SERVER"] = os.path.join(ROOT, "no-prebuilt-server")
    nodes = glob.glob(os.path.join(ROOT, ".nvm/versions/node/*/bin"))
    return dict(env, PATH=os.pathsep.join(nodes + [env["PATH"]]))


def follow(path):
    """The gate's log, printed as it is written, and every half minute what the machine has left."""
    at, n = 0, 0
    while True:
        n += 1
        if n % 30 == 0:
            with contextlib.suppress(OSError, KeyError, ValueError), open("/proc/meminfo") as f:
                m = {l.split(":")[0]: int(l.split()[1]) >> 10 for l in f}
                print("machine: %d MB of memory free, %d MB of swap used" % (m["MemAvailable"], m["SwapTotal"] - m["SwapFree"]), flush=True)
        try:
            with open(path, errors="replace") as f:
                f.seek(at)
                new = f.read()
                at = f.tell()
            if new:
                print(new.rstrip(), flush=True)
        except OSError:
            pass
        time.sleep(1)


def stream(cmd, env, cwd, timeout):
    """(exit status, output) of `cmd`, each line in the job's log as it comes: a job that is cut off, or
    slow, says how far it got."""
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True)
    late, lines = [], []

    def end():
        late.append(1)
        os.killpg(p.pid, signal.SIGKILL)
    timer = threading.Timer(timeout, end)
    timer.start()
    for line in p.stdout:
        lines.append(line)
        print("%s %s" % (time.strftime("%H:%M:%S"), line.rstrip()[:3000]), flush=True)
    p.wait()
    timer.cancel()
    if late:
        raise subprocess.TimeoutExpired(cmd, timeout)
    return p.returncode, "".join(lines)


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
        t, why, got = time.time(), "; ".join(broken[s] for s in needs if s in broken), None
        if not why:
            try:
                rc, text = stream([sys.executable, os.path.abspath(__file__), "part", "--parts", p, "--base", a.base, "--head", a.head],
                                  # Each compiler thread holds memory, and the unit tests' one compile has none to spare.
                                  part_env(parse_part(p)[0] in RUST, 2 if parse_part(p)[0] == "rust.unit" else 0), TREE, PART_TIMEOUT_S)
                m = re.search(r"^PART (\{.*\})$", text, re.M)
                got, why = json.loads(m.group(1)) if m else None, "ended with %d and no result: %s" % (rc, text.strip()[-600:])
            except subprocess.TimeoutExpired:
                why = "did not finish in %ds" % PART_TIMEOUT_S
        x = got or {"part": p, "population": [], "ran": [], "leg": {"verdict": "part_unmeasured", "why_unmeasured": why}}
        x.update(id=a.id, base=a.base, head=a.head, job=a.job, server_key=os.environ.get("LIGHT_SERVER_KEY", ""),
                 secs=round(time.time() - t, 1), started_s=round(t - t0, 1))
        with open(os.path.join(a.out, re.sub(r"[^\w.]", "_", p) + ".json"), "w") as f:
            json.dump(x, f, indent=1)
        say("part %s: %s in %ss, started at %ss" % (p, x["leg"].get("verdict"), x["secs"], x["started_s"]))
    ts = [threading.Thread(target=do, args=(s,)) for s in wanted] + [threading.Thread(target=one, args=(p,)) for p in parts]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


def said_by(l):
    """What a leg printed about its failures, whichever field the gate put it in."""
    named = []
    for f in ("errors", "details"):   # by test for the browser tests and checks, a list from the compiler
        x = l.get(f) or {}
        named += [("%s: %s" % kv)[-1500:] for kv in x.items()] if isinstance(x, dict) else [str(e)[-1500:] for e in x]
    return "\n".join(named + [str(l.get("detail") or "")[-2500:]]).strip()


def short_of(leg, mine):
    """Why the reports of one leg do not add up to all of it, or ""."""
    if not mine:
        return "%s did not report" % leg
    slices = [tuple(map(int, p["half"].split(":")[1].split("/"))) if "half" in p else parse_part(p["part"])[1:] for p in mine]
    whole = mine[0].get("population")
    n = slices[0][1]
    if sorted(slices) != [(i, n) for i in range(1, n + 1)]:
        return "%s: slices reported: %s" % (leg, ", ".join("%d/%d" % s for s in sorted(slices)))
    if not isinstance(whole, list) or any(p.get("population") != whole for p in mine):
        return "%s: the slices do not agree on what the gate selected" % leg
    ran = sorted(str(x) for p in mine for x in p.get("ran") or [])
    if ran != sorted(map(str, whole)):
        return "%s: selected and not run: %s" % (leg, ", ".join(sorted(set(map(str, whole)) - set(ran))[:8]) or "none, but a test ran twice")
    return ""


def collect(parts, rid, base, head, rust=False):
    """land-verdict.json from the parts' files. A leg is a pass only when all of it ran and passed. `rust`:
    this check builds the change, so its two Rust parts must report. Without, every part has checked that
    the change needs none."""
    good, gaps, failing, flaky, inherited = {}, [], [], [], []
    for p in parts:
        try:
            if (p["id"], p["base"], p["head"]) != (rid, base, head):
                raise ValueError("it answers for another check")
            good.setdefault(parse_part(p["part"])[0], []).append(p)
        except (KeyError, TypeError, ValueError) as e:
            gaps.append("a report was refused: %s" % str(e)[:200])
    legs = {} if rust else {"rust": {"verdict": "rust_not_affected"}}
    for name in (("rust",) if rust else ()) + ("e2e", "checks", "push_hooks"):
        seen, bad, red, mine = [], False, False, []
        for leg in (("rust",) if name == "rust" else GATES if name == "push_hooks" else (name,)):
            here = good.get(leg) or []
            if name == "rust":   # two halves of one filter, each on a machine of its own
                here = [dict(p, half="rust:%d/2" % (RUST.index(l) + 1)) for l in RUST for p in good.get(l) or []]
            short = short_of(leg, here)
            if short:
                gaps.append(short)
                bad = True
            mine += here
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
            "summary": "; ".join(str(p["leg"]["summary"]).strip() for p in mine if (p.get("leg") or {}).get("summary")),
            "detail": "\n".join(filter(None, (said_by(p.get("leg") or {}) for p in mine)))[-6000:],
            "parts": [{k: p[k] for k in ("part", "population", "ran", "over_the_limit", "secs", "started_s", "server_probe", "probe_s", "main_server", "server_key", "job")
                       if k in p} for p in mine]}
    blocked = [k for k, l in legs.items() if l["verdict"].endswith(("_fail", "_unmeasured"))]
    if gaps and not blocked:
        blocked = ["collect"]
    return {"id": rid, "base": base, "head": head, "blocked_by": blocked, "failing": failing + gaps, "flaky": flaky, "inherited": inherited,
            "verdict": "land_fail" if failing else "land_unmeasured" if blocked else "land_pass", "legs": legs,
            "caller_judges": ["owner", "revert", "opportunity", "review"], "run_url": os.environ.get("LAND_RUN_URL", "")}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("verb", choices=("fetch", "key", "server", "run", "part", "warm", "build-server", "collect"))
    ap.add_argument("--rust", action="store_true")
    for k in ("id", "base", "head", "parts", "out", "dir", "url", "job", "jobs", "key", "kind", "warm"):
        ap.add_argument("--" + k, default="")
    a = ap.parse_args()
    if a.verb == "fetch":
        t = time.time()
        # A build that may not be used or did not arrive leaves the Rust parts unmeasured, and says why.
        sha, coming = "", []
        for kind, into in ((a.kind, WARM), ("server", MAIN)):
            try:
                if a.warm and kind:
                    sha, wait = get_warm(a.warm, kind, into)
                    coming.append((wait, into))
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as e:
                say(str(e))
        fetch(a.url, a.base, a.head, sha)
        for wait, into in coming:
            try:
                wait()
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as e:
                shutil.rmtree(into, ignore_errors=True)
                say(str(e))
        say("fetched and checked out in %.0fs" % (time.time() - t))
    elif a.verb == "key":
        key = tree_key(TREE) or "none"
        with open(os.environ.get("GITHUB_OUTPUT", os.devnull), "a") as f:
            f.write("key=%s\n" % key)
        say("key=%s" % key)
    elif a.verb == "server":
        get_server(a.key, git("show", "-s", "--format=%ct", a.base))
    elif a.verb == "build-server":
        build_server(a.out)
    elif a.verb == "part":
        threading.Thread(target=follow, args=(load_gate().LOG,), daemon=True).start()
        print("PART " + json.dumps(judge(a.parts, a.base, a.head)), flush=True)
    elif a.verb == "warm":
        try:
            _, wait = get_warm(a.warm, a.kind)
            wait()
        except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as e:
            shutil.rmtree(WARM, ignore_errors=True)
            say("no earlier build to start from: %s" % e)
        fetch_main(a.url, a.head, warm_sha())
        for k in ("GH_TOKEN", "GITHUB_TOKEN"):
            os.environ.pop(k, None)
        warm(a.kind, a.out, a.head)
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
        v = collect(parts, a.id, a.base, a.head, a.rust)
        with open(a.out, "w") as f:
            json.dump(v, f, indent=1)
        print(json.dumps(v, indent=1))
        print("verdict=%s id=%s" % (v["verdict"], a.id))
        return 0 if v["verdict"] == "land_pass" else 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
