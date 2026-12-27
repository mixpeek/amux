#!/usr/bin/env python3
"""The land gate's push legs and the review's convergence rules.

Part 1 drives the REAL pre-push hook against a scratch repo whose origin/main
carries scripts/land_gate.py, land_review.py and review-tiers.txt from this
checkout, with a fake amux server for /api/land/approvals:
  - a person's push needs no receipt; an agent's push of unreceipted commits
    is refused, and a receipt for the same patches (even rebased) lets it in
  - the logged skip needs a reason
  - an [owner] path needs the owner's approval of that exact diff
  - a [deep] path needs a `Revert:` trailer
  - the tiers come from origin/main, so a push cannot drop its own tier
Part 2 runs scripts/land_review.py against a fake `claude` that answers from
fixtures, so the round logic is tested without a model:
  - an important finding blocks; the same finding is never reported twice
  - a prior finding the verifier calls fixed is closed
  - after three rounds the review stops hunting (no hunter call is made)
  - a finding the verifier rejects never reaches the author

Run: python3 scripts/git-hooks/test_land_gate.py   (exit 0 = pass)
"""
import contextlib, http.server, io, json, os, re, shutil, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HOOK = os.path.join(ROOT, "scripts", "git-hooks", "pre-push")
GATE_FILES = ["scripts/land_gate.py", "scripts/land_review.py", "scripts/review-tiers.txt"]
passed = failed = 0


def check(label, got, want, detail=""):
    global passed, failed
    if got != want and detail:
        print(detail[-1500:])
    if got == want:
        print("  ok    %-66s %s" % (label, got))
        passed += 1
    else:
        print("  FAIL  %-66s got %r want %r" % (label, got, want))
        failed += 1


class Approvals(http.server.BaseHTTPRequestHandler):
    approved = set()
    requests = []

    def log_message(self, *a):
        pass

    def _send(self, code, body):
        b = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    groups = []

    def do_GET(self):
        if self.path.startswith("/api/scope"):
            return self._send(200, {"level": "worker", "groups": Approvals.groups})
        pid = self.path.split("patch_id=", 1)[-1]
        self._send(200, {"patch_id": pid, "approved": pid in self.approved, "known": True})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        Approvals.requests.append(body)
        self._send(200, {"ok": True, "card": "AMUX-T1", "link": "/#land-approve=" + body.get("patch_id", "")})


def deleted_scratch_checkout(tmp):
    """The gate's scratch checkout deleted from disk (a cleanup) while git still
    lists it: the gate re-creates it instead of erroring."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate
    repo = os.path.join(tmp, "wt-repo")
    os.makedirs(repo)
    g = lambda *a: subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null", *a],
                                  capture_output=True, text=True)
    g("init", "-q")
    with open(os.path.join(repo, "a.txt"), "w") as f:
        f.write("a\n")
    g("add", ".")
    g("commit", "-qm", "a")
    tree = os.path.join(tmp, "wt-scratch")
    land_gate.checkout(repo, tree, "HEAD")
    shutil.rmtree(tree)
    try:
        land_gate.checkout(repo, tree, "HEAD")
        ok = os.path.isfile(os.path.join(tree, "a.txt"))
    except Exception as e:  # the old behaviour: "missing but already registered worktree"
        ok = False
        print("   ", e)
    check("a deleted scratch checkout git still lists is re-created, not an error", ok, True)


def unbuilt_exclusions_are_pruned():
    """filter_scope builds only some test binaries; a filter excluding one it
    does not build is refused by nextest, so those exclusions are dropped."""
    import land_gate
    expr = "(package(=amux-server) & kind(test) & !binary(=board_api) & !binary(=restart_persistence)) | (package(=amux-server) & binary(=file_pins_api))"
    scope = ["-p", "amux-server", "--lib", "--test", "file_pins_api", "--test", "restart_persistence"]
    got = land_gate.prune_unbuilt(expr, scope)
    check("an exclusion of an unbuilt binary is dropped", "!binary(=board_api)" in got, False, got)
    check("an exclusion of a built binary stays", "!binary(=restart_persistence)" in got, True, got)
    check("the binaries it selects are kept", "binary(=file_pins_api)" in got, True, got)
    check("a workspace build is left alone", land_gate.prune_unbuilt(expr, ["--workspace"]), expr)


def main():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Approvals)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    tmp = tempfile.mkdtemp(prefix="land-gate-test-")
    gate_home = os.path.join(tmp, "gate-home")
    base_env = {k: v for k, v in os.environ.items() if not k.startswith(("AMUX_", "GIT_"))}
    base_env.update(HOME=tmp, AMUX_URL="http://127.0.0.1:%d" % srv.server_port, AMUX_LAND_GATE_HOME=gate_home,
                    GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")

    def run(work, *a, env=None, input=None):
        e = dict(base_env, **(env or {}))
        return subprocess.run(["git", "-C", work, *a], capture_output=True, text=True, timeout=300, env=e, input=input)

    def write(work, rel, text):
        p = os.path.join(work, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(text)

    def commit(work, msg, *paths):
        run(work, "add", "--", *paths)
        return run(work, "commit", "-qm", msg)

    # AMUX_PUSH_GUARD=0: the fixture's commits carry no Amux-Session trailer,
    # so the attribution guard (a different leg) would refuse every agent push.
    agent = {"AMUX_SESSION": "lane-t", "AMUX_PUSH_GUARD": "0"}
    try:
        origin, work = os.path.join(tmp, "origin.git"), os.path.join(tmp, "work")
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", origin], check=True)
        subprocess.run(["git", "init", "-q", "-b", "main", work], check=True)
        run(work, "remote", "add", "origin", origin)
        for f in GATE_FILES:
            shutil.copy(os.path.join(ROOT, f), os.path.join(work, f)) if os.path.isdir(os.path.dirname(os.path.join(work, f))) \
                else (os.makedirs(os.path.dirname(os.path.join(work, f))), shutil.copy(os.path.join(ROOT, f), os.path.join(work, f)))
        write(work, "src/app.txt", "one\n")
        write(work, "boundaries.toml", "[payments]\n")
        write(work, ".github/workflows/ci.yml", "on: push\n")
        commit(work, "fixture", ".")
        check("seed push by a person (gate not on origin/main yet) is allowed",
              run(work, "push", "-q", "origin", "main").returncode, 0)
        hook = os.path.join(work, ".git", "hooks", "pre-push")
        shutil.copy(HOOK, hook)
        os.chmod(hook, 0o755)
        run(work, "fetch", "-q", "origin")

        write(work, "src/app.txt", "two\n")
        commit(work, "feat: two", "src")
        r = run(work, "push", "origin", "main")
        check("a person's push needs no receipt", r.returncode, 0)

        write(work, "src/app.txt", "three\n")
        commit(work, "feat: three", "src")
        r = run(work, "push", "origin", "main", env=agent)
        check("an agent's push with no receipt is refused", r.returncode != 0, True)
        check("the refusal names the command that makes one", "scripts/land_gate.py" in r.stderr, True)
        r = run(work, "push", "origin", "main", env=dict(agent, AMUX_SKIP_LAND_GATE="1"))
        check("the skip without a reason is still refused", r.returncode != 0, True)

        # A receipt for these patches, written by the gate's own functions.
        sys.path.insert(0, os.path.join(ROOT, "scripts"))
        os.environ["AMUX_LAND_GATE_HOME"] = gate_home
        import land_gate
        land_gate.HOME = gate_home

        def receipt(passed_=True):
            run(work, "fetch", "-q", "origin")
            cwd = os.getcwd()
            os.chdir(work)
            try:
                base = land_gate.git(work, "rev-parse", "origin/main").strip()
                cp = land_gate.commit_patch_ids(work, base, "HEAD")
                land_gate.write_receipt({"patch_id": land_gate.patch_id(work, base, "HEAD"), "pass": passed_,
                                         "commit_patch_ids": sorted(set(cp.values()))})
            finally:
                os.chdir(cwd)
        receipt(passed_=False)
        check("a FAILED receipt does not let it in",
              run(work, "push", "origin", "main", env=agent).returncode != 0, True)
        receipt()
        # Rebase onto a moved main: new shas, same patches.
        other = os.path.join(tmp, "other")
        subprocess.run(["git", "clone", "-q", origin, other], check=True, env=base_env)
        write(other, "src/other.txt", "peer\n")
        commit(other, "feat: peer", "src")
        run(other, "push", "-q", "origin", "main")
        run(work, "fetch", "-q", "origin")
        run(work, "rebase", "-q", "origin/main")
        r = run(work, "push", "origin", "main", env=agent)
        check("a receipt covers the same patches after a rebase", r.returncode, 0, r.stderr)

        write(work, "src/app.txt", "four\n")
        commit(work, "feat: four", "src")
        r = run(work, "push", "origin", "main", env=dict(agent, AMUX_SKIP_LAND_GATE="1",
                                                        AMUX_SKIP_LAND_GATE_REASON="test of the logged skip"))
        check("the skip with a reason lands it", r.returncode, 0)
        check("and says so", "verdict=pre_push_receipt_skipped" in r.stderr, True)
        lg = open(os.path.join(tmp, ".amux", "logs", "land-gate.log")).read()
        check("the skip and its reason are in the log", "test of the logged skip" in lg, True)

        # A direct push lets the land that holds main's lease finish first.
        import socket
        sleeper = subprocess.Popen(["sleep", "300"])
        me = socket.gethostname().split(".")[0]
        started = subprocess.run(["ps", "-o", "lstart=", "-p", str(sleeper.pid)], capture_output=True, text=True).stdout.strip()

        def lease(pid=None, start=None, ttl=600, host=me):
            tree = run(work, "hash-object", "-t", "tree", "-w", "/dev/null").stdout.strip()
            c = run(work, "commit-tree", tree, "-m", "amux land lease\n\nholder=%s:%s\nholder_start=%s\nlane=peer-lane\ntaken_at=1\n"
                    "expires_at=%d" % (host, pid or sleeper.pid, started if start is None else start, time.time() + ttl)).stdout.strip()
            run(work, "push", "-q", "--no-verify", "-f", "origin", c + ":refs/amux/land-lock/main")

        def direct(n, subject=None, **env):
            write(work, "src/lease.txt", "%s\n" % n)
            commit(work, subject or "feat: lease %s" % n, "src")
            t0 = time.time()
            r = run(work, "push", "origin", "main", env=dict(base_env, **env))
            return r, time.time() - t0
        lease()
        r, took = direct(1, AMUX_LAND_LEASE_WAIT_S="7")
        check("a direct push waits for the land that holds main, up to the bound, then goes in",
              (r.returncode, took >= 7, "ended=bound" in r.stderr), (0, True, True), r.stderr)
        check("it says who it waits for", "peer-lane is landing on main" in r.stderr, True, r.stderr)
        rel = threading.Timer(3, lambda: subprocess.run(["git", "--git-dir=" + origin, "update-ref", "-d", "refs/amux/land-lock/main"]))
        rel.start()
        r, took = direct(2, AMUX_LAND_LEASE_WAIT_S="100")
        check("and goes in as soon as the lease is released", (r.returncode, took < 60, "ended=released" in r.stderr), (0, True, True), r.stderr)
        waited = lambda r: "push_waited_for_lease" in r.stderr
        r, _ = direct(3)
        check("no lease, no wait", (r.returncode, waited(r)), (0, False), r.stderr)
        lease(ttl=-5)
        r, _ = direct(4)
        check("an expired lease is not waited for", (r.returncode, waited(r)), (0, False), r.stderr)
        lease(start="Thu Jan  1 00:00:00 1970")
        r, _ = direct(5)
        check("nor one whose process is gone and its pid reused", (r.returncode, waited(r)), (0, False), r.stderr)
        lease(pid=os.getpid(), start="")
        r, _ = direct(6)
        check("nor the one the push runs under", (r.returncode, waited(r)), (0, False), r.stderr)
        lease()
        r, _ = direct(7, AMUX_LAND_HOLDER_PID="1")
        check("a land's own push never waits", (r.returncode, waited(r)), (0, False), r.stderr)
        r, took = direct(8, subject='Revert "feat: lease 7"')
        check("a revert goes at once, and the log says so", (r.returncode, "secs=0 ended=revert" in r.stderr), (0, True), r.stderr)
        run(work, "push", "-q", "--no-verify", "origin", ":refs/amux/land-lock/main")
        sleeper.kill()
        check("no private ref is left behind", run(work, "for-each-ref", "refs/amux/land-lock-seen/").stdout, "")

        # [owner] path: needs the owner's approval of this exact diff. The pushed
        # hook reads the account's real global scope, which this test cannot
        # redirect by design: where the owner turned approval off, it just lands.
        real_off = (land_gate._env_value(os.path.join(land_gate.SCOPE_HOME, "amux.env"),
                                         land_gate.OWNER_APPROVAL_KEY) or "").lower() in land_gate._OFF
        write(work, "boundaries.toml", "[payments]\ncap = 1\n")
        commit(work, "feat: cap payments\n\nRevert: git revert", "boundaries.toml")
        receipt()
        r = run(work, "push", "origin", "main", env=agent)
        if real_off:
            check("with approval off for the workspace, it lands and asks nobody", (r.returncode, Approvals.requests), (0, []))
        else:
            check("an owner-gated change without approval is refused", r.returncode != 0, True)
            check("the refusal names the approval link", "#land-approve=" in r.stderr, True)
            check("an ask was filed with the server", bool(Approvals.requests) and
                  Approvals.requests[-1].get("files") == ["boundaries.toml"], True)
            Approvals.approved.add(Approvals.requests[-1]["patch_id"])
            r = run(work, "push", "origin", "main", env=agent)
            check("once that diff is approved, it lands", r.returncode, 0)

        # [deep] path: needs a Revert: trailer.
        write(work, ".github/workflows/ci.yml", "on: [push]\n")
        commit(work, "ci: list form", ".github")
        receipt()
        r = run(work, "push", "origin", "main", env=agent)
        check("a workflow change with no Revert: trailer is refused", r.returncode != 0, True)
        check("the refusal names the commit", "ci: list form" in r.stderr, True)
        run(work, "commit", "-q", "--amend", "-m", "ci: list form\n\nRevert: git revert; nothing else reads it")
        receipt()
        check("with the trailer it lands", run(work, "push", "origin", "main", env=agent).returncode, 0)

        # Tiers come from origin/main: dropping boundaries.toml from [owner] in
        # the same push does not lower that push's tier.
        if not real_off:
            tiers = open(os.path.join(work, "scripts/review-tiers.txt")).read().replace("boundaries.toml\n", "")
            write(work, "scripts/review-tiers.txt", tiers)
            write(work, "boundaries.toml", "[payments]\ncap = 2\n")
            commit(work, "chore: relax\n\nRevert: git revert", "scripts", "boundaries.toml")
            receipt()
            n = len(Approvals.requests)
            r = run(work, "push", "origin", "main", env=agent)
            check("a push cannot drop its own tier", r.returncode != 0, True)
            check("and the ask lists the owner files", len(Approvals.requests) > n and
                  sorted(Approvals.requests[-1]["files"]) == ["boundaries.toml", "scripts/review-tiers.txt"], True)

        # AMUX_LAND_OWNER_APPROVAL: the owner turns his approval off at global
        # or group scope (owner, 2026-11-13: "I dont want to approve PRs").
        # The scope directory comes from the account, never from $HOME, so
        # these call the gate's own functions with SCOPE_HOME pointed here.
        run(work, "checkout", "-q", "-B", "main", "origin/main")
        scope = os.path.join(tmp, "ci-scope-home")
        os.makedirs(os.path.join(scope, "env"))
        os.makedirs(os.path.join(scope, "sessions"))
        import pwd
        got = subprocess.run([sys.executable, "-c", "import land_gate; print(land_gate.SCOPE_HOME)"],
                             cwd=os.path.join(ROOT, "scripts"), capture_output=True, text=True,
                             env=dict(base_env, AMUX_LAND_SCOPE_HOME=tmp)).stdout.strip()
        check("the scope comes from the account, not $HOME or a variable",
              got, os.path.join(pwd.getpwuid(os.getuid()).pw_dir, ".amux"))
        land_gate.SCOPE_HOME = scope
        os.environ["AMUX_URL"] = base_env["AMUX_URL"]
        os.environ["HOME"] = tmp  # no endpoint.json here, so api() uses the fake server
        os.environ["AMUX_SESSION"] = "lane-t"
        tiers = land_gate.parse_tiers(open(os.path.join(work, "scripts/review-tiers.txt")).read())
        key = "AMUX_LAND_OWNER_APPROVAL"

        def leg(*paths):
            for p_ in paths:
                write(work, p_, "// %s\n" % time.time())
            commit(work, "change", *paths)
            base = land_gate.git(work, "rev-parse", "origin/main").strip()
            cwd = os.getcwd()
            os.chdir(work)
            try:
                return land_gate.owner_leg(work, base, "HEAD", tiers)
            finally:
                os.chdir(cwd)

        auth = "crates/amux-server/src/api/auth.rs"
        check("by default an owner-tier change waits on the owner", leg(auth)["verdict"], "owner_pending")
        open(os.path.join(scope, "sessions", "lane-t.env"), "w").write(key + "=0\n")
        os.environ[key] = "0"
        fake = os.path.join(tmp, "fake-home", ".amux")
        os.makedirs(fake)
        open(os.path.join(fake, "amux.env"), "w").write(key + "=0\n")
        os.environ["AMUX_LAND_SCOPE_HOME"] = os.path.dirname(fake)
        check("a worker layer, a shell export or a moved home cannot waive it",
              leg(auth)["verdict"], "owner_pending")
        open(os.path.join(scope, "amux.env"), "w").write("OTHER=1\nexport %s='0'\n" % key)
        o = leg(auth)
        check("off at global scope, an owner-tier change needs no owner", o["verdict"], "owner_not_required")
        check("and says where that was decided", o.get("source"), "global")
        # A worker's own scope can require approval (owner, 12-24: "workspace/group/worker level").
        open(os.path.join(scope, "sessions", "lane-t.env"), "w").write(key + "=1\n")
        o = leg(auth)
        check("a worker that keeps it on outranks global off", (o["verdict"], land_gate.owner_approval_setting("lane-t")[1]),
              ("owner_pending", "worker:lane-t"))
        open(os.path.join(scope, "sessions", "lane-t.env"), "w").write(key + "=0\n")
        Approvals.groups = ["core"]
        open(os.path.join(scope, "env", "core.env"), "w").write(key + "=1\n")
        check("a group that keeps it on outranks global off", leg(auth)["verdict"], "owner_pending")
        open(os.path.join(scope, "env", "core.env"), "w").write(key + "=off\n")
        check("off at the group, it is not needed", leg(auth)["verdict"], "owner_not_required")
        o = leg(auth, "boundaries.toml")
        check("nor for the boundary registry (owner, 12-25: auto approve all)", o["verdict"], "owner_not_required")
        check("and the waiver names both files", sorted(o.get("waived") or []), sorted([auth, "boundaries.toml"]))
    finally:
        srv.shutdown()

    static_readers(tmp)
    review_convergence(tmp)
    deleted_scratch_checkout(tmp)
    unbuilt_exclusions_are_pruned()
    e2e_serves_the_composed_tree(tmp)
    e2e_runs_on_cis_node(tmp)
    rust_leg_goes_to_ci(tmp)
    flaky_tests_are_quarantined(tmp)
    pool_decides_the_ci_line(tmp)
    review_is_retried_once(tmp)
    the_gate_drops_its_test_programs(tmp)
    compose_replays_like_rebase(tmp)
    a_runner_pass_outlives_a_silent_review(tmp)
    compose_survives_a_killed_gate(tmp)
    shutil.rmtree(tmp, ignore_errors=True)
    print("\nland gate: %d passed, %d failed" % (passed, failed))
    return 1 if failed else 0


def flaky_tests_are_quarantined(tmp):
    """Set-and-forget item 3: a flaky or inherited test goes on the quarantine
    list with one card, stays while it recurs, and leaves after N clean runs of
    its leg; the pool's [{leg, test}] lists feed the same list."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    saved = (lg.LOG, lg.QUARANTINE_CLEAN_N)
    lg.LOG = os.path.join(tmp, "q-land-gate.log")
    lg.QUARANTINE_CLEAN_N = 2
    os.environ["AMUX_LAND_GATE_QUARANTINE"] = os.path.join(tmp, "q", "quarantine.json")
    cards = []

    def card(leg, test, why):
        cards.append((leg, test, why))
        return "AF-%d" % len(cards)
    try:
        legs = {"rust": {"verdict": "rust_pass", "flaky": ["srv::a::flaps"], "inherited": []},
                "e2e": {"verdict": "e2e_pass", "inherited": ["[desktop] board.spec.ts > drags"]}}
        added, _ = lg.quarantine_update(legs, card=card)
        check("quarantine: a flaky and an inherited test are added, one card each",
              (sorted(added), len(cards)), (["e2e::[desktop] board.spec.ts > drags", "rust::srv::a::flaps"], 2))
        added, _ = lg.quarantine_update(legs, card=card)
        check("quarantine: a test that recurs files no second card", (added, len(cards)), ([], 2))
        calm = {"rust": {"verdict": "rust_pass"}, "e2e": {"verdict": "e2e_not_affected"}}
        lg.quarantine_update(calm, card=card)
        _, released = lg.quarantine_update(calm, card=card)
        check("quarantine: N clean runs of its leg release it; a leg that did not run counts nothing",
              released, ["rust::srv::a::flaps"])
        q = json.load(open(os.environ["AMUX_LAND_GATE_QUARANTINE"]))
        check("quarantine: the e2e test stays (its leg never ran)", sorted(q), ["e2e::[desktop] board.spec.ts > drags"])
        added, _ = lg.quarantine_update({}, extra=[{"leg": "checks", "test": "site header", "why": "inherited"}], card=card)
        check("quarantine: a pool verdict's list feeds it", added, ["checks::site header"])
        check("quarantine: added and released are logged",
              all(w in open(lg.LOG).read() for w in ("land_quarantine_added", "land_quarantine_released")), True)
    finally:
        lg.LOG, lg.QUARANTINE_CLEAN_N = saved
        os.environ.pop("AMUX_LAND_GATE_QUARANTINE", None)


