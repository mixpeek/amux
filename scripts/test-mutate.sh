#!/usr/bin/env bash
# Tests for `scripts/mutate.sh run` (AF-284).
#
# WHY THIS FILE EXISTS: amux verified `run` by using it, and scoped their
# sign-off precisely — they exercised apply, the failing-command path, the
# revert, and the ambiguity refusal, but NOT the killed-by-timeout path or the
# trap-disarm on double-fire. Those two are exactly the cells the author got
# wrong on the first attempt, and they are the reason the tool is safe on a
# shared checkout: a killed command must still revert, exactly once.
#
# Author-only verification of the most safety-critical path is what the peer
# gate exists to prevent, so the fix is not to argue about it — it is to make
# the cells runnable by anyone.
set -euo

# AF-562: the four `if ... then rc=0; else rc=$?; fi` captures below wrap commands
# whose NON-ZERO STATUS IS THE ASSERTION. Under `set -e` a bare `cmd; rc=$?`
# aborts before the capture. `if` is the set -e-safe form; `|| true` is NOT,
# because it would discard the exact value the next line tests. pipefail
# Overridable so the cells below can be run against a DELIBERATELY BROKEN copy,
# which is how they get shown to fail. Never mutate mutate.sh in place to do
# that: bash reads a running script incrementally, so editing the file being
# executed corrupts the running shell ("unexpected EOF"), and the test then
# passes for a reason that has nothing to do with the code.
MUT="${MUTATE_SH:-$(cd "$(dirname "$0")" && pwd)/mutate.sh}"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
fail=0
ok()   { printf '  ok   %s\n' "$1"; }
bad()  { printf '  FAIL %s\n' "$1"; fail=1; }

fresh() { printf 'alpha\nbeta\ngamma\n' > "$TMP/f.txt"; }

# 1. HAPPY PATH: applies, runs, reverts, file identical.
fresh; before=$(cat "$TMP/f.txt")
if out=$("$MUT" run "$TMP/f.txt" beta BETA -- true 2>&1); then rc=0; else rc=$?; fi
[ "$rc" -eq 0 ] && ok "happy path exits 0" || bad "happy path exit $rc"
[ "$(cat "$TMP/f.txt")" = "$before" ] && ok "happy path restores the file" || bad "happy path left residue"

# 2. FAILING COMMAND: the command's exit status is preserved, file restored.
fresh
if "$MUT" run "$TMP/f.txt" beta BETA -- sh -c 'exit 7' >/dev/null 2>&1; then rc=0; else rc=$?; fi
[ "$rc" -eq 7 ] && ok "failing command preserves exit 7" || bad "expected 7, got $rc"
[ "$(cat "$TMP/f.txt")" = "$before" ] && ok "failing command restores the file" || bad "residue after failure"

# 3. THE TOOL ITSELF IS KILLED — the cell amux did not exercise, and the whole
#    reason the trap exists. A killed `mutate.sh` must still revert, and the trap
#    must DISARM so it reverts exactly ONCE: without the disarm, TERM fires the
#    trap and then EXIT fires it again, the second pass finds 0 occurrences and
#    prints "NOT applied" — a failed-restore message after a SUCCESSFUL restore.
#    The file is correct either way; only the message lies, which is the failure
#    this tool exists to prevent, one layer up.
#
#    THE FIRST VERSION OF THIS CELL DID NOT TEST THE TRAP AT ALL. It ran
#    `-- timeout 1 sleep 5`, which kills the CHILD; mutate.sh survives, sees exit
#    124 and takes its ordinary revert path. It passed against a copy with the
#    disarm deleted, which is how it was caught. Killing the tool means signalling
#    the tool.
fresh
"$MUT" run "$TMP/f.txt" beta BETA -- sleep 5 >"$TMP/out" 2>&1 &
mpid=$!
sleep 1
[ "$(cat "$TMP/f.txt")" != "$before" ] && ok "mutation is in place while the command runs" || bad "mutation never landed, so the kill below proves nothing"
kill -TERM "$mpid" 2>/dev/null
if wait "$mpid" 2>/dev/null; then rc=0; else rc=$?; fi
out=$(cat "$TMP/out")
[ "$(cat "$TMP/f.txt")" = "$before" ] && ok "killed TOOL still restores the file" || bad "KILLING THE TOOL LEFT THE MUTATION IN PLACE"
n=$(printf '%s\n' "$out" | grep -c 'revert: LANDED')
[ "$n" -eq 1 ] && ok "killed tool reverts exactly once (trap disarmed)" || bad "reverted $n times — the trap did not disarm"
printf '%s\n' "$out" | grep -q 'NOT applied' && bad "printed a failed-restore message after a successful restore" || ok "no misleading NOT-applied line"

# 3b. A child that dies on its own is the ORDINARY path, not the trap path:
#     exit status preserved, file restored.
fresh
if "$MUT" run "$TMP/f.txt" beta BETA -- timeout 1 sleep 5 >/dev/null 2>&1; then rc=0; else rc=$?; fi
[ "$rc" -eq 124 ] && ok "child killed by timeout preserves exit 124" || bad "expected 124, got $rc"
[ "$(cat "$TMP/f.txt")" = "$before" ] && ok "child killed by timeout restores the file" || bad "residue after child timeout"

# 4. ABSENT TARGET: refuses, and the command must never run.
fresh; rm -f "$TMP/ran"
# EXPECTED TO REFUSE (non-zero). The assertion is the ABSENCE of $TMP/ran on the
# next line, so the status is deliberately discarded here — and `|| true` is the
# right form precisely because nothing reads it (AF-562).
"$MUT" run "$TMP/f.txt" nosuchstring X -- touch "$TMP/ran" >/dev/null 2>&1 || true
[ ! -f "$TMP/ran" ] && ok "absent target never runs the command" || bad "ran the command despite refusing"

