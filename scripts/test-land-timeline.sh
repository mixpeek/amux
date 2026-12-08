#!/usr/bin/env bash
# test-land-timeline.sh [amux]: every land writes one verdict=land_timeline
# line with its spans, and `amux land stats` prints p50/p90 per span from
# land.log (docs/design/ci-under-a-minute.md, "A land request on main in about
# a minute, p90"; mixpeek-meta-worker asked for a measured ticket-to-main).
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/ltl.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
trap 'cd / && rm -rf -- "${H:?}"' EXIT
cd "$H" || exit 1
fail=0; ok() { echo "ok   $*"; }; bad() { fail=1; echo "FAIL $*"; }
L="$H/.amux/logs/land.log"
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git a 2>/dev/null; git -C a config user.email t@t; git -C a config user.name t
(cd a && echo a > f && git add f && git commit -qm base && git push -q --no-verify origin HEAD:main 2>/dev/null)
(cd a && echo b > f && git add f && git commit -qm two)
(cd a && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=tl AMUX_LAND_REMOTE_LEASE_POLL_S=1 bash "$AM" land --tries 2 --no-batch > "$H/tl.out" 2>&1); rc=$?
line="$(grep -a 'verdict=land_timeline' "$L" | tail -1)"
[ "$rc" = 0 ] && [ "$(git -C a show origin/main:f 2>/dev/null)" = b ] && ok "the land lands (rc $rc)" || bad "land rc=$rc: $(tail -3 "$H/tl.out")"
printf '%s' "$line" | grep -qE 'outcome=landed rc=0 sha=[0-9a-f]{7,} gate_s=- enqueue_s=[0-9]+ queued_s=[0-9]+ lease_wait_s=[0-9]+ compose_s=[0-9]+ push_s=[0-9]+ total_s=[0-9]+' \
  && ok "a landed land writes one timeline line with every span it entered" || bad "timeline line: '$line'"
[ "$(grep -ac 'verdict=land_timeline' "$L")" = 1 ] && ok "exactly one line per land" || bad "count $(grep -ac 'verdict=land_timeline' "$L")"
# Stats over a synthetic log: values chosen so p50 and p90 are known.
S="$H/synthetic.log"; now="$(date -u +%FT%TZ)"
for t in 10 20 30 40 50 60 70 80 90 100; do
  echo "$now lane verdict=land_timeline outcome=landed rc=0 sha=abc1234 gate_s=- enqueue_s=1 queued_s=$t lease_wait_s=2 compose_s=3 push_s=4 total_s=$(( t + 10 )) [k]" >> "$S"
done
echo "$now lane verdict=land_timeline outcome=failed rc=7 sha=abc1234 gate_s=- enqueue_s=1 queued_s=9999 lease_wait_s=- compose_s=- push_s=- total_s=9999 [k]" >> "$S"
echo "2020-01-01T00:00:00Z lane verdict=land_timeline outcome=landed rc=0 sha=old gate_s=- enqueue_s=1 queued_s=5000 lease_wait_s=2 compose_s=3 push_s=4 total_s=5000 [k]" >> "$S"
out="$(HOME="$H" bash "$AM" land stats --since-h 24 --log "$S")"
printf '%s\n' "$out" | grep -qE '^  queued_s +10 +50s +1m30s +1m40s$' && ok "p50 and p90 per span over the landed lands in the window" || bad "stats: $out"
printf '%s\n' "$out" | grep -qE '^  total_s +10 +1m00s +1m40s +1m50s$' && ok "total_s is the land's start to main" || bad "total: $out"
printf '%s\n' "$out" | grep -q 'outcomes: failed 1, landed 10' && ok "a failed land is counted, and kept out of the spans" || bad "outcomes: $out"
printf '%s\n' "$out" | grep -q '11 land(s) (12 timeline line(s) in the file)' && ok "a land outside the window is left out, and the count says so" || bad "window: $out"
o2="$(HOME="$H" bash "$AM" land stats --log "$H/none.log" 2>&1)"; r2=$?
[ "$r2" = 1 ] && printf '%s' "$o2" | grep -q 'verdict=land_stats_unmeasured' && ok "an unreadable log is unmeasured, never an empty table" || bad "missing log: rc=$r2 $o2"
exit $fail
