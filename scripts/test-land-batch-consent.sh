#!/usr/bin/env bash
# test-land-batch-consent.sh [amux] [pre-push]: a batch of queued lands passes the
# push guard on its waiters' own tickets, and on nothing less.
#
# 2026-12-24 to 12-26: 22 of this repository's 24 batches were refused. The
# holder pushed its waiters' commits, and the guard refused every one written by
# another lane, because nothing told it they were queued lands.
#
# Part 1 asks the shipped hook about one commit at a time, with a real queue and
# a real running process behind each ticket. Every rule has its own cell, so a
# rule that stops holding is named. Part 2 runs real `amux land` processes: three
# lanes, one of them isolated, land in one push, and a fourth whose ticket does
# not cover its commit is left out without stopping them.
set -euo pipefail
cd "$(dirname "$0")/.."
AM="${1:-$PWD/amux}"
HOOK="${2:-$PWD/scripts/git-hooks/pre-push}"
T="$(mktemp -d "${TMPDIR:-/tmp}/lbc.XXXXXX")"; T="$(cd "$T" && pwd -P)"
for v in $(compgen -v | grep -E '^(AMUX_|CC_|GIT_)' || true); do unset "$v"; done
export HOME="$T/home" AMUX_URL="http://127.0.0.1:9" AMUX_TOOL_TRIED=1 AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t.test GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t.test
mkdir -p "$HOME/.amux/sessions" "$HOME/.amux/logs" "$T/bin"
pass=0; fail=0; pids=""
ok()  { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/       /' | tail -8; }
cleanup() {
  rm -f "$T/gate"
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  pkill -f "$T/" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf -- "${T:?}"
}
trap cleanup EXIT
printf 'CC_ISOLATED=1\n' > "$HOME/.amux/sessions/iso.env"
printf 'CC_DIR=/tmp\n' > "$HOME/.amux/sessions/bee.env"

# ── Part 1: the hook, one rule at a time ────────────────────────────────────
git init -q --bare --initial-branch=main "$T/one.git"
git clone -q "$T/one.git" "$T/w" 2>/dev/null
g() { git -C "$T/w" -c commit.gpgsign=false "$@"; }
change() { # <branch> <session> <text>: one commit on main, its sha
  g checkout -q -B "$1" origin/main
  printf 'def pay(u):\n%s\n' "$3" > "$T/w/pay.py"
  g add pay.py; g commit -qm "change by $2

Amux-Session: $2"
  g rev-parse HEAD
}
printf 'def pay(u):\n    pass\n' > "$T/w/pay.py"; g add pay.py; g commit -qm "base

Amux-Session: holder"; g push -q origin HEAD:main; g fetch -q
queue() { echo "$HOME/.amux/locks/land-$(printf '%s %s' "$1" "$2" | shasum | cut -c1-16).q"; }
Q="$(queue "$(g remote get-url origin)" main)"; mkdir -p "$Q"
# A land that is running: a process whose command is `amux land`.
printf '#!/bin/bash\nwhile :; do sleep 1; done\n' > "$T/bin/amux"
live() { bash "$T/bin/amux" land > /dev/null 2>&1 & LIVE=$!; pids="$pids $LIVE"; sleep 0.2; }
live; L1=$LIVE
NOW="$(printf '%012d' "$(date +%s)")"
ticket() { printf '%s\n%s\n%s\n%s\nv\n\n\n' "$2" "$3" "$T/w/.git" "${4:-1}" > "$1"; } # <file> <session> <sha> [batchable]
A="$(change a bee '    check(u)
    send(u)')"
# The same change on top of another land, as a holder replays it.
g checkout -q -B holder origin/main; echo x > "$T/w/other"; g add other; g commit -qm "mine

Amux-Session: holder"; g cherry-pick "$A" > /dev/null; R="$(g rev-parse HEAD)"
[ "$R" != "$A" ] || { echo "FAIL setup: the replay is the same commit"; exit 1; }
ask() { # <tip> <consent> [ref]: rc and output of the shipped hook's consent question
  local ref="${3:-refs/heads/main}"
  OUT="$(cd "$T/w" && printf 'refs/heads/main %s %s %s\n' "$1" "$ref" "$(git rev-parse origin/main)" \
    | AMUX_SESSION=holder AMUX_FOREIGN_CONSENT="$2" python3 "$HOOK" --consent origin "$(git remote get-url origin)" 2>&1)" && RC=0 || RC=$?
}
refused() { # <what> <tip> <consent> <words the reason must hold> [ref]
  ask "$2" "$3" "${5:-}"
  if [ "$RC" = 0 ]; then bad "$1: it was let through" "$OUT"
  elif printf '%s' "$OUT" | grep -qF -- "$4"; then ok "refused: $1"
  else bad "$1: refused, but not for that ($4)" "$OUT"; fi
}
K="$NOW-$L1"; ticket "$Q/$K" bee "$A"

ask "$R" ""
[ "$RC" != 0 ] && ok "with no consent the replayed commit is foreign, as before" || bad "no consent was needed" "$OUT"
ask "$R" "$R:bee:ticket:$K"
[ "$RC" = 0 ] && ok "a running land's ticket covers its own change, replayed" || bad "the ticket was refused" "$OUT"
grep -q "CONSENT-TICKET .*:bee:ticket:$K" "$HOME/.amux/logs/push-guard.log" 2>/dev/null \
  && ok "the audit log says which ticket covered which commit" || bad "no audit line" "$(cat "$HOME/.amux/logs/push-guard.log" 2>/dev/null)"

# Its author checked it on a scratch branch: that is not main.
g push -q --no-verify origin "$A:refs/heads/land-ci/x"; g fetch -q
ask "$R" ""
[ "$RC" != 0 ] && ok "a commit on a scratch branch of origin is not already on main" || bad "a scratch branch passed for main" "$OUT"
refused "no such ticket" "$R" "$R:bee:ticket:000000000001-$L1" "holds none by that name"
refused "a name that is a path" "$R" "$R:bee:ticket:../../x" "is not a ticket name"
sleep 0 & D=$!; wait "$D"; ticket "$Q/$NOW-$D" bee "$A"
refused "a dead ticket" "$R" "$R:bee:ticket:$NOW-$D" "no longer running"
sleep 60 & N=$!; pids="$pids $N"; ticket "$Q/$NOW-$N" bee "$A"
refused "a live process that is not a land" "$R" "$R:bee:ticket:$NOW-$N" "is not an amux land"
live; ticket "$Q/$NOW-$LIVE" bee "$A"; touch -t 202001010000 "$Q/$NOW-$LIVE"
refused "a pid used again since the ticket was written" "$R" "$R:bee:ticket:$NOW-$LIVE" "started after the ticket"
live; ticket "$Q/$NOW-$LIVE" cat "$A"
refused "another lane's ticket" "$R" "$R:bee:ticket:$NOW-$LIVE" "was filed by cat, not bee"
refused "a session the commit does not name" "$R" "$R:cat:ticket:$NOW-$LIVE" "actually authored by bee"
live; ticket "$Q/$NOW-$LIVE" bee "$A" 0
refused "a lane that asked to land alone" "$R" "$R:bee:ticket:$NOW-$LIVE" "asked to land alone"
ln -s "$Q/$K" "$Q/$NOW-1$L1"
refused "a link in place of a ticket" "$R" "$R:bee:ticket:$NOW-1$L1" "not a plain ticket file"
E="$(change e bee '    check(u)
    send(u, 2)')"
refused "a changed patch" "$E" "$E:bee:ticket:$K" "with this exact change"
W="$(change ws bee '    check(u)
        send(u)')"
refused "the same words indented differently" "$W" "$W:bee:ticket:$K" "with this exact change"
# The same patch, but the ticket's own commit was written by somebody else.
C="$(change c cat '    check(u)
    send(u)')"; live; ticket "$Q/$NOW-$LIVE" bee "$C"
refused "a ticket that carries it under another name" "$R" "$R:bee:ticket:$NOW-$LIVE" "with this exact change"
O="$(queue "$T/two.git" main)"; mkdir -p "$O"; live; ticket "$O/$NOW-$LIVE" bee "$A"
refused "a ticket for another repository" "$R" "$R:bee:ticket:$NOW-$LIVE" "holds none by that name"
refused "a ticket for another branch" "$R" "$R:bee:ticket:$K" "holds none by that name" refs/heads/release
g checkout -q holder; echo y > "$T/w/more"; g add more; g commit -qm "uncovered

Amux-Session: bee"
refused "a second commit with no ticket" "$(g rev-parse HEAD)" "$R:bee:ticket:$K" "Still uncovered"

I="$(change i iso '    iso(u)')"; live; ticket "$Q/$NOW-$LIVE" iso "$I"
g checkout -q -B holder2 origin/main; echo z > "$T/w/z"; g add z; g commit -qm "mine

Amux-Session: holder"; g cherry-pick "$I" > /dev/null; IR="$(g rev-parse HEAD)"
ask "$IR" "$IR:iso:ticket:$NOW-$LIVE"
[ "$RC" = 0 ] && ok "an isolated lane's own ticket covers it" || bad "an isolated lane's ticket was refused" "$OUT"
refused "an isolated lane on the pusher's word" "$IR" "$IR:iso" "ISOLATED"

# Main changed the line beside it, so the replay has another patch-id. `amux land` writes down what it
# replayed; that record vouches for the same lines and nothing else.
bee() { g commit -qm "$1

Amux-Session: ${2:-bee}"; }
g checkout -q -B near origin/main; mkdir -p "$T/w/scripts"
cp "$(dirname "$HOOK")/../land_gate.py" "$(dirname "$HOOK")/../land_review.py" "$T/w/scripts/"
printf 'a\nb\nc\nd\ne\n' > "$T/w/near"; g add near scripts; bee near holder; g push -q --no-verify origin HEAD:main; g fetch -q
sed 's/e/e by bee/' "$T/w/near" > "$T/n" && cp "$T/n" "$T/w/near"; g add near; bee "bee edits e"; NB="$(g rev-parse HEAD)"
g checkout -q -B moved origin/main; sed 's/c/c on main/' "$T/w/near" > "$T/n" && cp "$T/n" "$T/w/near"; g add near; bee "main edits c" holder
g push -q --no-verify origin HEAD:main; g fetch -q; g cherry-pick "$NB" > /dev/null; NR="$(g rev-parse HEAD)"
live; NK="$NOW-$LIVE"; ticket "$Q/$NK" bee "$NB"
refused "a replay beside a changed line that no land recorded" "$NR" "$NR:bee:ticket:$NK" "with this exact change"
mkdir -p "$HOME/.amux/land-gate"; echo "$NR $NB 1" > "$HOME/.amux/land-gate/replays"
ask "$NR" "$NR:bee:ticket:$NK"
[ "$RC" = 0 ] && ok "the land's own record of the replay covers it" || bad "a recorded replay was refused" "$OUT"
g checkout -q -B other origin/main; sed 's/e/e by nobody/' "$T/w/near" > "$T/n" && cp "$T/n" "$T/w/near"; g add near; bee "other lines"; NO="$(g rev-parse HEAD)"
echo "$NO $NB 1" >> "$HOME/.amux/land-gate/replays"
refused "a recorded replay that changes other lines" "$NO" "$NO:bee:ticket:$NK" "with this exact change"

# Whose commits these are is asked before the checks that cost minutes.
g checkout -q holder; mkdir -p "$T/w/scripts"
printf '#!/bin/bash\ntouch "%s/ran-a-gate"\n' "$T" > "$T/w/scripts/test-harness-wired.sh"
echo 'set -e' > "$T/w/scripts/test-new.sh"; g add scripts; g commit -qm "a harness

Amux-Session: bee"
cp "$HOOK" "$T/w/.git/hooks/pre-push"; chmod +x "$T/w/.git/hooks/pre-push"
if (cd "$T/w" && AMUX_SESSION=holder git push -q origin HEAD:main) > "$T/push.out" 2>&1; then bad "a foreign push went through" "$(cat "$T/push.out")"
elif [ -e "$T/ran-a-gate" ]; then bad "a gate ran before the commits were refused" "$(cat "$T/push.out")"
else ok "a foreign push is refused before any gate runs"; fi

# The already-upstream check reads only commits that touch the same files.
g fetch -q; g checkout -q -B up origin/main; g cherry-pick "$A" > /dev/null; g push -q --no-verify origin HEAD:main; g fetch -q
for n in 1 2 3; do echo "$n" > "$T/w/n$n"; g add "n$n"; g commit -qm "n$n

Amux-Session: holder"; done; g push -q --no-verify origin HEAD:main; g fetch -q
g checkout -q -B late "$(g rev-list --max-parents=0 HEAD)"; echo l > "$T/w/l"; g add l; g commit -qm "l

Amux-Session: holder"; g cherry-pick "$A" > /dev/null
ask "$(g rev-parse HEAD)" ""
[ "$RC" = 0 ] && printf '%s' "$OUT" | grep -q "ALREADY UPSTREAM" && ok "a commit already upstream still needs no consent" || bad "the twin was not found" "$OUT"

if [ "${LAND_BATCH_CONSENT_PART:-}" = 1 ]; then echo "$pass passed, $fail failed (part 1 only)"; [ "$fail" = 0 ]; exit; fi

# ── Part 2: real lands, one push ────────────────────────────────────────────
git init -q --bare --initial-branch=main "$T/origin.git"
for r in first holder bee iso cat; do
  git clone -q "$T/origin.git" "$T/$r" 2>/dev/null
  if [ "$r" = first ]; then
    echo base > "$T/first/base"; git -C "$T/first" add base; git -C "$T/first" commit -qm base
    git -C "$T/first" push -q origin HEAD:main 2>/dev/null
  fi
done
# `first` holds the lock in its hook while the others queue behind it.
printf '#!/bin/sh\necho up > "%s/holding"\nwhile [ -e "%s/gate" ]; do sleep 0.2; done\n' "$T" "$T" > "$T/first/.git/hooks/pre-push"
cp "$HOOK" "$T/holder/.git/hooks/pre-push"; chmod +x "$T/first/.git/hooks/pre-push" "$T/holder/.git/hooks/pre-push"
touch "$T/gate"
for r in first holder bee iso cat; do
  s="$r"; [ "$r" != cat ] || s=stranger   # cat's land carries work of a lane that never asked
  echo "$r" > "$T/$r/$r.txt"; git -C "$T/$r" add "$r.txt"; git -C "$T/$r" commit -qm "change of $r

Amux-Session: $s"
done
LOG="$HOME/.amux/logs/land.log"
waitfor() { local _; for _ in $(seq 1 240); do eval "$1" && return 0; sleep 0.5; done; return 1; }
land() { (cd "$T/$1" && AMUX_WORKER="$1" AMUX_SESSION="$1" bash "$AM" land ${2:-} > "$T/$1.out" 2>&1) & pids="$pids $!"; }
land first --no-batch
waitfor '[ -e "$T/holding" ]' || { bad "setup: first never reached its push" "$(cat "$T/first.out")"; exit 1; }
LQ="$(queue "$(git -C "$T/holder" remote get-url origin)" main)"; export LQ   # read by waitfor
n=0
for r in holder bee iso cat; do
  n=$((n + 1)); land "$r"
  waitfor '[ "$(ls "$LQ" 2>/dev/null | grep -c "^0")" -ge "$n" ]' || { bad "setup: $r never queued" "$(cat "$T/$r.out")"; exit 1; }
  sleep 1.1   # a ticket's place is its second of arrival
done
rm -f "$T/gate"
waitfor 'grep -q "holder landed .* on main" "$LOG"' || bad "the holder never landed" "$(tail -15 "$LOG")"
line="$(grep "holder landed .* on main" "$LOG" | tail -1 || true)"
case "$line" in *"with bee, iso"*) ok "three lanes, one isolated, land in one push" ;; *) bad "the batch did not land whole" "$line
$(tail -12 "$LOG")" ;; esac
have() { git --git-dir="$T/origin.git" cat-file -e "main:$1.txt" 2>/dev/null; }
have holder && have bee && have iso && ok "all three changes are on main" || bad "main lacks one of them"
grep -q "skipped cat ticket .*its ticket does not cover its commits .*verdict=land_batch_skip_consent lane=cat" "$LOG" \
  && ok "the lane whose ticket covers nothing is left out, and named" || bad "cat was not left out by name" "$(grep -a cat "$LOG" | tail -5)"
[ "$(grep -c 'verdict=land_batch ' "$LOG")" = 1 ] && grep -q 'verdict=land_batch size=3 outcome=landed secs=[0-9]*' "$LOG" \
  && ok "  while the batch is built, so it is built once: one verdict line, with size, outcome and seconds" || bad "batch verdicts" "$(grep 'verdict=land_batch' "$LOG")"
grep 'verdict=land_batch' "$LOG" | sed 's/^/     /'
if git --git-dir="$T/origin.git" log --format=%B main | grep -q stranger && ! grep -q "cat landed" "$LOG"; then bad "the stranger's work rode in"; else ok "the uncovered commit was not in the batch"; fi

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
