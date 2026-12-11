#!/usr/bin/env bash
# The deploy build yields on a strained Mac (Mac cpu RCA 20261211-111132):
# at or over the strained load per core it runs at nice >= 10 on half the
# cores and logs verdict=deploy_build_yielded_to_strained_host; on a quiet Mac
# it keeps the configured nice and jobs. Runs the shipped block, not a copy.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
block="$(sed -n '/# BEGIN strained-yield/,/# END strained-yield/p' "$here/rust-auto-build.sh")"
[ -n "$block" ] || { echo "FAIL: strained-yield block not found"; exit 1; }
run() { # load cores nice jobs -> prints "nice jobs" and the verdict line if any
  bash -c "AMUX_TEST_LOAD1=$1 AMUX_TEST_CORES=$2 DEPLOY_NICE=$3 DEPLOY_JOBS=$4; $block
echo \"result \$DEPLOY_NICE \$DEPLOY_JOBS\""
}
fail=0
out="$(run 48.0 28 0 28)"
echo "$out" | grep -q "result 10 14" || { echo "FAIL strained: $out"; fail=1; }
echo "$out" | grep -q "verdict=deploy_build_yielded_to_strained_host" || { echo "FAIL strained: no verdict: $out"; fail=1; }
out="$(run 12.0 28 0 28)"
echo "$out" | grep -q "result 0 28" || { echo "FAIL quiet: $out"; fail=1; }
echo "$out" | grep -q "verdict=" && { echo "FAIL quiet: logged a yield: $out"; fail=1; }
out="$(run 48.0 28 15 8)"
echo "$out" | grep -q "result 15 8" || { echo "FAIL strained keeps a stricter nice and fewer jobs: $out"; fail=1; }
[ "$fail" = 0 ] && echo "PASS deploy strained-yield (3 cases)"
exit $fail