def rust_leg_goes_to_ci(tmp):
    """AF-1920: when the host is critical or the local Rust leg ends unmeasured,
    CI's rust.yml `test` job on the composed commit decides, within a bounded
    wait, and the receipt names the run. A stand-in gh answers from a script."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    repo = os.path.join(tmp, "ci-repo")
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    subprocess.run(["git", "-C", repo, "remote", "add", "origin", "git@github.com:o/r.git"], check=True)
    open(os.path.join(repo, "f"), "w").write("x\n")
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    subprocess.run(["git", "-C", repo, "add", "f"], check=True, env=env)
    subprocess.run(["git", "-C", repo, "commit", "-qm", "c"], check=True, env=env)
    sha = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    tree = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD^{tree}"], capture_output=True, text=True).stdout.strip()
    saved = {k: getattr(lg, k) for k in ("ci_gh", "ci_push", "rust_leg", "rust_filter", "crate_pkgs", "LOG",
                                         "CI_RUST_MODE", "CI_RUST_WAIT_S", "CI_RUST_POLL_S")}
    lg.LOG = os.path.join(tmp, "ci-land-gate.log")
    os.environ["AMUX_LAND_CI_DIR"] = os.path.join(tmp, "land-ci")
    lg.CI_RUST_WAIT_S, lg.CI_RUST_POLL_S = 600, 120
    lg.rust_filter = lambda files, pkgs, tree=None: ("package(=amux-server)", [])
    lg.crate_pkgs = lambda tree: {}
    state = {}

    def reset(job=None, run_after=0, dispatch_rc=0, push_ok=True, local="rust_unmeasured", e2e=None):
        state.update(calls=[], pushes=[], job=job, e2e=e2e, run_after=run_after, polls=0, dispatch_rc=dispatch_rc,
                     push_ok=push_ok, local_calls=0, local=local, clock=0.0)

    def fake_gh(args):
        state["calls"].append(args)
        if args[:2] == ["workflow", "run"]:
            return state["dispatch_rc"], "", "HTTP 403: Resource not accessible" if state["dispatch_rc"] else ""
        if args[0] == "api" and "/workflows/" in args[1]:
            state["polls"] += 1
            mine = {"id": 9, "head_sha": sha, "html_url": "https://github.com/o/r/actions/runs/9"}
            if state.get("queued_polls", 0) >= state["polls"]:
                mine["status"] = "queued"
            if state.get("run_status"):
                mine["status"] = state["run_status"]
            runs = [] if state["polls"] <= state["run_after"] else [
                {"id": 11, "head_sha": "0" * 40, "html_url": "u/other"}, mine]
            return 0, json.dumps({"workflow_runs": runs}), ""
        if args[0] == "api" and "/runs/9/jobs" in args[1]:
            state["jobs_calls"] = state.get("jobs_calls", 0) + 1
            j = state["job"]
            jobs = [{"name": "check", "status": "completed", "conclusion": "failure"}]
            if j:
                jobs.append({"name": "test", "status": j[0], "conclusion": j[1], "html_url": "https://github.com/o/r/job/1"})
            if state.get("e2e"):
                jobs.append({"name": "e2e", "status": state["e2e"][0], "conclusion": state["e2e"][1], "html_url": "https://github.com/o/r/job/2"})
            return 0, json.dumps({"jobs": jobs}), ""
        return 0, "", ""

    def fake_push(repo_, refspec):
        state["pushes"].append(refspec)
        return state["push_ok"], "" if state["push_ok"] else "remote: refused"

    def fake_local(*a):
        state["local_calls"] += 1
        return {"verdict": state["local"], "detail": "nextest did not finish in 16200s", "secs": 16200}

    def sleep(s):
        state["clock"] += s

    lg.ci_gh, lg.ci_push, lg.rust_leg = fake_gh, fake_push, fake_local
    real_ci = lg.ci_rust_leg
    lg.ci_rust_leg = lambda repo_, composed, why, **kw: real_ci(repo_, composed, why, sleep=sleep, clock=lambda: state["clock"], **kw)
    calm, critical = {"pressure": "ok"}, {"pressure": "critical"}
    try:
        lg.CI_RUST_MODE = "auto"
        reset(job=("completed", "success"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, calm)
        check("ci: a local leg that ends unmeasured is decided by CI's test job", v["verdict"], "rust_pass")
        check("ci: the receipt names the run", v.get("ci_run_url"), "https://github.com/o/r/actions/runs/9")
        check("ci: and the composed tree it ran on", v.get("ci_tree"), tree)
        check("ci: and keeps the local run's verdict beside it", v.get("local", {}).get("verdict"), "rust_unmeasured")
        check("ci: the run is matched on the pushed sha, not the newest run", v.get("ci_run_id"), 9)
        check("ci: dispatched rust.yml on the land-ci ref it pushed",
              [c for c in state["calls"] if c[:2] == ["workflow", "run"]][0][2:3] + [state["pushes"][0].split(":")[1]],
              ["rust.yml", "refs/heads/" + v["ci_ref"]])
        check("ci: the ref is deleted after the verdict", state["pushes"][-1], ":refs/heads/" + v["ci_ref"])
        check("ci: the rest of the run is cancelled", ["run", "cancel", "9", "--repo", "o/r"] in state["calls"], True)
        logged = open(lg.LOG).read()
        check("ci: logs verdict=rust_leg_ci_offload with the run url",
              "verdict=rust_leg_ci_offload result=pass reason=local_unmeasured" in logged
              and "run=https://github.com/o/r/actions/runs/9" in logged, True, logged)

        reset(job=("completed", "success"), local="rust_pass")
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, calm)
        check("ci: a measured local leg on a calm host never asks CI", (v["verdict"], state["calls"]), ("rust_pass", []))

        reset(job=("completed", "success"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: on a critical host the local leg does not run", (state["local_calls"], v["verdict"], v["ci_reason"]),
              (0, "rust_pass", "host_critical"))

        reset(job=("completed", "failure"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: a red test job is rust_fail, naming the job", (v["verdict"], v["failing"]),
              ("rust_fail", ["CI test job failed: https://github.com/o/r/job/1"]))

        reset(job=None)
        state["run_status"] = "completed"
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: a run that ended without a test job ends the wait at once, not after CI_RUST_WAIT_S",
              (v["verdict"], v["ci_result"] if "ci_result" in v else lg.LOG and "run_ended_without_job" in open(lg.LOG).read(),
               state["clock"] < lg.CI_RUST_WAIT_S), ("rust_unmeasured", True, True), str(state))
        state["run_status"] = None

        reset(job=("in_progress", None), run_after=2)
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: a job that does not finish in the wait is unmeasured", v["verdict"], "rust_unmeasured")
        check("ci: and says why", v.get("why_unmeasured"), "CI's test job did not finish in 600s")
        # The run appears on the third tick (240 s); the 600 s wait counts from its start.
        check("ci: the wait is bounded, from the run's start (one list call per 120 s tick)",
              state["clock"] == 240 + 600 and state["polls"] == state["clock"] // 120 + 1, True,
              str(state))

        reset(job=("completed", "success"), run_after=99)
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: no run for the tree is unmeasured and says so",
              (v["verdict"], "no rust.yml run for commit %s (tree %s)" % (sha[:12], tree[:12]) in v.get("why_unmeasured", "")),
              ("rust_unmeasured", True))

        reset(dispatch_rc=1)
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: a refused dispatch is unmeasured with GitHub's reason",
              (v["verdict"], "HTTP 403" in v.get("why_unmeasured", "")), ("rust_unmeasured", True))
        check("ci: and the ref is still deleted", state["pushes"][-1].startswith(":refs/heads/land-ci/"), True)

        reset(push_ok=False)
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: a refused push never dispatches", (v["verdict"], [c for c in state["calls"] if c[0] == "workflow"]),
              ("rust_unmeasured", []))

        # The CI line (set-and-forget-landing.md): queued as weight=ci, the
        # Rust leg goes to CI even once the host is calm, and one run's test
        # and e2e jobs decide both legs.
        os.environ["AMUX_LAND_GATE_WEIGHT"] = "ci"
        reset(job=("completed", "success"), e2e=("completed", "success"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, calm, e2e_ci=True)
        check("ci line: a calm host still sends the Rust leg to CI", (v["verdict"], v.get("ci_reason"), state["local_calls"]),
              ("rust_pass", "ci_line", 0))
        e = lg.ci_e2e_verdict(v, {"verdict": "e2e_via_ci"})
        check("ci line: the same run's e2e job decides the e2e leg", (e["verdict"], e.get("ci_run_url")),
              ("e2e_pass", "https://github.com/o/r/actions/runs/9"))
        check("ci line: one dispatch serves both legs", len([c for c in state["calls"] if c[:2] == ["workflow", "run"]]), 1)
        reset(job=("completed", "success"), e2e=("in_progress", None))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, calm, e2e_ci=True)
        check("ci line: a pending e2e job is waited for, bounded, then unmeasured; Rust keeps its own pass",
              (v["verdict"], lg.ci_e2e_verdict(v, {"verdict": "e2e_via_ci"})["verdict"]), ("rust_pass", "e2e_unmeasured"))
        reset(job=("completed", "success"), e2e=("completed", "failure"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, calm, e2e_ci=True)
        e = lg.ci_e2e_verdict(v, {"verdict": "e2e_via_ci"})
        check("ci line: a red e2e job fails the e2e leg and names the job", (e["verdict"], "job/2" in (e.get("failing") or [""])[0]),
              ("e2e_fail", True))
        reset(e2e=("completed", "success"))
        lg.rust_filter = lambda files, pkgs, tree=None: ("", [])
        v = lg.rust_verdict(repo, repo, ["crates/x.html"], None, sha, calm, e2e_ci=True)
        check("ci line: no Rust test affected still asks CI for the e2e job, and Rust reads not affected",
              (v["verdict"], lg.ci_e2e_verdict(v, {"verdict": "e2e_via_ci"})["verdict"]), ("rust_not_affected", "e2e_pass"))
        check("ci line: the leg verdict is blocking until CI replaces it", "e2e_via_ci" in lg.BLOCKING, True)
        lg.rust_filter = lambda files, pkgs, tree=None: ("package(=amux-server)", [])
        os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)

        # One poller (set-and-forget item 4) and deadlines from the run's start.
        reset(job=("completed", "success"))
        state["queued_polls"], state["jobs_calls"] = 50, 0   # queued 50 polls x 120 s, past the 600 s wait
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("poll: time queued on GitHub is not counted against the wait", v["verdict"], "rust_pass")
        check("poll: no jobs call while the run is queued", state.get("jobs_calls"), 1)
        reset(job=("in_progress", None))
        state["queued_polls"] = 50
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("poll: once started, the wait still ends unmeasured",
              (v["verdict"], state["clock"] >= 50 * 120 + 600), ("rust_unmeasured", True))
        saved_queue = lg.CI_QUEUE_MAX_S
        lg.CI_QUEUE_MAX_S = 1200
        reset(job=("completed", "success"))
        state["queued_polls"] = 10 ** 6
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("poll: a run queued past its own bound is unmeasured and says queued",
              (v["verdict"], "still queued" in v.get("why_unmeasured", "")), ("rust_unmeasured", True))
        lg.CI_QUEUE_MAX_S = saved_queue
        reset(job=("completed", "success"))
        lg.ci_register("land-ci/a-1", "o/r", sha)
        lg.ci_register("land-ci/b-2", "o/r", sha)
        lg.ci_poll_all(lambda: 0.0)
        check("poll: one runs-list call serves every waiting gate",
              len([c for c in state["calls"] if c[0] == "api" and "/workflows/" in c[1]]), 1)
        check("poll: each gate's state is written",
              sorted(os.listdir(os.path.join(tmp, "land-ci", "state"))), ["land-ci_a-1.json", "land-ci_b-2.json"])
        before = len(state["calls"])
        st = lg.ci_state("land-ci/a-1", lambda: 0.0)   # tick 0 is taken by now; state is fresh
        check("poll: a gate whose state is fresh and whose tick is taken does not poll",
              (len(state["calls"]) - before, (st[0] or {}).get("id")), (0, 9))
        lg.ci_unregister("land-ci/a-1")
        lg.ci_unregister("land-ci/b-2")
        check("poll: an ended gate leaves nothing registered", os.listdir(os.path.join(tmp, "land-ci", "out")), [])

        lg.CI_RUST_MODE = "off"
        reset(job=("completed", "success"))
        v = lg.rust_verdict(repo, repo, ["crates/x.rs"], None, sha, critical)
        check("ci: AMUX_LAND_GATE_CI_RUST=off keeps the local verdict", (v["verdict"], state["calls"]),
              ("rust_unmeasured", []))
        os.environ["AMUX_LAND_GATE_WEIGHT"] = "ci"
        check("ci line: AMUX_LAND_GATE_CI_RUST=off turns the CI line off", lg.ci_line(), False)
        home, env_mode = lg.SCOPE_HOME, os.environ.pop(lg.CI_RUST_KEY, None)
        lg.SCOPE_HOME = tempfile.mkdtemp(prefix="ci-scope-", dir=tmp)
        try:
            check("ci mode: auto when nothing sets it", lg.ci_rust_mode(), "auto")
            real_pool, lg.has_runner_pool = lg.has_runner_pool, lambda repo=".": True
            check("ci mode: always by default where the runner pool can take it", lg.ci_rust_mode(), "always")
            lg.has_runner_pool = real_pool
            key = os.path.join(lg.SCOPE_HOME, "github-app", "get-token.sh")
            os.makedirs(os.path.dirname(key))
            open(key, "w").write("#!/bin/sh\n")
            os.chmod(key, 0o755)
            check("ci pool: a repository without land.yml on main has none", lg.has_runner_pool(repo), False)
            os.makedirs(os.path.join(repo, ".github/workflows"))
            open(os.path.join(repo, ".github/workflows/land.yml"), "w").write("on: workflow_dispatch\n")
            subprocess.run(["git", "-C", repo, "add", ".github"], check=True, env=env)
            subprocess.run(["git", "-C", repo, "commit", "-qm", "w"], check=True, env=env)
            subprocess.run(["git", "-C", repo, "update-ref", "refs/remotes/origin/main", "HEAD"], check=True, env=env)
            check("ci pool: with land.yml and the App key it has one", lg.has_runner_pool(repo), True)
            os.remove(key)
            check("ci pool: a machine without the App key has none", lg.has_runner_pool(repo), False)
            open(os.path.join(lg.SCOPE_HOME, "amux.env"), "w").write("%s=always\n" % lg.CI_RUST_KEY)
            check("ci mode: the global setting reaches a gate whose environment has none", lg.ci_rust_mode(), "always")
            os.environ[lg.CI_RUST_KEY] = "off"
            check("ci mode: the environment wins, so the runner pool stays off", lg.ci_rust_mode(), "off")
        finally:
            lg.SCOPE_HOME = home
            os.environ.pop(lg.CI_RUST_KEY, None)
            if env_mode is not None:
                os.environ[lg.CI_RUST_KEY] = env_mode
        lg.CI_RUST_MODE = "always"
        check("ci: always sends the Rust leg to CI on a calm host", lg.ci_rust_reason(calm, None), "always")
        check("ci line: always keeps a ci gate in the CI line", lg.ci_line(), True)
        compiles, lg.server_compiles = lg.server_compiles, lambda tree, base: False
        try:
            for was, want in ((None, True), ("light", True), ("build", True)):
                os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)
                if was:
                    os.environ["AMUX_LAND_GATE_WEIGHT"] = was
                got = lg.join_ci_line(repo, sha, ["crates/x.rs"], "ok")
                check("ci line: always, a gate that compiles, weighed %s" % (was or "by nobody (by hand)"),
                      (got, lg.ci_line()), (want, want))
            os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)
            affected, lg.rust_filter = lg.rust_filter, lambda files, pkgs, tree=None: ("", [])
            check("ci line: a gate by hand that compiles nothing stays here", lg.join_ci_line(repo, sha, ["d.md"], "ok"), False)
            lg.rust_filter = affected
            lg.CI_RUST_MODE = "auto"
            check("ci line: auto, by hand on a calm host, stays here", lg.join_ci_line(repo, sha, ["crates/x.rs"], "ok"), False)
            check("ci line: auto, by hand on a critical host, joins", lg.join_ci_line(repo, sha, ["crates/x.rs"], "critical"), True)
            tiers = lg.parse_tiers("[owner]\nsecret/**\n")
            lg.CI_RUST_MODE = "always"
            lg.owner_tier_mode(repo, ["crates/x.rs"], tiers)
            check("ci mode: an ordinary change keeps always", lg.CI_RUST_MODE, "always")
            lg.owner_tier_mode(repo, ["crates/x.rs", "secret/k"], tiers)
            check("ci mode: an owner-tier file turns always into auto", lg.CI_RUST_MODE, "auto")
            # The line a land waits in is chosen before the gate runs, by the same rule.
            import importlib.util
            sp = importlib.util.spec_from_file_location("lgw", os.path.join(os.path.dirname(os.path.abspath(lg.__file__)), "land_gate_weight.py"))
            lgw = importlib.util.module_from_spec(sp)
            sp.loader.exec_module(lgw)
            was, tiers_was = sys.modules.get("land_gate"), lg.load_tiers
            sys.modules["land_gate"], lg.load_tiers, lgw._weight = lg, lambda _repo: (tiers, "test"), lambda _files, _repo: "build"
            weight_was = os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)   # the line is not chosen yet
            try:
                for said, line in (("owner_pending", "build"), ("owner_not_required", "ci"), ("owner_approved", "ci")):
                    lg.CI_RUST_MODE = "always"
                    check("ci line: a change to the gate whose owner leg says %s waits in the %s line" % (said, line),
                          lgw.weight(["secret/k"], repo, pressure=lambda: "ok", owner={"verdict": said}), line)
                for owner, said in (({"verdict": "owner_pending"}, "owner_pending"), (None, "none")):
                    lg.CI_RUST_MODE, err = "always", io.StringIO()
                    with contextlib.redirect_stderr(err):
                        lgw.weight(["secret/k"], repo, pressure=lambda: "ok", owner=owner)
                    check("ci line: a change sent to the build line says so, with its owner leg: %s" % said,
                          "verdict=land_gate_weight_build owner=%s mode=auto pressure=ok" % said in err.getvalue(), True)
            finally:
                if weight_was is not None:
                    os.environ["AMUX_LAND_GATE_WEIGHT"] = weight_was
                lg.load_tiers = tiers_was
                if was is None:
                    del sys.modules["land_gate"]
                else:
                    sys.modules["land_gate"] = was
        finally:
            lg.server_compiles = compiles
    finally:
        os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)
        os.environ.pop("AMUX_LAND_CI_DIR", None)
        lg.ci_rust_leg = real_ci
        for k, val in saved.items():
            setattr(lg, k, val)


def e2e_serves_the_composed_tree(tmp):
    """The e2e leg never hands the server an inherited AMUX_DASHBOARD_DIR.
    Worker panes carry one (server.env, the shared tmux env), and
    e2e/serve-head.sh serves it, so the gate tested the live dashboard instead
    of the commit under test (2026-11-23)."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate
    tree = os.path.join(tmp, "pw-tree")
    os.makedirs(os.path.join(tree, "node_modules"))
    seen = {}

    def fake_sh(cmd, cwd=None, env=None, timeout=600, check=False):
        seen.update(env or {})
        return subprocess.CompletedProcess(cmd, 0, "", "")

    real_sh, real_log, logged = land_gate.sh, land_gate.log, []
    land_gate.sh, land_gate.log = fake_sh, logged.append
    os.environ["AMUX_DASHBOARD_DIR"] = "/somewhere/live/static"
    try:
        land_gate.playwright(tree, ["e2e/x.spec.ts"])
    finally:
        land_gate.sh, land_gate.log = real_sh, real_log
        os.environ.pop("AMUX_DASHBOARD_DIR", None)
    check("the e2e server gets no inherited AMUX_DASHBOARD_DIR", "AMUX_DASHBOARD_DIR" in seen, False)
    check("the e2e server still gets its specs", "AMUX_E2E_SPECS" in seen, True)
    check("dropping it is logged", any("e2e_dashboard_dir_dropped" in l for l in logged), True)


