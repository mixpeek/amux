#!/usr/bin/env bash
# test-land-gate-fold.sh [amux] [case]: one worker's waiting lands share ONE land gate
# (MSG-162392, 2026-12-22: nine gates waited, six of them one worker's).
# Runs the real `amux land` in worktrees of a temp repository whose origin/main
# carries this checkout's land_gate.py with its slow legs replaced: the "rust"
# leg logs the commit it gates and fails on a tree that holds a file named
# bad-*. The pre-push hook is the gate's own --pre-push, so a push with no
# receipt is refused. Temp HOME, local remote, no model, no build. Every case
# has its own repository and HOME, and they run at the same time: one after another
# they passed the push hook's 300 s for one script test on a loaded Mac.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
AM="${1:-$ROOT/amux}"; AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
if [ -z "${2:-}" ]; then
  O="$(mktemp -d "${TMPDIR:-/tmp}/lgfo.XXXXXX")"; trap 'rm -rf -- "${O:?}"' EXIT; rc=0; n=0
  for c in 1 2 3 4 5 6 7 8 9; do { crc=0; bash "$0" "$AM" "$c" > "$O/$c" 2>&1 || crc=$?; echo "$crc" > "$O/$c.rc"; } & done; wait
  for c in 1 2 3 4 5 6 7 8 9; do
    cat "$O/$c"; n=$((n + $(grep -c '^ok ' "$O/$c" || true)))
    # A case that ended early, or checked nothing, is a failure too.
    { [ "$(cat "$O/$c.rc")" = 0 ] && grep -q '^ok ' "$O/$c"; } || { echo "FAIL case $c"; rc=1; }
  done
  [ "$rc" = 0 ] && echo "PASS: land gate fold ($n checks, 9 cases)" || echo "FAIL: land gate fold"
  exit "$rc"
fi
T="$(mktemp -d "${TMPDIR:-/tmp}/lgf.XXXXXX")"; T="$(cd "$T" && pwd -P)"
for v in $(env | grep -oE '^(AMUX|LAND|GIT)_[A-Z0-9_]*' || true); do unset "$v"; done
unset TMUX TMUX_PANE   # amux reads its worker's name from the pane it runs in
export HOME="$T/home" T
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off AMUX_LAND_GATE_SLOT_POLL_S=1 AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SWAP_PCT=0
export AMUX_URL=http://127.0.0.1:9 PYTHONDONTWRITEBYTECODE=1
L="$HOME/.amux/locks/land-gate"; mkdir -p "$L" "$HOME/.amux/logs"
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
t() { local n="$1"; shift; if "$@"; then ok "$n"; else bad "$n"; echo "  gates: $(tr '\n' ';' < "$T/gates")"; fi; }
has() { grep -qa -- "$2" "$T/$1.out"; }
hasnt() { ! has "$@"; }
waitfor() { local i; for i in $(seq 1 180); do eval "$1" && return 0; sleep 0.5; done; echo "  (timed out waiting for: $1)"; return 1; }
cleanup() {
  set +e
  # A gate still in line runs as "amux land" with no path of ours in it: its pid is on its ticket or slot.
  { cat "$L"/wait-* "$L"/slot-*/owner; } 2>/dev/null | awk '/^[0-9]+( |$)/{print $1}' | xargs kill -9 2>/dev/null
  pkill -f "$T/" ; rm -rf -- "${T:?}"
}
trap 'cleanup >/dev/null 2>&1' EXIT

