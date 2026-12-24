#!/usr/bin/env bash
# `amux wait resources` (set and forget, Stage 3 C): a worker asks once to be
# woken when the machine leaves critical, gets two amux schedules back and ends
# its turn. A stand-in server answers /api/resources from a file and records
# every POST /api/schedules, so this runs in CI with no amux server.
#
# Checks:
#   - on a critical machine it registers a gated 2-minute wake (when_once, until)
#     and a once expiry that may fire through a critical host, then tells the
#     worker to end its turn
#   - the wake's check fails while critical and passes, once, when the level drops;
#     the expiry's check then stays quiet; each writes its verdict line
#   - with no wake by the end, the expiry check passes and logs the expiry
#   - a machine already below the threshold registers nothing
#   - a second ask reuses the open wait
#   - `amux resources` on a critical machine names the verb
#
# Exit 0 = all pass. Wired into .github/workflows/checks.yml.
set -euo pipefail
cd "$(dirname "$0")/.."
# This checkout's CLI, never an inherited AMUX_BIN (workers set it to the installed copy).
AMUX_BIN=./amux
PASS=0; FAIL=0
TMP=$(mktemp -d)
SRV_PID=""
trap '[ -n "$SRV_PID" ] && kill "$SRV_PID" 2>/dev/null; rm -rf "$TMP"' EXIT

ok()   { PASS=$((PASS+1)); echo "  ok    $1"; }
bad()  { FAIL=$((FAIL+1)); echo "  FAIL  $1${2:+: $2}"; }
has()  { case "$3" in *"$2"*) ok "$1" ;; *) bad "$1" "no '$2' in: $(printf '%s' "$3" | head -3)" ;; esac; }

echo critical > "$TMP/level"
cat > "$TMP/srv.py" <<'PY'
import http.server, json, os, sys
d = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, code, body):
        b = json.dumps(body).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        if self.path.startswith("/api/resources"):
            lv = open(os.path.join(d, "level")).read().strip()
            return self.send(200, {"host": {}, "pressure": {"level": lv, "measured": True, "reasons": []}})
        self.send(200, {})
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        p = os.path.join(d, "posts.jsonl")
        n = sum(1 for _ in open(p)) if os.path.exists(p) else 0
        with open(p, "a") as f:
            f.write(json.dumps(body) + "\n")
        self.send(201, {"id": "SCHED-%d" % (900 + n)})
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(os.path.join(d, "port"), "w").write(str(s.server_port))
s.serve_forever()
PY
python3 "$TMP/srv.py" "$TMP" & SRV_PID=$!; disown "$SRV_PID" 2>/dev/null || true
for _ in $(seq 50); do [ -s "$TMP/port" ] && break; sleep 0.1; done
export AMUX_API="http://127.0.0.1:$(cat "$TMP/port")" AMUX_URL="http://127.0.0.1:$(cat "$TMP/port")"
export HOME="$TMP/home" CC_HOME="$TMP/home/.amux" AMUX_HOME="$TMP/home/.amux" AMUX_SESSION="waittest"
mkdir -p "$CC_HOME"
run() { "$AMUX_BIN" "$@" 2>&1; }
post() { python3 -c 'import json,sys; print(json.dumps(json.loads(open(sys.argv[1]).read().splitlines()[int(sys.argv[2])]).get(sys.argv[3])))' "$TMP/posts.jsonl" "$1" "$2"; }
LOG="$CC_HOME/logs/wait-resources.log"

out=$(run wait resources)
has "registers on a critical machine and says end your turn" "End your turn now" "$out"
has "names the wake schedule" "SCHED-900 wakes you once when it is below critical" "$out"
[ "$(wc -l < "$TMP/posts.jsonl" | tr -d ' ')" = 2 ] && ok "two schedules posted" || bad "two schedules posted" "$(cat "$TMP/posts.jsonl")"
[ "$(post 0 kind)" = '"tmux"' ] && [ "$(post 0 schedule_expr)" = '"every 2m"' ] && [ "$(post 0 when_once)" = 1 ] \
  && [ "$(post 0 session)" = '"waittest"' ] && ok "the wake is a gated 2-minute prompt schedule for this worker, once" \
  || bad "wake schedule shape" "$(sed -n 1p "$TMP/posts.jsonl")"
[ "$(post 0 until)" != null ] && [ "$(post 1 once)" = "$(post 0 until)" ] && ok "the wake ends at the lifetime, where the expiry fires" \
  || bad "lifetime" "until=$(post 0 until) once=$(post 1 once)"
[ "$(post 1 critical)" = 1 ] && ok "the expiry may fire through a critical host" || bad "expiry critical" "$(sed -n 2p "$TMP/posts.jsonl")"
has "the registration is logged" "verdict=wait_resources_registered worker=waittest level=critical" "$(cat "$LOG")"

wake=$(post 0 when | python3 -c 'import json,sys; print(json.load(sys.stdin))')
expiry=$(post 1 when | python3 -c 'import json,sys; print(json.load(sys.stdin))')
case "$wake" in *" wait resources --check critical "*) ok "the wake's check is this CLI's --check" ;; *) bad "wake check" "$wake" ;; esac
# The check runs through the shipped CLI, as the scheduler would run it.
mark="${wake##* }"
if "$AMUX_BIN" wait resources --check critical "$mark"; then bad "the wake's check fails while critical"; else ok "the wake's check fails while critical"; fi
echo strained > "$TMP/level"
if "$AMUX_BIN" wait resources --check critical "$mark"; then ok "the wake's check passes once the level drops"; else bad "the wake's check passes once the level drops"; fi
has "the wake is logged with its level" "verdict=wait_resources_wake level=strained below=critical" "$(cat "$LOG")"
if "$AMUX_BIN" wait resources --check-expired "$mark"; then bad "after a wake the expiry stays quiet"; else ok "after a wake the expiry stays quiet"; fi

echo critical > "$TMP/level"
m2="$CC_HOME/wait-resources/other.critical.1.1"
if "$AMUX_BIN" wait resources --check-expired "$m2"; then ok "with no wake by the end, the expiry fires"; else bad "with no wake by the end, the expiry fires"; fi
has "the expiry is logged" "verdict=wait_resources_expired level=critical" "$(cat "$LOG")"

rm -f "$mark.woke"
out=$(run wait resources)
has "a second ask reuses the open wait" "verdict=wait_resources_reused" "$out"
[ "$(wc -l < "$TMP/posts.jsonl" | tr -d ' ')" = 2 ] && ok "and posts nothing" || bad "reuse posted" "$(wc -l < "$TMP/posts.jsonl")"

echo ok > "$TMP/level"
out=$(run wait resources --below strained)
has "a machine already below the threshold registers nothing" "verdict=wait_resources_already_clear" "$out"
out=$(run wait resources --below loud) || true  # refused: it exits non-zero
has "an unknown threshold is refused" "--below takes critical or strained" "$out"

echo critical > "$TMP/level"
out=$(run resources)
has "amux resources on a critical machine names the verb" "amux wait resources, then end your turn" "$out"

echo "wait resources: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