def e2e_runs_on_cis_node(tmp):
    """The browser specs run on the Node rust.yml pins: 22.24.0 drops good
    localhost connections, which refused two script-only lands on 2026-12-23."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg

    def node(path, version):
        os.makedirs(path, exist_ok=True)
        with open(os.path.join(path, "node"), "w") as f:
            f.write("#!/bin/sh\necho v%s\n" % version)
        os.chmod(os.path.join(path, "node"), 0o755)

    tree, nvm, shell = (os.path.join(tmp, d) for d in ("node-tree", "node-nvm", "node-shell"))
    os.makedirs(os.path.join(tree, ".github/workflows"))
    with open(os.path.join(tree, ".github/workflows/rust.yml"), "w") as f:
        f.write("        with: { node-version: '22.23.5' }\n")
    node(shell, "22.24.0")
    env = {"PATH": shell + os.pathsep + os.environ["PATH"], "NVM_DIR": nvm, "HOME": tmp}
    real_log, logged = lg.log, []
    lg.log = logged.append
    try:
        check("the pin not installed: the shell's Node, and the log says so",
              (lg.pin_node(tree, env)["PATH"] == env["PATH"], any("e2e_node_unpinned have=22.24.0 want=22.23.5" in l for l in logged)), (True, True))
        node(os.path.join(nvm, "versions/node/v22.23.5/bin"), "22.23.5")
        got = lg.pin_node(tree, env)
        check("the pin installed: the specs get it, and the log names both",
              (lg.sh(["node", "--version"], env=got).stdout.strip(), any("e2e_node_pinned was=22.24.0 now=22.23.5" in l for l in logged)), ("v22.23.5", True))
        check("already on the pin: nothing changes", lg.pin_node(tree, got) is got, True)
        # The repository's own workflow still carries a pin this can read.
        del logged[:]
        lg.pin_node(ROOT, env)
        check("rust.yml still names its Node", any("no_pin_in_rust_yml" in l for l in logged), False)
    finally:
        lg.log = real_log


def static_readers(tmp):
    """A change to one crate's static files selects the tests in other crates
    that read them. 2eb8f94ce changed amux-dashboard/static/app.js, the gate
    ran only amux-dashboard's tests, and amux-server's dashboard_assets.rs
    turned main red for 15h51m (velocity audit 2026-11-14)."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate
    tree = os.path.join(tmp, "readers")
    files = {
        "crates/dash/Cargo.toml": 'name = "dash"\n',
        "crates/dash/static/app.js": "x\n",
        "crates/srv/Cargo.toml": 'name = "srv"\n',
        "crates/srv/tests/assets.rs": 'const P: &str = "../dash/static";\n',
        "crates/srv/tests/unrelated.rs": "fn t() {}\n",
        "crates/srv/src/api/files.rs": '// serves dash/static\n',
        "crates/srv/src/api/other.rs": "fn f() {}\n",
        "crates/srv/src/lib.rs": '// embeds dash/static\n',
    }
    for rel, text in files.items():
        os.makedirs(os.path.dirname(os.path.join(tree, rel)), exist_ok=True)
        open(os.path.join(tree, rel), "w").write(text)
    pkgs = land_gate.crate_pkgs(tree)
    expr, _ = land_gate.rust_filter(["crates/dash/static/app.js"], pkgs, tree)
    check("a static change runs the other crate's test binary that reads it",
          "(package(=srv) & binary(=assets))" in expr, True, expr)
    check("and the unit tests of the module that reads it",
          "(package(=srv) & kind(lib) & test(/^api::files::/))" in expr, True, expr)
    check("a crate root that reads it runs its own tests",
          "(package(=srv) & kind(lib) & test(/^tests::/))" in expr, True, expr)
    check("a test that does not read it stays out", "unrelated" in expr or "api::other" in expr, False, expr)
    expr, _ = land_gate.rust_filter(["crates/dash/src/lib.rs"], pkgs, tree)
    check("a Rust change in that crate does not pull the readers in", "package(=srv)" in expr, False, expr)
    # A data file under tests/ is no binary (2026-12-23: binary(=fixtures) made nextest
    # refuse the filter and the Rust leg read unmeasured).
    for rel, text in {"crates/srv/tests/golden.rs": 'include_str!("fixtures/boundary/live_recorded.json");\n',
                      "crates/srv/tests/fixtures/boundary/live_recorded.json": "{}\n",
                      "crates/srv/tests/common/mod.rs": "pub fn h() {}\n",
                      "crates/srv/tests/uses_common.rs": "mod common;\n",
                      "crates/srv/tests/suite/main.rs": "fn t() {}\n"}.items():
        os.makedirs(os.path.dirname(os.path.join(tree, rel)), exist_ok=True)
        open(os.path.join(tree, rel), "w").write(text)
    expr, _ = land_gate.rust_filter(["crates/srv/tests/fixtures/boundary/live_recorded.json"], pkgs, tree)
    check("a fixture names no binary of its own", "binary(=fixtures)" in expr, False, expr)
    check("  and runs the binary that reads it", "(package(=srv) & binary(=golden))" in expr, True, expr)
    check("  and not the whole integration suite (land review F1)", "kind(test)" in expr, False, expr)
    expr, _ = land_gate.rust_filter(["crates/srv/tests/common/mod.rs"], pkgs, tree)
    check("a shared test module runs the binaries that declare it",
          "binary(=uses_common)" in expr and "binary(=common)" not in expr, True, expr)
    expr, _ = land_gate.rust_filter(["crates/srv/tests/suite/main.rs"], pkgs, tree)
    check("a tests/<dir>/main.rs is the binary <dir>", "(package(=srv) & binary(=suite))" in expr, True, expr)
    # A file mounted with #[path] runs under its mounted name (2026-12-23: ten
    # independent security tests were skipped and the gate passed).
    mounted = tempfile.mkdtemp()
    for rel, text in {"crates/srv/Cargo.toml": 'name = "srv"\n',
                      "crates/srv/src/lib.rs": "mod api;\n",
                      "crates/srv/src/api/mod.rs": '#[cfg(test)]\n#[path = "conf_indep.rs"]\nmod indep;\nmod conn;\nmod plain;\n',
                      "crates/srv/src/api/conn.rs": '#[path = "conn_oauth.rs"]\n#[allow(dead_code)]\npub(crate) mod oauth;\n',
                      "crates/srv/src/api/conn_oauth.rs": '#[path = "deep_tests.rs"]\nmod tests;\n',
                      "crates/srv/src/api/conf_indep.rs": "", "crates/srv/src/api/deep_tests.rs": "",
                      "crates/srv/src/api/plain.rs": '// #[path = "x.rs"] names nothing\n'}.items():
        os.makedirs(os.path.dirname(os.path.join(mounted, rel)), exist_ok=True)
        open(os.path.join(mounted, rel), "w").write(text)
    mpk = land_gate.crate_pkgs(mounted)
    for f, want in {"conf_indep": "api::indep", "conn_oauth": "api::conn::oauth", "deep_tests": "api::conn::oauth::tests",
                    "plain": "api::plain"}.items():
        expr, _ = land_gate.rust_filter(["crates/srv/src/api/%s.rs" % f], mpk, mounted)
        check("%s.rs runs as %s" % (f, want), "test(/^%s::/)" % want in expr, True, expr)
        check("  and under no name it does not have", f == "plain" or "api::%s::" % f not in expr, True, expr)
    expr, _ = land_gate.rust_filter(["crates/srv/tests/fixtures/orphan.txt"], pkgs, tree)
    check("a file no test names runs the crate's integration tests",
          "(package(=srv) & kind(test)" in expr and "binary(=fixtures)" not in expr, True, expr)


