#!/usr/bin/env bash
# test-land-prio-loan.sh [amux]: a holder bisecting a red batch off the remote
# lease lends this machine's land lock to a --priority ticket and to an
# ordinary ticket queued outside its batch, keeps its own batch's waiters out
# while the lock is lent, and takes the lock back after each borrower
# (mixpeek-meta-worker 2026-12-04: mvs-infra's S2 fix waited about 1 h behind
# a 13-landing bisect that held the local lock; 12-07: ordinary tickets outside
# the batch waited out the same bisects).
set -uo pipefail
# A pre-push hook runs this with the pushing repo's GIT_DIR and the land's
# AMUX_LAND_* in its env: without this, the test's own commits would go into
# the pushing checkout and its inner land would see the outer one's lock.
while read -r v; do unset "$v"; done < <(env | grep -oE '^(GIT_|AMUX_LAND_)[A-Z_]*')
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lpl.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
# The loan helpers, the kept-ref release and the queue head the loan reads
# (it lends only to a ticket that may lead), taken from the script under test.
awk '/^# PRIORITY LOAN \(/{on=1} /^_land_mq_keep\(\)/{on=0} on' "$AM" > "$H/loan.sh"
awk '/^_land_mq_release_kept\(\)/{on=1} on{print} on&&/^}/{exit}' "$AM" >> "$H/loan.sh"
awk '/^_land_queue_head\(\)/{on=1} on{print} on&&/^}/{exit}' "$AM" >> "$H/loan.sh"
grep -q '_land_prio_loan_start' "$H/loan.sh" || { echo "FAIL the loan helpers were not found in $AM"; exit 1; }
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git base 2>/dev/null
git -C base config user.email t@t; git -C base config user.name t
echo a > base/f; git -C base add f; git -C base commit -qm base; git -C base push -q origin HEAD:main 2>/dev/null
git -C base worktree add -q --detach "$H/l1" origin/main 2>/dev/null
echo l1 > l1/l1; git -C l1 add l1; git -C l1 commit -qm "l1 change"
git -C base worktree add -q --detach "$H/l2" origin/main 2>/dev/null
echo l2 > l2/l2; git -C l2 add l2; git -C l2 commit -qm "l2 change"
key="$(printf '%s %s' "$(git -C l1 remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; mkdir -p "$lock.q"
fail=0
# A runner that times this test out kills only the test: its fake holder and
# waiters would loop on (a holder left by a timed-out push ran 5 h, 12-04).
holder=""; w=""; pw=""; w2=""
trap 'touch "$H/die" 2>/dev/null; kill $holder $w $pw $w2 2>/dev/null; pkill -f "$H/" 2>/dev/null' EXIT
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
waitfor() { local i; for i in $(seq 1 "$1"); do eval "$2" && return 0; sleep 0.5; done; return 1; }

# The holder: owns the lock, bisects off the lease (here: waits for $H/end).
# The holder runs under errexit, as amux land does: a helper's non-zero exit
# must not end it (12-04: \`wait\` on the killed loan helper returned 143).
cat > "$H/holder.sh" <<EOF
set -euo pipefail
_land_log() { echo "amux land: \$*" >> "$H/holder.log"; }
. "$H/loan.sh"
lock="$lock"; mkdir "\$lock"; echo \$\$ > "\$lock/pid"; echo holder > "\$lock/who"; date +%s > "\$lock/since"
ps -o lstart= -p \$\$ | tr -s ' ' > "\$lock/start"
_land_prio_loan_start "\$lock"
while [ ! -e "$H/end" ]; do sleep 0.2; done
_land_prio_loan_end "\$lock"
touch "$H/ended"
while [ ! -e "$H/die" ]; do sleep 0.2; done
EOF
# Every background process writes to its own file: the pre-push runner reads
# this test's output until the pipe closes, so a child holding it hangs the push.
AMUX_LAND_PRIO_LOAN_POLL_S=3 bash "$H/holder.sh" > "$H/holder.out" 2>&1 & holder=$!
waitfor 20 '[ "$(cat "$lock/pid" 2>/dev/null)" = "$holder" ]' || bad "the holder never took the lock"

# An ordinary waiter queues behind it, and the holder puts it in the batch it
# bisects (its .inbatch marker names the holder), so it must not borrow.
(cd l1 && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_LAND_WAIT_POLL_S=1 AMUX_WORKER=lpl-l1 exec bash "$AM" land --tries 1 > "$H/l1.out" 2>&1) & w=$!
waitfor 60 '[ -n "$(ls "$lock.q" 2>/dev/null)" ]' || bad "the ordinary waiter never queued: $(tail -3 "$H/l1.out")"
l1t="$(ls "$lock.q" | head -1)"
printf '%s\n%s\n%s\n%s\n' holder "$holder" "$(date +%s)" "$(git -C l1 rev-parse HEAD)" > "$lock.q/.inbatch-$l1t"

# A --priority ticket arrives: the holder lends it the lock.
# Its waiter must be alive: a waiter sweeps tickets whose pid is gone.
sleep 300 > /dev/null 2>&1 & pw=$!
prio="000$(printf '%09d' $(( $(date +%s) % 1000000000 )))-$pw"; echo prio-lane > "$lock.q/$prio"
if waitfor 20 '[ ! -d "$lock" ] && [ -d "$lock.lent-$holder" ]'; then
  ok "a priority ticket at the head gets the bisecting holder's lock"
else
  bad "the lock was not lent: queue [$(ls "$lock.q" | tr "\n" " ")], lock pid $(cat "$lock/pid" 2>/dev/null), holder $holder"
fi
waitfor 10 'grep -q verdict=land_prio_loan_out "$H/holder.log"' && ok "the loan is logged (land_prio_loan_out)" || bad "no land_prio_loan_out line"

# The priority land runs: it takes the lock and drops its ticket.
mkdir "$lock" && echo $$ > "$lock/pid" && echo prio-lane > "$lock/who" && rm -f "$lock.q/$prio"
sleep 4
[ -d "$lock.lent-$holder" ] && ok "the holder waits while the priority land holds the lock" || bad "the holder took the lock back during the priority land"
# The priority land ends. The ordinary waiter now heads the queue and polls
# every second, the holder every 3 s: only the loan marker keeps it out.
rm -rf -- "${lock:?}"
if waitfor 20 '[ "$(cat "$lock/pid" 2>/dev/null)" = "$holder" ]'; then
  ok "after the priority land the holder takes its lock back, ahead of the ordinary waiter"
else
  bad "the lock went to $(cat "$lock/who" 2>/dev/null || echo nobody), not back to the holder"
fi
waitfor 10 'grep -q verdict=land_prio_loan_back "$H/holder.log"' && ok "the return is logged (land_prio_loan_back)" || bad "no land_prio_loan_back line"
git -C base fetch -q origin; git -C base cat-file -e "origin/main:l1" 2>/dev/null && bad "the batch's waiter landed during the loan" || ok "the batch's own waiter never took the lent lock"

# An ordinary ticket OUTSIDE the batch arrives: it borrows the lock and lands,
# and its land does not carry the lender's batch member l1.
(cd l2 && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_LAND_WAIT_POLL_S=1 AMUX_WORKER=lpl-l2 exec bash "$AM" land --tries 1 > "$H/l2.out" 2>&1) & w2=$!
waitfor 30 'grep -q verdict=land_bisect_loan_out "$H/holder.log"' && ok "the lock is lent to an ordinary ticket outside the batch (land_bisect_loan_out)" || bad "no land_bisect_loan_out line: $(tail -3 "$H/holder.log")"
for _ in $(seq 1 120); do kill -0 "$w2" 2>/dev/null || break; sleep 1; done
git -C base fetch -q origin
git -C base cat-file -e "origin/main:l2" 2>/dev/null && ok "it lands during the bisect" || bad "l2 never landed during the loan: $(tail -5 "$H/l2.out")"
git -C base cat-file -e "origin/main:l1" 2>/dev/null && bad "the borrower's land carried the lender's batch member l1" || ok "the borrower does not batch the lender's batch member"
[ -f "$lock.q/.inbatch-$l1t" ] && ok "the borrower kept the lender's batch marker" || bad "the borrower cleared the lender's .inbatch marker"
waitfor 20 '[ "$(cat "$lock/pid" 2>/dev/null)" = "$holder" ]' && ok "the holder takes its lock back after the ordinary borrower" || bad "the lock went to $(cat "$lock/who" 2>/dev/null || echo nobody) after l2"

# The bisect ends: the marker goes, and the ordinary waiter lands after the holder.
rm -f -- "$lock.q/.inbatch-$l1t"
touch "$H/end"
waitfor 20 '[ -e "$H/ended" ] && [ ! -e "$lock.loan" ]' && ok "the loan ends with the bisect and its marker is removed" || bad "the loan marker stayed"
touch "$H/die"; for _ in $(seq 1 20); do kill -0 "$holder" 2>/dev/null || break; sleep 0.5; done
for _ in $(seq 1 120); do kill -0 "$w" 2>/dev/null || break; sleep 1; done
git -C base fetch -q origin
git -C base cat-file -e "origin/main:l1" 2>/dev/null && ok "the ordinary waiter lands once the holder is gone" || bad "l1 never landed: $(tail -5 "$H/l1.out")"

# A dead holder's marker never blocks the queue, and a land on a lent lock
# leaves the lender's kept green refs alone.
(
  _land_log() { echo "amux land: $*" >> "$H/unit.log"; }
  . "$H/loan.sh"
  sleep 0.1 > /dev/null 2>&1 & dead=$!; wait "$dead"
  echo "$dead" > "$H/x.loan"; mkdir -p "$H/x.lent-$dead"
  if _land_loan_blocks "$H/x" 000000000001-5; then echo "FAIL a dead holder's loan blocked a waiter"; exit 1; fi
  [ ! -e "$H/x.loan" ] && [ ! -d "$H/x.lent-$dead" ] || { echo "FAIL the orphaned loan was not cleared"; exit 1; }
  grep -q 'verdict=land_prio_loan_orphaned' "$H/unit.log" || { echo "FAIL no land_prio_loan_orphaned line"; exit 1; }
  sleep 30 > /dev/null 2>&1 & live=$!
  echo "$live" > "$H/y.loan"; echo some-batch > "$H/y.mq-kept"; mkdir -p "$H/y.q"
  _land_loan_blocks "$H/y" 000000000001-5 && { echo "FAIL a live loan blocked a --priority ticket"; exit 1; }
  _land_loan_blocks "$H/y" 100000000001-5 && { echo "FAIL a live loan kept out an ordinary ticket outside its batch"; exit 1; }
  printf 'h\n%s\n0\nabc\n' "$live" > "$H/y.q/.inbatch-100000000002-6"
  _land_loan_blocks "$H/y" 100000000002-6 || { echo "FAIL a live loan let its own batch member in"; exit 1; }
  AMUX_LAND_LOAN_SCOPE=priority _land_loan_blocks "$H/y" 100000000001-5 || { echo "FAIL AMUX_LAND_LOAN_SCOPE=priority let an ordinary ticket in"; exit 1; }
  echo "$live" > "$H/y.loan-back"
  _land_loan_blocks "$H/y" 000000000001-5 || { echo "FAIL a loan being taken back let a --priority ticket in"; exit 1; }
  rm -f "$H/y.loan-back"
  _land_mq_release_kept origin "$H/y" "the hold ended" 2>/dev/null
  [ -s "$H/y.mq-kept" ] || { echo "FAIL a land on a lent lock dropped the lender's kept refs"; exit 1; }
  kill "$live" 2>/dev/null
  # A borrower killed while it holds the lent lock: the holder takes it back.
  mkdir -p "$H/z.lent-$$" "$H/z"; echo "$$" > "$H/z.lent-$$/pid"; echo "$dead" > "$H/z/pid"
  _land_prio_loan_back "$H/z" || { echo "FAIL a dead borrower's lock was never taken back"; exit 1; }
  [ "$(cat "$H/z/pid")" = "$$" ] && [ ! -d "$H/z.lent-$$" ] || { echo "FAIL the lock was not restored to the holder"; exit 1; }
  grep -q 'verdict=land_prio_loan_borrower_gone' "$H/unit.log" || { echo "FAIL no land_prio_loan_borrower_gone line"; exit 1; }
  # A live borrower keeps it.
  mkdir -p "$H/v.lent-$$" "$H/v"; sleep 30 > /dev/null 2>&1 & alive=$!; echo "$alive" > "$H/v/pid"
  _land_prio_loan_back "$H/v" && { echo "FAIL the lock was taken from a live borrower"; exit 1; }
  kill "$alive" 2>/dev/null
  echo "ok   a dead holder's loan is cleared; a live one admits all but its batch (only --priority under scope=priority, nobody while taken back) and keeps its kept refs; a dead borrower's lock comes back"
) || fail=1

kill "$holder" "$w" "$pw" 2>/dev/null; wait 2>/dev/null
cd / && rm -rf -- "${H:?}"
exit $fail
