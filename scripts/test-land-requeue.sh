#!/usr/bin/env bash
# test-land-requeue.sh [amux]: a holder that ends without landing puts its
# ticket back at its old place, and the detached land runs again for it and
# tells its lane (verdict=land_ticket_requeued). Specimen: mvs-infra's
# 8fd49d00498 and ef1b449b5e9 vanished with holder 78172 at 15:31Z on 12-04.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE $(env | grep -oE '^AMUX_LAND_[A-Z_]+' || true)
H="$(mktemp -d "${TMPDIR:-/tmp}/requeue.XXXXXX")"; trap 'rm -rf "$H"' EXIT
export HOME="$H" AMUX_HOME="$H/.amux"
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
F="$H/fns.sh"
{ sed -n '/^_land_requeue() {/,/^}/p' "$AM"; sed -n '/^_land_ahead_say() {/,/^}/p' "$AM"; } > "$F"
# shellcheck disable=SC1090
. "$F"
_LAND_RL_LOG="$H/land.log"; _LAND_RL_ME=lane-x

setup() { rm -rf "$H/lock" "$H/lock.q" "$H/.amux"; mkdir -p "$H/lock" "$H/lock.q"
  printf 'lane-x\nabc\ncommon\n1\nv\n\n' > "$H/lock/ticket"; echo "001796440684-78172" > "$H/lock/tname"; echo $$ > "$H/lock/pid"; : > "$H/land.log"; }

setup; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 7 "$H/lock" "$H/lock.q"
{ [ -f "$H/lock.q/001796440684-4242" ] && cmp -s "$H/lock/ticket" "$H/lock.q/001796440684-4242" \
  && grep -q 'verdict=land_ticket_requeued rc=7 ticket=001796440684-4242' "$H/land.log" \
  && [ "$(head -1 "$H/.amux/locks/detached/4242.requeue")" = 001796440684-4242 ]; } \
  && ok "rc 7: the ticket is back under its old prefix, owned by the wrapper, and the wrapper is told" || bad "rc 7: $(ls "$H/lock.q") $(cat "$H/land.log")"

setup; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 0 "$H/lock" "$H/lock.q"
[ -z "$(ls "$H/lock.q")" ] && ok "rc 0 (landed): nothing put back" || bad "rc 0 put back $(ls "$H/lock.q")"

setup; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 2 "$H/lock" "$H/lock.q"
{ [ -z "$(ls "$H/lock.q")" ] && [ ! -e "$H/.amux/locks/detached/4242.requeue" ] && grep -q 'verdict=land_ticket_not_requeued rc=2' "$H/land.log"; } \
  && ok "rc 2 (a conflict): nothing put back, and land.log says why" || bad "rc 2: $(ls "$H/lock.q") $(cat "$H/land.log")"

setup; _land_requeue 7 "$H/lock" "$H/lock.q"
[ -z "$(ls "$H/lock.q")" ] && ok "a foreground land (no wrapper) puts nothing back" || bad "foreground put back $(ls "$H/lock.q")"

setup; echo "by peer" > "$H/lock/cancelled"; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 143 "$H/lock" "$H/lock.q"
[ -z "$(ls "$H/lock.q")" ] && ok "a cancelled hold puts nothing back" || bad "cancelled put back"

setup; echo 99999 > "$H/lock/pid"; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 7 "$H/lock" "$H/lock.q"
[ -z "$(ls "$H/lock.q")" ] && ok "a hold taken over by another holder puts nothing back" || bad "takeover put back"

setup; echo 2 > "$H/lock.q/.requeued-001796440684"; AMUX_LAND_WRAPPER_PID=4242 _land_requeue 6 "$H/lock" "$H/lock.q"
{ [ ! -e "$H/lock.q/001796440684-4242" ] && grep -q 'verdict=land_ticket_requeue_exhausted' "$H/land.log"; } \
  && ok "after AMUX_LAND_REQUEUE_MAX tries it stops and says so" || bad "exhausted: $(ls -a "$H/lock.q") $(cat "$H/land.log")"

# The detached wrapper: the first land ends rc 7 having requeued; the wrapper
# messages the lane and lands again adopting that ticket; that one lands.
PY="$H/wrapper.py"
awk '/AMUX_LAND_GUARDED=1 .*python3 -c .$/ {on=1; next} on && /^. \$\{fwd_args/ {exit} on' "$AM" > "$PY"
grep -q 'land_ticket_requeued' "$PY" || bad "could not extract the detached wrapper"
cat > "$H/fake-amux" <<'FAKE'
#!/usr/bin/env bash
case "$1" in
  land)
    if [ -z "${AMUX_LAND_ADOPT:-}" ]; then
      mkdir -p "$HOME/.amux/locks/detached"
      printf '001796440684-%s\n7\n' "$AMUX_LAND_WRAPPER_PID" > "$HOME/.amux/locks/detached/$AMUX_LAND_WRAPPER_PID.requeue"
      echo "amux land: ended with rc 7; last command: return 7 (verdict=land_exit_status)"; exit 7
    fi
    echo "$AMUX_LAND_ADOPT" >> "$HOME/adopted"; echo "amux land: landed"; exit 0 ;;
  send) cat >> "$HOME/sent"; sleep "${FAKE_SEND_S:-0}" ;;
esac
FAKE
chmod +x "$H/fake-amux"; mkdir -p "$H/.amux/logs"
AMUX_LAND_ME=lane-x AMUX_LAND_DLOG="$H/d.log" AMUX_LAND_SELF="$H/fake-amux" python3 -c "$(cat "$PY")"; rc=$?
{ [ "$rc" = 0 ] && grep -q '^001796440684-[0-9]*$' "$H/adopted" && grep -q 'verdict=land_ticket_requeued' "$H/.amux/receipts/lane-x.jsonl" \
  && grep -q 'rc 7 without landing' "$H/.amux/receipts/lane-x.jsonl" && grep -q 'land_receipt_held rc=0' "$H/.amux/logs/land.log"; } \
  && ok "detached: the lane gets a receipt saying why, the land runs again adopting its ticket, and the landing is a receipt" \
  || bad "detached rc=$rc adopted=$(cat "$H/adopted" 2>/dev/null) receipts=$(cat "$H/.amux/receipts/lane-x.jsonl" 2>/dev/null | head -3)"
# Set and forget (2026-12-23): a requeue the land recovers from by itself wakes nobody.
{ [ ! -s "$H/sent" ] && grep -q 'verdict=land_requeue_receipt_held rc=7' "$H/.amux/logs/land.log"; } \
  && ok "detached: a requeue is a receipt, not a wake" || bad "a requeue woke the lane: $(cat "$H/sent" 2>/dev/null | head -3)"
# The message does not hold the rerun: its ticket is at the head meanwhile.
rm -f "$H/adopted"; t0=$(date +%s)
FAKE_SEND_S=60 AMUX_LAND_ME=lane-x AMUX_LAND_DLOG="$H/d2.log" AMUX_LAND_SELF="$H/fake-amux" python3 -c "$(cat "$PY")" & w=$!
for _ in $(seq 1 45); do [ -s "$H/adopted" ] && break; sleep 1; done
took=$(( $(date +%s) - t0 ))
{ [ -s "$H/adopted" ] && [ "$took" -lt 45 ]; } && ok "a slow message to the lane does not hold the rerun (${took}s)" || bad "the rerun waited for the message"
wait "$w"; pkill -P $$ sleep 2>/dev/null
exit $fail
