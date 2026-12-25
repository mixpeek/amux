#!/usr/bin/env bash
# The land runner refuses every job but a dispatched land.yml, and its verdict never reads a
# missing or unmeasured answer as a pass.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
fail=0 n=0
hook() { # want-exit event repo workflow_ref
  local got=0; n=$((n+1))
  GITHUB_EVENT_NAME=$2 GITHUB_REPOSITORY=$3 GITHUB_WORKFLOW_REF=$4 bash scripts/land-runner/job-started.sh >/dev/null 2>&1 || got=$?
  [ "$got" = "$1" ] || { echo "FAIL hook event=$2 repo=$3 ref=$4: exit $got, want $1"; fail=1; }
}
L=mixpeek/amux/.github/workflows
hook 0 workflow_dispatch mixpeek/amux "$L/land.yml@refs/heads/land-ci/abc-1"
hook 0 workflow_dispatch mixpeek/amux "$L/land.yml@refs/heads/main"
hook 1 pull_request mixpeek/amux "$L/land.yml@refs/pull/9/merge"
hook 1 pull_request mixpeek/amux "$L/evil.yml@refs/pull/9/merge"
hook 1 pull_request_target mixpeek/amux "$L/land.yml@refs/heads/main"
hook 1 workflow_dispatch mixpeek/amux "$L/other.yml@refs/heads/main"
hook 1 workflow_dispatch stranger/amux "stranger/amux/.github/workflows/land.yml@refs/heads/main"
hook 1 push mixpeek/amux "$L/land.yml@refs/heads/main"
hook 1 "" "" ""
bash -n scripts/land-runner/setup.sh || fail=1
python3 - <<'PY' || fail=1
import os, subprocess, sys, tempfile
sys.path.insert(0, "scripts/land-runner")
import run
def v(blocked, passed=False, **legs):
    return run.verdict_of({"pass": passed, "blocked_by": blocked, "legs": legs})
assert v([], True, rust={"verdict": "rust_pass"})[0] == "land_pass"
f = v(["rust"], rust={"verdict": "rust_fail", "failing": ["amux-server a::b"]}, e2e={"verdict": "e2e_pass", "flaky": ["x"], "inherited": ["y"]})
assert f == ("land_fail", ["rust: amux-server a::b"], [{"leg": "e2e", "test": "x"}], [{"leg": "e2e", "test": "y"}]), f
assert v(["rust"], rust={"verdict": "rust_unmeasured"})[0] == "land_unmeasured"
assert v(["rust", "e2e"], rust={"verdict": "rust_unmeasured"}, e2e={"verdict": "e2e_fail", "failing": ["s"]})[0] == "land_fail"
assert v(["owner"], owner={"verdict": "owner_unmeasured"})[0] == "land_unmeasured"
assert v([], False)[0] == "land_unmeasured", "a receipt that does not say pass is not a pass"
assert v(["revert"], revert={"verdict": "revert_missing", "missing": [{"commit": "c"}]})[0] == "land_fail"
with tempfile.TemporaryDirectory() as d:
    g = lambda *a: subprocess.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null", *a],
                                  check=True, capture_output=True, text=True).stdout.strip()
    g("init", "-q"); g("commit", "-q", "--allow-empty", "-m", "a"); a = g("rev-parse", "HEAD")
    g("commit", "-q", "--allow-empty", "-m", "b"); b = g("rev-parse", "HEAD")
    assert run.refuse(d, a, b) == ""
    assert "no change" in run.refuse(d, b, b)
    assert "full commit" in run.refuse(d, "main", b)
    assert "dispatched ref" in run.refuse(d, b, a)
    g("checkout", "-q", "--detach", a); g("commit", "-q", "--allow-empty", "-m", "c"); c = g("rev-parse", "HEAD")
    assert "not an ancestor" in run.refuse(d, b, c)
# The pinned Node is installed once, from a file that matches its published checksum.
import hashlib, io, tarfile
def tgz(name):
    b = io.BytesIO()
    with tarfile.open(fileobj=b, mode="w:gz") as t:
        i = tarfile.TarInfo(name + "/bin/node"); i.size, i.mode = 3, 0o755
        t.addfile(i, io.BytesIO(b"bin"))
    return b.getvalue()
