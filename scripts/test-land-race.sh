#!/usr/bin/env bash
# test-land-race.sh [amux]: main moves under a land's push. What was checked and cannot have changed is
# not checked again. Real `amux land` processes on a scratch repository with a slow render, a slow land
# precheck and the real receipt rule, whose main moves from inside the push hook.
#
# 2026-12-26: a batch held main for over an hour and lost it three times, at 8 to 15 minutes a round.
set -euo pipefail
cd "$(dirname "$0")/.."
AM="${1:-$PWD/amux}"
case "$AM" in /*) ;; *) AM="$PWD/$AM" ;; esac
RULE="$PWD/scripts/land_gate.py"
T="$(mktemp -d "${TMPDIR:-/tmp}/lrace.XXXXXX")"; T="$(cd "$T" && pwd -P)"
for v in $(compgen -v | grep -E '^(AMUX_|CC_|GIT_)' || true); do unset "$v"; done
export HOME="$T/home" AMUX_URL="http://127.0.0.1:9" AMUX_TOOL_TRIED=1 AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off T
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t.test GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t.test
mkdir -p "$HOME/.amux/logs" "$HOME/.amux/land-gate/receipts"
R="$HOME/.amux/land-gate/receipts"; LOG="$HOME/.amux/logs/land.log"
pass=0; fail=0; pids=""
ok()  { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/       /' | tail -16; }
t() { local what="$1"; shift; if "$@"; then ok "$what"; else bad "$what" "$(tail -16 "$LOG" 2>/dev/null | cut -c1-260)"; fi; }
cleanup() { rm -f "$T"/gate-*; for p in $pids; do kill "$p" 2>/dev/null || true; done; pkill -f "$T/" 2>/dev/null || true; wait 2>/dev/null || true; rm -rf -- "${T:?}"; }
trap cleanup EXIT
waitfor() { local _; for _ in $(seq 1 240); do eval "$1" && return 0; sleep 0.5; done; return 1; }

git init -q --bare --initial-branch=main "$T/origin.git"
git clone -q "$T/origin.git" "$T/seed" 2>/dev/null
mkdir -p "$T/seed/scripts" "$T/seed/.githooks" "$T/seed/.amux" "$T/seed/src"
cp "$RULE" "$T/seed/scripts/land_gate.py"; printf 'l%s\n' 1 2 3 4 5 6 7 8 9 > "$T/seed/shared"
echo one > "$T/seed/src/a"; echo one > "$T/seed/list"
cat > "$T/seed/.amux/land.conf" <<'CONF'
[amux]
	landRegenerable = list
	landRegenerateInput = src
	landRegenerateInput = list
	landRegenerateInput = gen.sh
	landRegenerate = sh gen.sh
CONF
printf '#!/bin/sh\n[ "${AMUX_LAND_PRECHECK_MODE:-}" = batch ] || exit 0\necho "$2 $(git show "$2:list" | tr "\\n" ,)" >> "$T/prechecks"; sleep 3\necho "land-precheck: clean"\n' > "$T/seed/.githooks/land-precheck"
chmod +x "$T/seed/.githooks/land-precheck"
# The push hook renders too, to compare; only the land's own renders are counted.
printf '[ -n "$AMUX_LAND_HOLDER_PID" ] || { echo r >> "$T/renders"; sleep 3; }\ncat src/* > list\n' > "$T/seed/gen.sh"
git -C "$T/seed" add .; git -C "$T/seed" commit -qm base; git --git-dir="$T/origin.git" fetch -q "$T/seed" HEAD:main

cat > "$T/move" <<'MOVE'
#!/bin/bash
# move <file> <line or -> <text>: main gains a commit that sets one line of a file, or adds the file
set -e; exec 9> "$T/move.lock"
git -C "$T/seed" fetch -q origin main; git -C "$T/seed" reset -q --hard FETCH_HEAD
if [ "$2" = - ]; then echo "$3" > "$T/seed/$1"; else sed "$2s/.*/$3/" "$T/seed/$1" > "$T/m" && cp "$T/m" "$T/seed/$1"; fi
git -C "$T/seed" add "$1"; git -C "$T/seed" commit -qm "main: $3"; git --git-dir="$T/origin.git" fetch -q "$T/seed" HEAD:main
MOVE
chmod +x "$T/move"
receipt() {
  local id; id="$(git -C "$T/$1" show "$2" | git patch-id --stable | cut -d' ' -f1)"
  printf '{"pass": true, "at": %s, "secs": 1, "commit_patch_ids": ["%s"]}' "$(date +%s)" "$id" > "$R/$1-${2:0:10}.json"
}
# lane NAME FILE LINE TEXT: a clone with one gated commit; its push hook runs $T/hook-NAME-<nth push> first.
lane() {
  git clone -q "$T/origin.git" "$T/$1" 2>/dev/null
  if [ "$3" = - ]; then echo "$4" > "$T/$1/$2"; else sed "$3s/.*/$4/" "$T/$1/$2" > "$T/e" && cp "$T/e" "$T/$1/$2"; fi
  git -C "$T/$1" add .; git -C "$T/$1" commit -qm "$1: $4"; receipt "$1" "$(git -C "$T/$1" rev-parse HEAD)"
  cat > "$T/$1/.git/hooks/pre-push" <<HOOK
#!/bin/sh
echo "$1" >> "$T/pushes"; n=\$(grep -cx "$1" "$T/pushes")
while [ -e "$T/gate-$1" ]; do : > "$T/holding-$1"; sleep 0.2; done
[ ! -e "$T/hook-$1-\$n" ] || . "$T/hook-$1-\$n"
while read -r _ l _ r; do python3 "$RULE" --pre-push --remote "\$r" --local "\$l" || exit 1; done
HOOK
  chmod +x "$T/$1/.git/hooks/pre-push"
}
land() { (cd "$T/$1" && rc=0; AMUX_WORKER="$1" AMUX_SESSION="$1" bash "$AM" land --no-gate ${2:-} > "$T/$1.out" 2>&1 || rc=$?; echo "$rc" > "$T/$1.rc") & pids="$pids $!"; }
ended() { local n; for n in "$@"; do waitfor "[ -e \"$T/$n.rc\" ]" || true; done; }
rc() { cat "$T/$1.rc" 2>/dev/null || echo "still running"; }
shows() { git --git-dir="$T/origin.git" show "main:$1" 2>/dev/null | grep -qx "$2"; }
said() { grep -qE "$1" "$LOG"; }
count() { grep -cE "$2" "$1" 2>/dev/null || true; }
queue() { ls "$Q" 2>/dev/null | grep -c '^0' || true; }
hold() { lane "$1" "$1.txt" - "$1"; touch "$T/gate-$1"; land "$1" --no-batch; waitfor "[ -e \"$T/holding-$1\" ]" || { bad "setup: $1 never reached its push" "$(cat "$T/$1.out")"; exit 1; }; }
free() { rm -f "$T/gate-$1"; }
enqueue() { local n; n="$(queue)"; land "$1"; waitfor "[ \$(queue) -gt $n ]" || { bad "setup: $1 never queued" "$(cat "$T/$1.out")"; exit 1; }; sleep 1.1; }
start() { : > "$T/pushes"; : > "$T/renders"; : > "$T/prechecks"; }
Q="$HOME/.amux/locks/land-$(printf '%s %s' "$T/origin.git" main | shasum | cut -c1-16).q"