FAKE_CLAUDE = r'''#!/usr/bin/env python3
import json, os, re, sys
prompt = sys.argv[sys.argv.index("-p") + 1]
with open(os.environ["FAKE_LOG"], "a") as f:
    f.write(("vote" if "verifying review findings" in prompt else "hunt") + "\n")
if "verifying review findings" in prompt:
    plan = json.loads(os.environ.get("FAKE_VOTES", "{}"))
    ids = re.findall(r"^- id (F\d+):", prompt, re.M)
    out = {"votes": [{"id": i, "verdict": plan.get(i, "real"), "why": "fixture"} for i in ids]}
else:
    out = {"findings": json.loads(os.environ.get("FAKE_FINDINGS", "[]")), "summary": "fixture"}
print(json.dumps({"structured_output": out, "total_cost_usd": 0.01, "is_error": False}))
'''


def review_convergence(tmp):
    repo = os.path.join(tmp, "rv")
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    open(os.path.join(repo, "a.py"), "w").write("x = 1\n")
    subprocess.run(["git", "-C", repo, "add", "."], check=True, env=env)
    subprocess.run(["git", "-C", repo, "commit", "-qm", "base"], check=True, env=env)
    base = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()

    def change(text, msg):
        open(os.path.join(repo, "a.py"), "w").write(text)
        subprocess.run(["git", "-C", repo, "commit", "-qam", msg], check=True, env=env)
        return subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()

    fake = os.path.join(tmp, "fake-claude")
    open(fake, "w").write(FAKE_CLAUDE)
    os.chmod(fake, 0o755)
    log = os.path.join(tmp, "fake.log")
    os.environ.update(AMUX_LAND_REVIEW_CLAUDE=fake, FAKE_LOG=log, AMUX_LAND_GATE_HOME=os.path.join(tmp, "rv-state"))
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import importlib
    import land_review
    importlib.reload(land_review)
    land_review.LOG = os.path.join(tmp, "rv.log")
    bug = {"file": "a.py", "line": 1, "severity": "important", "title": "x is never validated before division",
           "failure_scenario": "x=0 divides by zero", "bug_class": "input"}
    nit = {"file": "a.py", "line": 1, "severity": "important", "title": "rename variable for clarity",
           "failure_scenario": "none", "bug_class": "style"}

    def calls():
        return open(log).read().split() if os.path.exists(log) else []

    h1 = change("x = 2\n", "feat: two\n\nAmux-Request: MSG-1")
    os.environ.update(FAKE_FINDINGS=json.dumps([bug, nit]), FAKE_VOTES=json.dumps({"F2": "style"}))
    out = land_review.run(repo, base, h1, "standard", "req:MSG-1", "", "HEAD")
    check("round 1: the confirmed important finding blocks", out["verdict"], "review_blocking")
    check("round 1: the style finding the verifier rejected is dropped", [f["title"] for f in out["open"]], [bug["title"]])
    check("round 1: two hunters and one verifier ran", calls(), ["hunt", "hunt", "vote"])

    h2 = change("x = 3\n", "fix: three\n\nAmux-Request: MSG-1")
    os.environ.update(FAKE_FINDINGS=json.dumps([dict(bug, line=2)]), FAKE_VOTES=json.dumps({"F1": "still_open"}))
    out = land_review.run(repo, base, h2, "standard", "req:MSG-1", "", "HEAD")
    check("round 2: reviews only the change since round 1", out["mode"], "incremental")
    check("round 2: the same finding is not reported again", len(out["new"]), 0)
    check("round 2: still blocking while it is open", out["verdict"], "review_blocking")

    h3 = change("x = 4\n", "fix: four\n\nAmux-Request: MSG-1")
    os.environ.update(FAKE_FINDINGS="[]", FAKE_VOTES=json.dumps({"F1": "fixed"}))
    out = land_review.run(repo, base, h3, "standard", "req:MSG-1", "", "HEAD")
    check("round 3: the verifier closes the fixed finding", out["closed"], ["F1"])
    check("round 3: passes", out["verdict"], "review_pass")

    n = len(calls())
    h4 = change("x = 5\n", "fix: five\n\nAmux-Request: MSG-1")
    os.environ.update(FAKE_FINDINGS=json.dumps([dict(bug, title="a brand new thing in round four")]))
    out = land_review.run(repo, base, h4, "standard", "req:MSG-1", "", "HEAD")
    check("round 4: capped, the author is told to rethink", out["verdict"], "review_capped")
    check("round 4: no hunter ran", "hunt" in calls()[n:], False)

    land_review.resolve("req:MSG-9", "F1", "x") if False else None
    h5 = change("x = 6\n", "feat: other\n\nAmux-Request: MSG-2")
    os.environ.update(FAKE_FINDINGS=json.dumps([bug]), FAKE_VOTES="{}")
    out = land_review.run(repo, h4, h5, "quick", "req:MSG-2", "", "HEAD")
    check("a different change starts at round 1 with its own findings", (out["round"], out["verdict"]),
          (1, "review_blocking"))
    land_review.resolve("req:MSG-2", out["blocking"][0]["id"], "x is checked by the caller")
    out = land_review.run(repo, h4, h5, "quick", "req:MSG-2", "", "HEAD")
    check("a finding resolved with a reason stops blocking", out["verdict"], "review_pass")

    # GitHub #473: rounds belong to a change, not to the request it cites. A
    # fix-up keeps its change's key; a second change under one request does not
    # inherit its rounds.
    k1 = land_review.change_key(repo, base, h1)
    check("a change's key names its request and first subject", k1, "req:MSG-1|subject:feat: two")
    check("fix-up commits keep the change's key", land_review.change_key(repo, base, h4), k1)
    h6 = change("x = 7\n", "feat: unrelated\n\nAmux-Request: MSG-1")
    check("a new change citing the same request gets its own key",
          land_review.change_key(repo, h5, h6) != k1, True)

    os.environ["AMUX_LAND_REVIEW_CLAUDE"] = os.path.join(tmp, "no-such-claude")
    out = land_review.run(repo, h4, h5, "quick", "req:MSG-3", "", "HEAD")
    check("a review that could not run says unmeasured, never pass", out["verdict"], "review_unmeasured")



