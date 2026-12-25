#!/usr/bin/env bash
# test-land-review-ahead.sh [amux]: `amux land` starts the change's review before
# anything else, the land gate reuses that answer, and a changed patch is reviewed.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
AM="${1:-$HERE/../amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lra.XXXXXX")"; mkdir -p "$H/.amux/logs/land" "$H/tmp"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
git config user.email t@t; git config user.name t
mkdir -p scripts
cp "$HERE/land_review.py" scripts/
# A stand-in gate that reviews as land_gate.py does and says how it was answered.
cat > scripts/land_gate.py <<'PY'
import os, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
def load_tiers(repo): return {}, "test"
def tier_for(tiers, files, lines): return "quick"
if __name__ == "__main__":
    import land_review as lr
    g = lambda *a: subprocess.run(["git", *a], capture_output=True, text=True, check=True).stdout.strip()
    head, base = g("rev-parse", "HEAD"), g("merge-base", "origin/main", "HEAD")
    r = lr.run(".", base, head, "quick", lr.change_key(".", base, head), "", "origin/main")
    open(os.path.join(os.environ["HOME"], "gate"), "a").write("%s %s\n" % (r["mode"], r["verdict"]))
    sys.exit(1)  # stop here: this test is about the review, and nothing is to be pushed
PY
# A slow reviewer that counts its calls and notes what its checkout holds.
cat > "$H/claude" <<'SH'
#!/bin/sh
sleep 3
echo call >> "$HOME/calls"
cat f > "$HOME/saw"
echo '{"structured_output": {"findings": [], "summary": "no issues"}}'
SH
chmod +x "$H/claude"
echo a > f; git add f scripts; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
echo b > f; git commit -qm one -- f
fail=0
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
calls() { if [ -f "$H/calls" ]; then wc -l < "$H/calls" | tr -d ' '; else echo 0; fi; }
run() { HOME="$H" TMPDIR="$H/tmp" CC_HOME="$H/.amux" AMUX_HOME="$H/.amux" AMUX_URL="http://127.0.0.1:9" AMUX_LAND_NOTIFY=0 \
  AMUX_LAND_GATE_HOME="$H/.amux/land-gate" AMUX_LAND_REVIEW_CLAUDE="$H/claude" AMUX_LAND_PRECHECK="${PRE:-true}" \
  AMUX_WORKER=lane-x bash "$AM" land --tries 1 --no-batch "$@" 2>"$H/err"; }
last() { tail -1 "$H/gate" 2>/dev/null; }

git update-index --assume-unchanged f
echo "someone else's draft" > f          # uncommitted: the early review must not read it
run; ok "the gate reused the review the land had started" "$(last)" "reused review_pass"
ok "one review was paid for" "$(calls)" 1
ok "the early review read the commit, in a checkout of its own" "$(cat "$H/saw")" b
if grep -q 'review started for' "$H/err"; then echo "ok   the land says so"; else echo "FAIL the land said nothing"; cat "$H/err"; fail=1; fi
echo b > f; git update-index --no-assume-unchanged f

run; ok "landing the same patch again asks nothing" "$(last) $(calls)" "reused review_pass 1"

echo c > f; git commit -q --amend -m one -- f
run; ok "a changed patch is reviewed again" "$(last) $(calls)" "reused review_pass 2"
ok "and it was the new patch that was read" "$(cat "$H/saw")" c

echo d > f; git commit -q --amend -m one -- f
AMUX_LAND_REVIEW_AHEAD=0 run
ok "with the early start off, the gate reviews the changed patch itself" "$(last) $(calls)" "incremental review_pass 3"

echo e > f; git commit -q --amend -m two -- f
n="$(wc -l < "$H/gate")"
PRE=false run
ok "a land its precheck refuses never reached the gate" "$(wc -l < "$H/gate")" "$n"
i=0; while [ $i -lt 30 ] && [ "$(calls)" -lt 4 ]; do sleep 1; i=$((i + 1)); done
run; ok "and the next land reuses the review it had started" "$(last) $(calls)" "reused review_pass 4"
i=0; while [ $i -lt 30 ] && ls "$H/tmp" | grep -q amux-land-; do sleep 1; i=$((i + 1)); done
ok "no checkout or copy is left behind" "$(ls "$H/tmp" | grep -c amux-land-) $(git worktree list | wc -l | tr -d ' ')" "0 1"
cd / && rm -rf -- "${H:?}"
exit $fail
