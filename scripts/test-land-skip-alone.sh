#!/usr/bin/env bash
# test-land-skip-alone.sh [amux]: a land run with LAND_PRECHECK_SKIP set joins
# no batch and batches no one (mixpeek-meta-worker, 12-06: the docs escape
# 072ba249756 rode a batch with LAND_PRECHECK_SKIP=tests, so a red it carried
# would have bisected other lanes' commits). Run twice: the skip on the land
# that holds next, then on the waiter behind it. `first` (clone a) holds the
# lock in a push hook while `holder` (worktree b) and `waiter` (clone c) queue.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
fail=0
run() { # <who carries the skip: holder|waiter>
  local skip="$1" T q log
  T="$(mktemp -d "${TMPDIR:-/tmp}/lsa.XXXXXX")"; T="$(cd "$T" && pwd -P)"
  (
  export HOME="$T/home"; mkdir -p "$HOME"
  export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
  export AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off
  cd "$T" || exit 1
  git init -q --bare --initial-branch=main origin.git
  git clone -q "$T/origin.git" a 2>/dev/null
  echo base > a/base; git -C a add base; git -C a commit -qm base; git -C a push -q origin HEAD:main 2>/dev/null
  git -C a worktree add -q --detach "$T/b" origin/main
  git clone -q "$T/origin.git" c 2>/dev/null
  printf '#!/bin/sh\nn=$(( $(cat "%s/n" 2>/dev/null || echo 0) + 1 )); echo $n > "%s/n"\nwhile [ -e "%s/gate$n" ]; do sleep 0.2; done\n' "$T" "$T" "$T" > a/.git/hooks/pre-push
  chmod +x a/.git/hooks/pre-push; touch "$T/gate1"
  echo 1 > a/one; git -C a add one; git -C a commit -qm "first change"
  echo 2 > b/two; git -C b add two; git -C b commit -qm "holder change"
  echo 3 > c/three; git -C c add three; git -C c commit -qm "waiter change"
  waitfor() { local i; for i in $(seq 1 240); do eval "$1" && return 0; sleep 0.5; done; return 1; }  # 120 s: a loaded box (load 26) took over 60 s to reach the first push
  hs=""; ws=""; [ "$skip" = holder ] && hs=tests; [ "$skip" = waiter ] && ws=tests
  (cd a && AMUX_WORKER=first bash "$AM" land --no-batch > "$T/first.out" 2>&1) &
  waitfor '[ "$(cat "$T/n" 2>/dev/null)" = 1 ]' || { echo "FAIL $skip: first never reached its push: $(tail -5 "$T/first.out")"; exit 1; }
  (cd b && AMUX_WORKER=holder LAND_PRECHECK_SKIP="$hs" bash "$AM" land > "$T/holder.out" 2>&1) &
  waitfor 'q="$(ls -d "$HOME"/.amux/locks/land-*.q 2>/dev/null | head -1)"; [ -n "$q" ] && ls "$q" | grep -q .' || { echo "FAIL $skip: holder never queued"; exit 1; }
  q="$(ls -d "$HOME"/.amux/locks/land-*.q | head -1)"; sleep 1.1
  (cd c && AMUX_WORKER=waiter LAND_PRECHECK_SKIP="$ws" bash "$AM" land > "$T/waiter.out" 2>&1) &
  waitfor '[ "$(ls "$q" | wc -l | tr -d " ")" -ge 2 ]' || { echo "FAIL $skip: waiter never queued"; exit 1; }
  rm -f "$T/gate1"
  log="$HOME/.amux/logs/land.log"
  waitfor 'grep -q "waiter landed" "$log" && grep -q "holder landed" "$log"' || { echo "FAIL $skip: both did not land: $(grep -a 'landed' "$log")"; exit 1; }
  r=0
  grep -q "$skip verdict=land_skip_lands_alone: LAND_PRECHECK_SKIP=tests" "$log" \
    && echo "ok   ($skip skips) the skipping land says it lands alone" || { echo "FAIL $skip: no land_skip_lands_alone"; r=1; }
  ! grep -q "holder landed .* with waiter" "$log" && ! grep -q "waiter landed in a batch" "$log" \
    && echo "ok   ($skip skips) the holder did not carry the waiter; each landed on its own" || { echo "FAIL $skip: batched: $(grep -a 'landed' "$log")"; r=1; }
  git --git-dir="$T/origin.git" cat-file -e main:two 2>/dev/null && git --git-dir="$T/origin.git" cat-file -e main:three 2>/dev/null \
    && echo "ok   ($skip skips) both changes are on main" || { echo "FAIL $skip: main lacks a change"; r=1; }
  exit $r
  ) || fail=1
  pkill -f "$T/" 2>/dev/null; sleep 0.5; rm -rf -- "${T:?}"
}
run holder
run waiter
exit $fail