def review_is_retried_once(tmp):
    """A review that could not run is asked once more by the gate itself; a second silence still blocks."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    saved, lg.LOG = lg.LOG, os.path.join(tmp, "retry-land-gate.log")
    try:
        def answers(*seq):
            left, ran = list(seq), []

            def review():
                ran.append(1)
                v = left.pop(0)
                if v == "crash":
                    raise RuntimeError("no login")
                if v == "silent":
                    return {"verdict": "review_unmeasured", "missing_parts": 1, "calls": [{"cost_usd": None}, {"cost_usd": None}], "errors": []}
                return {"verdict": v, "secs": 10, "cost_usd": 1.0, "calls": [v], "errors": [], "open": [], "blocking": []}
            return lg.review_twice(review), len(ran)
        r, n = answers("review_unmeasured", "review_pass")
        check("review: an unmeasured one is asked again, and its answer counts", (r["verdict"], n, r["gate_tries"]), ("review_pass", 2, 2))
        check("review: both tries' time, cost and calls are in the receipt", (r["secs"], r["cost_usd"], len(r["calls"])), (20, 2.0, 2))
        r, n = answers("crash", "review_unmeasured", "review_pass")
        check("review: a second silence is not asked a third time", (r["verdict"], n), ("review_unmeasured", 2))
        r, n = answers("silent", "review_pass")
        check("review: a reviewer asked twice inside it is not asked again here", (r["verdict"], n), ("review_unmeasured", 1))
        check("review: and the receipt says how many tries have no known cost", r["cost_unknown"], 2)
        check("review: and it still blocks the land", r["verdict"] in lg.BLOCKING, True)
        for v in ("review_pass", "review_blocking", "review_capped"):
            check("review: %s is not asked again" % v, answers(v, "review_pass")[1], 1)
    finally:
        lg.LOG = saved


def pool_decides_the_ci_line(tmp):
    """Stage 3 A: in the CI line one land.yml check on the runner pool decides.
    The run is matched by its name "land <id>", its land-verdict artifact is
    read, land_unmeasured is resubmitted at most twice, owner-tier changes stay
    local, and waiting lands are stacked into one check and bisected on red."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo = os.path.join(tmp, "pool-repo")

    def g(*a):
        return subprocess.run(["git", "-C", repo, *a], check=True, capture_output=True, text=True, env=env).stdout.strip()
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    g("remote", "add", "origin", "git@github.com:o/r.git")
    open(os.path.join(repo, "base"), "w").write("b\n")
    g("add", "-A"); g("commit", "-qm", "base")
    base = g("rev-parse", "HEAD")
    heads = {}
    for n in ("a", "b", "c", "d", "c2"):
        g("checkout", "-q", "--detach", base)
        fn = "c" if n == "c2" else n
        open(os.path.join(repo, fn), "w").write(n + "\n")
        g("add", "-A"); g("commit", "-qm", n)
        heads[n] = g("rev-parse", "HEAD")
    g("checkout", "-q", "main")
    saved = {k: getattr(lg, k) for k in ("ci_gh", "ci_push", "LOG", "CI_RUST_POLL_S", "CI_QUEUE_MAX_S", "POOL_WAIT_S")}
    lg.LOG = os.path.join(tmp, "pool-land-gate.log")
    os.environ["AMUX_LAND_CI_DIR"] = os.path.join(tmp, "pool-ci")
    lg.CI_RUST_POLL_S, lg.CI_QUEUE_MAX_S, lg.POOL_WAIT_S = 30, 600, 900
    st = {}

    def reset(verdicts, queued=False, other_name=False):
        st.update(calls=[], pushes=[], verdicts=list(verdicts), runs={}, queued=queued, other=other_name, clock=0.0)

    def fake_gh(args):
        st["calls"].append(args)
        if args[:2] == ["workflow", "run"]:
            f = dict(args[i + 1].split("=", 1) for i, x in enumerate(args) if x == "-f")
            rid = 100 + len(st["runs"])
            st["runs"][rid] = {"id": rid, "head_sha": f["head"], "display_title": "land " + f["id"],
                               "status": "queued" if st["queued"] else "completed",
                               "html_url": "https://github.com/o/r/actions/runs/%d" % rid}
            return 0, "", ""
        if args[0] == "api" and "/workflows/land.yml/runs" in args[1]:
            runs = list(st["runs"].values())
            if st["other"]:   # same sha, another check's name: never this gate's verdict
                runs = [dict(r, id=r["id"] + 1000, display_title="land someone-else") for r in runs] + runs
            return 0, json.dumps({"workflow_runs": runs}), ""
        if args[:2] == ["run", "download"]:
            rid = int(args[2])
            if rid >= 1000:
                return 0, "", ""
            v = st["verdicts"].pop(0) if st["verdicts"] else {"verdict": "land_unmeasured"}
            d = args[args.index("-D") + 1]
            json.dump(dict(v, run_url=st["runs"][rid]["html_url"]), open(os.path.join(d, "land-verdict.json"), "w"))
            return 0, "", ""
        return 0, "", ""

    def fake_push(repo_, refspec):
        st["pushes"].append(refspec)
        return True, ""

    def sleep(s):
        st["clock"] += s
    clock = lambda: st["clock"]
    lg.ci_gh, lg.ci_push = fake_gh, fake_push
    dispatches = lambda: [c for c in st["calls"] if c[:2] == ["workflow", "run"]]
    try:
        reset([{"verdict": "land_pass", "secs": 57, "flaky": [{"leg": "rust", "test": "srv::x"}]}])
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: a land_pass verdict artifact passes", v["verdict"], "pool_pass")
        d = dispatches()[0]
        check("pool: dispatched land.yml on land-ci/<id> with id, base and head",
              (d[2], d[d.index("--ref") + 1], "base=" + base in d, "head=" + heads["a"] in d, "id=" + v["pool_id"] in d),
              ("land.yml", "land-ci/" + v["pool_id"], True, True, True))
        check("pool: the verdict's flaky list is carried", v.get("flaky"), [{"leg": "rust", "test": "srv::x"}])
        check("pool: the ref is pushed and then deleted",
              (st["pushes"][0].endswith(":refs/heads/land-ci/" + v["pool_id"]), st["pushes"][-1]),
              (True, ":refs/heads/land-ci/" + v["pool_id"]))
        # The push checks the runner ran are recorded as run: read as "skipped",
        # every push ran them again here (2026-12-24, over 20 min a push).
        ok = {"push_hooks": {"verdict": "push_hooks_pass", "secs": 9}}
        reset([{"verdict": "land_pass", "legs": ok}])
        side = lg.pool_side(lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock))
        check("pool: the runner's passing push checks reach the receipt",
              (side["push_hooks"]["verdict"], side["push_hooks"].get("measured"), side["rust"]["verdict"]),
              ("push_hooks_pass", True, "rust_skipped"))
        for name, res in (("a runner that says nothing", {"verdict": "pool_pass"}),
                          ("push checks that did not run", {"verdict": "pool_pass", "legs": {"push_hooks": {"verdict": "push_hooks_unmeasured"}}}),
                          ("a failed round", {"verdict": "pool_fail", "legs": ok})):
            check("pool: %s is not a pass of the push checks" % name, lg.pool_side(res)["push_hooks"]["verdict"], "push_hooks_skipped")
        # The hook's own reader, on a receipt holding that leg.
        import importlib.machinery, importlib.util
        ld = importlib.machinery.SourceFileLoader("pre_push_hook", os.path.join(os.path.dirname(os.path.abspath(__file__)), "pre-push"))
        hook = importlib.util.module_from_spec(importlib.util.spec_from_loader("pre_push_hook", ld))
        ld.exec_module(hook)
        rh = tempfile.mkdtemp()
        os.makedirs(os.path.join(rh, "receipts"))
        show = subprocess.run(["git", "-C", repo, "show", heads["a"]], capture_output=True)
        pid = subprocess.run(["git", "patch-id", "--stable"], input=show.stdout, capture_output=True).stdout.decode().split()[0]
        old_home, old_cwd = os.environ.get("AMUX_LAND_GATE_HOME"), os.getcwd()
        os.environ["AMUX_LAND_GATE_HOME"] = rh
        os.chdir(repo)
        try:
            for leg, want in ((side["push_hooks"], True), ({"verdict": "push_hooks_skipped"}, False)):
                with open(os.path.join(rh, "receipts", "r.json"), "w") as f:
                    json.dump({"pass": True, "commit_patch_ids": [pid], "legs": {"push_hooks": leg}}, f)
                check("pool: the push hook reads %s" % leg["verdict"], hook._gate_already_ran([(heads["a"], base, "")]), want)
            # Whether a push has a receipt is asked before any suite runs: on 2026-12-25 one with
            # none ran 387 s of them first, holding main, and then did it all again.
            import io
            asked, real_in = [], sys.stdin
            hook._gate_already_ran = lambda refs: False
            hook._kill_switch_engaged = lambda: None
            # Whose commits these are is another guard's question, asked first; it has its own tests.
            hook._foreign_guard = lambda *a: 0
            for n in ("_spa_gates", "_harness_guard_gate", "_script_tests_gate"):
                setattr(hook, n, lambda refs, n=n: asked.append(n) or 0)
            for refuse, want in ((1, ["receipt"]), (0, ["receipt", "_spa_gates", "_harness_guard_gate", "_script_tests_gate"])):
                asked.clear()
                hook._land_gate_leg = lambda text, refuse=refuse: asked.append("receipt") or refuse
                sys.stdin = io.StringIO("refs/heads/x %s refs/heads/main %s\n" % (heads["a"], base))
                try:
                    rc = hook.main()
                finally:
                    sys.stdin = real_in
                check("hook: %s" % ("a push with no receipt is refused before any suite" if refuse else "one with a receipt runs them all"),
                      (asked, rc != 0 if refuse else True), (want, True))
        finally:
            os.chdir(old_cwd)
            if old_home is None:
                os.environ.pop("AMUX_LAND_GATE_HOME", None)
            else:
                os.environ["AMUX_LAND_GATE_HOME"] = old_home
        reset([{"verdict": "land_fail", "failing": ["rust::srv::y"]}])
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: land_fail fails and names the failing test", (v["verdict"], v.get("failing")), ("pool_fail", ["rust::srv::y"]))
        reset([{"verdict": "land_pass"}], other_name=True)
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: the run is matched on its name, not only the sha",
              (v["verdict"], [c[2] for c in st["calls"] if c[:2] == ["run", "download"]]), ("pool_pass", ["100"]))
        reset([{"verdict": "land_unmeasured"}, {"verdict": "land_unmeasured"}, {"verdict": "land_pass"}])
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: land_unmeasured is resubmitted, and a later pass counts", (v["verdict"], len(dispatches())), ("pool_pass", 3))
        reset([{"verdict": "land_unmeasured"}] * 5)
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: land_unmeasured is never a pass; resubmitted at most twice", (v["verdict"], len(dispatches())),
              ("pool_unmeasured", 3))
        reset([{"verdict": "land_unmeasured", "blocked_by": ["owner"]}] * 3)
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: an owner-tier refusal is not resubmitted", (v["verdict"], len(dispatches())), ("pool_unmeasured", 1))
        green = {"rust": {"verdict": "rust_pass"}, "e2e": {"verdict": "e2e_pass"}, "checks": {"verdict": "checks_none"},
                 "push_hooks": {"verdict": "push_hooks_pass"}, "owner": {"verdict": "owner_unmeasured"}}
        def owner_only(legs, blocked=("owner",)):
            reset([{"verdict": "land_unmeasured", "blocked_by": list(blocked), "legs": legs}] * 3)
            return lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)["verdict"]
        check("pool: every measured leg passed and only the owner question is open: it passes", owner_only(green), "pool_pass")
        check("pool: a leg that did not run is not a pass", owner_only({k: v for k, v in green.items() if k != "push_hooks"}), "pool_unmeasured")
        check("pool: an unmeasured leg is not a pass", owner_only(dict(green, rust={"verdict": "rust_unmeasured"})), "pool_unmeasured")
        check("pool: a second blocker is not a pass", owner_only(green, ("owner", "revert")), "pool_unmeasured")
        reset([], queued=True)
        v = lg.pool_check(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("pool: a check queued past its bound falls back to the rust.yml legs", v["verdict"], "pool_fallback")
        check("pool: each check is logged", "verdict=land_pool_check result=pass" in open(lg.LOG).read(), True)
        check("pool: its red verdicts block the land", ("pool_fail" in lg.BLOCKING, "pool_unmeasured" in lg.BLOCKING), (True, True))

        # Which gates use the pool.
        os.environ["AMUX_LAND_GATE_WEIGHT"] = "ci"
        tiers = lg.parse_tiers("[owner]\nscripts/land_gate.py\n")
        check("pool: no land.yml on origin/main keeps the rust.yml legs", lg.pool_reason(repo, tiers, ["a"]), "")
        os.makedirs(os.path.join(repo, ".github", "workflows"))
        open(os.path.join(repo, ".github", "workflows", "land.yml"), "w").write("name: land\n")
        g("add", "-A"); g("commit", "-qm", "land.yml")
        g("update-ref", "refs/remotes/origin/main", "HEAD")
        check("pool: a CI-line land with land.yml on main goes to the pool", lg.pool_reason(repo, tiers, ["a"]), "ci_line")
        check("pool: an owner-tier change stays local", lg.pool_reason(repo, tiers, ["scripts/land_gate.py"]), "")
        for said, where in (("owner_pending", ""), ("owner_unmeasured", ""), ("owner_approved", "ci_line"), ("owner_not_required", "ci_line")):
            check("pool: an owner-tier change whose own owner leg says %s" % said,
                  lg.pool_reason(repo, tiers, ["scripts/land_gate.py"], {"verdict": said}), where)
        check("pool: the gate's own owner leg still blocks a land by itself", {"owner_pending", "owner_unmeasured"} <= set(lg.BLOCKING), True)
        os.environ["AMUX_LAND_GATE_WEIGHT"] = "build"
        check("pool: outside the CI line the pool is not used", lg.pool_reason(repo, tiers, ["a"]), "")
        os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)

        # The number of runners can change while lands wait.
        rf = os.path.join(lg.pool_queue_dir(), "runners")
        for text, want in ((None, lg.POOL_RUNNERS), ("6\n", 6), ("0", lg.POOL_RUNNERS), ("many", lg.POOL_RUNNERS), ("999", lg.POOL_RUNNERS)):
            if text is not None:
                open(rf, "w").write(text)
            check("pool: the runner count file says %r" % text, lg.pool_runners(), want)
        os.remove(rf)

        # One check per land: a free runner takes the oldest waiting land, and nobody waits on another's red.
        od = os.path.join(lg.pool_queue_dir(), "one")
        os.makedirs(od, exist_ok=True)

        def one_req(n, **kw):
            json.dump(dict({"pid": os.getpid(), "lane": n, "at": 0}, **kw), open(os.path.join(od, n), "w"))
        for n in ("1-a", "2-b", "3-c"):
            one_req(n)
        check("one: with two runners the third land waits, and says why", [lg.pool_claim(n, 2)[0] for n in ("3-c", "2-b", "1-a")], [False, True, True])
        check("one: a full pool names its place and its load", lg.pool_claim("3-c", 2), (False, 1, "2 of 2 runners in use"))
        one_req("0-dead", pid=999999, claimed=1)
        os.remove(os.path.join(od, "1-a"))
        check("one: a runner claimed by a gate that died goes to the next land", (lg.pool_claim("3-c", 2)[0], os.path.exists(os.path.join(od, "0-dead"))), (True, False))
        for n in os.listdir(od):
            os.remove(os.path.join(od, n)) if not n.startswith(".") else None
        # Eight gates in eight processes race for three runners: never more than three at once, each runs once.
        code = ("import sys,time,os;sys.path.insert(0,%r);import land_gate as lg\n"
                "def ck(r,b,c,**k):\n open(os.environ['EV'],'a').write('+\\n');time.sleep(0.4);open(os.environ['EV'],'a').write('-\\n');return {'verdict':'pool_fail' if c.startswith('0') else 'pool_pass'}\n"
                "lg.POOL_RUNNERS=3;lg.CI_RUST_POLL_S=0.05\n"
                "print(lg.pool_one('.','b',sys.argv[1]*12,check=ck)['verdict'])") % os.path.dirname(os.path.abspath(lg.__file__))
        ev = os.path.join(od, ".events")
        ps = [subprocess.Popen([sys.executable, "-c", code, str(i)], stdout=subprocess.PIPE, text=True, env=dict(os.environ, EV=ev)) for i in range(8)]
        outs = [p.communicate(timeout=60)[0].strip().split("\n")[-1] for p in ps]   # a waiting land says its place first
        now = peak = 0
        for l in open(ev).read().split():
            now += 1 if l == "+" else -1
            peak = max(peak, now)
        check("one: eight lands race for three runners, all answered, one red blocks nobody", (outs.count("pool_fail"), outs.count("pool_pass"), peak <= 3, peak >= 2), (1, 7, True, True))
        check("one: nothing is left claimed", [n for n in os.listdir(od) if not n.startswith(".")], [])
        reset([{"verdict": "land_pass"}])
        v = lg.pool_leg(repo, base, heads["a"], sleep=sleep, clock=clock)
        check("one: a land runs its own check by default", (v["verdict"], v["batch"], len(dispatches())), ("pool_pass", 1, 1))
        # A gate that is gone leaves no run behind it.
        gone = []
        real_gh = lg.ci_gh
        lg.ci_gh = lambda args: (gone.append(args), (0, "", ""))[1]
        pd = lg.ci_poll_dir()
        json.dump({"run": {"id": 77, "status": "in_progress"}}, open(os.path.join(pd, "state", "land-ci_gone.json"), "w"))
        lg.pool_cancel({"ref": "land-ci/gone", "slug": "o/r", "name": "land gone"}, "gate_gone")
        json.dump({"run": {"id": 78, "status": "completed"}}, open(os.path.join(pd, "state", "land-ci_gone.json"), "w"))
        lg.pool_cancel({"ref": "land-ci/gone", "slug": "o/r", "name": "land gone"}, "gate_gone")
        lg.ci_gh = real_gh
        os.remove(os.path.join(pd, "state", "land-ci_gone.json"))
        check("one: a dead gate's running check is cancelled, a finished one is left", gone, [["run", "cancel", "77", "--repo", "o/r"]])
        lg.POOL_ONE = False   # the batch round, still there behind AMUX_LAND_GATE_POOL_ONE=0
        # Batching: one check for every waiting land, bisect on red.
        lg.POOL_PARALLEL = 1   # the serial search first; two runners at once below
        probes, told = [], []   # told: whose result was out when each probe began

        def fake_check(repo_, base_, head, **kw):
            files = g("ls-tree", "--name-only", head).split()
            probes.append(sorted(f for f in files if f in "abcd"))
            red = "c" in files and st.get("c_red")
            told.append([n for n in "abcd" if os.path.exists(os.path.join(qd, "res", n))])
            return {"verdict": "pool_fail" if red else "pool_pass", "run_url": "u/%d" % len(probes)}
        qd = lg.pool_queue_dir()

        def file_req(name):
            json.dump({"base": base, "head": heads[name], "pid": os.getpid(), "at": 0}, open(os.path.join(qd, "req", name), "w"))

        def res(name):
            p_ = os.path.join(qd, "res", name)
            return (json.load(open(p_)) or {}).get("verdict") if os.path.exists(p_) else None
        for n in ("a", "b", "c", "d"):
            file_req(n)
        lg.pool_round(repo, fake_check)
        check("batch: four waiting lands share one check", (len(probes), probes[0]), (1, ["a", "b", "c", "d"]))
        check("batch: a green stack passes every member", [res(n) for n in "abcd"], ["pool_pass"] * 4)
        for n in "abcd":
            os.remove(os.path.join(qd, "res", n))
        probes.clear(); told.clear()
        st["c_red"] = True
        for n in ("a", "b", "c", "d"):
            file_req(n)
        lg.pool_round(repo, fake_check)
        check("batch: a red stack is bisected over its prefixes", probes, [["a", "b", "c", "d"], ["a", "b"], ["a", "b", "c"]])
        check("batch: a green prefix hears at once, not after the search for the red", told, [[], [], ["a", "b"]])
        check("batch: members before the red one pass, the red one fails, the rest wait",
              [res(n) for n in "abcd"], ["pool_pass", "pool_pass", "pool_fail", None])
        check("batch: the waiting member is still queued", os.path.exists(os.path.join(qd, "req", "d")), True)
        probes.clear()
        lg.pool_round(repo, fake_check)
        check("batch: next round checks it alone", (probes, res("d")), ([["d"]], "pool_pass"))
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        # Two runners: the tip and a split point go out together, then two splits a wave.
        lg.POOL_PARALLEL = 2
        check("parallel: split points cover the range", (lg.pool_points(0, 3, 1), lg.pool_points(0, 9, 2), lg.pool_points(2, 3, 2)),
              ([1], [3, 6], [2]))
        import threading
        live, peak, gate_ = [0], [0], threading.Lock()

        def slow_check(repo_, base_, head, **kw):
            with gate_:
                live[0] += 1
                peak[0] = max(peak[0], live[0])
            time.sleep(0.05)
            try:
                return fake_check(repo_, base_, head, **kw)
            finally:
                with gate_:
                    live[0] -= 1
        probes.clear()
        for n in ("a", "b", "c", "d"):
            file_req(n)
        lg.pool_round(repo, slow_check)
        check("parallel: a red stack's first wave checks the tip and a split point at once",
              (sorted(map(tuple, probes[:2])), peak[0]), ([("a", "b"), ("a", "b", "c", "d")], 2))
        check("parallel: the red member is found in two waves, not three",
              ([res(n) for n in "abcd"], len(probes), "waves=2 parallel=2" in open(lg.LOG).read()),
              (["pool_pass", "pool_pass", "pool_fail", None], 3, True))
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        os.remove(os.path.join(qd, "req", "d"))
        st["c_red"] = False
        probes.clear()

        def flaky_split(repo_, base_, head, **kw):
            files = g("ls-tree", "--name-only", head).split()
            probes.append(sorted(f for f in files if f in "abcd"))
            return {"verdict": "pool_pass" if "d" in files else "pool_fail"}
        for n in ("a", "b", "c", "d"):
            file_req(n)
        lg.pool_round(repo, flaky_split)
        check("parallel: a green tip clears the stack even when its split point read red",
              ([res(n) for n in "abcd"], len(probes)), (["pool_pass"] * 4, 2))
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        for n in ("a", "b", "c", "d"):
            file_req(n)
        lg.pool_round(repo, lambda *a_, **k_: {"verdict": "pool_fallback", "why": "no runner"})
        check("parallel: a tip and split point that both get no run still decide the stack, not loop",
              [res(n) for n in "abcd"], ["pool_fallback"] * 4)
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        st["c_red"] = True
        lg.POOL_PARALLEL = 1
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        st["c_red"] = False
        probes.clear()
        file_req("c"); file_req("c2")
        lg.pool_round(repo, fake_check)
        check("batch: a land that does not merge onto the stack waits for its own round",
              (res("c"), res("c2"), os.path.exists(os.path.join(qd, "req", "c2"))), ("pool_pass", None, True))
        check("batch: each round is logged", "verdict=land_pool_round batch=1 left_out=1" in open(lg.LOG).read(), True)
        os.remove(os.path.join(qd, "req", "c2"))
        os.remove(os.path.join(qd, "res", "c"))
        json.dump({"base": base, "head": heads["a"], "pid": 999999, "at": 0}, open(os.path.join(qd, "req", "gone"), "w"))
        probes.clear()
        lg.pool_round(repo, fake_check)
        check("batch: a request whose gate has ended is dropped unchecked",
              (probes, os.path.exists(os.path.join(qd, "req", "gone"))), ([], False))
        # Across bases: a request composed on an older main rides the newer base's round
        # (12-24: 14 requests on 11 bases ran one check each, about 5 h on one runner).
        g("checkout", "-q", "--detach", base)
        open(os.path.join(repo, "e"), "w").write("main moved\n")
        g("add", "-A"); g("commit", "-qm", "main moved")
        newer = g("rev-parse", "HEAD")
        open(os.path.join(repo, "b"), "w").write("b\n")
        g("add", "-A"); g("commit", "-qm", "b on the newer main")
        b_new = g("rev-parse", "HEAD")
        g("checkout", "-q", "main")
        json.dump({"base": base, "head": heads["a"], "pid": os.getpid(), "at": 0}, open(os.path.join(qd, "req", "1-old"), "w"))
        json.dump({"base": newer, "head": b_new, "pid": os.getpid(), "at": 0}, open(os.path.join(qd, "req", "2-new"), "w"))
        seen = []
        real = fake_check

        def on_base(repo_, base_, head, **kw):
            seen.append(base_)
            return real(repo_, base_, head, **kw)
        probes.clear()
        lg.pool_round(repo, on_base)
        check("batch: requests on an older and a newer main share one check, on the newer base",
              (len(probes), probes[0], seen, res("1-old"), res("2-new")), (1, ["a", "b"], [newer], "pool_pass", "pool_pass"))
        check("batch: the older request's change is replayed, not main's move undone",
              "e" in g("ls-tree", "--name-only", lg.pool_stack(repo, newer, [(heads["a"], base)])[0][0][1]).split(), True)
        for n in os.listdir(os.path.join(qd, "res")):
            os.remove(os.path.join(qd, "res", n))
        probes.clear()
        v = lg.pool_leg(repo, base, heads["b"], sleep=sleep, clock=clock, check=fake_check)
        check("batch: a gate files its request, leads the round and gets its verdict", (v["verdict"], probes), ("pool_pass", [["b"]]))
        check("batch: and leaves nothing queued", (os.listdir(os.path.join(qd, "req")), os.listdir(os.path.join(qd, "res"))), ([], []))

        # A [deep] change: the stack commit squashes it, so it must carry the
        # change's own Revert: lines, and only when every such commit has one.
        dtiers = lg.parse_tiers("[deep]\ndeep\n")
        made = {}
        for n, trailer in (("with", "\n\nRevert: git revert this"), ("without", "")):
            g("checkout", "-q", "--detach", base)
            open(os.path.join(repo, "deep"), "w").write(n + "\n")
            g("add", "-A"); g("commit", "-qm", "deep " + n + trailer)
            made[n] = g("rev-parse", "HEAD")
        g("checkout", "-q", "main")
        chain, _ = lg.pool_stack(repo, base, [made["with"]], dtiers)
        check("batch: a [deep] change with its Revert: trailer passes the pool's revert check",
              lg.revert_leg(repo, base, chain[0][1], dtiers)["verdict"], "revert_ok")
        chain, _ = lg.pool_stack(repo, base, [made["without"]], dtiers)
        check("batch: a [deep] change without one is still refused",
              lg.revert_leg(repo, base, chain[0][1], dtiers)["verdict"], "revert_missing")
    finally:
        os.environ.pop("AMUX_LAND_GATE_WEIGHT", None)
        os.environ.pop("AMUX_LAND_CI_DIR", None)
        for k, val in saved.items():
            setattr(lg, k, val)


