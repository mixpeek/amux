#!/usr/bin/env bash
# test-land-recover.sh [amux]: a restart that kills every waiting land does not
# lose them (GitHub #571). The Mac restarted at 09:41 on 2026-12-21 and a land
# that had waited 5 h 45 min, second in line, ended with it; nothing queued it
# again and nothing told its lane. Four lands queue behind a held lock: A and
# B are then killed (A by SIGKILL, as a power loss; B by SIGTERM, as a
# shutdown), C is cancelled, and D's commit reaches main another way, and E's
# checkout is deleted. `amux land --recover` must queue A and B again in their
# original order, leave C cancelled, drop D as landed, tell E's lane why, and
# once the lock is free A and B must each land exactly once. Throwaway HOME.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(cd "$(mktemp -d "${TMPDIR:-/tmp}/lrec.XXXXXX")" && pwd -P)"; mkdir -p "$H/.amux/logs/land" "$H/bin"
# A stub amux on PATH: --cancel-for tells the lane with `amux send`.
printf '#!/bin/sh\necho "$*" >> "%s/sends"\ncat >/dev/null\n' "$H" > "$H/bin/amux"; chmod +x "$H/bin/amux"
export PATH="$H/bin:$PATH" HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_LAND_WAIT_POLL_S=1 AMUX_URL="https://127.0.0.1:9"
unset AMUX_SESSION AMUX_WORKER TMUX TMUX_PANE
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
mk() { git clone -q origin.git "$1" 2>/dev/null; git -C "$1" config user.email t@t; git -C "$1" config user.name t; }
mk seed; (cd seed && echo a > f && git add f && git commit -qm base && git push -q origin HEAD:main 2>/dev/null)
for l in a b c d e; do mk "lane$l"; (cd "lane$l" && echo "$l" > "file-$l" && git add "file-$l" && git commit -qm "lane $l edit"); done
key="$(printf '%s %s' "$(git -C lanea remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; q="$lock.q"; mkdir -p "$lock"
hold() { sleep 600 & holder=$!; echo "$holder" > "$lock/pid"; echo other > "$lock/who"; date +%s > "$lock/since"; }
hold
fail=0
ok() { echo "ok   $1"; }
no() { echo "FAIL $1"; fail=1; }
waiter() { # <lane letter>: queue a foreground land, print its ticket name
  (cd "lane$1" && AMUX_WORKER="l$1" exec bash "$AM" land --no-gate) > "$H/$1.out" 2>&1 &
  local t _
  for _ in $(seq 1 60); do
    t="$(grep -l "^l$1\$" "$q"/* 2>/dev/null | head -1)"
    [ -n "$t" ] && { echo "${t##*/}"; return 0; }
    sleep 1
  done
  return 1
}
ta="$(waiter a)"; sleep 1.1; tb="$(waiter b)"; sleep 1.1; tc="$(waiter c)"; sleep 1.1; td="$(waiter d)"; sleep 1.1; te="$(waiter e)"
[ -n "$ta" ] && [ -n "$tb" ] && [ -n "$tc" ] && [ -n "$td" ] && [ -n "$te" ] && ok "five lands queued behind the held lock" \
  || { no "lands did not queue: a=$ta b=$tb c=$tc d=$td e=$te $(tail -3 "$H"/a.out)"; }
# A ticket is written just before its record, so give the last one a moment.
for _ in $(seq 1 20); do
  n="$(ls "$H/.amux/land-pending" 2>/dev/null | wc -l | tr -d ' ')"; [ "$n" = 5 ] && break; sleep 0.5
done
[ "$n" = 5 ] && ok "each waiting land has a record on disk" || no "records: $n"
grep -q "^$H/lanea\$" "$H/.amux/land-pending"/*-la 2>/dev/null && ok "a record names its checkout" || no "record lacks the checkout: $(cat "$H/.amux/land-pending"/*-la 2>/dev/null)"

# C is cancelled; it must stay cancelled.
bash "$AM" land --cancel-for lc "${tc##*-}" --reason "test cancel" >/dev/null 2>&1
[ -z "$(ls "$H/.amux/land-pending" | grep -- '-lc$')" ] && ok "a cancelled land drops its record" || no "cancelled record kept"
# The restart: A dies with no trap (power loss), B, D and E by SIGTERM (shutdown).
kill -KILL "${ta##*-}" 2>/dev/null
kill -TERM "${tb##*-}" "${td##*-}" "${te##*-}" 2>/dev/null
for _ in $(seq 1 60); do
  kill -0 "${ta##*-}" 2>/dev/null || kill -0 "${tb##*-}" 2>/dev/null || kill -0 "${td##*-}" 2>/dev/null || kill -0 "${te##*-}" 2>/dev/null || break
  sleep 1
done
kill -0 "${ta##*-}" 2>/dev/null || kill -0 "${tb##*-}" 2>/dev/null || kill -0 "${td##*-}" 2>/dev/null || kill -0 "${te##*-}" 2>/dev/null \
  && no "a waiter survived the kill"
[ -f "$H/.amux/land-pending/$key-${tb%-*}-lb" ] && ok "a land a signal ended keeps its record" || no "B's record is gone: $(ls "$H/.amux/land-pending")"
grep -q "verdict=land_pending_kept rc=143" "$H/.amux/logs/land.log" && ok "the kept record is logged" || no "no land_pending_kept line"
# D reached main another way; E's checkout is gone.
(cd seed && git fetch -q "$H/laned" HEAD && git cherry-pick -q FETCH_HEAD >/dev/null 2>&1 && git push -q origin HEAD:main 2>/dev/null)
(cd laned && git fetch -q origin && git reset -q --hard origin/main)
sed -i.bak "2s/.*/$(git -C laned rev-parse HEAD)/" "$H/.amux/land-pending/$key-${td%-*}-ld" 2>/dev/null
sed -i.bak "9s/.*/$(git -C laned rev-parse HEAD)/" "$H/.amux/land-pending/$key-${td%-*}-ld"; rm -f "$H/.amux/land-pending"/*.bak
rm -rf -- "${H:?}/lanee"

out="$(bash "$AM" land --recover 2>&1)"; rc=$?
[ "$rc" = 0 ] && ok "--recover exits 0" || no "--recover rc=$rc: $out"
echo "$out" | grep -q "4 record(s): 2 queued again, 1 could not be, 1 already landed" && ok "the summary counts each outcome" || no "summary: $out"
grep -q "verdict=land_recover_summary records=4 recovered=2 failed=1 already_landed=1" "$H/.amux/logs/land.log" && ok "the summary is logged" || no "no summary verdict"
grep -q "le WARN verdict=land_recover_failed: not queued again: its checkout $H/lanee is gone" "$H/.amux/logs/land.log" \
  && ok "a land that cannot be queued again is reported with its reason" || no "no failure line for E"
grep -q "ld verdict=land_recover_already_landed" "$H/.amux/logs/land.log" && ok "a land already on main is not brought back" || no "D not dropped"
now_a="$(grep -l '^la$' "$q"/* 2>/dev/null | head -1)"; now_b="$(grep -l '^lb$' "$q"/* 2>/dev/null | head -1)"
[ -n "$now_a" ] && [ -n "$now_b" ] && ok "A and B are waiting again" || no "not requeued: a=$now_a b=$now_b; $(ls "$q")"
[ "${now_a##*/}" != "$ta" ] && [ "$(basename "${now_a%-*}")" = "${ta%-*}" ] && [ "$(basename "${now_b%-*}")" = "${tb%-*}" ] \
  && ok "each kept its arrival time (its place), under a live pid" || no "places: a=$ta->${now_a##*/} b=$tb->${now_b##*/}"
first="$(ls "$q" | sort | head -1)"
[ "$first" = "${now_a##*/}" ] && ok "A is still ahead of B" || no "order: $(ls "$q" | sort | tr '\n' ' ')"
[ -z "$(grep -l '^lc$' "$q"/* 2>/dev/null)" ] && [ -z "$(grep -l '^ld$' "$q"/* 2>/dev/null)" ] && ok "the cancelled and the landed stay out" || no "C or D came back"
again="$(bash "$AM" land --recover 2>&1)"
echo "$again" | grep -q "0 queued again, 0 could not be, 0 already landed, 2 still running" && ok "a second --recover leaves the running lands alone" || no "second run: $again"

# Free the lock: A and B land, once each.
kill "$holder" 2>/dev/null; rm -rf -- "${lock:?}"
for _ in $(seq 1 120); do
  [ -z "$(ls "$q" 2>/dev/null)" ] && [ ! -d "$lock" ] && [ -z "$(ls "$H/.amux/land-pending" 2>/dev/null)" ] && break
  sleep 1
done
git -C seed fetch -q origin
na="$(git -C seed log --format=%s origin/main | grep -c '^lane a edit$')"; nb="$(git -C seed log --format=%s origin/main | grep -c '^lane b edit$')"
[ "$na" = 1 ] && [ "$nb" = 1 ] && ok "A and B each landed once" || no "landed a=$na b=$nb; $(tail -5 "$H/.amux/logs/land.log")"
[ -z "$(ls "$H/.amux/land-pending" 2>/dev/null)" ] && ok "no record is left once they landed" || no "records left: $(ls "$H/.amux/land-pending"); $(grep -a ' lb ' "$H/.amux/logs/land.log" | tail -8)"

# A record whose pid is alive but is no longer a land (the pid was reused) is
# judged gone, and that judgment is logged so a misjudged live land shows up.
sleep 600 & other=$!
printf 'c\nb\nh\nticket-%s\n' "$other" > "$H/reused-record"
fns="$(awk '/^_grep_all\(\) \{/,/^\}/' "$AM"; awk '/^_land_pending_live\(\) \{/,/^\}/' "$AM")"
( HOME="$H"; eval "$fns"; _land_pending_live "$H/reused-record" ) && no "a reused pid read as a live land" || ok "a live pid that is not a land reads as gone"
grep -q "WARN verdict=land_pending_pid_reused pid=$other command=sleep 600" "$H/.amux/logs/land.log" \
  && ok "and the judgment is logged with the pid and its command" || no "no land_pending_pid_reused line: $(tail -2 "$H/.amux/logs/land.log")"
kill "$other" 2>/dev/null

kill "$holder" 2>/dev/null; pkill -f "$H" 2>/dev/null; wait 2>/dev/null
cd / && rm -rf -- "${H:?}"
exit $fail
