#!/usr/bin/env bash
# A land precheck that only waits for a remote run gives its slot up by creating
# the file AMUX_LAND_PC_SLOT_RELEASE names (mixpeek-cicd, 2026-12-26: 28 lands
# waited a median 93 min for 3 slots). Every cell runs the shipped _land_precheck
# with a stub check. Temp dirs and local processes only.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'touch "$TMP"/go-*; kill $(jobs -p) 2>/dev/null; rm -rf "$TMP"' EXIT
export HOME="$TMP/home" TMPDIR="$TMP/t" T="$TMP"
export AMUX_LAND_PRECHECK_POLL_S=1 AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0 AMUX_LAND_PC_KILL_GRACE_S=2
unset AMUX_LAND_PC_SLOT_RELEASE AMUX_LAND_PRECHECK AMUX_LAND_PRECHECK_RELEASED_MAX_S LAND_PRECHECK_SKIP
mkdir -p "$HOME" "$TMPDIR"
g() { git -c user.name=t -c user.email=t@t "$@"; }
git init -q --bare "$TMP/o.git"; git init -q -b main "$TMP/r"; cd "$TMP/r" || exit 1
g commit -q --allow-empty -m a; git remote add origin "$TMP/o.git"; git push -q origin main; g commit -q --allow-empty -m b
D="$(_land_pc_slot_dir)"; log="$TMP/land.log"; : > "$log"
# A live ticket keeps the queue busy, so an enqueue takes a slot and does not lead.
sleep 900 & busy=$!
Q="$HOME/.amux/locks/land-$(printf '%s %s' "$TMP/o.git" main | shasum | cut -c1-16).q"
mkdir -p "$Q"; echo lane > "$Q/100000000001-$busy"
# The stub: record the variable, then do what $T/do-<lane> says.
cat > "$TMP/check" <<'EOF'
#!/bin/bash
printf '%s\n' "${AMUX_LAND_PC_SLOT_RELEASE-unset}" > "$T/var-$LANE"
[ ! -e "${AMUX_LAND_PC_SLOT_RELEASE:-/nonexistent}" ] || echo existed > "$T/var-$LANE"
env | grep -c '^_AMUX_PC_' > "$T/leak-$LANE"
until_go() { while [ ! -e "$T/go-$LANE" ]; do sleep 0.3; done; }
. "$T/do-$LANE"
EOF
chmod +x "$TMP/check"
start() { # <lane> <what its check does> [phase]: a land's precheck in its own process
  printf '%s\n' "$2" > "$TMP/do-$1"
  rm -f "$HOME/.amux/locks/precheck-runs"   # every lane here lands the same commit, and two timeouts of one are final
  LANE="$1" AMUX_LAND_PRECHECK="$TMP/check" bash -c 'source "$1"; set +e
    _land_precheck origin main HEAD "$2" "$3" "$4"; echo "rc=$? unjudged=${AMUX_LAND_UNJUDGED:-}" > "$T/end-$2"' \
    _ "$ROOT/amux" "$1" "$log" "${3:-enqueue}" > "$TMP/out-$1" 2>&1 &
}
till() { local i; for i in $(seq 1 300); do eval "$1" && return 0; sleep 0.3; done; return 1; } # 90 s: this Mac runs at load 100
clean() { [ -z "$(ls "$D" | grep -E '^(slot|wait)-')" ] && [ -z "$(ls "$TMPDIR")" ]; }

echo "1. a precheck that releases lets the next waiter in while it still runs"
start a 'touch "$AMUX_LAND_PC_SLOT_RELEASE"; until_go; echo "land-precheck: passed"'
ok "the slot is freed and logged with the lane and the seconds held" 'till "grep -Eq \" a enqueue precheck released .*verdict=land_precheck_slot_released lane=a held_s=[0-9]+\" \"\$log\""'
start b 'until_go; echo "land-precheck: passed"'
ok "the next one runs in the slot" 'till "[ -s \"\$TMP/var-b\" ]" && [ -L "$D/slot-1" ]'
ok "while the first still runs" '[ ! -e "$TMP/end-a" ]'
theirs="$(readlink "$D/slot-1")"; touch "$TMP/go-a"
ok "the first then passes as judged" 'till "[ -s \"\$TMP/end-a\" ]" && [ "$(cat "$TMP/end-a")" = "rc=0 unjudged=" ]'
ok "and its end leaves the slot with the second" '[ -n "$theirs" ] && [ "$(readlink "$D/slot-1")" = "$theirs" ] && [ ! -e "$TMP/end-b" ]'
ok "the path did not exist, was its own, and no private name reached the check" \
  '[ "$(cat "$TMP/var-a")" != existed ] && [ "$(cat "$TMP/var-a")" != unset ] && [ "$(cat "$TMP/var-a")" != "$(cat "$TMP/var-b")" ] && [ "$(cat "$TMP/leak-a")" = 0 ]'

