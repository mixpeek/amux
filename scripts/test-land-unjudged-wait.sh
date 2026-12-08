#!/usr/bin/env bash
# test-land-unjudged-wait.sh [amux]: a ticket whose land precheck passed with a
# gate it did not judge ("land-precheck: NOT JUDGED HERE: ...") or never
# finished (unmeasured) waits out of batches until its own recheck judges it.
# mixpeek-cicd, 2026-12-06: three commits whose tests gate went unjudged at
# enqueue rode fast lands untested on 12-05 and 12-06 (57a371b93f, 64d00eec54,
# 20feb089bb), and only the tests after the land caught them.
# `first` holds the lock in a push hook; `uj` queues unjudged and `ok` queues
# judged behind it. When `first` lands, `ok` leads past `uj` and its batch
# leaves `uj` out; once a recheck judges `uj`, it lands. `um` queues
# unmeasured and its recheck refuses it; `rides` is never judged and rides
# after AMUX_LAND_UNJUDGED_MAX_S; `ks` turns the wait off.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
T="$(mktemp -d "${TMPDIR:-/tmp}/luw.XXXXXX")"
T="$(cd "$T" && pwd -P)"
export HOME="$T/home"; mkdir -p "$HOME"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off
export AMUX_LAND_UNJUDGED_RECHECK_S=1 AMUX_LAND_UNJUDGED_RECHECK_MAX_S=1
cd "$T" || exit 1
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
cleanup() { rm -f "$T/gate"; sleep 1; pkill -f "$T/" 2>/dev/null; wait 2>/dev/null; rm -rf -- "${T:?}"; }
waitfor() { local _n; for _n in $(seq 1 120); do eval "$1" && return 0; sleep 0.5; done; return 1; }

# The two helpers, read from the CLI itself.
eval "$(sed -n '/^_land_precheck_unjudged() {/,/^}/p; /^_land_queue_head() {/,/^}/p' "$AM")"
got="$(_land_precheck_unjudged "$(printf '%s\n' 'land-precheck: passed' \
  "land-precheck: NOT JUDGED HERE: gate tests; gate(s) infra, skipped by LAND_PRECHECK_SKIP. The pass above isn't theirs, and the merge queue still runs them.")")"
[ "$got" = "gate tests; gate(s) infra, skipped by LAND_PRECHECK_SKIP" ] \
  && ok "the unjudged gates are the NOT JUDGED line's first sentence" || bad "unjudged read '$got'"
[ -z "$(_land_precheck_unjudged "land-precheck: passed")" ] && ok "a pass with no NOT JUDGED line judged everything" || bad "a full pass read unjudged"
mkdir uq
printf 'a\nsha\nc\n1\nv\n\nnot judged: gate tests\n' > uq/100-1
printf 'b\nsha\nc\n1\nv\n\n\n' > uq/101-2
printf 'c\nsha\nc\n1\nv\n\n' > uq/102-3
[ "$(_land_queue_head uq)" = 101-2 ] && ok "the queue head is the oldest judged ticket" || bad "head $(_land_queue_head uq), want 101-2"
rm uq/101-2 uq/102-3
[ -z "$(_land_queue_head uq)" ] && ok "with every ticket unjudged nobody leads" || bad "head $(_land_queue_head uq) with every ticket unjudged"
printf 'd\nsha\nc\n1\nv\n' > uq/099-4
[ "$(_land_queue_head uq)" = 099-4 ] && ok "a ticket written before line 7 existed reads judged" || bad "an old 5-line ticket did not lead"

