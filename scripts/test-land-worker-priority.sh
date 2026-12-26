#!/usr/bin/env bash
# test-land-worker-priority.sh [amux]: the line for main goes by worker priority
# (owner, 2026-12-25: "should work for how it uses ci queued based on priority").
# Real waiters queue behind a held lock: a High worker that arrives last goes
# ahead of Normal, Low and Background ones, an approved --priority gate fix still
# goes first, and aging counts from the real arrival, not the head start.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
AM="${1:-$ROOT/amux}"
H="$(mktemp -d "${TMPDIR:-/tmp}/lwp.XXXXXX")"; mkdir -p "$H/.amux/logs/land" "$H/.amux/sessions" "$H/.amux/bin"
cp "$AM" "$H/amux-copy"; cp "$ROOT/scripts/worker_priority.py" "$H/.amux/bin/"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
git config user.email t@t; git config user.name t
echo a > f; git add f; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
# A gate path, so --priority is granted.
mkdir -p scripts/ci; echo b > scripts/ci/x.sh; git add scripts/ci/x.sh; git commit -qm change -- scripts/ci/x.sh
for p in high low background; do echo "AMUX_WORKER_PRIORITY=$p" > "$H/.amux/sessions/w-$p.env"; done
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; mkdir -p "$lock"
sleep 300 & holder=$!
echo "$holder" > "$lock/pid"; echo other > "$lock/who"; date +%s > "$lock/since"
pids="$holder"; fail=0
ok() { if [ "$2" = 1 ]; then echo "ok   $1"; else echo "FAIL $1 (got: ${3:-})"; fail=1; fi; }
land() { env -u AMUX_SESSION -u AMUX_HOME -u CC_HOME HOME="$H" AMUX_LAND_NOTIFY=0 "$@"; }
line() { local t; for t in "$lock.q"/*; do [ -f "$t" ] && head -1 "$t"; done | tr '\n' ' '; }
ticket() { local t; for t in "$lock.q"/*; do [ -f "$t" ] && [ "$(head -1 "$t")" = "$1" ] && { echo "$t"; return; }; done; }
queue() { # <worker> [land args]: start a waiter and wait for its ticket
  local w="$1"; shift
  land AMUX_WORKER="$w" AMUX_LAND_WORKER_PRIORITY="${ORDER:-1}" bash "$H/amux-copy" land "$@" > "$H/$w.out" 2>&1 &
  pids="$pids $!"
  for _ in $(seq 1 60); do [ -n "$(ticket "$w")" ] && return 0; sleep 0.5; done
  echo "FAIL setup: $w never queued"; tail -5 "$H/$w.out"; fail=1
}

queue w-background; queue w-low; queue w-normal; queue w-high
got="$(line)"; r=0; [ "$got" = "w-high w-normal w-low w-background " ] && r=1
ok "high passes everyone; low and background let later ones go first" "$r" "$got"

queue w-gate --priority --reason test
got="$(line)"; r=0; [ "${got%% *}" = w-gate ] && r=1
ok "an approved gate fix still goes before a High worker" "$r" "$got"

r=0; grep -q 'w-high .*verdict=land_line_priority priority=high head_start_s=21600' "$H/.amux/logs/land.log" && r=1
ok "the head start is logged" "$r"

got="$(cd "$H/lane" && land AMUX_WORKER=x bash "$H/amux-copy" land --status 2>&1 | grep w-high)"
r=0; case "$got" in *"high-priority worker"*) r=1 ;; esac; case "$got" in *"36"[0-9]" min"*) r=0 ;; esac
ok "--status shows the real wait" "$r" "$got"

# Past a poll round: a 6 h head start against the 4 h aging limit must not read
# as a ticket that has waited 6 hours, which would pass approved gate fixes.
sleep 11; got="$(basename "$(ticket w-high)")"; r=1; case "$got" in 000*|"") r=0 ;; esac
ok "a head start does not age the ticket" "$r" "$got"

# One change's own place (scripts/test-land-release-priority.sh) outranks its worker's.
place() { local t; t="$(ticket w-high)"; printf '%s\nowner\nMSG-7\n' "$1" > "$lock.q/.place-${t##*-}"; for _ in $(seq 1 60); do [ -e "$lock.q/.place-${t##*-}" ] || break; sleep 0.5; done; }
place low; got="$(line)"; r=0; case "$got" in *" w-high ") [ "$(sed -n 8p "$(ticket w-high)")" = 0 ] && r=1 ;; esac
ok "a change set to low goes last, whoever's it is" "$r" "$got"
place normal; got="$(line)"; r=0; case "$got" in *"w-high w-normal "*) [ "$(sed -n 8p "$(ticket w-high)")" = 21600 ] && r=1 ;; esac
ok "and set back to normal it has its worker's head start again" "$r" "$got"

echo "AMUX_WORKER_PRIORITY=high" > "$H/.amux/sessions/w-off.env"
ORDER=0 queue w-off
got="$(line)"; r=0; [ "$(sed -n 8p "$(ticket w-off)")" = 0 ] && case "$got" in *"w-normal w-off "*) r=1 ;; esac
ok "AMUX_LAND_WORKER_PRIORITY=0 keeps arrival order" "$r" "$got"

# shellcheck disable=SC2086  # a list of pids
kill $pids 2>/dev/null; pkill -f "$H/amux-copy" 2>/dev/null; wait 2>/dev/null
cd / && rm -rf -- "${H:?}"
exit $fail
