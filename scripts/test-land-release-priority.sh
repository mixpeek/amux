#!/usr/bin/env bash
# test-land-release-priority.sh [amux]: a priority the server sets on a change moves its live
# ticket in the queue for main, with no restart (owner, 2026-12-25). Three ordinary waiters
# queue behind a fake holder; markers move the last to the front, the first behind the others,
# and back. The waiter's pid never changes, and what comes after low has yielded stays behind it.
# With AMUX_RELEASE_PRIORITY=0 a marker is ignored and a moved ticket goes back.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
HOOK="$(dirname "$AM")/scripts/git-hooks/pre-push"
for v in $(compgen -v | grep -E '^(AMUX_|CC_|GIT_)'); do unset "$v"; done
H="$(mktemp -d "${TMPDIR:-/tmp}/lrp.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
YIELD="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["low_yields_s"])' "$(dirname "$AM")/scripts/release-priority-cases.json")"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
mk() { git clone -q origin.git "$1" 2>/dev/null; git -C "$1" config user.email t@t; git -C "$1" config user.name t; }
mk seed; (cd seed && echo a > f && git add f && git commit -qm base && git push -q origin HEAD:main 2>/dev/null)
key="$(printf '%s %s' "$(git -C seed remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; q="$lock.q"; mkdir -p "$lock"
sleep 3600 & holder=$!
echo "$holder" > "$lock/pid"; echo other > "$lock/who"; date +%s > "$lock/since"
# A ticket is known by the clone it lands from (its third line), not by the worker's name, which
# amux may read from the process that runs this test.
from() { basename "$(dirname "$(sed -n 3p "$1" 2>/dev/null)")"; }
order() { local t; for t in "$q"/*; do [ -f "$t" ] && printf '%s ' "$(from "$t")"; done; }
pid_of() { local t; for t in "$q"/*; do [ -f "$t" ] && [ "$(from "$t")" = "$1" ] && echo "${t##*-}"; done; }
# The server's word on a raise: what $H/server.json holds.
cat > "$H/server.py" <<'EOF'
import http.server, os, sys
class S(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers()
        self.wfile.write(open(os.path.join(sys.argv[1], "server.json"), "rb").read() if "/api/pipelines/priority?keys=MSG-7" in self.path else b"{}")
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), S)
open(os.path.join(sys.argv[1], "port.tmp"), "w").write(str(s.server_port)); os.rename(os.path.join(sys.argv[1], "port.tmp"), os.path.join(sys.argv[1], "port"))
s.serve_forever()
EOF
says() { printf '{"set":{%s}}' "${1:+\"MSG-7\":{\"at\":1.5,\"state\":\"$1\"\}}" | sed 's/\\//g' > "$H/server.tmp"; mv "$H/server.tmp" "$H/server.json"; }
says ""
python3 "$H/server.py" "$H" & web=$!
for _ in $(seq 1 30); do [ -s "$H/port" ] && break; sleep 1; done
export AMUX_URL="http://127.0.0.1:$(cat "$H/port")"
pids=""
for n in la lb lc; do
  mk "$n"; (cd "$n" && echo "$n" > "$n" && git add "$n" && git commit -qm "$n

Amux-Session: $n" -- "$n" && git config amux.landPriorityAgingS 99999)
  (cd "$n" && HOME="$H" CC_HOME="$H/.amux" AMUX_HOME="$H/.amux" AMUX_LAND_NOTIFY=0 AMUX_WORKER="$n" AMUX_SESSION="$n" exec bash "$AM" land >/dev/null 2>&1) & pids="$pids $!"
  for _ in $(seq 1 90); do [ -n "$(pid_of "$n")" ] && break; sleep 1; done
  sleep 1
done
set_to() { printf '%s\nowner\nMSG-7\n%s\n' "$2" "${3-$YIELD}" > "$q/.place-$(pid_of "$1")"; }
fail=0
want() { # <order> <what>
  for _ in $(seq 1 90); do [ "$(order)" = "$1" ] && break; sleep 1; done
  if [ "$(order)" = "$1" ]; then echo "ok   $2"; else echo "FAIL $2: wanted '$1', got '$(order)'"; ls "$q"; fail=1; fi
}
# The push hook's own answer: may another lane's batch carry this waiter's commit on its ticket?
covers() { # <waiter> <what>
  local t sha out; t="$(ls "$q" | grep -- "-$(pid_of "$1")\$")"; sha="$(git -C "$1" rev-parse HEAD)"
  if out="$(cd "$1" && printf 'refs/heads/main %s refs/heads/main %s\n' "$sha" "$(git rev-parse origin/main)" \
    | HOME="$H" AMUX_SESSION=holder AMUX_FOREIGN_CONSENT="$sha:$1:ticket:$t" python3 "$HOOK" --consent origin "$(git remote get-url origin)" 2>&1)"
  then echo "ok   $2"; else echo "FAIL $2 (ticket $t)"; printf '%s\n' "$out" | tail -8; fail=1; fi
}
want "la lb lc " "arrival order with nothing set"
named() { local t; for t in "$q"/*-"$(pid_of "$1")"; do t="${t##*/}"; echo $(( 10#${t%%-*} )); done; }
came="$(named la)"
was="$(pid_of lc)"
set_to lc first
for _ in $(seq 1 60); do grep -q "verdict=land_queue_priority_mismatch" "$H/.amux/logs/land.log" && break; sleep 1; done
grep -q "verdict=land_queue_priority_mismatch" "$H/.amux/logs/land.log" && echo "ok   a raise the server does not know is logged" || { echo "FAIL no mismatch line"; fail=1; }
want "la lb lc " "and moves nothing"
says first
set_to lc first;  want "lc la lb " "first goes to the front"
covers lc "first: its ticket still covers its commit in a batch"
says high
set_to lb high;   want "lc lb la " "high passes the ordinary waiter and not the first"
covers lb "high: its ticket still covers its commit in a batch"
set_to lb normal; want "lc la lb " "normal goes back to its arrival"
set_to la low;    want "lc lb la " "low goes behind every ordinary waiter"
covers la "low: its ticket still covers its commit in a batch"
# A running holder carries lb: its ticket keeps its name until that batch ends.
carried="$(ls "$q" | grep -- "-$(pid_of lb)\$")"
printf 'other\n%s\n%s\n\n' "$holder" "$(date +%s)" > "$q/.inbatch-$carried"
set_to lb low
for _ in $(seq 1 60); do grep -q "verdict=land_queue_priority_in_batch" "$H/.amux/logs/land.log" && break; sleep 1; done
sleep 12
[ -e "$q/$carried" ] && grep -q "verdict=land_queue_priority_in_batch" "$H/.amux/logs/land.log" && echo "ok   a ticket in a landing batch keeps its name" || { echo "FAIL the carried ticket moved or nothing was logged"; ls "$q"; fail=1; }
covers lb "in a batch: its ticket still covers its commit"
rm -f -- "$q/.inbatch-$carried"
want "lc la lb " "and it moves once the batch ends"
set_to lb normal; want "lc lb la " "back to its arrival"
set_to lc normal; want "lb lc la " "undoing first goes back to its arrival"
[ "$(pid_of lc)" = "$was" ] && echo "ok   the same waiter, never restarted" || { echo "FAIL the waiter changed"; fail=1; }
late() { echo $(( $(named la) - came )); }
[ "$(late)" = "$YIELD" ] && echo "ok   low yields for as long as the marker says ($YIELD s)" || { echo "FAIL low is named $(late) s late, not $YIELD"; fail=1; }
set_to la normal; want "la lb lc " "and goes back"
set_to la low 7200; want "lb lc la " "another number is taken from the marker"
[ "$(late)" = 7200 ] && echo "ok   and it is that number" || { echo "FAIL low is named $(late) s late, not 7200"; fail=1; }
set_to la normal; want "la lb lc " "back again"
set_to la low 99999999999; want "lb lc la " "a number past a day is not believed"
[ "$(late)" -le 86400 ] && echo "ok   and is held to a day" || { echo "FAIL $(late)"; fail=1; }
# The switch, turned with everybody waiting and nobody restarted.
echo 'AMUX_RELEASE_PRIORITY=0' > "$H/.amux/server.env"
want "la lb lc " "turned off: a ticket already moved goes back to its place"
says first; set_to lc first
for _ in $(seq 1 60); do [ -e "$q/.place-$(pid_of lc)" ] || break; sleep 1; done
[ -e "$q/.place-$(pid_of lc)" ] && { echo "FAIL the marker is still there"; fail=1; } || echo "ok   a marker is dropped"
sleep 6; want "la lb lc " "and moves nothing"
: > "$H/.amux/server.env"
set_to lc first; want "lc la lb " "turned on: it counts again"
grep -q "verdict=land_queue_priority state=first" "$H/.amux/logs/land.log" && echo "ok   each move is logged" || { echo "FAIL no log line"; fail=1; }
kill "$holder" "$web" 2>/dev/null; pkill -f "$H" 2>/dev/null; for p in $pids; do kill "$p" 2>/dev/null; done; wait 2>/dev/null
[ "$fail" = 0 ] && { cd / && rm -rf -- "${H:?}"; } || echo "kept $H"
exit $fail