# 5. AMBIGUOUS TARGET: refuses rather than half-mutating (the cell amux hit for real).
printf 'dup\ndup\n' > "$TMP/g.txt"; rm -f "$TMP/ran"
# Same: refusal is expected, and the two assertions below read the FILESYSTEM,
# not the status.
"$MUT" run "$TMP/g.txt" dup X -- touch "$TMP/ran" >/dev/null 2>&1 || true
[ ! -f "$TMP/ran" ] && ok "ambiguous target never runs the command" || bad "ran the command on an ambiguous target"
[ "$(cat "$TMP/g.txt")" = "$(printf 'dup\ndup\n')" ] && ok "ambiguous target leaves the file untouched" || bad "half-mutated an ambiguous file"

# 6. LIMITS (2026-12-23: a mutation that made a loop endless ran three hours to
#    43 GB after its caller had gone). Each stops the whole tree, reverts, exits
#    125, says it is no verdict, and leaves a line in the log.
export MUTATE_LIMIT_LOG="$TMP/limits.log"
gone() { for _ in $(seq 1 50); do kill -0 "$1" 2>/dev/null || return 0; sleep 0.2; done; return 1; }
limited() { # <what> <expected words> <command file>: with the MUTATE_* limits already exported
  fresh; rm -f "$TMP/pid"; : > "$TMP/limits.log"
  if "$MUT" run "$TMP/f.txt" beta BETA -- bash -c "python3 '$3' '$TMP/pid' | cat" >"$TMP/out" 2>&1; then rc=0; else rc=$?; fi
  [ "$rc" -eq 125 ] && ok "$1: exits 125" || bad "$1: expected 125, got $rc: $(tail -2 "$TMP/out")"
  [ "$(cat "$TMP/f.txt")" = "$before" ] && ok "$1: the file is restored" || bad "$1: residue"
  if [ -s "$TMP/pid" ] && gone "$(cat "$TMP/pid")"; then ok "$1: the process inside the pipe is stopped"; else bad "$1: left running: $(cat "$TMP/pid" 2>/dev/null)"; fi
  grep -q "$2" "$TMP/out" && grep -q 'NOT a verdict' "$TMP/out" && grep -q 'verdict=mutate_run_limit' "$TMP/limits.log" \
    && ok "$1: says why, and logs it" || bad "$1: $(cat "$TMP/out" "$TMP/limits.log")"
}
printf 'import os,sys,time\nopen(sys.argv[1],"w").write(str(os.getpid()))\nwhile True: time.sleep(0.05)\n' > "$TMP/loop.py"
printf 'import os,sys,time\nopen(sys.argv[1],"w").write(str(os.getpid()))\nb=bytearray(os.urandom(1<<20))*400\ntime.sleep(300)\n' > "$TMP/hog.py"
MUTATE_TIMEOUT_S=3; export MUTATE_TIMEOUT_S; limited "endless loop" 'ran past 3 s' "$TMP/loop.py"
MUTATE_TIMEOUT_S=100 MUTATE_MAX_GB=0.2; export MUTATE_TIMEOUT_S MUTATE_MAX_GB; limited "memory" 'GB, over 0.2' "$TMP/hog.py"
unset MUTATE_TIMEOUT_S MUTATE_MAX_GB

# 7. A signal to the tool stops the command at once, not when it would have ended.
fresh; rm -f "$TMP/pid"
"$MUT" run "$TMP/f.txt" beta BETA -- python3 "$TMP/loop.py" "$TMP/pid" >"$TMP/out" 2>&1 & mp=$!
for _ in $(seq 1 150); do [ -s "$TMP/pid" ] && break; sleep 0.2; done
kill -TERM "$mp"; if gone "$mp"; then ok "a signal ends the tool while its command loops"; else bad "still waiting for the command"; kill -9 "$mp" 2>/dev/null || true; fi
gone "$(cat "$TMP/pid")" && ok "and stops the command" || { bad "command left running"; kill -9 "$(cat "$TMP/pid")" 2>/dev/null || true; }
[ "$(cat "$TMP/f.txt")" = "$before" ] && ok "and the file is restored" || bad "residue after a signal"

# 8. A survey does not count a stopped command as a killed mutation.
printf 'if a == b:\n' > "$TMP/s.txt"
MUTATE_TIMEOUT_S=2 "$MUT" survey "$TMP/s.txt" --stop-at '' -- python3 "$TMP/loop.py" "$TMP/pid" >"$TMP/out" 2>&1 || true
grep -q '0 killed, 0 SURVIVED' "$TMP/out" && grep -q '1 NOT MEASURED' "$TMP/out" && ok "a survey reports it as not measured" || bad "survey: $(tail -3 "$TMP/out")"

# 9. A build stopped at its limit is not a type error (land review, 2026-12-23).
printf 'go(alpha, beta)\n' > "$TMP/c.txt"
MUTATE_TIMEOUT_S=2 "$MUT" seams "$TMP/c.txt" --build "python3 $TMP/loop.py $TMP/pid" -- true >"$TMP/out" 2>&1 || true
grep -q '0 held-by-types, 0 killed, 0 SURVIVED' "$TMP/out" && grep -q '1 NOT MEASURED' "$TMP/out" && ok "a stopped build is not held-by-types" || bad "seams: $(tail -4 "$TMP/out")"

[ "$fail" -eq 0 ] && echo "PASS" || echo "FAIL"
exit "$fail"