git init -q --bare --initial-branch=main origin.git
git clone -q "$T/origin.git" a 2>/dev/null
echo base > a/base; git -C a add base; git -C a commit -qm base; git -C a push -q origin HEAD:main 2>/dev/null
for c in u o m r k i; do git clone -q "$T/origin.git" "$c" 2>/dev/null; done
cat > a/.git/hooks/pre-push <<EOF
#!/bin/sh
touch "$T/pushing"
while [ -e "$T/gate" ]; do sleep 0.2; done
EOF
chmod +x a/.git/hooks/pre-push
# The precheck refuses while $T/refuse-<worker> exists, dies as a timeout does
# (124) while $T/die-<worker> exists, passes without judging the tests gate
# while $T/unjudged-<worker> exists, and judges everything otherwise.
cat > "$T/chk.sh" <<EOF
#!/bin/sh
echo "\$AMUX_WORKER \$2" >> "$T/runs"
[ -e "$T/refuse-\$AMUX_WORKER" ] && { echo "leg: REFUSED"; exit 1; }
[ -e "$T/die-\$AMUX_WORKER" ] && exit 124
echo "land-precheck: passed"
[ -e "$T/unjudged-\$AMUX_WORKER" ] && echo "land-precheck: NOT JUDGED HERE: gate tests. The pass above isn't theirs, and the merge queue still runs them."
exit 0
EOF
chmod +x "$T/chk.sh"
export AMUX_LAND_PRECHECK="$T/chk.sh"
for c in a u o m r k i; do echo "$c" > "$c/file-$c"; git -C "$c" add "file-$c"; git -C "$c" commit -qm "change $c"; done
log="$HOME/.amux/logs/land.log"
onmain() { git --git-dir="$T/origin.git" cat-file -e "main:file-$1" 2>/dev/null; }
line7() { local f; for f in "$q"/*; do [ "$(sed -n 1p "$f" 2>/dev/null)" = "$1" ] && sed -n 7p "$f"; done; }
# Who holds a ticket, one per line. Every check reads captured text: a grep -q
# ending a pipeline reads a match as failure under pipefail (SIGPIPE upstream).
queued() { local f; for f in "$q"/*; do [ -e "$f" ] && sed -n 1p "$f"; done 2>/dev/null; }
has() { case $'\n'"$1"$'\n' in *$'\n'"$2"$'\n'*) return 0 ;; esac; return 1; }

touch "$T/gate"
(cd a && AMUX_WORKER=first bash "$AM" land --no-batch > "$T/first.out" 2>&1) &
waitfor '[ -e "$T/pushing" ]' || { echo "FAIL setup: first never reached its push"; cat "$T/first.out"; cleanup; exit 1; }
touch "$T/unjudged-uj"
(cd u && AMUX_WORKER=uj bash "$AM" land > "$T/uj.out" 2>&1) &
waitfor 'q="$(ls -d "$HOME"/.amux/locks/land-*.q 2>/dev/null | head -1)"; [ -n "$q" ] && ls "$q" | grep -q .' \
  || { echo "FAIL setup: uj never queued"; cat "$T/uj.out"; cleanup; exit 1; }
q="$(ls -d "$HOME"/.amux/locks/land-*.q | head -1)"
sleep 1.1   # tickets sort by arrival time; keep ok strictly behind uj
(cd o && AMUX_WORKER=ok bash "$AM" land > "$T/ok.out" 2>&1) &
waitfor '[ "$(ls "$q" | wc -l | tr -d " ")" -ge 2 ]' || { echo "FAIL setup: ok never queued"; cat "$T/ok.out"; cleanup; exit 1; }

[ "$(line7 uj)" = "not judged: gate tests" ] && ok "a pass that did not judge the tests gate marks the ticket" || bad "uj's line 7 is '$(line7 uj)'"
[ -z "$(line7 ok)" ] && ok "a full pass leaves the ticket unmarked" || bad "ok's line 7 is '$(line7 ok)'"
grep -q "uj .*verdict=land_precheck_unjudged" "$log" && ok "the unjudged pass is logged with its verdict" || bad "no land_precheck_unjudged verdict for uj"
st="$(cd u && bash "$AM" land --status 2>&1)"
case "$st" in *"out of batches until its recheck (not judged: gate tests)"*) ok "--status says the ticket waits for its recheck" ;; *) bad "--status: $st" ;; esac
waitfor 'grep -q "uj .*verdict=land_unjudged_rechecked result=unjudged" "$log"' \
  && ok "the waiter rechecks while unjudged and stays out" || bad "uj never rechecked: $(grep -a ' uj ' "$log" | tail -3)"

rm -f "$T/gate"
waitfor 'grep -q "ok landed .* on main" "$log"' || { echo "FAIL ok never landed"; tail -5 "$T/ok.out"; grep -a ' ok \| uj ' "$log" | tail -8; cleanup; exit 1; }
grep -q "batch skipped uj ticket .*verdict=land_batch_skip_unjudged" "$log" \
  && ok "the batch leaves the unjudged ticket out, saying why" || bad "no batch skip for uj: $(grep -a 'batch skipped\|ok landed' "$log")"
landed_ok="$(grep "ok landed .* on main" "$log")"
case "$landed_ok" in *"with uj"*) bad "ok's batch carried uj: $landed_ok" ;; *) ok "the judged ticket behind it landed without it" ;; esac
onmain u && bad "uj's change is on main while unjudged" || ok "the unjudged change is not on main"

rm -f "$T/unjudged-uj"
waitfor 'grep -q "uj landed .* on main" "$log"' || bad "uj never landed after its precheck judged it: $(grep -a ' uj ' "$log" | tail -4)"
grep -q "uj .*verdict=land_unjudged_rechecked result=pass" "$log" && ok "a recheck that judges it clears the mark" || bad "no result=pass for uj"
onmain u && ok "the rechecked change lands" || bad "uj's change is not on main"

touch "$T/die-um"
(cd m && AMUX_WORKER=um bash "$AM" land > "$T/um.out" 2>&1; echo $? > "$T/um.rc") &
waitfor '[ -n "$(line7 um)" ]' || bad "um never queued marked: $(cat "$T/um.out")"
case "$(line7 um)" in "unmeasured: rc 124 after "*) ok "an unmeasured precheck marks the ticket" ;; *) bad "um's line 7 is '$(line7 um)'" ;; esac
sleep 2
onmain m && bad "an unmeasured ticket led with the lock free" || ok "an unmeasured ticket does not lead, even with the lock free"
rm -f "$T/die-um"; touch "$T/refuse-um"
waitfor '[ -s "$T/um.rc" ]' || bad "um's waiter never stopped after its recheck was refused"
[ "$(cat "$T/um.rc" 2>/dev/null)" = 1 ] && ok "a recheck the precheck refuses ends the land (rc 1)" || bad "um rc $(cat "$T/um.rc" 2>/dev/null)"
grep -q "um .*verdict=land_unjudged_rechecked result=refused" "$log" && ok "the refusal is logged with its verdict" || bad "no result=refused for um"
has "$(queued)" um && bad "um's ticket is still queued" || ok "the refused ticket left the queue"
onmain m && bad "the refused change is on main" || ok "the refused change is not on main"

touch "$T/unjudged-rides"
(cd r && AMUX_WORKER=rides AMUX_LAND_UNJUDGED_MAX_S=4 bash "$AM" land > "$T/rides.out" 2>&1) &
waitfor 'grep -q "rides landed .* on main" "$log"' || bad "rides never landed: $(grep -a ' rides ' "$log" | tail -4)"
onmain r && ok "the ticket that rode is on main" || bad "rides' change is not on main"
grep -q "rides .*verdict=land_unjudged_rides" "$log" && ok "a ticket no recheck judges rides after AMUX_LAND_UNJUDGED_MAX_S, logged" || bad "no land_unjudged_rides for rides"

touch "$T/die-idle"
(cd i && AMUX_WORKER=idle AMUX_LAND_UNJUDGED_IDLE_S=3 bash "$AM" land > "$T/idle.out" 2>&1) &
waitfor 'grep -q "idle landed .* on main" "$log"' || bad "a queue nobody could lead stayed stalled: $(grep -a ' idle ' "$log" | tail -4)"
grep -q "idle .*verdict=land_unjudged_idle_queue" "$log" && ok "the oldest ticket of a queue nobody can lead says when it will lead" || bad "no land_unjudged_idle_queue for idle"
grep -q "idle .*verdict=land_unjudged_leads_idle_queue" "$log" && ok "and leads after AMUX_LAND_UNJUDGED_IDLE_S, well before the ride bound" || bad "no land_unjudged_leads_idle_queue for idle"
onmain i && ok "its change lands through the holder's gate" || bad "idle's change is not on main"
rm -f "$T/die-idle"

touch "$T/unjudged-ks"
(cd k && AMUX_WORKER=ks AMUX_LAND_UNJUDGED_WAIT=0 bash "$AM" land > "$T/ks.out" 2>&1) &
waitfor 'grep -q "ks landed .* on main" "$log"' || bad "ks never landed: $(grep -a ' ks ' "$log" | tail -4)"
grep -q "ks .*land_precheck_unjudged\|ks .*land_unjudged_rechecked" "$log" && bad "AMUX_LAND_UNJUDGED_WAIT=0 still marked ks" || ok "AMUX_LAND_UNJUDGED_WAIT=0 lands without the wait"
[ "$(grep -c '^ks ' "$T/runs")" = 1 ] && ok "and runs the precheck once" || bad "ks ran the precheck $(grep -c '^ks ' "$T/runs") times"

cleanup
exit $fail