echo "2. one that never releases keeps its slot to the end"
start c 'echo "land-precheck: passed"'
ok "the next one waits" 'till "grep -q \" c enqueue precheck waits at place 1 of 1\" \"\$log\"" && sleep 3 && [ ! -e "$TMP/var-c" ] && [ ! -e "$TMP/end-b" ]'
touch "$TMP/go-b"
ok "and runs once it is done, with nothing left behind" 'till "[ -s \"\$TMP/end-c\" ]" && [ "$(cat "$TMP/end-c")" = "rc=0 unjudged=" ] && clean'
ok "no release is logged for either" '! grep -Eq "slot_released lane=[bc]" "$log"'
AMUX_LAND_PRECHECK_TIMEOUT_S=2 start d 'echo started; sleep 100'
ok "its budget still ends it, unjudged" 'till "[ -s \"\$TMP/end-d\" ]" && grep -q "rc=0 unjudged=unmeasured: rc 142" "$TMP/end-d"'

echo "3. a released precheck that then fails refuses"
start e 'touch "$AMUX_LAND_PC_SLOT_RELEASE"; sleep 3; echo "FAIL the remote run is red"; exit 1'
ok "the land is refused with the check's words" 'till "[ -s \"\$TMP/end-e\" ]" && grep -q "^rc=1 " "$TMP/end-e" && grep -q "the remote run is red" "$TMP/out-e" && grep -q "slot_released lane=e" "$log"'

echo "4. one that dies after release leaves nothing behind"
start f 'touch "$AMUX_LAND_PC_SLOT_RELEASE"; sleep 3; kill -9 $$'
ok "it reads as unjudged" 'till "[ -s \"\$TMP/end-f\" ]" && grep -q "rc=0 unjudged=unmeasured: rc 137" "$TMP/end-f"'
ok "no slot, no ticket, no folder" 'grep -q "slot_released lane=f" "$log" && clean'

echo "5. after a release it has its own time bound, and the memory bound still holds"
AMUX_LAND_PRECHECK_TIMEOUT_S=3 start h 'touch "$AMUX_LAND_PC_SLOT_RELEASE"; sleep 8; echo "land-precheck: passed"'
ok "the budget from before the release no longer ends it" 'till "[ -s \"\$TMP/end-h\" ]" && [ "$(cat "$TMP/end-h")" = "rc=0 unjudged=" ]'
AMUX_LAND_PRECHECK_RELEASED_MAX_S=3 start i 'echo "gate secrets FAIL"; touch "$AMUX_LAND_PC_SLOT_RELEASE"; sleep 100'
ok "past the bound it is ended and unjudged, though a leg printed FAIL" 'till "[ -s \"\$TMP/end-i\" ]" && grep -q "rc=0 unjudged=unmeasured: rc 145" "$TMP/end-i" && grep -q "verdict=land_precheck_released_bound max_s=3" "$log"'
AMUX_LAND_PRECHECK_MAX_RSS_MB=60 AMUX_LAND_PRECHECK_RSS_POLL_S=1 start j 'touch "$AMUX_LAND_PC_SLOT_RELEASE"; sleep 3; exec python3 -c "import time; a = bytearray(200*1024*1024); time.sleep(100)"'
ok "over the memory cap it is stopped and unjudged" 'till "[ -s \"\$TMP/end-j\" ]" && grep -q "slot_released lane=j" "$log" && grep -q "rc=0 unjudged=unmeasured: rc 144" "$TMP/end-j" && grep -q " j the precheck group used .*verdict=land_precheck_rss_stopped" "$log"'
ok "and nothing is left of any of them" clean

echo "6. with no slot there is nothing to release, so the variable is unset"
export AMUX_LAND_PC_SLOT_RELEASE="$TMP/outer" # as in an amux run inside another precheck
AMUX_LAND_PRECHECK_SLOTS=0 start k 'echo "land-precheck: passed"'
ok "a precheck that took no slot" 'till "[ -s \"\$TMP/end-k\" ]" && [ "$(cat "$TMP/var-k")" = unset ]'
echo 'echo "land-precheck: passed"' > "$TMP/do-batch"
LANE=batch AMUX_LAND_PRECHECK="$TMP/check" _land_precheck_exec origin/main HEAD > /dev/null 2>&1; rc=$?
ok "a holder's batch precheck" '[ "$rc" = 0 ] && [ "$(cat "$TMP/var-batch")" = unset ]'

echo "test-land-precheck-slot-release: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
