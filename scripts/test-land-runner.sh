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
log = "   Compiling x\nerror[E0063]: missing field `a` in initializer\n --> src/l.rs:1:2\n  |\n\nerror: could not compile `x` (lib test) due to 1 previous error\n"
errs = run.compile_errors(log)
assert len(errs) == 1 and "src/l.rs:1:2" in errs[0], errs
assert run.compile_errors("warning: unused\nerror: could not compile `x`\n") == []
say = lambda head, base: run.explain_unmeasured("t", "b" * 40, "h" * 40, {}, lambda t, sha, env: head if sha[0] == "h" else base)
assert say(["e"], [])[0] == "land_fail"
assert say(["e"], ["e"])[0] == "land_unmeasured" and "does not compile" in say(["e"], ["e"])[1][0]
assert say(["e"], None)[0] == "land_unmeasured"
assert say([], [])[0] == say(None, [])[0] == "land_unmeasured"
print("ok: verdict mapping, request checks and compile errors, 18 cases")
PY
[ "$fail" = 0 ] && echo "PASS land runner: $n hook cases" || { echo "FAIL land runner"; exit 1; }