echo "== main moves twice under a batch, on files of its own"
start; hold h1; lane a1 src/a - "a1 in src"; lane b1 shared 9 "b1 edits nine"; enqueue a1; enqueue b1
echo "$T/move foreign1 - x" > "$T/hook-a1-1"; echo "$T/move foreign2 - x" > "$T/hook-a1-2"
: > "$T/renders"; : > "$T/prechecks"; free h1; ended h1 a1 b1
t "the batch lands: the holder" shows src/a "a1 in src"
t "  and its waiter" shows shared "b1 edits nine"
t "  after main's two commits" shows foreign2 x
t "  on the third push of the same hold" [ "$(count "$T/pushes" '^a1$')" = 3 ]
t "  with one render" [ "$(count "$T/renders" .)" = 1 ]
t "  and one stack" [ "$(count "$LOG" 'a1 stack built in')" = 1 ]
t "  each reuse is logged" [ "$(count "$LOG" 'a1 .*verdict=land_retry_reused')" = 2 ]
t "  and the seconds of each phase, with the races" said "a1 verdict=land_timeline outcome=landed .*stack_s=[0-9]+ regen_s=[0-9]+ precheck_s=[0-9]+ pushing_s=[0-9]+ tries=1 races=2 reused=2"
t "  the waiter is told it landed" [ "$(rc b1)" = 0 ]

echo "== the precheck runs beside the render"
t "it read the stack before the render and, since that changed a file, the rendered one" [ "$(count "$T/prechecks" .)" = 2 ]
t "  and the last answer is about the rendered file" [ "$(tail -1 "$T/prechecks" | cut -d' ' -f2-)" = "a1 in src," ]
start; hold h2; lane a2 a2.txt - a2; lane b2 b2.txt - b2; enqueue a2; enqueue b2; : > "$T/renders"; : > "$T/prechecks"; free h2; ended h2 a2 b2
t "with no input of the render changed there is no render" [ "$(count "$T/renders" .)" = 0 ]
t "  and one precheck" [ "$(count "$T/prechecks" .)" = 1 ]

echo "== main moves twice on a file the batch also changes"
start; hold h3; lane a3 shared 2 "a3 edits two"; lane b3 b3.txt - b3; enqueue a3; enqueue b3
echo "$T/move shared 6 'main edits six'" > "$T/hook-a3-1"; echo "$T/move shared 8 'main edits eight'" > "$T/hook-a3-2"
free h3; ended h3 a3 b3
t "nothing is reused" [ "$(count "$LOG" 'a3 .*verdict=land_retry_reused')" = 0 ]
t "  and the reason is logged" [ "$(count "$LOG" 'a3 .*verdict=land_retry_full why=shared_file')" = 2 ]
t "after the second loss the holder lands its own change alone" said "a3 .*verdict=land_retry_alone"
t "  it is on main, with main's lines" shows shared "a3 edits two"
t "  (the last of them)" shows shared "main edits eight"
t "  and the waiter lands on its own turn" shows b3.txt b3
t "  both end well" [ "$(rc a3)$(rc b3)" = 00 ]

echo "== main and the batch both change an input of the render"
start; hold h4; lane a4 src/b - "a4 in src"; enqueue a4; echo "$T/move src/c - 'main in src'" > "$T/hook-a4-1"
: > "$T/renders"; free h4; ended h4 a4
t "the full round runs, and says why" said "a4 .*verdict=land_retry_full why=regenerate_input"
t "  so the rendered file holds both" eval 'shows list "a4 in src" && shows list "main in src"'

echo "$pass passed, $fail failed"
[ "$fail" = 0 ]
