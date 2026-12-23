#!/usr/bin/env bash
# AF-1947: `amux browser for app.slack.com` named profile `ethan` from a Slack
# cookie and exited 0 while the profile landed on Slack's workspace sign-in.
# `for` now asks the server to load the page in the profile, and a dead session
# exits 3 with where to sign in. Runs the real CLI against a stand-in server.
# Exit 0 = all pass.
set -euo pipefail
cd "$(dirname "$0")/.."
PASS=0; FAIL=0
TMP=$(mktemp -d)
cat > "$TMP/srv.py" <<'PY'
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
live = sys.argv[1]  # "true" | "false" | "null"
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def _send(self, d):
        b = json.dumps(d).encode(); self.send_response(200)
        self.send_header("content-type", "application/json"); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        if self.path.startswith("/api/browser/profile-for"):
            return self._send({"profile": "ethan", "site": "slack.com", "signed_in": True, "why": "cookie evidence"})
        self._send({})
    def do_POST(self):
        n = int(self.headers.get("content-length") or 0); body = json.loads(self.rfile.read(n) or b"{}")
        if self.path == "/api/browser/login-check":
            v = json.loads(live)
            return self._send({"profile": body.get("profile"), "signed_in": v, "why": "loaded",
                "advice": "signed out of slack.com in profile ethan; sign in at https://app.slack.com in the owner's Chrome" if v is False else None})
        self._send({})
s = HTTPServer(("127.0.0.1", 0), H); print(s.server_address[1], flush=True); s.serve_forever()
PY
PIDS=""
cleanup() { local rc=$?; set +e; for p in $PIDS; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; rm -rf "$TMP"; exit "$rc"; }
trap cleanup EXIT
for v in false true null; do python3 "$TMP/srv.py" "$v" > "$TMP/port.$v" & PIDS="$PIDS $!"; done
url() {
  for _ in $(seq 1 50); do [ -s "$TMP/port.$1" ] && break; sleep 0.1; done
  echo "http://127.0.0.1:$(head -1 "$TMP/port.$1")"
}
check() { if [ "$2" = 0 ]; then PASS=$((PASS+1)); echo "  ok    $1"; else FAIL=$((FAIL+1)); echo "  FAIL  $1  ($3)"; fi; }
run() { CC_HOME="$TMP" AMUX_API="$1" AMUX_SESSION=t ./amux browser for https://app.slack.com "${@:2}" >"$TMP/out" 2>"$TMP/err"; echo $?; }

dead=$(url false); ok=$(url true); unk=$(url null)
rc=$(run "$dead" || true)
[ "$rc" = 3 ] && grep -q "signed out of slack.com in profile ethan" "$TMP/err" && r=0 || r=1
check "a dead session exits 3 and says where to sign in" $r "rc=$rc $(cat "$TMP/err")"
rc=$(run "$ok" || true)
[ "$rc" = 0 ] && grep -q "loaded signed in" "$TMP/err" && r=0 || r=1
check "a live session exits 0" $r "rc=$rc $(cat "$TMP/err")"
rc=$(run "$unk" || true)
[ "$rc" = 0 ] && grep -q "unproven" "$TMP/err" && r=0 || r=1
check "an unchecked session says the cookies are unproven" $r "rc=$rc $(cat "$TMP/err")"
rc=$(run "$dead" --no-live || true)
[ "$rc" = 0 ] && r=0 || r=1
check "--no-live skips the page load" $r "rc=$rc"
echo "browser for live: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