cd "$T" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q "$T/origin.git" main 2>/dev/null
mkdir main/scripts
cp "$ROOT/scripts/land_review.py" "$ROOT/scripts/land_gate_fold.py" "$ROOT/scripts/review-tiers.txt" main/scripts/
python3 - "$ROOT/scripts/land_gate.py" main/scripts/land_gate.py <<'PY'
import sys
src = open(sys.argv[1]).read()
cut = src.rindex('if __name__ == "__main__":')
open(sys.argv[2], "w").write(src[:cut] + '''
def _rust(repo, tree, files, base_tree_fn):
    T = os.environ["T"]
    subjects = git(tree, "log", "--format=%s", "origin/main..HEAD").splitlines()
    with open(T + "/gates", "a") as f:
        f.write("%s | specs=%d\\n" % (" + ".join(reversed(subjects)), MAX_LOCAL_SPECS))
    while os.path.exists(T + "/hold"):
        time.sleep(0.2)
    bad = [f for f in os.listdir(tree) if f.startswith("bad-")]
    return {"verdict": "rust_fail" if bad else "rust_pass", "failing": bad}


def _review(tree, main, composed, tier, key, *a):
    import land_review
    st = land_review.load_state(key)
    if os.path.exists(os.path.join(tree, "bad-review")) and not st["findings"]:
        st["findings"]["F1"] = {"id": "F1", "file": "bad-review", "line": 1, "severity": "important",
                                "status": "open", "title": "a defect in bad review", "failure_scenario": "x"}
        land_review.save_state(st)
    return {"verdict": "review_pass"}


import land_review
land_review.run = _review
rust_leg = _rust
e2e_leg = lambda *a: {"verdict": "e2e_not_affected"}
checks_leg = lambda *a: {"verdict": "checks_none"}
push_hooks_leg = lambda *a: {"verdict": "push_hooks_pass"}
wait_for_load = lambda: {"verdict": "load_ok"}
dep_variant_target = lambda *a, **k: None
''' + src[cut:])
PY
printf 'one\ntwo\nthree\nfour\nfive\n' > main/shared
git -C main add scripts shared; git -C main commit -qm base; git -C main push -q origin HEAD:main 2>/dev/null
cat > main/.git/hooks/pre-push <<'HOOK'
#!/bin/sh
d=$(mktemp -d); git archive origin/main scripts | tar -x -C "$d"
while read -r _ l _ r; do python3 "$d/scripts/land_gate.py" --pre-push --remote "$r" --local "$l" || exit 1; done
HOOK
chmod +x main/.git/hooks/pre-push

# lane NAME FILE CONTENT: a worktree at origin/main with one commit, "NAME change"
lane() {
  git -C main fetch -q origin main
  git -C main worktree add -q --detach "$T/$1" origin/main
  mkdir -p "$(dirname "$T/$1/$2")"; printf '%s\n' "$3" > "$T/$1/$2"
  git -C "$1" add "$2"; GIT_AUTHOR_NAME="author-$1" git -C "$1" commit -qm "$1 change"
}
block() { rm -rf "$L"; mkdir -p "$L/slot-1"; sleep 600 & blocker=$!; echo "$blocker busy 1" > "$L/slot-1/owner"; : > "$T/gates"; }
unblock() { rm -rf "$L/slot-1"; kill "$blocker" 2>/dev/null || true; wait "$blocker" 2>/dev/null || true; }
tickets() { find "$L" -maxdepth 1 -name 'wait-*' 2>/dev/null | wc -l | tr -d ' '; }
# queue WORKER NAME: start its land and wait for its ticket, so the line's order is known
queue() {
  local n; n=$(tickets)
  (cd "$T/$2" && AMUX_WORKER="$1" exec bash "$AM" land > "$T/$2.out" 2>&1) & eval "pid_$2=$!"
  waitfor "[ \$(tickets) -gt $n ]" || { echo "FAIL setup: $2 never queued"; tail -5 "$T/$2.out"; exit 1; }
  sleep 1.1   # tickets sort by second
}
done_all() { local n p prc; for n in "$@"; do p="pid_$n"; prc=0; wait "${!p}" 2>/dev/null || prc=$?; eval "rc_$n=$prc"; done; git -C "$T/main" fetch -q origin main; }
gates() { wc -l < "$T/gates" | tr -d ' '; }
on_main() { grep -qx "author-$1 $1 change" <<< "$(git -C "$T/main" log --format='%an %s' origin/main)"; }   # no pipe: grep -q ends it early
not_on_main() { ! on_main "$1"; }
pid_of() { git -C "$T/main" show "$1" | git patch-id --stable | cut -d' ' -f1; }

