#!/usr/bin/env bash
# amux send retries a transport failure on a time budget (AF-1663). Under host
# load a send outlasts its 5 s attempt while the server delivers it detached;
# two tries (~12 s) reported send_delivery_unknown for four confirmed deliveries
# on 12-07 and the sender resent the same instruction three times.
# Stubs the transport and sleep; no server.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
AMUX_API=http://stub.invalid; CC_HOME=$TMP; export AMUX_SESSION=probe
resolve_session() { printf '%s' "$1"; }
sleep() { :; }
_curl() {
  local n; n=$(( $(wc -l < "$TMP/n") + 1 )); echo x >> "$TMP/n"
  [ "$n" -le "$FAILS" ] && return 28
  printf '%s' '{"ok":true,"message":"delivered"}'
}
run() { : > "$TMP/n"; FAILS=$1 AMUX_SEND_SETTLE_S=$2 cmd_send target "hello" > "$TMP/o" 2> "$TMP/e"; echo $?; }

rc=$(run 5 90)
ok "five timeouts inside the budget still end in a delivered send" '[ "$rc" = 0 ] && grep -q "^sent to target" "$TMP/o" && [ "$(wc -l < "$TMP/n" | tr -d " ")" = 6 ]'
rc=$(run 99 90)
ok "a server that never answers still ends UNCONFIRMED, once the budget is spent" '[ "$rc" = 1 ] && grep -q "send_delivery_unknown: target" "$TMP/e"'
rc=$(run 5 0)
ok "a zero budget keeps the old three requests" '[ "$rc" = 1 ] && [ "$(wc -l < "$TMP/n" | tr -d " ")" = 3 ]'
ok "the failure ledger records the real attempts and wait" 'python3 -c "import json,sys; r=[json.loads(l) for l in open(sys.argv[1])][-1]; sys.exit(0 if r[\"attempts\"]==3 and \"waited_s\" in r else 1)" "$TMP/logs/send-failures.jsonl"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