def the_gate_drops_its_test_programs(tmp):
    """The last gate out deletes the integration-test programs it built, and
    nothing another gate or the next build needs (disk RCA 20261224-011821)."""
    import fcntl
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate
    log_was, land_gate.LOG = land_gate.LOG, os.path.join(tmp, "programs.log")
    root = os.path.join(tmp, "programs")
    tree, target = os.path.join(root, "tree"), os.path.join(root, "target")
    deps = os.path.join(target, "debug", "deps")
    os.makedirs(os.path.join(tree, "crates", "srv", "tests")); os.makedirs(deps)
    for t in ("board_api", "e2e-flow"):
        open(os.path.join(tree, "crates", "srv", "tests", t + ".rs"), "w").close()
    h = "-0123456789abcdef"

    def fill():
        for n in ("board_api" + h, "e2e_flow" + h, "srv" + h, "other" + h, "board_api" + h + ".d", "libsrv" + h + ".rlib", "server" + h):
            open(os.path.join(deps, n), "w").write("x" * 9000)
        if not os.path.exists(os.path.join(target, "debug", "server")):
            os.link(os.path.join(deps, "server" + h), os.path.join(target, "debug", "server"))
    had = {k: os.environ.get(k) for k in ("AMUX_LAND_GATE_TARGET", "AMUX_LAND_GATE_KEEP_PROGRAMS")}
    os.environ["AMUX_LAND_GATE_TARGET"] = target
    os.environ.pop("AMUX_LAND_GATE_KEEP_PROGRAMS", None)
    here = lambda: sorted(n.split("-")[0] for n in os.listdir(deps) if "." not in n)
    try:
        fill()
        first, second = land_gate.gate_target_user(), land_gate.gate_target_user()
        check("programs: kept while another gate uses the folder",
              (land_gate.drop_test_programs(first, tree), here()), (None, ["board_api", "e2e_flow", "other", "server", "srv"]))
        check("programs: the last gate out drops the integration tests, and only those",
              (land_gate.drop_test_programs(second, tree), here()), (2, ["other", "server", "srv"]))
        check("programs: libraries and dep files stay",
              all(os.path.exists(os.path.join(deps, n)) for n in ("libsrv" + h + ".rlib", "board_api" + h + ".d")), True)
        fill()
        with open(os.path.join(target, "debug", ".cargo-lock"), "a") as c:
            fcntl.flock(c, fcntl.LOCK_EX)
            check("programs: kept while a build holds the folder", land_gate.drop_test_programs(land_gate.gate_target_user(), tree), None)
        run = os.path.join(deps, "board_api" + h)
        # A script: macOS kills a copied system program as it starts.
        os.remove(run); open(run, "w").write("#!/bin/sh\nsleep 60\n:\n"); os.chmod(run, 0o755)
        p_ = subprocess.Popen([run])
        try:
            time.sleep(0.5)
            check("programs: the running one is alive, so the next check means something", p_.poll(), None)
            check("programs: kept while one of them runs", land_gate.drop_test_programs(land_gate.gate_target_user(), tree), None)
        finally:
            p_.kill(); p_.wait()
        os.environ["AMUX_LAND_GATE_KEEP_PROGRAMS"] = "1"
        check("programs: AMUX_LAND_GATE_KEEP_PROGRAMS=1 keeps them", land_gate.drop_test_programs(land_gate.gate_target_user(), tree), None)
        with open(os.path.join(target, ".amux-gate-users"), "a") as f_:
            try:
                fcntl.flock(f_, fcntl.LOCK_EX | fcntl.LOCK_NB)
                freed = True
            except OSError:
                freed = False
        check("programs: and it lets go of the folder", freed, True)
        os.environ.pop("AMUX_LAND_GATE_KEEP_PROGRAMS")
        check("programs: and it is logged", "verdict=land_gate_programs_dropped n=2" in open(land_gate.LOG).read(), True)
    finally:
        land_gate.LOG = log_was
        for k, v in had.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def a_runner_pass_outlives_a_silent_review(tmp):
    """The runners passed and only the review gave no answer: the lane's next gate takes that pass, for the
    same lines, by the same rules, on the same main or one that moved beside it, for some hours."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    d = os.path.join(tmp, "kept")
    repo, home = os.path.join(d, "r"), os.path.join(d, "home")
    os.makedirs(repo), os.makedirs(home)
    saved = lg.HOME, lg.LOG, lg.POOL_REUSE_H, os.environ.get("AMUX_SESSION")
    lg.HOME, lg.LOG, os.environ["AMUX_SESSION"] = home, os.path.join(d, "log"), "lane-a"
    git = lambda *a: subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, capture_output=True, text=True).stdout.strip()
    conf, now = {"globs": [], "inputs": [], "cmds": []}, time.time()

    def put(name, text):
        os.makedirs(os.path.dirname(os.path.join(repo, name)), exist_ok=True)
        with open(os.path.join(repo, name), "w") as f:
            f.write(text)
        git("add", "-A"), git("commit", "-qm", name)
        return git("rev-parse", "HEAD")
    body = ["l%d" % i for i in range(1, 12)]
    text = lambda **k: "\n".join(k.get(l, l) for l in body) + "\n"
    try:
        git("init", "-q", "-b", "main")
        put("scripts/land_gate.py", "rules 1\n")
        main = put("f", text())
        mine = put("f", text(l6="    mine"))

        def receipt(**change):
            cp = lg.commit_patch_ids(repo, main, mine)
            rec = {"patch_id": "p", "commit_patch_ids": sorted(cp.values()), "head": mine, "main": main, "lane": "lane-a", "at": now,
                   "pass": False, "blocked_by": ["review"], "rules": lg.gate_rules(repo, main), "lines": lg.change_lines(repo, cp, conf),
                   "legs": {"pool": {"verdict": "pool_pass", "measured_at": now - 60, "run_url": "u", "legs": {"push_hooks": {"verdict": "push_hooks_pass"}}},
                            "review": {"verdict": "review_unmeasured"}}}
            for k, v in change.items():
                leg, _, field = k.partition("__")
                if field:
                    rec["legs"][leg][field] = v
                else:
                    rec[k] = v
            lg.write_receipt(rec)

        def asked(on, head):
            open(lg.LOG, "w").close()
            got = lg.kept_pool_pass(repo, on, lg.commit_patch_ids(repo, on, head), conf, now)
            m = re.search(r"result=(\S+) why=(\S+)", open(lg.LOG).read())
            return bool(got), m.group(2) if m else ""
        receipt()
        check("kept pass: the same commits on the same main", asked(main, mine), (True, "same_main"))
        kept = lg.kept_pool_pass(repo, main, lg.commit_patch_ids(repo, main, mine), conf, now)
        check("  its age still counts from the run", kept["measured_at"], now - 60)
        check("  and its push checks are the runner's", lg.pool_side(kept)["push_hooks"]["verdict"], "push_hooks_pass")
        for name, change, why in (
                ("a failed run", {"pool__verdict": "pool_fail"}, "not_a_pass"),
                ("a run with a part missing", {"pool__verdict": "pool_unmeasured"}, "not_a_pass"),
                ("a gate something else blocked too", {"blocked_by": ["revert", "review"]}, "more_than_the_review_was_missing"),
                ("a review that found something", {"review__verdict": "review_blocking"}, "more_than_the_review_was_missing"),
                ("a run past its hours", {"pool__measured_at": now - 4 * 3600 - 1}, "too_old"),
                ("a run nobody dated", {"pool__measured_at": None}, "too_old"),
                ("a receipt that names no rules", {"rules": ""}, "gate_rules_changed"),
                ("another lane's", {"lane": "lane-b"}, "")):
            receipt(**change)
            check("kept pass: not from " + name, asked(main, mine), (False, why))
        receipt()
        lg.POOL_REUSE_H = 0
        check("kept pass: 0 hours turns it off", asked(main, mine), (False, ""))
        lg.POOL_REUSE_H = saved[2]
        more = put("g", "one more\n")
        check("kept pass: not for a commit more", asked(main, more), (False, "other_lines"))
        git("checkout", "-q", "--detach", main)
        spaced = put("f", text(l6="  mine"))
        check("  the patch-id is blind to an indentation", *[list(lg.commit_patch_ids(repo, main, c).values()) for c in (spaced, mine)])
        receipt(lines=lg.change_lines(repo, [mine], conf) + ["x"])
        check("kept pass: not for fewer commits", asked(main, mine), (False, "other_lines"))
        both = put("g", "one more\n")
        receipt(lines=lg.change_lines(repo, [mine, both], conf))
        check("kept pass: not for another indentation", asked(main, both), (False, "other_lines"))
        receipt()
        # Main moves: far from the edit, then beside it, then in the gate's own rules.
        for name, edit, noted, want in (
                ("elsewhere", {"l1": "far"}, False, (True, "main_moved_beside_it")),
                ("beside it, and nobody recorded the replay", {"l4": "near"}, False, (False, "main_changed_around_it")),
                ("beside it, in a replay amux land recorded", {"l4": "near"}, True, (True, "main_moved_beside_it"))):
            git("checkout", "-q", "--detach", main)
            on = put("f", text(**edit))
            git("cherry-pick", mine)
            new = git("rev-parse", "HEAD")
            with open(os.path.join(home, "replays"), "w") as f:
                f.write("%s %s %d\n" % (new, mine, now) if noted else "")
            check("kept pass: main moved " + name, asked(on, new), want)
        git("checkout", "-q", "--detach", main)
        on = put("scripts/land_gate.py", "rules 2\n")
        git("cherry-pick", mine)
        check("kept pass: not under other gate rules", asked(on, git("rev-parse", "HEAD")), (False, "gate_rules_changed"))
    finally:
        lg.HOME, lg.LOG, lg.POOL_REUSE_H = saved[:3]
        os.environ.pop("AMUX_SESSION") if saved[3] is None else os.environ.update(AMUX_SESSION=saved[3])


def compose_replays_like_rebase(tmp):
    """Stage 3 B: a commit already on main under another sha is dropped, as
    amux land's own rebase drops it, so a stale base is no refusal; a real
    conflict still refuses and names its files."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import land_gate as lg
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo = os.path.join(tmp, "compose-repo")

    def g(*a, cwd=None):
        return subprocess.run(["git", "-C", cwd or repo, *a], check=True, capture_output=True, text=True, env=env).stdout.strip()

    def commit(name, text, msg):
        open(os.path.join(repo, name), "w").write(text)
        g("add", "-A"); g("commit", "-qm", msg)
        return g("rev-parse", "HEAD")
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    # compose() replays with git's own identity, and a CI runner has none.
    g("config", "user.name", "t"); g("config", "user.email", "t@t")
    base = commit("f", "1\n", "base")
    commit("f", "2\n", "X landed by a batch")      # X' on main
    main = commit("f", "3\n", "W after it")         # and a later change to the same line
    g("checkout", "-q", "--detach", base)
    commit("f", "2\n", "X")                         # the worker's X, under another sha
    head = commit("g", "y\n", "Y")
    g("checkout", "-q", "--detach", base)
    bad = commit("f", "9\n", "V")
    g("checkout", "-q", "main")
    saved = lg.LOG
    lg.LOG = os.path.join(tmp, "compose-land-gate.log")
    tree = os.path.join(tmp, "compose-tree")
    try:
        c = lg.compose(repo, tree, base, head, main)
        check("compose: a commit already on main is dropped, as a rebase drops it",
              (g("show", c + ":f"), g("show", c + ":g"), g("rev-list", "--count", main + ".." + c)), ("3", "y", "1"))
        check("compose: the drop is logged", "verdict=land_gate_compose_dropped_upstream dropped=1 kept=1" in open(lg.LOG).read(), True)
        try:
            lg.compose(repo, tree, base, bad, main)
            got = "composed"
        except RuntimeError as e:
            got = "conflicts with origin/main" in str(e) and " in f;" in str(e)
        check("compose: a real conflict still refuses and names the file", got, True)
        check("compose: the conflict is logged", "verdict=land_gate_compose_conflict files=f" in open(lg.LOG).read(), True)
        check("compose: the tree is left clean after a conflict", g("status", "--porcelain", cwd=tree), "")
    finally:
        lg.LOG = saved


