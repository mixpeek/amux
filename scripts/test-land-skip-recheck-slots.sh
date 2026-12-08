#!/usr/bin/env bash
# test-land-skip-recheck-slots.sh [amux]: the slot half of
# test-land-skip-recheck.sh (s1, s2, ks, kc: one skip-recheck at a time, a
# dead or reused-pid waiter's slot taken back, AMUX_LAND_RECHECK_SKIPPED=0).
# Split so each half fits the pre-push hook's 300 s cap per script test.
LSR_PART=slots exec bash "$(dirname "$0")/test-land-skip-recheck.sh" "$@"
