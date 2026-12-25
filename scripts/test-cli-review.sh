#!/usr/bin/env bash
# test-cli-review.sh [amux]: `amux review` asks with the commit it resolved here, names
# the worker (isolated included), prints a refusal and exits non-zero, and counts only an
# approval of exactly this version. A stub server records each request. CC_HOME and HOME
# are an empty scratch folder, so nothing can reach the real server.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
T="$(mktemp -d "${TMPDIR:-/tmp}/cli-review.XXXXXX")"
pass=0; fail=0
check() { if [ "$2" = 0 ]; then echo "ok   $1"; pass=$((pass+1)); else echo "FAIL $1: $3"; fail=$((fail+1)); fi; }
cat > "$T/stub.py" <<'PY'
import http.server, json, os, sys
T = sys.argv[1]
def review(**k):
    return dict({"id": "REV-1", "change": "CHG-1", "repo": "acme/shop", "subject": "fix: the till", "patch_id": "p", "exact_id": "e", "commit": "c" * 40,
        "version_proof": "git", "current": True, "author": {"kind": "worker", "name": "ann"}, "requester": {"kind": "worker", "name": "ann"},
        "reviewer": {"kind": "worker", "name": "sec"}, "verdict": "requested", "state": "requested", "counts": False, "why": "look", "reason": None,
        "delivery": "sent", "delivery_note": None, "requested_at": 1.8e9, "first_response_at": None, "decided_at": None}, **k)
class H(http.server.BaseHTTPRequestHandler):
    def go(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        with open(T + "/log", "a") as f:
            f.write(json.dumps({"m": self.command, "path": self.path, "who": self.headers.get("X-Amux-Session"), "body": json.loads(body or b"{}")}) + "\n")
        code, out = 200, {"ok": True, "review": review()}
        if "/REV-9/" in self.path:
            code, out = 403, {"ok": False, "code": "not_the_reviewer", "error": "REV-9 asks sec, and you are ann"}
        elif self.command == "GET":
            exact = open(T + "/exact").read().strip() if os.path.exists(T + "/exact") else ""
            old = review(id="REV-2", exact_id="other", state="approved", verdict="approved", counts=True, reviewer={"kind": "worker", "name": "old"})
            out = {"reviews": [review(exact_id=exact, state="approved", verdict="approved", counts=True), old], "next": None, "n_considered": 7}
        b = json.dumps(out).encode()
        self.send_response(code); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    do_GET = do_POST = go
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(T + "/port", "w").write(str(s.server_address[1]))
s.serve_forever()
PY
python3 "$T/stub.py" "$T" &
spid=$!
trap 'kill "$spid" 2>/dev/null || true; wait "$spid" 2>/dev/null || true; rm -rf "${T:?}"' EXIT
for _ in $(seq 1 100); do [ -s "$T/port" ] && break; sleep 0.1; done
mkdir -p "$T/home" "$T/repo"
export CC_HOME="$T/home" HOME="$T/home"
export AMUX_API="http://127.0.0.1:$(cat "$T/port")" AMUX_URL="http://127.0.0.1:$(cat "$T/port")"
unset TMUX_PANE AMUX_WORKER AMUX_SESSION AMUX_ISOLATED_WORKER AMUX_WORKER_TOKEN GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE || true
g() { git -C "$T/repo" -c user.name=t -c user.email=t@acme.test -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"; }
g init -q; printf 'a:\n  b\n' > "$T/repo/f"; g add f; g commit -qm one
sha=$(g rev-parse HEAD)
last() { tail -1 "$T/log" 2>/dev/null || true; }

out=$(cd "$T/repo" && AMUX_ISOLATED_WORKER=iso-t bash "$AM" review request HEAD --from owner --source MSG-7 look at "the till" 2>&1) || true
l=$(last)
[ -s "$T/log" ] || { echo "FAIL the request did not reach the stub; stopping before anything else can reach a real server: $out"; exit 1; }
[[ "$l" == *'"who": "iso-t"'* && "$l" == *"\"commit\": \"$sha\""* && "$l" == *'"reviewer": "owner"'* && "$l" == *'"why": "look at the till"'* && "$l" == *'"source": "MSG-7"'* ]] && r=0 || r=1
check "a request names the worker, the full commit, the reviewer and the reason" $r "$l"

AMUX_SESSION=sec bash "$AM" review changes REV-1 "the total is wrong" --findings 2 >/dev/null 2>&1 || true
l=$(last)
[[ "$l" == *'/api/reviews/REV-1/decide"'* && "$l" == *'"verdict": "changes_requested"'* && "$l" == *'"findings": 2'* && "$l" == *'"who": "sec"'* ]] && r=0 || r=1
check "an answer carries its verdict and findings" $r "$l"

n=$(wc -l < "$T/log")
out=$(AMUX_SESSION=sec bash "$AM" review approve REV-1 2>&1) && rc=0 || rc=$?
[[ "$rc" != 0 && "$(wc -l < "$T/log")" == "$n" ]] && r=0 || r=1
check "an answer with no reason is not sent" $r "rc=$rc $out"

out=$(AMUX_SESSION=ann bash "$AM" review approve REV-9 "ok" 2>&1) && rc=0 || rc=$?
[[ "$rc" != 0 && "$out" == *"not_the_reviewer"*"you are ann"* ]] && r=0 || r=1
check "a refusal is printed and exits non-zero" $r "rc=$rc $out"

out=$(AMUX_SESSION=sec bash "$AM" review waiting 2>&1) || true
l=$(last)
[[ "$l" == *'state=requested&reviewer=sec"'* && "$out" == *"2 shown, of 7 you can see."* ]] && r=0 || r=1
check "waiting asks for what waits on this worker" $r "$l $out"

g show --format= HEAD | git patch-id --verbatim | cut -d' ' -f1 > "$T/exact"
out=$(cd "$T/repo" && AMUX_SESSION=ann bash "$AM" review status 2>&1) || true
[[ "$out" == *"1 review(s) of exactly this version; approved by sec."* ]] && r=0 || r=1
check "status leaves out an approval of other whitespace" $r "$out"

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
