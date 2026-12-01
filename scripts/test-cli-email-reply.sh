#!/usr/bin/env bash
# test-cli-email-reply.sh [amux]: `amux email send` and `amux email reply` name
# the worker. An isolated worker's launch unsets AMUX_SESSION, so its raw
# `X-Amux-Session: $AMUX_SESSION` replies were held as "unattributed" in the
# owner's Outbound (mxp-presales, 2026-12-01). A stub server records each
# request's header and body. CC_HOME and HOME point at an empty scratch dir:
# with the real ~/.amux/endpoint.json the CLI heals a localhost URL to the
# live server (_amux_heal_url), and this test's first draft went there.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
T="$(mktemp -d "${TMPDIR:-/tmp}/cli-email.XXXXXX")"
pass=0; fail=0
check() { if [ "$2" = 0 ]; then echo "ok   $1"; pass=$((pass+1)); else echo "FAIL $1: $3"; fail=$((fail+1)); fi; }
cat > "$T/stub.py" <<'EOF'
import http.server, json, sys
log = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        with open(log, "a") as f:
            f.write(json.dumps({"path": self.path, "who": self.headers.get("X-Amux-Session"), "body": body}) + "\n")
        who = self.headers.get("X-Amux-Session") or ""
        out = {"ok": False, "delivered": False, "code": "approval_required", "approval_id": "apr_t",
               "unattributed": not who,
               "attribution_hint": None if who else "this draft names no worker; use amux email reply"}
        b = json.dumps(out).encode()
        self.send_response(403); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(sys.argv[2], "w").write(str(s.server_address[1]))
s.serve_forever()
EOF
python3 "$T/stub.py" "$T/log" "$T/port" &
spid=$!
trap 'kill "$spid" 2>/dev/null || true; wait "$spid" 2>/dev/null || true; rm -rf "${T:?}"' EXIT
for _ in $(seq 1 50); do [ -s "$T/port" ] && break; sleep 0.1; done
mkdir -p "$T/home"
export CC_HOME="$T/home" HOME="$T/home"
export AMUX_API="http://127.0.0.1:$(cat "$T/port")" AMUX_URL="http://127.0.0.1:$(cat "$T/port")"
run() { env -u TMUX_PANE -u AMUX_WORKER "$@"; }
last() { tail -1 "$T/log" 2>/dev/null || true; }

# A: an isolated worker (no AMUX_SESSION) replying is named by AMUX_ISOLATED_WORKER.
out=$(echo "hi" | run env -u AMUX_SESSION AMUX_ISOLATED_WORKER=presales-t bash "$AM" email reply --message-id '<m1@x>' --reply-all --stdin 2>&1) || true
l=$(last)
[ -s "$T/log" ] || { echo "FAIL the request did not reach the stub; stopping before anything else can reach a real server: $out"; exit 1; }
[[ "$l" == *'"path": "/api/email/reply"'* && "$l" == *'"who": "presales-t"'* ]] && r=0 || r=1
check "reply from an isolated worker carries its name" $r "$l"
[[ "$l" == *'"message_id": "<m1@x>"'* && "$l" == *'"reply_all": true'* && "$l" == *'"body": "hi\n"'* ]] && r=0 || r=1
check "reply sends message_id, reply_all and the body" $r "$l"
[[ "$out" == *"held for the owner's OK (approval apr_t)"* ]] && r=0 || r=1
check "a held reply says it is held" $r "$out"

# B: a lane with AMUX_SESSION sends under that name, which wins over the isolated name.
echo "b" | run env AMUX_SESSION=lane-t AMUX_ISOLATED_WORKER=other bash "$AM" email send --to a@b.c --subject S --stdin >/dev/null 2>&1 || true
l=$(last)
[[ "$l" == *'"path": "/api/email/send"'* && "$l" == *'"who": "lane-t"'* ]] && r=0 || r=1
check "send carries AMUX_SESSION first" $r "$l"

# C: no name at all warns, and the server's hint reaches the caller.
out=$(echo "c" | run env -u AMUX_SESSION -u AMUX_ISOLATED_WORKER bash "$AM" email reply --message-id m2 --stdin 2>&1) || true
[[ "$out" == *"no worker name"* && "$out" == *"use amux email reply"* ]] && r=0 || r=1
check "a nameless reply warns and prints the server's hint" $r "$out"

# D: a reply without --message-id is refused before any request.
n0=$(wc -l < "$T/log")
echo "d" | run env AMUX_SESSION=lane-t bash "$AM" email reply --stdin >/dev/null 2>&1 && r=1 || r=0
n1=$(wc -l < "$T/log")
[ "$r" = 0 ] && [ "$n0" = "$n1" ] && r=0 || r=1
check "reply without --message-id is refused locally" $r "requests $n0 -> $n1"

echo "cli email reply: $pass passed, $fail failed"
[ "$fail" = 0 ]