case "$2" in
1)
echo "== 1. two waiters of one worker take one gate and both land"
lane a1 a1.txt a; lane b1 b1.txt b
own="$(pid_of "$(git -C b1 rev-parse HEAD)")"   # before the land: it rebases the checkout
block; queue w a1; queue w b1; unblock; done_all a1 b1
t "one gate ran for both ($(gates): $(tr '\n' ';' < "$T/gates"))" [ "$(gates)" = 1 ]
t "it tested both changes" grep -q 'a1 change + b1 change' "$T/gates"
t "each brought its own e2e budget" grep -q 'specs=24' "$T/gates"
t "both lands exit 0" [ "$rc_a1$rc_b1" = 00 ]
t "both are on main under their own authors" eval 'on_main a1 && on_main b1'
m="$(git -C main log --format='%H %s' origin/main | awk '/ b1 change/{print $1}')"
t "with the patch-id the lane committed" [ "$(pid_of "$m")" = "$own" ]
t "the naming commit never lands" eval '! grep -q "land gate fold" <<< "$(git -C main log --format=%s origin/main)"'
t "the waiter says it took no slot" has b1 verdict=land_gate_folded_pass
t "the fold is logged with its count" grep -q 'verdict=land_gate_folded changes=2 commits=2' "$HOME/.amux/logs/land-gate.log"
t "nothing is left in the line" [ -z "$(ls -A "$L")" ]
;;
2)
echo "== 2. a conflicting waiter keeps its place; the others still share"
lane a2 shared "$(printf 'one\nA\nthree')"; lane c2 shared "$(printf 'one\nC\nthree')"; lane b2 b2.txt b
block; touch "$T/hold"; queue w a2; queue w c2; queue w b2; unblock
waitfor '[ "$(gates)" = 1 ]' || true
t "it is not in the stack" grep -q ' + a2 change + b2 change | specs=24$' "$T/gates"
t "it is named" has a2 verdict=land_gate_fold_conflict
w="$(grep -l "^$T/c2\$" "$L"/wait-* 2>/dev/null || true)"
t "its ticket is still in line, unclaimed" eval '[ -f "$w" ] && [ ! -d "$L/fold-${w##*/wait-}" ]'
rm -f "$T/hold"; done_all a2 b2 c2
t "the two that share landed" eval 'on_main a2 && on_main b2 && [ "$rc_a2$rc_b2" = 00 ]'
t "it went on to a gate of its own, and was refused as a conflict" eval 'not_on_main c2 && [ "$rc_c2" != 0 ] && hasnt c2 verdict=land_gate_folded_pass'
;;
3)
echo "== 3. a failing stack falls back to one gate each"
lane a3 a3.txt a; lane x3 bad-review x; lane c3 c3.txt c
block; queue w a3; queue w x3; queue w c3; unblock; done_all a3 x3 c3
t "the stack, then each alone ($(gates))" [ "$(gates)" = 4 ]
t "the last three gates held one change each" [ "$(tail -3 "$T/gates" | grep -c ' + ' || true)" = 0 ]
t "the good ones landed and the bad one did not" eval 'on_main a3 && on_main c3 && not_on_main x3 && [ "$rc_a3$rc_c3" = 00 ] && [ "$rc_x3" = 5 ]'
t "the failure is said, to holder and waiter" eval 'has a3 verdict=land_gate_fold_failed && has c3 verdict=land_gate_fold_released'
t "the stack's review finding moved to the change it is about" grep -q 'verdict=land_gate_fold_failed changes=3 findings_carried=1' "$HOME/.amux/logs/land-gate.log"
t "and is open under that change's own key" eval 'grep -l carried_from "$HOME"/.amux/land-gate/reviews/*.json | xargs grep -q "\"key\": \"subject:x3 change\""'
;;
4)
echo "== 4. another worker's waiter is never touched"
lane a4 a4.txt a; lane o4 o4.txt o
block; touch "$T/hold"; queue w a4; queue other o4; unblock
waitfor '[ "$(gates)" = 1 ]' || true
t "no claim is made on it" [ -z "$(find "$L" -name 'fold-*')" ]
rm -f "$T/hold"; done_all a4 o4
t "two gates, one change each" eval '[ "$(gates)" = 2 ] && ! grep -q " + " "$T/gates"'
t "both landed" eval 'on_main a4 && on_main o4'
;;
5)
echo "== 5. AMUX_LAND_FOLD=0 is one gate per land"
lane a5 a5.txt a; lane b5 b5.txt b
export AMUX_LAND_FOLD=0
block; queue w a5; queue w b5
t "tickets carry no claimable lines" [ "$(cat "$L"/wait-* | wc -l | tr -d ' ')" = 4 ]
unblock; done_all a5 b5; unset AMUX_LAND_FOLD
t "two gates, one change each, both landed" eval '[ "$(gates)" = 2 ] && ! grep -q " + " "$T/gates" && on_main a5 && on_main b5'
;;
6)
echo "== 6. an [owner] change and a land that skips a gate are left out"
lane a6 a6.txt a; lane o6 boundaries.toml o; lane s6 s6.txt s
block; touch "$T/hold"; queue w a6; queue w o6; export AMUX_SKIP_LAND_GATE=1; queue w s6; unset AMUX_SKIP_LAND_GATE; unblock
waitfor '[ "$(gates)" = 1 ]' || true
t "the holder is gated alone" eval '! grep -q " + " "$T/gates"'
t "the owner-gated one is named" has a6 'owner_gated.*verdict=land_gate_fold_skipped'
kill "$pid_o6" "$pid_s6" 2>/dev/null || true; rm -f "$T/hold"; done_all a6 o6 s6
;;
7)
echo "== 7. a claimed waiter: takes no free slot, holds nobody up, starts nothing"
lane a7 a7.txt a; lane b7 b7.txt b; lane o7 o7.txt o; lane m7 m7.txt m
block; touch "$T/hold"
export AMUX_LAND_GATE_SLOTS=2; mkdir "$L/slot-2"; echo "$blocker busy 1" > "$L/slot-2/owner"
queue w a7
mkdir "$T/shim"   # b7 logs every command it starts
for n in ps awk sed head cat git date sysctl mkdir rm sleep; do printf '#!/bin/sh\necho %s >> "%s/calls"\nexec "%s" "$@"\n' "$n" "$T" "$(command -v "$n")" > "$T/shim/$n"; done; chmod +x "$T"/shim/*
PATH="$T/shim:$PATH" queue w b7; queue w m7; queue other o7
rm -rf "$L/slot-1"
waitfor '[ "$(find "$L" -name by | wc -l | tr -d " ")" = 2 ] && [ "$(gates)" = 1 ]' || true
rm -rf "$L/slot-2"
waitfor '[ "$(gates)" = 2 ]' || true
t "the free slot goes past both to the other worker" eval 'tail -1 "$T/gates" | grep -q "^o7 change"'
echo more > m7/m7b.txt; git -C m7 add m7b.txt; git -C m7 commit -qm "m7 second"
sleep 1; : > "$T/calls"; sleep 6
naps="$(grep -c '^sleep' "$T/calls" || true)"; kids="$(grep -vc '^sleep' "$T/calls" || true)"
t "its poll starts nothing but sleep ($naps sleeps, $kids others)" [ "$naps" -gt 0 -a "$kids" = 0 ]
rm -f "$T/hold"; done_all a7 b7 m7 o7
t "b7 landed from the stack" eval 'on_main b7 && has b7 verdict=land_gate_folded_pass'
t "a HEAD that moved is gated again before it lands" eval 'has m7 verdict=land_gate_fold_moved && grep -q "m7 change + m7 second" "$T/gates" && on_main m7'
;;
8)
echo "== 8. a killed holder"
lane a8 a8.txt a; lane b8 b8.txt b
block; touch "$T/hold"; queue w a8; queue w b8; unblock
waitfor '[ "$(gates)" = 1 ] && [ -n "$(find "$L" -name by)" ]' || true
hold="$(head -1 "$L"/fold-*/by)"; kill -9 "$hold"
waitfor 'has b8 verdict=land_gate_fold_holder_gone' || true
t "a killed holder frees its waiter" has b8 verdict=land_gate_fold_holder_gone
rm -f "$T/hold"; done_all b8; wait "$pid_a8" 2>/dev/null || true
t "which is gated itself and lands" eval 'on_main b8 && [ "$rc_b8" = 0 ]'
;;
9)
echo "== 9. a change whose surrounding lines a stacked neighbour edits keeps its own receipt"
lane a9 shared "$(printf 'ONE\ntwo\nthree\nfour\nfive')"; lane b9 shared "$(printf 'one\ntwo\nthree\nFOUR\nfive')"
own="$(pid_of "$(git -C b9 rev-parse HEAD)")"
block; queue w a9; queue w b9; unblock; done_all a9 b9
t "one gate, both landed" eval '[ "$(gates)" = 1 ] && on_main a9 && on_main b9'
m="$(git -C main log --format='%H %s' origin/main | awk '/ b9 change/{print $1}')"
t "stacking did change its patch-id" [ -n "$own" -a "$(pid_of "$m")" != "$own" ]
t "and its own patch-id has a passing receipt" [ -n "$(grep -l "\"$own\"" "$HOME"/.amux/land-gate/receipts/*.json || true)" ]
;;
*) echo "FAIL no case $2"; exit 2 ;;
esac
exit "$fail"
