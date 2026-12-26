#!/usr/bin/env bash
# test-land-no-receipt.sh [amux]: a land whose commits have no land-gate receipt never costs the
# lands beside it a push. Real `amux land` processes on a scratch repository that has the real
# scripts/land_gate.py on its main, behind the real receipt check in its push hook.
#
# 2026-12-26: a lane committed twice while its land was queued. The queue moved its ticket to the
# new commits, which nothing had gated. At its turn it composed a batch, the hook refused all of
# it, and it took main again at its place: nothing landed for over 30 minutes.
set -euo pipefail
cd "$(dirname "$0")/.."
AM="${1:-$PWD/amux}"
case "$AM" in /*) ;; *) AM="$PWD/$AM" ;; esac
RULE="${LAND_GATE_PY:-$PWD/scripts/land_gate.py}"
T="$(mktemp -d "${TMPDIR:-/tmp}/lnr.XXXXXX")"; T="$(cd "$T" && pwd -P)"
for v in $(compgen -v | grep -E '^(AMUX_|CC_|GIT_)' || true); do unset "$v"; done
export HOME="$T/home" AMUX_URL="http://127.0.0.1:9" AMUX_TOOL_TRIED=1 AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t.test GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t.test
mkdir -p "$HOME/.amux/logs" "$HOME/.amux/land-gate/receipts"
R="$HOME/.amux/land-gate/receipts"; LOG="$HOME/.amux/logs/land.log"
pass=0; fail=0; pids=""
ok()  { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/       /' | tail -14; }
t() { local what="$1"; shift; if "$@"; then ok "$what"; else bad "$what" "$(tail -14 "$LOG" 2>/dev/null)"; fi; }
cleanup() { rm -f "$T"/gate-*; for p in $pids; do kill "$p" 2>/dev/null || true; done; pkill -f "$T/" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf -- "${T:?}"; }
trap cleanup EXIT
waitfor() { local _; for _ in $(seq 1 240); do eval "$1" && return 0; sleep 0.5; done; return 1; }

git init -q --bare --initial-branch=main "$T/origin.git"
git clone -q "$T/origin.git" "$T/seed" 2>/dev/null
mkdir -p "$T/seed/scripts"; cp "$RULE" "$T/seed/scripts/land_gate.py"; echo base > "$T/seed/base"
git -C "$T/seed" add .; git -C "$T/seed" commit -qm base
git --git-dir="$T/origin.git" fetch -q "$T/seed" HEAD:main

receipt() { # <clone> <commit>: the receipt a passing gate leaves for it
  local id; id="$(git -C "$T/$1" show "$2" | git patch-id --stable | cut -d' ' -f1)"
  printf '{"pass": true, "at": %s, "secs": 1, "commit_patch_ids": ["%s"]}' "$(date +%s)" "$id" > "$R/$1-${2:0:10}.json"
}
commit() { echo "$2" > "$T/$1/$2.txt"; git -C "$T/$1" add "$2.txt"; git -C "$T/$1" commit -qm "$2 of $1"; }
# lane NAME [no]: a clone with one commit, its receipt unless `no`, and the push hook's own check.
lane() {
  git clone -q "$T/origin.git" "$T/$1" 2>/dev/null; commit "$1" "$1"
  [ "${2:-}" = no ] || receipt "$1" "$(git -C "$T/$1" rev-parse HEAD)"
  cat > "$T/$1/.git/hooks/pre-push" <<HOOK
#!/bin/sh
echo "$1" >> "$T/pushes"
[ ! -e "$T/hook-$1" ] || . "$T/hook-$1"
while [ -e "$T/gate-$1" ]; do : > "$T/holding-$1"; sleep 0.2; done
while read -r _ l _ r; do python3 "$RULE" --pre-push --remote "\$r" --local "\$l" || exit 1; done
HOOK
  chmod +x "$T/$1/.git/hooks/pre-push"
}
land() { (cd "$T/$1" && rc=0; AMUX_WORKER="$1" AMUX_SESSION="$1" bash "$AM" land --no-gate ${2:-} > "$T/$1.out" 2>&1 || rc=$?; echo "$rc" > "$T/$1.rc") & pids="$pids $!"; }
ended() { waitfor "[ -e \"$T/$1.rc\" ]" || true; }
rc() { cat "$T/$1.rc" 2>/dev/null || echo "still running"; }
have() { git --git-dir="$T/origin.git" cat-file -e "main:$1.txt" 2>/dev/null; }
lacks() { ! have "$1"; }
said() { grep -qE "$1" "$LOG"; }
pushed() { grep -cx "$1" "$T/pushes" 2>/dev/null || true; }
queue() { ls "$Q" 2>/dev/null | grep -c '^0' || true; }
# hold NAME: a land that sits in its push hook, so the next ones queue behind it. free NAME: it goes on.
hold() { lane "$1"; touch "$T/gate-$1"; land "$1" --no-batch; waitfor "[ -e \"$T/holding-$1\" ]" || { bad "setup: $1 never reached its push" "$(cat "$T/$1.out")"; exit 1; }; }
free() { rm -f "$T/gate-$1"; }
enqueue() { local n; n="$(queue)"; land "$1"; waitfor "[ \$(queue) -gt $n ]" || { bad "setup: $1 never queued" "$(cat "$T/$1.out")"; exit 1; }; sleep 1.1; }
: > "$T/pushes"
Q="$HOME/.amux/locks/land-$(printf '%s %s' "$T/origin.git" main | shasum | cut -c1-16).q"

echo "== before it queues"
lane early no; land early; ended early
t "a land with no receipt is refused (rc 1)" [ "$(rc early)" = 1 ]
t "  in the hook's words, naming its commit" grep -q "have no passing land-gate receipt" "$T/early.out"
t "  with no push tried" [ "$(pushed early)" = 0 ]
t "  logged with lane and commit" said "verdict=land_member_no_receipt where=enqueue lane=early commit=$(git -C "$T/early" rev-parse HEAD | cut -c1-12)"

echo "== the holder's own receipt is missing at its turn"
hold h1
for r in a1 b1 c1; do lane "$r"; enqueue "$r"; done
rm -f "$R"/a1-*; free h1; ended a1; ended b1; ended c1
t "both waiters land" have b1; t "  (the second)" have c1
t "the holder is refused with the hook's rc" [ "$(rc a1)" = 1 ]
t "  and told why" grep -q "have no passing land-gate receipt" "$T/a1.out"
t "  before it pushed anything" [ "$(pushed a1)" = 0 ]
t "  logged with lane and commit" said "verdict=land_member_no_receipt where=holder lane=a1 commit=[0-9a-f]{12}"
t "  and it does not take main again" [ "$(grep -c 'where=holder lane=a1' "$LOG")" = 1 ]
t "  nor does its change land" lacks a1

echo "== a waiter's is missing"
hold h2
for r in a2 b2 c2; do lane "$r"; enqueue "$r"; done
rm -f "$R"/b2-*; free h2; ended a2; ended b2; ended c2
t "the batch goes without it, in one push" [ "$(pushed a2)" = 1 ]
t "  and lands the other two" have a2; t "  (the second)" have c2
t "  it is named" said "where=batch lane=b2 commit=[0-9a-f]{12}"
t "  and refused at its own turn" [ "$(rc b2)" = 1 ]
t "  without a push" [ "$(pushed b2)" = 0 ]

echo "== commits added while queued"
hold h3
lane a3; enqueue a3; commit a3 later
waitfor "said 'where=head_moved lane=a3'" || true
t "the ticket does not follow HEAD to a commit nobody gated" said "where=head_moved lane=a3 commit=$(git -C "$T/a3" rev-parse HEAD | cut -c1-12)"
free h3; ended a3
t "  the gated commit lands" have a3; t "  and the other waits for its own land" lacks later
hold h4
lane a4; enqueue a4; commit a4 gated; receipt a4 "$(git -C "$T/a4" rev-parse HEAD)"
sleep 3; free h4; ended a4
t "it does follow HEAD to a commit with a receipt" have gated

echo "== the hook finds one missing that the queue did not"
hold h5
for r in a5 b5 c5; do lane "$r"; enqueue "$r"; done
echo "rm -f $R/b5-*" > "$T/hook-a5"
free h5; ended a5; ended c5; ended b5
t "that waiter leaves the batch and the rest land" have a5; t "  (the second)" have c5
t "  after two pushes" [ "$(pushed a5)" = 2 ]
t "  named from the push" said "where=push lane=b5 commit=[0-9a-f]{12}"
t "  its change is not on main" lacks b5
hold h6
for r in a6 b6; do lane "$r"; enqueue "$r"; done
echo "rm -f $R/a6-*" > "$T/hook-a6"
free h6; ended a6; ended b6
t "the holder's own: one push, never a second try alone" [ "$(pushed a6)" = 1 ]
t "  and its waiter lands on its own turn" have b6
t "  the holder's rc is the hook's" [ "$(rc a6)" = 1 ]

echo "== main changes the line beside an edit while the land waits"
main_file() { # <name> <line to change> <text>: main's nine-line file, one line changed, as a landed commit
  git -C "$T/seed" fetch -q origin main; git -C "$T/seed" reset -q --hard FETCH_HEAD
  [ -e "$T/seed/$1" ] || printf 'l%s\n' 1 2 3 4 5 6 7 8 9 > "$T/seed/$1"
  [ -z "${2:-}" ] || python3 -c 'import sys; p,n,t=sys.argv[1:]; l=open(p).read().split("\n"); l[int(n)-1]=t; open(p,"w").write("\n".join(l))' "$T/seed/$1" "$2" "$3"
  git -C "$T/seed" add "$1"; git -C "$T/seed" commit -qm "main: $1 ${2:-}"; git --git-dir="$T/origin.git" fetch -q "$T/seed" HEAD:main
}
edit() { # <lane> <file> <line> <text>: the lane's one commit edits a line of main's file, and is gated
  git -C "$T/$1" reset -q --hard origin/main
  python3 -c 'import sys; p,n,t=sys.argv[1:]; l=open(p).read().split("\n"); l[int(n)-1]=t; open(p,"w").write("\n".join(l))' "$T/$1/$2" "$3" "$4"
  git -C "$T/$1" commit -qam "$4"; receipt "$1" "$(git -C "$T/$1" rev-parse HEAD)"
}
shows() { git --git-dir="$T/origin.git" show "main:$1" | grep -qx "$2"; }
main_file near; hold h8
for r in a8 b8; do lane "$r"; done
edit a8 near 6 "a8 edits six"; edit b8 near 9 "b8 edits nine"; enqueue a8; enqueue b8
main_file near 4 "main edits four"; free h8; ended h8; ended a8; ended b8
t "the holder lands: same lines, new surroundings" shows near "a8 edits six"
t "  and so does its waiter" shows near "b8 edits nine"
t "  on main's new line" shows near "main edits four"
t "  the log says which gated commit it was" grep -q "verdict=pre_push_receipt_ok_replayed commit=[0-9a-f]* source=$(git -C "$T/a8" rev-parse HEAD | cut -c1-12)" "$HOME/.amux/logs/land-gate.log"
lane r8; edit r8 near 2 "r8 edits two"; main_file near 4 "main edits four again"
git -C "$T/r8" fetch -q origin; git -C "$T/r8" rebase -q origin/main; land r8; ended r8
t "a lane's own rebase beside a moved line is not vouched for" [ "$(rc r8)$(pushed r8)" = 10 ]
lane d8; commit d8 other
printf '%s %s %s\n' "$(git -C "$T/d8" rev-parse HEAD)" "$(git -C "$T/d8" rev-parse HEAD~1)" "$(date +%s)" >> "$HOME/.amux/land-gate/replays"
land d8; ended d8
t "nor a recorded replay that changes other lines" [ "$(rc d8)$(pushed d8)" = 10 ]
t "  and it is told so" grep -q "replaying that on today's main changes other lines" "$T/d8.out"

echo "== the check itself is broken"
sed 's/^def receipts(a):$/def receipts(a):\n    raise ImportError("broken")/' "$RULE" > "$T/seed/scripts/land_gate.py"
git -C "$T/seed" commit -qam "a broken rule"
git -C "$T/seed" fetch -q origin; git -C "$T/seed" rebase -q origin/main; git --git-dir="$T/origin.git" fetch -q "$T/seed" HEAD:main
lane a7; land a7; ended a7
t "a check that cannot run refuses nobody: the land goes on to the hook" have a7
t "  and says it did not run" grep -q "verdict=land_receipts_unmeasured" "$T/a7.out"

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