def compose_survives_a_killed_gate(tmp):
    """A gate killed while it replays several commits leaves a half-done
    cherry-pick in its checkout. The next gate there clears it, and never calls
    it a conflict of the change (2026-12-25, 13 commits that rebase cleanly)."""
    sys.path.insert(0, os.path.join(ROOT, "scripts"))
    import signal
    import land_gate as lg
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo, trees, mark = (os.path.join(tmp, n) for n in ("killed-repo", "killed-trees", "killed-mark"))

    def g(*a, cwd=None, ok=True):
        return subprocess.run(["git", "-C", cwd or repo, *a], check=ok, capture_output=True, text=True, env=env).stdout.strip()

    def commit(name, text, msg):
        open(os.path.join(repo, name), "w").write(text)
        g("add", "-A"); g("commit", "-qm", msg)
        return g("rev-parse", "HEAD")
    subprocess.run(["git", "init", "-q", "-b", "main", repo], check=True)
    g("config", "user.name", "t"); g("config", "user.email", "t@t")
    # A merge of `f` waits here while `mark` exists, so the kill lands inside the replay.
    g("config", "merge.slow.driver", "if [ -e '%s' ]; then ps -o args= -p $PPID > '%s'; sleep 60; fi; git merge-file %%A %%O %%B" % (mark, mark))
    open(os.path.join(repo, ".gitattributes"), "w").write("f merge=slow\n")
    body = ["line %d" % i for i in range(20)]
    # `gen` is rendered from src/, so two changes conflict in it and the replay goes on (--continue).
    os.makedirs(os.path.join(repo, "src")); os.makedirs(os.path.join(repo, ".amux"))
    open(os.path.join(repo, ".amux", "land.conf"), "w").write(
        "[amux]\n\tlandRegenerable = gen\n\tlandRegenerateInput = src\n\tlandRegenerate = cat src/* > gen\n")
    for n in ("src/a", "gen"):
        open(os.path.join(repo, n), "w").write("a\n")
    base = commit("f", "\n".join(body) + "\n", "base")
    open(os.path.join(repo, "src", "m"), "w").write("m\n"); open(os.path.join(repo, "gen"), "w").write("a\nm\n")
    main_ = commit("f", "\n".join(["top"] + body[1:]) + "\n", "main moves the top of f")
    g("checkout", "-q", "--detach", base)
    commit("g", "1\n", "one")
    commit("f", "\n".join(body[:-1] + ["end"]) + "\n", "two")
    head = commit("h", "3\n", "three")
    # The same, after a commit of its own to the generated file and one that is that file alone.
    g("checkout", "-q", "--detach", base)
    open(os.path.join(repo, "src", "b"), "w").write("b\n"); commit("gen", "a\nb\n", "generated")
    empty_last = commit("gen", "a\nb \n", "generated, and nothing else")
    g("cherry-pick", "%s..%s" % (base, head))
    regen = g("rev-parse", "HEAD")
    g("checkout", "-q", "main")
    gate = lambda head: ("import sys; sys.path.insert(0, %r); import land_gate as lg; lg.LOG = %r; n = lg.claim_tree('k'); "
            "lg.compose(%r, lg.gate_tree(n), %r, %r, %r)" % (
                os.path.join(ROOT, "scripts"), os.path.join(tmp, "killed.log"), repo, base, head, main_))

    def kill_mid_compose(whole_group, sig=signal.SIGKILL, head=head):
        open(mark, "w").close()
        p = subprocess.Popen([sys.executable, "-c", gate(head)], env=dict(env, AMUX_LAND_GATE_TREES=trees), start_new_session=True,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(600):
            if os.path.exists(mark) and os.path.getsize(mark):
                break
            time.sleep(0.1)
        (os.killpg if whole_group else os.kill)(p.pid, sig)
        p.wait()
        # The gate's gits hold its claim too, and wait() is for the gate alone: until the
        # last of the group is gone the checkout is rightly taken (main's CI, 2026-12-26).
        for _ in range(100 if whole_group else 0):
            try:
                os.killpg(p.pid, 0)
            except (ProcessLookupError, PermissionError):
                break
            time.sleep(0.1)
        return p.pid
    saved = lg.LOG, os.environ.get("AMUX_LAND_GATE_TREES"), list(lg._held)
    lg.LOG = os.path.join(tmp, "killed.log")
    os.environ["AMUX_LAND_GATE_TREES"] = trees
    want = ("top", "end", "1", "3")

    def composed(tree, head=head, more=()):
        try:
            c = lg.compose(repo, tree, base, head, main_)
        except RuntimeError as e:
            return str(e)[:200]
        f = g("show", c + ":f").splitlines()
        return f[0], f[-1], g("show", c + ":g"), g("show", c + ":h"), *(g("show", c + ":" + n) for n in more)
    try:
        # A TERM lets git remove its lock files; a KILL leaves them, and the reset itself then fails.
        for name, sig in (("term", signal.SIGTERM), ("kill", signal.SIGKILL)):
            kill_mid_compose(True, sig)
            os.unlink(mark)
            tree = lg.gate_tree("k")
            gd = g("rev-parse", "--absolute-git-dir", cwd=tree)
            check("compose cut by %s: the half-done cherry-pick is really there" % name, os.path.isdir(os.path.join(gd, "sequencer")), True)
            check("compose cut by %s: its checkout is free again" % name, lg.claim_tree("k"), "k")
            check("compose cut by %s: the next gate there composes the whole change" % name, composed(tree), want)
            said = open(lg.LOG).read() if os.path.exists(lg.LOG) else ""
            check("compose cut by %s: what it cleared is logged, and no conflict" % name,
                  ("verdict=land_gate_compose_cleared" in said, "land_gate_compose_conflict" in said), (True, False))
            while len(lg._held) > len(saved[2]):
                lg._held.pop().close()
        # Killed in a --continue, after a conflict in a generated file was settled.
        kill_mid_compose(True, head=regen)
        check("compose cut in a --continue: that is where it was", "cherry-pick --continue" in open(mark).read(), True)
        os.unlink(mark)
        tree = lg.gate_tree("k")
        gd = g("rev-parse", "--absolute-git-dir", cwd=tree)
        check("compose cut in a --continue: the half-done cherry-pick is really there", os.path.isdir(os.path.join(gd, "sequencer")), True)
        check("compose cut in a --continue: its checkout is free again", lg.claim_tree("k"), "k")
        check("compose cut in a --continue: the next gate composes it all and renders the file",
              composed(tree, regen, ("gen",)), want + ("a\nb\nm",))
        check("compose cut in a --continue: no conflict is logged", "land_gate_compose_conflict" in open(lg.LOG).read(), False)
        while len(lg._held) > len(saved[2]):
            lg._held.pop().close()
        c = lg.compose(repo, lg.gate_tree("k"), base, empty_last, main_)
        check("a last commit left empty by the settled file ends the replay, with every commit in it",
              (g("rev-list", "--count", main_ + ".." + c + "~1"), g("show", c + ":src/b"), g("show", c + ":gen")), ("2", "b", "a\nb\nm"))
        # And that git keeps the checkout as well when only its gate dies.
        pid = kill_mid_compose(False, head=regen)
        check("killed gate, live --continue: the next gate takes another checkout",
              ("cherry-pick --continue" in open(mark).read(), lg.claim_tree("k")), (True, "k-2"))
        os.unlink(mark)
        os.killpg(pid, signal.SIGKILL)
        while len(lg._held) > len(saved[2]):
            lg._held.pop().close()
        for _ in range(100):  # the kill takes a moment to give the claim back
            if lg.claim_tree("k") == "k":
                break
            lg._held.pop().close(); time.sleep(0.1)
        while len(lg._held) > len(saved[2]):
            lg._held.pop().close()
        # Only the gate dies; its git goes on. The checkout is still that git's.
        pid = kill_mid_compose(False)
        check("killed gate, live cherry-pick: the next gate takes another checkout", lg.claim_tree("k"), "k-2")
        os.unlink(mark)
        check("killed gate, live cherry-pick: and composes the whole change there", composed(lg.gate_tree("k-2")), want)
        os.killpg(pid, signal.SIGKILL)
        # A replay git refuses to start is the gate's trouble, never the change's.
        real, lg.clear_unfinished = lg.clear_unfinished, lambda tree: []
        try:
            os.makedirs(os.path.join(g("rev-parse", "--absolute-git-dir", cwd=lg.gate_tree("k-2")), "sequencer"))
            got = composed(lg.gate_tree("k-2"))
        finally:
            lg.clear_unfinished = real
        check("an unfinished cherry-pick is never reported as a conflict of the change",
              ("conflicts with" in got, "says nothing about the change" in got), (False, True))
    finally:
        while len(lg._held) > len(saved[2]):
            lg._held.pop().close()
        lg.LOG = saved[0]
        os.environ.pop("AMUX_LAND_GATE_TREES") if saved[1] is None else os.environ.update(AMUX_LAND_GATE_TREES=saved[1])


if __name__ == "__main__":
    sys.exit(main())