with tempfile.TemporaryDirectory() as d:
    os.makedirs(d + "/t/.github/workflows")
    open(d + "/t/.github/workflows/rust.yml", "w").write("          node-version: '22.23.5'\n")
    name = "node-v22.23.5-linux-x64"; blob = tgz(name); asked = []
    def web(good):
        def get(url):
            asked.append(url)
            return blob if url.endswith(".tar.gz") else ("%s  %s.tar.gz\n" % (hashlib.sha256(blob).hexdigest() if good else "0" * 64, name)).encode()
        return get
    node = d + "/h/.nvm/versions/node/v22.23.5/bin/node"
    assert "why=checksum_mismatch" in run.ensure_node(d + "/t", d + "/h", web(False), "x86_64") and not os.path.exists(node)
    assert "land_runner_node_installed node=22.23.5" in run.ensure_node(d + "/t", d + "/h", web(True), "x86_64") and os.access(node, os.X_OK)
    n = len(asked)
    assert "land_runner_node_ready" in run.ensure_node(d + "/t", d + "/h", web(True), "x86_64") and len(asked) == n
    assert os.listdir(d + "/h/.nvm/versions/node") == ["v22.23.5"], "nothing half-unpacked is left"
    def down(url): raise OSError("no network")
    assert "why=OSError" in run.ensure_node(d + "/t", d + "/h2", down, "x86_64"), "a runner with no network still runs"
# Compiler caches nobody used lately go, then the oldest past the budget; the newest always stay.
with tempfile.TemporaryDirectory() as d:
    inc = d + "/debug/incremental"
    for name, age in (("new", 10), ("mid", 100), ("old", 200), ("idle", 90000)):
        os.makedirs(inc + "/" + name + "/s-1")
        with open(inc + "/" + name + "/s-1/dep.bin", "wb") as f: f.truncate(2**20)
        os.utime(inc + "/" + name, (100000 - age, 100000 - age))
    assert run.trim_incremental(d, keep_gb=2.5 / 1024, now=lambda: 100000)[0] == 2
    assert sorted(os.listdir(inc)) == ["mid", "new"], os.listdir(inc)
    assert run.trim_incremental(d + "/none") == (0, 0), "a cold target has nothing to trim"
# Two checks on one volume never share a clone or a target, a finished slot stays warm, and compiled
# output that cannot be trusted is dropped.
with tempfile.TemporaryDirectory() as d:
    clock, host = [1000.0], ["h1"]
    now, boot = (lambda: clock[0]), (lambda: host[0])
    def claim(): return run.claim_slot(d, now, boot)
    def end(slot, finished=True):
        if finished: run.mark_slot(slot, True, now, boot)
        run._held.pop().close()
    a, said = claim(); assert "slot=1 warm=false cold_because=new" in said, said
    b, said = claim(); assert a != b and "slot=2" in said, said
    end(b); obj = a + "/target/debug/x"
    os.makedirs(obj); os.makedirs(a + "/target-base/debug"); os.makedirs(a + "/src/.git/worktrees/land")
    lock = a + "/src/.git/worktrees/land/index.lock"; open(lock, "w").close()
    end(a); clock[0] += 60
    s, said = claim(); assert s == a and "warm=true" in said and os.path.isdir(obj), said
    assert not os.path.exists(lock), "a killed git's lock is cleared"
    end(s, finished=False)
    s, said = claim(); assert "warm=true" in said and os.path.isdir(obj), "a check killed on a live host keeps its files: " + said
    end(s, finished=False); host[0] = "h2"
    s, said = claim(); assert "cold_because=host_lost" in said and not os.path.exists(obj) and not os.path.exists(a + "/target-base"), said
    os.makedirs(obj); end(s); clock[0] -= 30
    s, said = claim(); assert "cold_because=clock_behind" in said and not os.path.exists(obj), said
    os.makedirs(obj); end(s); open(s + "/used.json", "w").write("{")
    s, said = claim(); assert "cold_because=record_unreadable" in said and not os.path.exists(obj), said
    os.makedirs(obj); end(s); os.unlink(s + "/used.json")
    s, said = claim(); assert "cold_because=no_record" in said and not os.path.exists(obj), said
    end(s)
e = run.memory_env({"AMUX_CARGO_MAX_RSS_MB": "40000", "CARGO_BUILD_JOBS": "14"}, 27648)
assert (e["AMUX_CARGO_MAX_RSS_MB"], e["CARGO_BUILD_JOBS"]) == ("23552", "8"), e
e = run.memory_env({"AMUX_CARGO_MAX_RSS_MB": "40000", "CARGO_BUILD_JOBS": "14"}, 49152)
assert (e["AMUX_CARGO_MAX_RSS_MB"], e["CARGO_BUILD_JOBS"]) == ("40000", "14"), e
with tempfile.NamedTemporaryFile("w+") as f:
    f.write("max\n"); f.flush(); whole = run.memory_limit_mb(f.name)
    f.seek(0); f.truncate(); f.write("%d\n" % (64 << 20)); f.flush()
    assert run.memory_limit_mb(f.name) == 64 < whole
assert v(["rust"], rust={"verdict": "rust_unmeasured", "errors": ["error: a", "error: b"], "detail": "x" * 9000})[1] == [
    "rust: rust_unmeasured error: a", "rust: rust_unmeasured error: b"], "a verdict names the compiler's errors"
print("ok: verdict mapping, request checks and slots")
PY
[ "$fail" = 0 ] && echo "PASS land runner: $n hook cases" || { echo "FAIL land runner"; exit 1; }
