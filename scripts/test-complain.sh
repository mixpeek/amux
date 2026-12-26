#!/usr/bin/env bash
# amux complain (MSG-165934): a complaint is one file in the inbox, needs what
# happened, how to reproduce it and what it cost, and a task gets two.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
H=$(mktemp -d -t complain-test.XXXXXX)
trap 'rm -rf "${H:?}"' EXIT
# Outside a pane, so the CLI takes the identity from the environment (inside
# one it corrects a stale AMUX_SESSION from the pane name, AMUX-4033).
unset TMUX TMUX_PANE
export AMUX_HOME="$H" AMUX_SESSION=lane-a AMUX_WORKER=lane-a AMUX_COMPLAINTS_TO=amux-frustrations
FAILED=0; CELLS=0
cell() { # <label> <expected rc 0|1> <command...>
  local label="$1" want="$2"; shift 2
  CELLS=$((CELLS + 1))
  if "$@" >/dev/null 2>&1; then got=0; else got=1; fi
  if [[ "$got" == "$want" ]]; then echo "  ok    $label"; else echo "  FAIL  $label"; FAILED=$((FAILED + 1)); fi
}
n() { find "$H/complaints" -name '*.json' 2>/dev/null | wc -l | tr -d ' '; }

cell "a complaint with all three fields is filed" 0 bash amux complain --card T-1 --what "flaky test x" --repro "run y twice" --cost "20 min"
[[ "$(n)" == 1 ]] && echo "  ok    one file in the inbox" || { echo "  FAIL  one file in the inbox ($(n))"; FAILED=$((FAILED + 1)); }
CELLS=$((CELLS + 1))
cell "a complaint missing its cost is refused" 1 bash amux complain --card T-1 --what "a" --repro "b"
[[ "$(n)" == 1 ]] && echo "  ok    the refused one wrote nothing" || { echo "  FAIL  the refused one wrote nothing ($(n))"; FAILED=$((FAILED + 1)); }
CELLS=$((CELLS + 1))
cell "--stdin reads What:, Repro: and Cost: lines" 0 bash -c 'printf "What: a stale doc\nsays port 8822\nRepro: open docs/x.md\nCost: a wrong curl\n" | bash amux complain --card T-1 --stdin'
cell "a third complaint for the same task is refused" 1 bash amux complain --card T-1 --what "c" --repro "d" --cost "e"
cell "another task has its own two" 0 bash amux complain --card T-2 --what "c" --repro "d" --cost "e"
cell "another worker has its own two" 0 env AMUX_SESSION=lane-b AMUX_WORKER=lane-b bash amux complain --card T-1 --what "c" --repro "d" --cost "e"
cell "the stdin complaint kept its second line" 0 bash -c "grep -rq 'says port 8822' '$H/complaints'"
cell "each file names who sent it and where it goes" 0 bash -c "grep -rq '\"to\": \"amux-frustrations\"' '$H/complaints' && grep -rq '\"from\": \"lane-b\"' '$H/complaints'"
cell "ls counts what was filed" 0 bash -c "bash amux complain ls | grep -q '^4 complaint(s)'"
ID=$(basename "$(find "$H/complaints" -name '*.json' | head -1)" .json)
cell "the receiving lane marks one grouped in its card" 0 bash amux complain mark "$ID" --card AF-1
cell "a marked complaint names the card" 0 bash -c "grep -rq '\"handled_in\": \"AF-1\"' '$H/complaints'"
cell "ls counts it as no longer open" 0 bash -c "bash amux complain ls | grep -q '3 open'"
cell "the nightly gate fires with open complaints" 0 bash scripts/complaints-pending.sh amux-frustrations
cell "the nightly gate skips a lane with none" 1 bash scripts/complaints-pending.sh nobody-lane
echo
if [[ "$FAILED" -eq 0 ]]; then echo "PASS ($CELLS outcome cells)"; else echo "FAIL ($FAILED of $CELLS)"; exit 1; fi
