#!/usr/bin/env bash
# test-land-merge-queue.sh [amux]: `amux land` with amux.landMergeQueue (MC-92,
# Mixpeek's research/cicd/MERGE-QUEUE.md). A stand-in gh judges a candidate by
# its tree: a file `bad` makes its run red, a file `lost` makes the first run of
# a candidate red on a lost runner only. Each case uses a fresh bare origin.
#   off       lands directly and never calls gh
#   off by AMUX_LAND_MERGE_QUEUE on a queued repository: the holder lands
#             alone, the waiter keeps its ticket
#   enforce   green: main is fast-forwarded to the dispatched candidate, the
#             mq ref is gone, and the base reaches the workflow input
#   enforce   red alone: rc 6, main unchanged
#   enforce   red batch: bisected, the culprit waiter ejected, the prefix that
#             already passed lands, the waiters after the culprit keep tickets;
#             a culprit in first place lands the holder alone
#   enforce   red batch while main moves: the passing prefix is carried onto
#             the new main and lands when nothing overlaps; re-tested when a
#             file is shared
#   enforce   red on the holder's own commit in a batch: rc 6, waiters keep
#             their tickets
#   enforce   a green bisect step's mq ref stands while the next step runs
#             and is gone once its prefix lands; a killed holder's kept ref
#             and an orphaned step ref are dropped by the next holder
#   enforce   lost runner: dispatched once more, lands
#   enforce   dispatch fails: rc 6, nothing pushed to main
#   enforce   only no-code paths: lands with no candidate; an excluded path or code
#             beside it gets one; its check can still refuse
#   enforce   main moves under a green candidate: carried when nothing overlaps or
#             the new commit is no-code, re-composed when a file is shared
#   enforce   carry check (amux.landMergeQueueCarryCheck): carried when it names
#             no member, re-tested when it names one or fails, on both carry paths
#   shadow    candidate dispatched, main pushed directly even when it is red
#   misconfigured (no workflow): lands directly with a WARN
#   ahead ref  refs/amux/land-ahead/main while a candidate runs: the candidate
#             plus the next batch, its message fields; after the land, the
#             branch plus the waiters left; deleted when nobody waits
#   per-host ahead refs  main@<host> published on the lease (candidate empty)
#             and on release; the plain main ref, never a symref, names the
#             holder's host, then the oldest waiter's after release, and the
#             holder's while this land waits for it; a cancelled ticket leaves
#             the composition on the next poll; main@<host> deleted when that
#             host has nothing, main when no host has anything
#   regen store  the ahead composition's render is stored at
#             refs/amux/land-regen/<tree>; a holder composing that tree uses
#             the stored render instead of running its own
#   revert handover  a --priority revert queued while the holder's candidate
#             runs: the run is cancelled, the revert lands first on the lent
#             lock, and the holder re-composes on it and lands
#   fast check  amux.landFastVerdictCheck judges the candidate instead of a CI
#             run: green lands with no dispatch, red pushes nothing, unknown
#             past the bound pushes nothing, a slow check is never killed
#             a batch it refuses: the landings it names are ejected with no bisect;
#             when it names none, it is asked about the prefixes, not the workflow
#   flake check  a bisect's red read as unrelated reruns that prefix: green
#             lands with nobody ejected; red again ejects; read as related
#             ejects at once; with no check set nothing changes
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
# [part]: a or b runs that half of the cases (checks.yml runs the halves as two
# checks, in parallel); none runs them all.
PART="${2:-}"; part() { [ -z "$PART" ] || [ "$PART" = "$1" ]; }
case "$PART" in ''|a|b) ;; *) echo "FAIL unknown part '$PART' (a, b or none)"; exit 2 ;; esac
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }

setup() { # -> H, lane checkout as cwd
  H="$(mktemp -d "${TMPDIR:-/tmp}/lmq.XXXXXX")"; mkdir -p "$H/.amux/logs/land" "$H/bin"
  cd "$H" || exit 1
  git init -q --bare --initial-branch=main origin.git
  git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
  git config user.email t@t; git config user.name t
  echo a > f; git add f; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
  cat > "$H/bin/gh" <<'GH'
#!/usr/bin/env bash
H="$FAKE_GH_HOME"; O="$H/origin.git"
echo "$*" >> "$H/gh.log"
if [ "$1 $2" = "workflow run" ]; then
  [ -f "$H/dispatch-fails" ] && { echo "HTTP 403: Resource not accessible by integration" >&2; exit 1; }
  ref=""; prev=""; for a in "$@"; do [ "$prev" = --ref ] && ref="$a"; prev="$a"; done
  sha="$(git --git-dir="$O" rev-parse -q --verify "refs/heads/$ref")" || { echo "no ref $ref" >&2; exit 1; }
  echo "$ref $sha" >> "$H/dispatched"
  # Something that happens on this machine once the candidate is dispatched.
  if [ -f "$H/on-dispatch" ]; then mv "$H/on-dispatch" "$H/on-dispatch.run"; bash "$H/on-dispatch.run" > "$H/on-dispatch.out" 2>&1 & fi
  # Whether main's lease was held when this candidate was dispatched.
  if git --git-dir="$O" rev-parse -q --verify refs/amux/land-lock/main >/dev/null; then echo held; else echo free; fi > "$H/lease-${ref##*/}"
  # A stand-in deployd: the candidates it could boot ahead while this one runs.
  git --git-dir="$O" for-each-ref --format='%(refname:short)' refs/heads/mq/ > "$H/seen-${ref##*/}"
  if a="$(git --git-dir="$O" rev-parse -q --verify refs/amux/land-ahead/main)"; then
    git --git-dir="$O" log -1 --format=%B "$a" > "$H/ahead-${ref##*/}"
    git --git-dir="$O" ls-tree --name-only -r "$a" > "$H/ahead-tree-${ref##*/}"
  fi
  # Every land-ahead ref then, the per-host ones and the plain one deployd reads.
  git --git-dir="$O" for-each-ref --format='%(objectname) %(refname)' refs/amux/land-ahead/ > "$H/ahead-refs-${ref##*/}"
  # Main moves while this candidate runs, once.
  if [ -f "$H/move-main" ]; then
    f="$(cat "$H/move-main")"; rm -f "$H/move-main"
    W="$(mktemp -d)"; git clone -q "$O" "$W" 2>/dev/null
    ( cd "$W" && git config user.email m@m && git config user.name m && mkdir -p "$(dirname "$f")" && echo moved > "$f" && git add -A && git commit -qm "moved $f" && git push -q origin HEAD:main ) 2>/dev/null
    rm -rf "$W"
  fi
  exit 0
fi
if [ "$1 $2" = "run cancel" ]; then [ -f "$H/cancel-fails" ] && exit 1; exit 0; fi
[ "$1" = api ] || exit 2
case "$2" in
  */runs\?event=workflow_dispatch*)
    # The unfiltered list: every dispatched candidate, newest first, with its
    # branch, as GitHub returns it when its filtered listing lags.
    printf '{"workflow_runs":['; sep=""
    tac "$H/dispatched" 2>/dev/null | while read -r b sha; do
      id="$(printf '%s' "$b" | cksum | cut -d' ' -f1)"
      n="$(cat "$H/polls-$id" 2>/dev/null || echo 0)"; n=$((n + 1)); echo "$n" > "$H/polls-$id"
      co='"success"'; st=completed; [ "$n" -ge 2 ] || { st=in_progress; co=null; }
      git --git-dir="$O" cat-file -e "$sha:bad" 2>/dev/null && co='"failure"'
      printf '%s{"id":%s,"head_sha":"%s","head_branch":"%s","status":"%s","conclusion":%s,"html_url":"https://ci/runs/%s"}' "$sep" "$id" "$sha" "$b" "$st" "$co" "$id"
      sep=","
    done
    printf ']}\n' ;;
  */runs\?branch=*)
    # A waiter cancelled while the candidate runs (its ticket file, once).
    if [ -f "$H/cancel-on-poll" ]; then
      t="$(cat "$H/cancel-on-poll")"; rm -f -- "$H/cancel-on-poll" "$t"; kill "${t##*-}" 2>/dev/null
    fi
    # GitHub's filtered listing lagging: nothing found by branch.
    [ -f "$H/filtered-lag" ] && { echo '{"workflow_runs":[]}'; exit 0; }
    b="${2#*branch=}"; b="${b%%&*}"
    sha="$(awk -v b="$b" '$1==b {print $2}' "$H/dispatched" 2>/dev/null | tail -1)"
    [ -n "$sha" ] || { echo '{"workflow_runs":[]}'; exit 0; }
    id="$(printf '%s' "$b" | cksum | cut -d' ' -f1)"
    n="$(cat "$H/polls-$id" 2>/dev/null || echo 0)"; n=$((n + 1)); echo "$n" > "$H/polls-$id"
    st=completed; co='"success"'; kind=green
    if git --git-dir="$O" cat-file -e "$sha:bad" 2>/dev/null; then co='"failure"'; kind=red
    elif git --git-dir="$O" cat-file -e "$sha:lost" 2>/dev/null && [ "${b%-r}" = "$b" ]; then co='"failure"'; kind=lost
    elif git --git-dir="$O" cat-file -e "$sha:flaky" 2>/dev/null && [ "${b%-f}" = "$b" ]; then co='"failure"'; kind=red
    elif git --git-dir="$O" cat-file -e "$sha:ownred" 2>/dev/null; then co='"failure"'; kind=ownred
    elif git --git-dir="$O" cat-file -e "$sha:ownskip" 2>/dev/null; then co='"failure"'; kind=ownskip; fi
    # A run whose gate job fails early still runs its other jobs for a while.
    done_at=2; case "$kind" in ownred|ownskip) done_at=4 ;; esac
    [ "$n" -ge "$done_at" ] || { st=in_progress; co=null; }
    echo "$kind" > "$H/run-$id"
    printf '{"workflow_runs":[{"id":%s,"head_sha":"%s","status":"%s","conclusion":%s,"html_url":"https://ci/runs/%s"}]}\n' "$id" "$sha" "$st" "$co" "$id" ;;
  */jobs*)
    id="${2#*/runs/}"; id="${id%%/*}"
    k="$(cat "$H/run-$id" 2>/dev/null)"
    if [ "$k" = ownred ] || [ "$k" = ownskip ]; then
      c=success; [ "$k" = ownskip ] && c=skipped
      printf '{"jobs":[{"name":"rust","conclusion":"failure","steps":[{"name":"build","conclusion":"failure"},{"name":"a red of this job'"'"'s own","conclusion":"%s"}]},{"name":"e2e","conclusion":null,"steps":[]}]}\n' "$c"
    elif [ "$k" = lost ]; then
      echo '{"jobs":[{"name":"Unit shard 2 of 6 (retry after a lost runner)","conclusion":"failure"},{"name":"Lint","conclusion":"success"}]}'
    else
      echo '{"jobs":[{"name":"Unit shard 2 of 6","conclusion":"failure"}]}'
    fi ;;
  *) exit 2 ;;
esac
GH
  chmod +x "$H/bin/gh"
}
queue_on() { # [mode]
  git config amux.landMergeQueue "${1:-enforce}"
  git config amux.landMergeQueueWorkflow fast.yml
  git config amux.landMergeQueueRepo o/r
  git config amux.landMergeQueueBaseInput base_sha
  git config amux.landMergeQueueLostJob 'retry after a lost runner'
}
land() { # extra args...
  # A fake waiter never takes the lease, so a yield to it lasts its whole cap:
  # keep the cap these cases were written against (POLL_S x 15), not the
  # 900 s default, unless a case sets one.
  AMUX_LAND_REMOTE_LEASE_YIELD_MAX_S="${AMUX_LAND_REMOTE_LEASE_YIELD_MAX_S:-15}" \
  HOME="$H" FAKE_GH_HOME="$H" AMUX_LAND_MQ_GH="$H/bin/gh" AMUX_LAND_MQ_POLL_S=0 AMUX_LAND_NET_BACKOFF_S=0 \
    AMUX_LAND_NOTIFY=0 AMUX_WORKER=lmq bash "$AM" land --tries 6 "$@" > "$H/out" 2>&1
}
commit_file() { mkdir -p "$(dirname "$1")"; echo "$2" > "$1"; git add "$1"; git commit -qm "add $1"; }
main_has() { git --git-dir="$H/origin.git" cat-file -e "main:$1" 2>/dev/null; }
mq_refs() { git --git-dir="$H/origin.git" for-each-ref --format='%(refname)' refs/heads/mq/ | grep -c . ; }
dispatches() { cat "$H/dispatched" 2>/dev/null | grep -c . ; }
done_case() { cd / && rm -rf -- "${H:?}"; }
plant() { # <name> <file> [content] -> a ticket behind the holder for a commit on origin/main
  git checkout -q -b "$1" origin/main; commit_file "$2" "${3:-x}"
  local sha pid common; sha="$(git rev-parse HEAD)"; git checkout -q main
  sleep 300 & pid=$!; PIDS="${PIDS:-} $pid"
  common="$(cd "$(git rev-parse --git-common-dir)" && pwd -P)"
  printf '%s\n%s\n%s\n1\nx\n\n' "$1" "$sha" "$common" > "$q/$(printf '%012d' $(( $(date +%s) + 100 + ${#PIDS} )))-$pid"
}

if part a; then
# --- off: unchanged behaviour
setup; commit_file g1 x
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && [ ! -f "$H/gh.log" ]; } && ok "off: lands directly and never calls gh" || bad "off rc=$rc gh=$(cat "$H/gh.log" 2>/dev/null)"
done_case

# --- a --priority holder batches the ordinary waiters behind it, unless
# AMUX_LAND_PRIORITY_BATCH=0 (mixpeek-cicd, 12-05: 12 of 14 holds landed alone).
for pb in 1 0; do
  setup; commit_file h x
  key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
  q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
  plant w1 w1
  AMUX_LAND_PRIORITY_PATHS="h" AMUX_LAND_PRIORITY_BATCH=$([ "$pb" = 1 ] && echo 1 || echo 0) land --priority --reason "grant: test"; rc=$?
  if [ "$pb" = 1 ]; then
    { [ "$rc" = 0 ] && main_has h && main_has w1 && grep -q 'verdict=land_priority_batches' "$H/.amux/logs/land.log"; } \
      && ok "priority: the holder batches the ordinary waiter behind it" || bad "priority batch rc=$rc w1=$(main_has w1 && echo y): $(tail -3 "$H/out")"
  else
    { [ "$rc" = 0 ] && main_has h && ! main_has w1; } \
      && ok "priority: AMUX_LAND_PRIORITY_BATCH=0 lands the holder alone" || bad "priority alone rc=$rc w1=$(main_has w1 && echo y): $(tail -3 "$H/out")"
  fi
  kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case
done

# --- AMUX_LAND_MERGE_QUEUE=off on a repository that runs the queue: the holder
# lands alone and the waiter keeps its ticket (mixpeek, 2026-12-02: such a
# holder batched 14 waiters and the push hook refused the batch).
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1
AMUX_LAND_MERGE_QUEUE=off land; rc=$?
{ [ "$rc" = 0 ] && main_has h && ! main_has w1 && [ ! -f "$H/gh.log" ]; } \
  && ok "off override on a queued repository: only the holder's commit lands, with no candidate" || bad "override rc=$rc w1=$(main_has w1 && echo landed); $(tail -4 "$H/out")"
ls "$q" | grep -q . && ok "off override: the waiter keeps its ticket" || bad "the waiter's ticket is gone"
grep -q "verdict=land_solo_mq_override" "$H/.amux/logs/land.log" && ok "off override: land.log says why it went alone" || bad "no land_solo_mq_override line"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- enforce, green
setup; queue_on; base="$(git rev-parse origin/main)"; commit_file g1 x
land; rc=$?
cand="$(awk '{print $2}' "$H/dispatched" 2>/dev/null | tail -1)"
{ [ "$rc" = 0 ] && [ -n "$cand" ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$cand" ]; } \
  && ok "enforce green: main is fast-forwarded to exactly the candidate the workflow ran on" || bad "enforce green rc=$rc cand=$cand main=$(git --git-dir="$H/origin.git" rev-parse main); $(tail -5 "$H/out")"
grep -q "workflow run fast.yml --repo o/r --ref mq/[0-9]*-[0-9]*-a1 -f base_sha=$base" "$H/gh.log" && ok "enforce green: dispatched on mq/<batch> with the base sha as the input" || bad "dispatch args: $(grep 'workflow run' "$H/gh.log")"
[ "$(mq_refs)" = 0 ] && ok "enforce green: the candidate ref is deleted" || bad "mq refs left: $(mq_refs)"
grep -q '"phase": "landed"' "$H/.amux/logs/land-mq.jsonl" && ok "enforce green: the ledger records the landing" || bad "no landed ledger line"
done_case

# --- enforce, green, while GitHub's filtered run listing lags (2026-12-02
# 18:25-18:46Z): the run is found in the unfiltered list by branch and sha.
setup; queue_on; commit_file g x
touch "$H/filtered-lag"
land; rc=$?
{ [ "$rc" = 0 ] && main_has g && grep -q 'verdict=mq_run_found_unfiltered' "$H/.amux/logs/land.log"; } \
  && ok "filtered listing lags: the run is found unfiltered and the land goes through" || bad "lag rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
done_case

# --- enforce, green, while another land's young mq ref is on origin
# (mixpeek-ops-server, 2026-11-17: the sweep's loop status ended the land under
# set -e with exit 1 and no message.)
setup; queue_on; commit_file g1 x
young="mq/$(date +%s)-424242-a1"
git push -q origin "HEAD:refs/heads/$young" 2>/dev/null
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1; } && ok "enforce green beside another land's young mq ref: lands" || bad "young mq ref rc=$rc; $(tail -5 "$H/out")"
git --git-dir="$H/origin.git" rev-parse -q --verify "refs/heads/$young" >/dev/null && ok "the young mq ref is left for its own land" || bad "the young mq ref was swept"
done_case

# --- enforce, red alone
setup; queue_on; base="$(git rev-parse origin/main)"; commit_file bad x
land; rc=$?
{ [ "$rc" = 6 ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$base" ]; } && ok "enforce red alone: rc 6 and main unchanged" || bad "enforce red rc=$rc"
grep -q "candidate red (https://ci/runs/[0-9]*); this lane's change is refused" "$H/.amux/logs/land.log" && ok "enforce red alone: land.log names the run" || bad "no refusal line"
done_case

# --- enforce, red batch: holder h, waiters w1, w2 (bad), w3
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3
land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && ! main_has bad && ! main_has w3; } \
  && ok "enforce red batch: the culprit is bisected out and the prefix that passed lands" || bad "red batch rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -8)"
# Mixpeek 2026-11-15: three red batches each re-ran a passing prefix and landed
# none of it. The prefix is landed as the exact candidate that ran green.
[ "$(dispatches)" = 4 ] && ok "enforce red batch: 4 runs (full, then its 3 prefixes at once); the passing prefix is not run again" || bad "dispatches=$(dispatches)"
[ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$(grep -- '-b1 ' "$H/dispatched" | awk '{print $2}' | tail -1)" ] \
  && ok "enforce red batch: main is exactly the prefix candidate that ran green" || bad "main $(git --git-dir="$H/origin.git" rev-parse main) is not the b1 candidate: $(cat "$H/dispatched")"
grep -q "landing the prefix that already passed (this lane and 1 waiter(s), verdict=mq_prefix_landed)" "$H/.amux/logs/land.log" && ok "enforce red batch: land.log says the prefix landed" || bad "no prefix line: $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -3)"
grep -q "^landed " "$H/.amux/locks/land-$key.r/"*w1* 2>/dev/null || grep -lq "^landed " "$H/.amux/locks/land-$key.r/"* 2>/dev/null && ok "enforce red batch: the prefix waiter is told it landed" || bad "no landed result for w1"
ls "$q" | grep -q . && ok "enforce red batch: the waiter after the culprit keeps its ticket" || bad "w3's ticket is gone: $(ls "$q")"
grep -q "refused the batch on your commit" "$H/.amux/locks/land-$key.r/"* 2>/dev/null && ok "enforce red batch: the culprit's waiter is told it was refused" || bad "no refusal written for w2"
grep -q "bisected to w2's commit" "$H/.amux/logs/land.log" && ok "enforce red batch: land.log names the culprit lane" || bad "culprit not logged"
[ "$(mq_refs)" = 0 ] && ok "enforce red batch: no candidate ref left" || bad "mq refs left: $(mq_refs)"
# mixpeek-meta-worker, 2026-11-25: the green prefix lost its ref when its run
# ended, so deployd could not boot it while the bisect tested the next step.
b1="$(awk '/-b1 /{print $1}' "$H/dispatched" | tail -1)"; b2="$(awk '/-b2 /{print $1}' "$H/dispatched" | tail -1)"
{ [ -n "$b1" ] && [ -n "$b2" ] && grep -qx "$b1" "$H/seen-${b2##*/}"; } \
  && ok "enforce red batch: the green step's ref stands while the next step runs" || bad "b1=$b1 not seen at $b2: $(cat "$H/seen-${b2##*/}" 2>/dev/null)"
grep -q "mq/${b1#mq/} stays on origin until its land is pushed or set aside (verdict=mq_green_ref_kept)" "$H/.amux/logs/land.log" && grep -q "dropped green candidate ${b1} (its land is pushed" "$H/out" \
  && ok "enforce red batch: the kept ref is logged, and dropped once the prefix lands" || bad "no kept/dropped lines: $(grep -a 'green candidate\|green_ref' "$H/out" | tail -4)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- a kept ref a killed holder left, and a step ref nobody lands, are dropped;
# a step ref of a land announced as waiting stays
setup; queue_on; commit_file g1 x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
now=$(date +%s); mkdir -p "$H/.amux/locks"
for n in "$now-11111-a1" "$now-999999-a2-b1" "$now-424242-a1-b1" "$now-535353-a1-b1"; do git push -q origin "HEAD~1:refs/heads/mq/$n" 2>/dev/null; done
echo "$now-11111-a1" > "$H/.amux/locks/land-$key.mq-kept"
wc="$(printf 'amux land wait\n\nholder=othermac:424242\nlane=other-machine\nexpires_at=%s\n' $(( now + 900 )) | git commit-tree "$(git mktree </dev/null)")"
git push -q origin "$wc:refs/amux/land-wait/main/othermac-424242" 2>/dev/null
# A waiter that died days ago: its ref is past expires_at (mixpeek, 2026-11-28).
dc="$(printf 'amux land wait\n\nholder=othermac:535353\nlane=gone\nexpires_at=%s\n' $(( now - 86400 )) | git commit-tree "$(git mktree </dev/null)")"
git push -q origin "$dc:refs/amux/land-wait/main/othermac-535353" 2>/dev/null
land; rc=$?
has_ref() { git --git-dir="$H/origin.git" rev-parse -q --verify "refs/heads/mq/$1" >/dev/null; }
{ [ "$rc" = 0 ] && main_has g1 && ! has_ref "$now-11111-a1" && [ ! -e "$H/.amux/locks/land-$key.mq-kept" ]; } \
  && ok "a green ref a killed holder kept is dropped by the next holder" || bad "stale kept rc=$rc: $(git --git-dir="$H/origin.git" for-each-ref refs/heads/mq/)"
{ ! has_ref "$now-999999-a2-b1" && grep -q "verdict=mq_sweep_orphan_step" "$H/.amux/logs/land.log"; } \
  && ok "a green step ref whose holder no longer lands is dropped at once" || bad "orphan step left: $(git --git-dir="$H/origin.git" for-each-ref refs/heads/mq/)"
has_ref "$now-424242-a1-b1" && ok "a step ref of a land announced as waiting stays" || bad "the waiting land's step ref was dropped"
{ ! git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-wait/main/othermac-535353 >/dev/null \
  && git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-wait/main/othermac-424242 >/dev/null \
  && grep -q "verdict=land_wait_stale_dropped" "$H/.amux/logs/land.log"; } \
  && ok "a waiter ref past its expiry is deleted; a live one stays" || bad "stale waiter ref: $(git --git-dir="$H/origin.git" for-each-ref refs/amux/land-wait/)"
! has_ref "$now-535353-a1-b1" && ok "a step ref of an expired waiter is dropped" || bad "the expired waiter kept its step ref"
done_case

# --- enforce, red batch whose culprit is the first waiter: the holder lands
# alone (mxp-presales 2026-11-23: BSD head refused -n 0 and the land exited 1).
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 bad; plant w2 w2
land; rc=$?
{ [ "$rc" = 0 ] && main_has h && ! main_has bad && ! main_has w2; } \
  && ok "red batch, culprit is waiter 1: the holder's prefix of one lands" || bad "culprit-first rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6); $(tail -3 "$H/out")"
grep -q "this lane and 0 waiter(s), verdict=mq_prefix_landed" "$H/.amux/logs/land.log" && ok "red batch, culprit is waiter 1: land.log says the holder landed alone" || bad "no prefix-of-one line"
ls "$q" | grep -q . && ok "red batch, culprit is waiter 1: the waiter after it keeps its ticket" || bad "w2's ticket is gone"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- a deep queue takes a bigger batch (Mixpeek 2026-11-23: 36 deep at 7 a batch).
setup; queue_on; commit_file h x
git config amux.landMergeQueueBatchMax 3; git config amux.landMergeQueueDeepQueue 2; git config amux.landMergeQueueBatchMaxDeep 6
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 w2; plant w3 w3; plant w4 w4
land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && main_has w4 && [ "$(dispatches)" = 1 ]; } \
  && ok "deep queue: 4 waiters past a depth of 2 land in one candidate, not 2 at a time" || bad "deep rc=$rc dispatches=$(dispatches); $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
grep -q "verdict=mq_batch_deep" "$H/.amux/logs/land.log" && ok "deep queue: land.log says the batch grew" || bad "no mq_batch_deep line"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- a red batch's bisect runs off the lease, so the other machine's waiter
# lands meanwhile; the first step here (h, w1) is red.
handovers() { grep -c 'verdict=land_remote_lease_handover' "$H/out" "$H/.amux/logs/land.log" 2>/dev/null | awk -F: '{s+=$2} END{print s+0}'; }
other_waits() {
  local wc; wc="$(printf 'amux land wait\n\nholder=othermac:4242\nlane=other-machine\nexpires_at=%s\n' $(( $(date +%s) + 900 )) | git commit-tree "$(git mktree </dev/null)")"
  git push -q origin "$wc:refs/amux/land-wait/main/othermac-4242" 2>/dev/null
}
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
git config amux.landMergeQueueBisectParallel 1
plant w1 bad; plant w2 w2; plant w3 w3
other_waits
AMUX_LAND_REMOTE_LEASE_POLL_S=1 land; rc=$?
{ [ "$rc" = 0 ] && main_has h && ! main_has bad; } \
  && ok "bisect with a waiter on the other machine: the prefix still lands" || bad "bisect handover rc=$rc; $(grep -a 'merge queue\|lease' "$H/.amux/logs/land.log" | tail -6)"
{ grep -q 'verdict=mq_bisect_off_lease' "$H/.amux/logs/land.log" && grep -q 'verdict=mq_bisect_lease_retake' "$H/.amux/logs/land.log" \
  && grep -q 'verdict=land_remote_lease_yield:' "$H/.amux/logs/land.log"; } \
  && ok "bisect: the lease goes on the first red, and the green prefix takes it again behind the other machine's waiter" || bad "no off-lease bisect: $(grep -a 'lease\|bisect' "$H/.amux/logs/land.log" | tail -6)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- once a bisect step ran green, that prefix lands at once and the rest keep
# their tickets (mixpeek-meta-worker 2026-11-28: keeping the lease to the end of
# the bisect held main about 2 h with 46 lands waiting). No handover happens
# after the green step, so main cannot move under it. (h, w1) is green.
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
git config amux.landMergeQueueBisectParallel 1
plant w1 w1; plant w2 bad; plant w3 w3
other_waits
AMUX_LAND_REMOTE_LEASE_POLL_S=1 land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && ! main_has bad; } \
  && ok "bisect after a green step: the green prefix lands" || bad "green-step bisect rc=$rc; $(grep -a 'merge queue\|lease' "$H/.amux/logs/land.log" | tail -6)"
{ grep -q 'verdict=mq_bisect_prefix_early' "$H/.amux/logs/land.log" && [ "$(handovers)" = 0 ]; } \
  && ok "bisect after a green step: no handover, and land.log says the prefix lands early" || bad "handovers=$(handovers): $(grep -a 'lease\|early' "$H/.amux/logs/land.log" | tail -4)"
[ "$(dispatches)" = 2 ] && ok "bisect after a green step: no step runs after the green one (2 runs: full, prefix of 2)" || bad "dispatches=$(dispatches): $(cat "$H/dispatched")"
[ "$(ls "$q" | grep -c .)" = 2 ] && ! grep -q "refused the batch on your commit" "$H/.amux/locks/land-$key.r/"* 2>/dev/null \
  && ok "bisect after a green step: w2 and w3 keep their tickets and nobody is refused" || bad "tickets: $(ls "$q"); results: $(cat "$H/.amux/locks/land-$key.r/"* 2>/dev/null)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- a red batch's prefixes all run at once and the lease is held for one
# round (mixpeek-meta-worker, 2026-11-26: a 6-landing binary bisect held main
# over an hour, one full run per step). w2 is the culprit of h, w1..w4: the
# prefix of 4 is cancelled once the prefix of 3 reads red.
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3; plant w4 w4
other_waits
AMUX_LAND_REMOTE_LEASE_POLL_S=1 land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && ! main_has bad && ! main_has w3; } \
  && ok "parallel bisect: the culprit is ejected and the green prefix lands" || bad "parallel rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
[ "$(dispatches)" = 5 ] && [ "$(grep -c -- '-b[0-9]* ' "$H/dispatched")" = 4 ] \
  && ok "parallel bisect: the full run, then all 4 prefixes in one round" || bad "dispatches=$(dispatches): $(cat "$H/dispatched")"
{ grep -q "dispatched 4 prefixes at once.*verdict=mq_bisect_parallel" "$H/.amux/logs/land.log" && grep -q "verdict=mq_bisect_cancel_rest" "$H/.amux/logs/land.log" && grep -q "^run cancel" "$H/gh.log"; } \
  && ok "parallel bisect: land.log says so, and the run past the culprit is cancelled" || bad "no parallel/cancel lines: $(grep -a 'bisect' "$H/.amux/logs/land.log" | tail -4); $(grep cancel "$H/gh.log")"
{ [ "$(handovers)" = 0 ] && ! grep -q "verdict=mq_bisect_prefix_early" "$H/.amux/logs/land.log"; } \
  && ok "parallel bisect: one round, so no step boundary to hand over or hold at" || bad "handovers=$(handovers)"
[ "$(mq_refs)" = 0 ] && ok "parallel bisect: no candidate ref left" || bad "mq refs left: $(git --git-dir="$H/origin.git" for-each-ref refs/heads/mq/)"
full="$(awk 'NR==1 {print $1}' "$H/dispatched")"
{ [ "$(cat "$H/lease-${full##*/}")" = held ] && [ "$(cat "$H/lease-"*-b[0-9]* | sort -u)" = free ] \
  && [ "$(grep -c 'verdict=land_remote_lease_taken' "$H/.amux/logs/land.log")" = 2 ] \
  && ! git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-lock/main >/dev/null; } \
  && ok "off-lease bisect: the full batch runs under the lease, every prefix off it, and the prefix lands under a lease taken again" \
  || bad "lease states: full=$(cat "$H/lease-${full##*/}" 2>/dev/null) prefixes=$(cat "$H/lease-"*-b[0-9]* 2>/dev/null | tr '\n' ' ') takes=$(grep -c 'verdict=land_remote_lease_taken' "$H/.amux/logs/land.log")"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- enforce, red batch while main moves (Mixpeek 2026-11-23: three commits
# reached main during the bisect and the green prefix was re-composed instead).
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3
echo other.txt > "$H/move-main"
land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && main_has other.txt && ! main_has bad && ! main_has w3; } \
  && ok "red batch, main moved, no shared file: the passing prefix is carried onto the new main and lands" || bad "carried prefix rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
[ "$(dispatches)" = 4 ] && ok "red batch, main moved: no run after the bisect" || bad "dispatches=$(dispatches)"
grep -q "verdict=mq_prefix_carried" "$H/.amux/logs/land.log" && grep -q "verdict=mq_prefix_landed" "$H/.amux/logs/land.log" \
  && ok "red batch, main moved: land.log says the prefix was carried and landed" || bad "no carried line: $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
ls "$q" | grep -q . && ok "red batch, main moved: the waiter after the culprit keeps its ticket" || bad "w3's ticket is gone"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3
echo w1 > "$H/move-main"
land; rc=$?
{ grep -q "verdict=mq_prefix_overlap" "$H/.amux/logs/land.log" && ! grep -q "verdict=mq_prefix_carried" "$H/.amux/logs/land.log"; } \
  && ok "red batch, main moved on a file the prefix changes: not carried, tested again" || bad "overlap prefix rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# A green prefix whose carry the carry check refuses (main moved during the
# off-lease bisect) is tested again as a new candidate, never landed on its
# old result.
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3
echo other.txt > "$H/move-main"
git config amux.landMergeQueueCarryCheck 'echo engine'
land; rc=$?
{ [ "$rc" = 0 ] && main_has h && main_has w1 && main_has other.txt && ! main_has bad \
  && grep -q "verdict=mq_carry_changes_members members=engine" "$H/.amux/logs/land.log" && ! grep -q "verdict=mq_prefix_carried" "$H/.amux/logs/land.log" \
  && [ "$(dispatches)" -gt 4 ]; } \
  && ok "off-lease bisect, carry refused: the green prefix is tested again on the moved main before it lands" || bad "carry refused rc=$rc dispatches=$(dispatches); $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- a green prefix whose carry cannot be judged is tested ALONE next, never
# re-composed with the rest (mixpeek-meta-worker 12-02/03: a 12-batch went red
# three times on the same unfound culprit). (h, w1) runs green before the
# culprit is found; main moves; the carry check exits 2.
setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
git config amux.landMergeQueueBisectParallel 1
git config amux.landMergeQueueCarryCheck 'exit 2'
plant w1 w1; plant w2 bad; plant w3 w3
echo other.txt > "$H/move-main"
land; rc=$?
last="$(awk 'END {print $2}' "$H/dispatched")"
{ [ "$rc" = 0 ] && main_has h && main_has w1 && main_has other.txt && ! main_has bad && ! main_has w3 \
  && grep -q 'verdict=mq_prefix_retest_alone' "$H/.amux/logs/land.log" \
  && ! git --git-dir="$H/origin.git" cat-file -e "$last:w3" 2>/dev/null; } \
  && ok "uncarried green prefix: retested alone on the new main and landed; the culprit and the rest keep their tickets" \
  || bad "prefix alone rc=$rc dispatched=$(tr '\n' ' ' < "$H/dispatched"); $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
[ "$(ls "$q" | grep -c .)" = 2 ] && ok "uncarried green prefix: w2 and w3 still queued" || bad "tickets: $(ls "$q")"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- enforce, the holder's own commit is the culprit of a batch
setup; queue_on; base="$(git rev-parse origin/main)"; commit_file bad x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1
land; rc=$?
{ [ "$rc" = 6 ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$base" ] && [ "$(ls "$q" | grep -c .)" = 1 ]; } \
  && ok "enforce holder culprit: rc 6, main unchanged, the waiter keeps its ticket" || bad "holder culprit rc=$rc tickets=$(ls "$q")"
{ grep -q 'verdict=mq_bisect_off_lease' "$H/.amux/logs/land.log" && ! grep -q 'verdict=mq_bisect_lease_retake' "$H/.amux/logs/land.log" \
  && [ "$(grep -c 'verdict=land_remote_lease_taken' "$H/.amux/logs/land.log")" = 1 ]; } \
  && ok "enforce holder culprit: the lease went on the red and is not taken again" || bad "holder culprit lease: $(grep -a 'lease' "$H/.amux/logs/land.log" | tail -4)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- enforce, lost runner
setup; queue_on; commit_file lost x
land; rc=$?
{ [ "$rc" = 0 ] && main_has lost && [ "$(dispatches)" = 2 ] && grep -q -- '-r ' "$H/dispatched"; } \
  && ok "enforce lost runner: dispatched once more, never bisected, lands" || bad "lost runner rc=$rc dispatches=$(dispatches)"
done_case

# --- enforce, own red while the run runs: judged red at once, the run cancelled
setup; queue_on; git config amux.landMergeQueueOwnRedStep "^a red of this job's own\$"
base="$(git rev-parse origin/main)"; commit_file ownred x
land; rc=$?
rid="$(printf '%s' "$(awk '{print $1}' "$H/dispatched" | head -1)" | cksum | cut -d' ' -f1)"
{ [ "$rc" = 6 ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$base" ] && grep -q "^run cancel $rid" "$H/gh.log" \
  && grep -q 'job "rust" failed on its own code.*verdict=mq_own_red_early' "$H/.amux/logs/land.log" && [ "$(cat "$H/polls-$rid")" = 1 ]; } \
  && ok "enforce own red: a failed gate job is red at its first poll, the run cancelled, main unchanged" \
  || bad "own red rc=$rc polls=$(cat "$H/polls-$rid" 2>/dev/null) cancel=$(grep -c 'run cancel' "$H/gh.log") log=$(grep -c mq_own_red_early "$H/.amux/logs/land.log")"
done_case

# --- enforce, own red and the cancel refused: still red now, and said so
setup; queue_on; git config amux.landMergeQueueOwnRedStep "^a red of this job's own\$"; touch "$H/cancel-fails"
commit_file ownred x
land; rc=$?
{ [ "$rc" = 6 ] && grep -q "verdict=mq_own_red_cancel_failed" "$H/.amux/logs/land.log"; } \
  && ok "enforce own red, cancel refused: judged red at once, the refusal logged" || bad "own red cancel refused rc=$rc"
done_case

# --- enforce, a failed job whose own-red step did not run is waited for (a lost runner fails that way)
setup; queue_on; git config amux.landMergeQueueOwnRedStep "^a red of this job's own\$"
base="$(git rev-parse origin/main)"; commit_file ownskip x
land; rc=$?
rid="$(printf '%s' "$(awk '{print $1}' "$H/dispatched" | head -1)" | cksum | cut -d' ' -f1)"
{ [ "$rc" = 6 ] && ! grep -q "^run cancel $rid" "$H/gh.log" && ! grep -q mq_own_red_early "$H/.amux/logs/land.log" && [ "$(cat "$H/polls-$rid")" -ge 4 ]; } \
  && ok "enforce own-red step skipped: no early verdict, the run is judged when it completes" \
  || bad "own skip rc=$rc polls=$(cat "$H/polls-$rid" 2>/dev/null) cancel=$(grep -c 'run cancel' "$H/gh.log")"
done_case

# --- enforce, dispatch fails
setup; queue_on; base="$(git rev-parse origin/main)"; commit_file g1 x; touch "$H/dispatch-fails"
land; rc=$?
{ [ "$rc" = 6 ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$base" ] && [ "$(mq_refs)" = 0 ]; } \
  && ok "enforce dispatch failure: rc 6, nothing on main, no ref left" || bad "dispatch failure rc=$rc refs=$(mq_refs)"
grep -q "candidate not measured (unmeasured - - dispatch_failed" "$H/.amux/logs/land.log" && ok "enforce dispatch failure: land.log says why" || bad "no unmeasured line"
done_case

fi
if part b; then
# --- enforce, a stack of only no-code paths
nocode() { git config --add amux.landMergeQueueNoCodePath 'research/*'; git config --add amux.landMergeQueueNoCodePath '!research/cicd/*'; }
setup; queue_on; nocode; commit_file research/notes.md x
land; rc=$?
{ [ "$rc" = 0 ] && main_has research/notes.md && [ "$(dispatches)" = 0 ]; } \
  && ok "no-code: lands with no candidate" || bad "no-code rc=$rc dispatches=$(dispatches)"
done_case

setup; queue_on; nocode; commit_file research/cicd/runs.py x
land; rc=$?
{ [ "$rc" = 0 ] && main_has research/cicd/runs.py && [ "$(dispatches)" = 1 ]; } \
  && ok "no-code: an excluded path still gets a candidate" || bad "excluded rc=$rc dispatches=$(dispatches)"
done_case

setup; queue_on; nocode; commit_file research/notes.md x; commit_file code.py y
land; rc=$?
{ [ "$rc" = 0 ] && [ "$(dispatches)" = 1 ]; } && ok "no-code: code beside it still gets a candidate" || bad "mixed rc=$rc dispatches=$(dispatches)"
done_case

setup; queue_on; nocode; git config amux.landMergeQueueNoCodeCheck 'echo planted secret; exit 1'; base="$(git rev-parse origin/main)"; commit_file research/notes.md x
land; rc=$?
{ [ "$rc" = 6 ] && [ "$(git --git-dir="$H/origin.git" rev-parse main)" = "$base" ]; } \
  && ok "no-code: its check still refuses, nothing on main" || bad "no-code check rc=$rc"
done_case

setup; queue_on; nocode; git config amux.landMergeQueueNoCodeCheck 'git cat-file -e "$AMUX_LAND_TIP:research/notes.md"'; commit_file research/notes.md x
land; rc=$?
{ [ "$rc" = 0 ] && main_has research/notes.md; } && ok "no-code: its check sees the stack's tip" || bad "no-code tip rc=$rc"
done_case

setup; queue_on; nocode; mkdir research; git mv f research/f; git commit -qm "move f"
land; rc=$?
{ [ "$rc" = 0 ] && [ "$(dispatches)" = 1 ]; } && ok "no-code: code renamed under a no-code path still gets a candidate" || bad "rename rc=$rc dispatches=$(dispatches)"
done_case

# A check script this checkout does not hold (a sparse set without it) runs from the
# stack tip's bytes (mvs-infra, 2026-12-26: secret_scan.sh missing refused the stack, rc 6).
setup; queue_on; nocode; mkdir -p ci; printf 'exit 0\n' > ci/scan.sh; git add ci/scan.sh; git commit -qm scan; git push -q origin HEAD:main
git config amux.landMergeQueueNoCodeCheck 'bash ci/scan.sh'; rm ci/scan.sh; git update-index --skip-worktree ci/scan.sh; commit_file research/notes.md x
land; rc=$?
{ [ "$rc" = 0 ] && main_has research/notes.md && grep -q 'verdict=mq_check_from_commit' "$H/.amux/logs/land.log"; } \
  && ok "no-code: a check script missing from the checkout runs from the tip's bytes" || bad "sparse check rc=$rc"
done_case

# The check refuses a waiter's file: the holder still lands, alone, and the waiter keeps its place.
setup; queue_on; nocode; git config amux.landMergeQueueNoCodeCheck '! git cat-file -e "$AMUX_LAND_TIP:research/planted.md"'; commit_file research/notes.md x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 research/planted.md
land; rc=$?
{ [ "$rc" = 0 ] && main_has research/notes.md && ! main_has research/planted.md && [ "$(ls "$q" | grep -c .)" = 1 ]; } \
  && ok "no-code: a batch its check refuses lands the holder alone, the waiter keeps its ticket" || bad "no-code batch rc=$rc tickets=$(ls "$q")"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- enforce, main moves under a green candidate
setup; queue_on; commit_file g1 x; echo other.txt > "$H/move-main"
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && main_has other.txt && [ "$(dispatches)" = 1 ]; } \
  && ok "moved main, no shared file: the green candidate lands, replayed, with no second run" || bad "carried rc=$rc dispatches=$(dispatches)"
done_case

setup; queue_on; commit_file g1 x; echo g1 > "$H/move-main"
land; rc=$?
{ grep -q "re-composing on the new tip" "$H/.amux/logs/land.log" && ! grep -q "replayed onto the new tip" "$H/.amux/logs/land.log"; } \
  && ok "moved main on the same file: not carried" || bad "overlap rc=$rc dispatches=$(dispatches)"
done_case

# --- the carry check (Mixpeek 2026-11-24: a carried prefix landed a tree no
# candidate built). It prints the members whose tree the replay changes.
setup; queue_on; commit_file g1 x; echo other.txt > "$H/move-main"
git config amux.landMergeQueueCarryCheck 'env | grep ^AMUX_LAND_ | sort > "$FAKE_GH_HOME/carry-env"'
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && [ "$(dispatches)" = 1 ]; } && ok "carry check prints nothing: carried with no second run" || bad "empty carry check rc=$rc dispatches=$(dispatches)"
{ grep -q "^AMUX_LAND_REPLAY=$(git --git-dir="$H/origin.git" rev-parse main)$" "$H/carry-env" \
  && grep -q '^AMUX_LAND_CANDIDATE=[0-9a-f]\{40\}$' "$H/carry-env" && grep -q '^AMUX_LAND_ONTO=[0-9a-f]\{40\}$' "$H/carry-env" && grep -q '^AMUX_LAND_BASE=[0-9a-f]\{40\}$' "$H/carry-env"; } \
  && ok "carry check: given the base, the moved main, the candidate and the landed replay as full shas" || bad "carry env: $(cat "$H/carry-env" 2>/dev/null)"
done_case

setup; queue_on; commit_file g1 x; echo other.txt > "$H/move-main"
git config amux.landMergeQueueCarryCheck 'echo engine; echo platform'
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && [ "$(dispatches)" = 2 ] && grep -q "verdict=mq_carry_changes_members members=engine,platform" "$H/.amux/logs/land.log" \
  && ! grep -q "replayed onto the new tip" "$H/.amux/logs/land.log"; } \
  && ok "carry check names members: not carried, tested as a new candidate, then lands" || bad "member carry rc=$rc dispatches=$(dispatches); $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
done_case

setup; queue_on; commit_file g1 x; echo other.txt > "$H/move-main"
git config amux.landMergeQueueCarryCheck 'echo boom >&2; exit 3'
land; rc=$?
{ [ "$rc" = 0 ] && [ "$(dispatches)" = 2 ] && grep -q "verdict=mq_carry_unmeasured" "$H/.amux/logs/land.log"; } \
  && ok "carry check fails: unjudged, so tested as a new candidate" || bad "failing carry check rc=$rc dispatches=$(dispatches); $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
done_case

setup; queue_on; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 bad; plant w3 w3
echo other.txt > "$H/move-main"
git config amux.landMergeQueueCarryCheck 'echo engine'
land; rc=$?
{ grep -q "verdict=mq_carry_changes_members members=engine" "$H/.amux/logs/land.log" && ! grep -q "verdict=mq_prefix_carried" "$H/.amux/logs/land.log" \
  && ! grep -q "verdict=mq_prefix_overlap" "$H/.amux/logs/land.log"; } \
  && ok "red batch, main moved, carry check names a member: the prefix is not carried, tested again" || bad "member prefix rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

setup; queue_on; nocode; commit_file g1 x; echo research/notes.md > "$H/move-main"
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && [ "$(dispatches)" = 1 ]; } && ok "moved main by a no-code commit: carried" || bad "no-code move rc=$rc dispatches=$(dispatches)"
done_case

# --- shadow
setup; queue_on shadow; commit_file bad x
land; rc=$?
{ [ "$rc" = 0 ] && main_has bad && [ "$(dispatches)" = 1 ] && ! grep -q 'runs?branch' "$H/gh.log"; } \
  && ok "shadow: the candidate is dispatched and main is pushed directly without waiting" || bad "shadow rc=$rc dispatches=$(dispatches)"
grep -q '"phase": "shadow"' "$H/.amux/logs/land-mq.jsonl" && ok "shadow: the ledger records the candidate" || bad "no shadow ledger line"
done_case

# --- misconfigured: on, but no workflow
setup; git config amux.landMergeQueue enforce; git config amux.landMergeQueueRepo o/r; commit_file g1 x
land; rc=$?
{ [ "$rc" = 0 ] && main_has g1 && [ ! -f "$H/gh.log" ] && grep -q "verdict=mq_misconfigured" "$H/.amux/logs/land.log"; } \
  && ok "misconfigured: lands directly and logs verdict=mq_misconfigured" || bad "misconfigured rc=$rc"
done_case

# --- ahead ref: the candidate plus the next batch, while the candidate runs
setup; queue_on; git config amux.landBatchMax 1; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 w2; plant w3 w3
land; rc=$?
cand="$(awk 'NR==1 {print $2}' "$H/dispatched" 2>/dev/null)"; b="$(awk 'NR==1 {print $1}' "$H/dispatched" 2>/dev/null)"
A="$H/ahead-${b##*/}"; AT="$H/ahead-tree-${b##*/}"
{ [ "$rc" = 0 ] && [ -s "$A" ] && head -1 "$A" | grep -qx 'amux land ahead'; } && ok "ahead ref: on origin while the candidate runs, subject 'amux land ahead'" || bad "ahead ref missing at dispatch rc=$rc; $(grep -a ahead "$H/.amux/logs/land.log" | tail -3)"
{ grep -qx "base=$cand" "$A" && grep -qx "candidate=$b" "$A" && grep -qx "candidate_sha=$cand" "$A" && grep -qx 'lanes=w2' "$A" && grep -q '^tickets=[0-9]*-[0-9]*$' "$A" && grep -q '^composed_at=[0-9]*$' "$A" && grep -q '^host=.' "$A"; } \
  && ok "ahead ref: base, candidate, candidate_sha, tickets, lanes, composed_at, host" || bad "ahead message: $(cat "$A" 2>/dev/null | tr '\n' '|')"
{ grep -qx h "$AT" && grep -qx w1 "$AT" && grep -qx w2 "$AT" && ! grep -qx w3 "$AT"; } \
  && ok "ahead ref: its tree is the candidate plus the next batch (landBatchMax 1), the rest wait" || bad "ahead tree: $(tr '\n' ' ' < "$AT" 2>/dev/null)"
grep -q 'verdict=land_ahead_pushed' "$H/.amux/logs/land.log" && ok "ahead ref: land.log says it was pushed" || bad "no land_ahead_pushed"
a="$(git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-ahead/main)"
m="$(git --git-dir="$H/origin.git" rev-parse main)"
{ [ -n "$a" ] && git --git-dir="$H/origin.git" log -1 --format=%B "$a" | grep -qx "base=$m" \
  && git --git-dir="$H/origin.git" log -1 --format=%B "$a" | grep -qx 'candidate=' && git --git-dir="$H/origin.git" log -1 --format=%B "$a" | grep -qx 'lanes=w2'; } \
  && ok "ahead ref: after the land, the branch plus the next waiter, with no candidate" || bad "ahead after land: $(git --git-dir="$H/origin.git" log -1 --format=%B "$a" 2>/dev/null | tr '\n' '|')"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- ahead ref: deleted when the lease goes and nobody waits
setup; queue_on; commit_file g1 x
land; rc=$?
b="$(awk 'NR==1 {print $1}' "$H/dispatched" 2>/dev/null)"
{ [ "$rc" = 0 ] && grep -qx 'tickets=' "$H/ahead-${b##*/}" 2>/dev/null; } && ok "ahead ref: a lone candidate is published with no waiters" || bad "lone ahead: rc=$rc $(cat "$H/ahead-${b##*/}" 2>/dev/null | tr '\n' '|')"
{ ! git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-ahead/main >/dev/null && grep -q 'verdict=land_ahead_deleted' "$H/.amux/logs/land.log"; } \
  && ok "ahead ref: deleted once the land is pushed and nobody waits" || bad "ahead ref still there: $(grep -a ahead "$H/.amux/logs/land.log" | tail -2)"
{ [ -z "$(git --git-dir="$H/origin.git" for-each-ref refs/amux/land-ahead/)" ] && grep -q 'verdict=land_ahead_deleted host=' "$H/.amux/logs/land.log"; } \
  && ok "per-host ahead: main@<host> deleted too when no host has a lease, a waiter or a composition" || bad "per-host refs left: $(git --git-dir="$H/origin.git" for-each-ref refs/amux/land-ahead/ | tr '\n' '|')"
done_case

# --- per-host ahead refs (mixpeek-cicd-p90's contract, 11-30). ME is this
# machine's host id; othermac is the other machine, faked by its refs.
ME="$(printf '%s' "$(hostname -s 2>/dev/null || hostname)" | tr -c 'A-Za-z0-9._-' '-')"
HN="$(hostname -s 2>/dev/null || hostname)"
oref() { git --git-dir="$H/origin.git" rev-parse -q --verify "$1" 2>/dev/null; }
omsg() { git --git-dir="$H/origin.git" log -1 --format=%B "$1" 2>/dev/null; }
other_ahead() { # othermac's published composition -> its sha
  local c; c="$(printf 'amux land ahead\n\nbase=x\ncandidate=\ncandidate_sha=\ncomposed_at=1\ntickets=\nlanes=other-machine\nhost=othermac\n' | git commit-tree "$(git mktree </dev/null)")"
  git push -q origin "$c:refs/amux/land-ahead/main@othermac" 2>/dev/null; echo "$c"
}
other_waiter() { # othermac's land announced on refs/amux/land-wait, waiting since long ago
  local wc; wc="$(printf 'amux land lease\n\nholder=othermac:4242\nlane=other-machine\nexpires_at=%s\nwait_since=1\n' $(( $(date +%s) + 900 )) | git commit-tree "$(git mktree </dev/null)")"
  git push -q origin "$wc:refs/amux/land-wait/main/othermac-4242" 2>/dev/null
}
not_symref() { ! git --git-dir="$H/origin.git" symbolic-ref -q refs/amux/land-ahead/main >/dev/null 2>&1; }
LL="$H/.amux/logs/land.log"

# Published on the lease and on release; main names the holder, then the
# oldest waiter (othermac) once the lease is released.
setup; queue_on; git config amux.landBatchMax 1; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""; LL="$H/.amux/logs/land.log"
plant w1 w1; plant w2 w2
OC="$(other_ahead)"; other_waiter
AMUX_LAND_REMOTE_LEASE_POLL_S=1 AMUX_LAND_REMOTE_LEASE_YIELD_S=1 land; rc=$?
b="$(awk 'NR==1 {print $1}' "$H/dispatched" 2>/dev/null)"; R="$H/ahead-refs-${b##*/}"
mine_at="$(awk -v r="refs/amux/land-ahead/main@$ME" '$2==r {print $1}' "$R" 2>/dev/null)"
main_at="$(awk '$2=="refs/amux/land-ahead/main" {print $1}' "$R" 2>/dev/null)"
{ [ "$rc" = 0 ] && [ -n "$mine_at" ] && [ "$main_at" = "$mine_at" ] && grep -qx "host=$HN" "$H/ahead-${b##*/}" && grep -qx "candidate=$b" "$H/ahead-${b##*/}"; } \
  && ok "per-host ahead: while the candidate runs, main@$ME is published and main is at the holder's commit" || bad "per-host at dispatch rc=$rc: $(tr '\n' '|' < "$R" 2>/dev/null)"
l1="$(grep -n "verdict=land_ahead_pushed host=$ME target=refs/amux/land-ahead/main@$ME candidate= " "$LL" | head -1 | cut -d: -f1)"
l2="$(grep -n "verdict=land_ahead_pushed host=$ME target=refs/amux/land-ahead/main@$ME candidate=mq/" "$LL" | head -1 | cut -d: -f1)"
{ [ -n "$l1" ] && [ -n "$l2" ] && [ "$l1" -lt "$l2" ]; } \
  && ok "per-host ahead: pushed once the lease is taken and the stack built, candidate empty, before the dispatch names one" || bad "no lease-time push (l1=$l1 l2=$l2): $(grep -a 'ahead' "$LL" | head -4)"
grep -q "verdict=land_ahead_published host=$ME target=refs/amux/land-ahead/main why=holder" "$LL" \
  && ok "per-host ahead: land.log says main follows the holder's host" || bad "no holder publish: $(grep -a 'land_ahead_published' "$LL" | head -3)"
a="$(oref "refs/amux/land-ahead/main@$ME")"; m="$(oref main)"
{ [ -n "$a" ] && omsg "$a" | grep -qx "base=$m" && omsg "$a" | grep -qx 'candidate=' && omsg "$a" | grep -qx 'candidate_sha=' && omsg "$a" | grep -qx 'lanes=w2'; } \
  && ok "per-host ahead: on release main@$ME is the branch plus the waiter left, base= the branch, candidate empty" || bad "main@$ME after release: $(omsg "$a" | tr '\n' '|')"
{ [ "$(oref refs/amux/land-ahead/main)" = "$OC" ] && grep -q 'verdict=land_ahead_published host=othermac target=refs/amux/land-ahead/main why=oldest_waiter' "$LL"; } \
  && ok "per-host ahead: after release main is the oldest waiter's host's commit (othermac)" || bad "main after release: $(oref refs/amux/land-ahead/main) want $OC; $(grep -a 'land_ahead_published' "$LL" | tail -2)"
not_symref && ok "per-host ahead: refs/amux/land-ahead/main is a plain ref, not a symref" || bad "land-ahead/main is a symref"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# A ticket cancelled while the candidate runs leaves the composition on the next poll.
setup; queue_on; git config amux.landBatchMax 1; commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""; LL="$H/.amux/logs/land.log"
plant w1 w1; plant w2 w2; T2="$(ls "$q" | sort | tail -1)"; plant w3 w3
echo "$q/$T2" > "$H/cancel-on-poll"
land; rc=$?
c1="$(grep -a "verdict=land_ahead_pushed host=$ME .*candidate=mq/" "$LL" | head -1)"
c2="$(grep -a "verdict=land_ahead_pushed host=$ME .*candidate=mq/" "$LL" | sed -n 2p)"
{ [ "$rc" = 0 ] && printf '%s' "$c1" | grep -q "tickets=$T2" && [ -n "$c2" ] && ! printf '%s' "$c2" | grep -q "$T2"; } \
  && ok "per-host ahead: a ticket cancelled while the candidate runs is gone from the next poll's composition" || bad "cancel rc=$rc first: ${c1##*verdict=} second: ${c2##*verdict=}"
{ ! omsg refs/amux/land-ahead/main | grep -q "$T2" && omsg refs/amux/land-ahead/main | grep -qx 'lanes=w3'; } \
  && ok "per-host ahead: main no longer names the cancelled ticket" || bad "main still names $T2: $(omsg refs/amux/land-ahead/main | tr '\n' '|')"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# A lone land beside othermac's waiter: main@$ME is deleted when this host has
# nothing left, and main stays at othermac's composition.
setup; queue_on; commit_file g1 x; LL="$H/.amux/logs/land.log"
OC="$(other_ahead)"; other_waiter
AMUX_LAND_REMOTE_LEASE_POLL_S=1 AMUX_LAND_REMOTE_LEASE_YIELD_S=1 land; rc=$?
{ [ "$rc" = 0 ] && [ -z "$(oref "refs/amux/land-ahead/main@$ME")" ] && [ "$(oref refs/amux/land-ahead/main)" = "$OC" ] && [ "$(oref refs/amux/land-ahead/main@othermac)" = "$OC" ]; } \
  && ok "per-host ahead: main@$ME deleted when this host has no lease and no waiter; main stays at the other host's" || bad "lone beside othermac rc=$rc: $(git --git-dir="$H/origin.git" for-each-ref refs/amux/land-ahead/ | tr '\n' '|')"
not_symref && ok "per-host ahead: still a plain ref after the deletes" || bad "land-ahead/main became a symref"
done_case

# Another host's composition with no lease and no waiter behind it, older than
# the bound: main does not follow it (verdict=land_ahead_host_stale); a fresh
# one is still followed.
setup; queue_on; commit_file g2 x; LL="$H/.amux/logs/land.log"
OC="$(other_ahead)"
AMUX_LAND_AHEAD_HOST_STALE_S=600 land; rc=$?
{ [ "$rc" = 0 ] && [ "$(oref refs/amux/land-ahead/main)" != "$OC" ] && grep -q 'verdict=land_ahead_host_stale host=othermac age_s=[0-9]* bound_s=600' "$LL"; } \
  && ok "per-host ahead: another host's leftover composition past the bound is skipped (land_ahead_host_stale)" || bad "stale host rc=$rc main=$(oref refs/amux/land-ahead/main) other=$OC: $(grep -a 'ahead' "$LL" | tail -3)"
done_case
setup; queue_on; commit_file g3 x; LL="$H/.amux/logs/land.log"
FC="$(printf 'amux land ahead\n\nbase=x\ncandidate=\ncandidate_sha=\ncomposed_at=%s\ntickets=\nlanes=other-machine\nhost=othermac\n' "$(date +%s)" | git commit-tree "$(git mktree </dev/null)")"
git push -q origin "$FC:refs/amux/land-ahead/main@othermac" 2>/dev/null
AMUX_LAND_AHEAD_HOST_STALE_S=600 land; rc=$?
{ [ "$rc" = 0 ] && [ "$(oref refs/amux/land-ahead/main)" = "$FC" ] && ! grep -q 'verdict=land_ahead_host_stale' "$LL"; } \
  && ok "per-host ahead: a fresh composition from another host is still followed" || bad "fresh host rc=$rc main=$(oref refs/amux/land-ahead/main) want $FC: $(grep -a 'ahead' "$LL" | tail -3)"
done_case

# While this land waits for othermac's lease, main@$ME is published (the
# branch plus this land's commit) and main stays at the holder's (othermac).
setup; queue_on; commit_file h x; LL="$H/.amux/logs/land.log"
OC="$(other_ahead)"
# 45 s, not 15: the holder now prepares (announced) before it reaches the
# lease, and on a loaded box that outlasted a 15 s lease, so it never waited.
lc="$(printf 'amux land lease\n\nholder=othermac:4242\nholder_start=x\nlane=other-machine\nhead=abc\ntaken_at=%s\nexpires_at=%s\n' "$(date +%s)" $(( $(date +%s) + 45 )) | git commit-tree "$(git mktree </dev/null)")"
git push -q origin "$lc:refs/amux/land-lock/main" 2>/dev/null
AMUX_LAND_REMOTE_LEASE_POLL_S=1 AMUX_LAND_REMOTE_LEASE_SKEW_S=0 land; rc=$?
lw="$(grep -n "verdict=land_ahead_pushed host=$ME .*candidate= " "$LL" | head -1 | cut -d: -f1)"
lh="$(grep -n 'verdict=land_ahead_published host=othermac target=refs/amux/land-ahead/main why=holder' "$LL" | head -1 | cut -d: -f1)"
lt="$(grep -n 'verdict=land_remote_lease_takeover' "$LL" | head -1 | cut -d: -f1)"
{ [ "$rc" = 0 ] && main_has h && [ -n "$lw" ] && [ -n "$lh" ] && [ -n "$lt" ] && [ "$lw" -lt "$lt" ] && [ "$lh" -lt "$lt" ]; } \
  && ok "per-host ahead: a land waiting on the other machine's lease publishes main@$ME, and main names the holder (othermac)" || bad "waiting publish rc=$rc lw=$lw lh=$lh lt=$lt: $(grep -a 'ahead\|lease' "$LL" | head -6)"
done_case

# --- regen store: the ahead composition is rendered once and stored by its tree
setup; queue_on; git config amux.landBatchMax 1
git config --add amux.landRegenerable 'gen/*'
git config amux.landRegenerate 'mkdir -p gen && ls | grep -v gen | sort > gen/files'
commit_file h x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
plant w1 w1; plant w2 w2
land; rc=$?
b="$(awk 'NR==1 {print $1}' "$H/dispatched" 2>/dev/null)"
st=""; for _ in $(seq 1 40); do
  st="$(git --git-dir="$H/origin.git" for-each-ref --format='%(refname)' refs/amux/land-regen/ | head -1)"; [ -n "$st" ] && break; sleep 0.5
done
{ [ "$rc" = 0 ] && [ -n "$st" ] && git --git-dir="$H/origin.git" show "$st:gen/files" 2>/dev/null | grep -qx w2; } \
  && ok "regen store: the ahead composition's render is stored at refs/amux/land-regen/<tree>" || bad "regen store: rc=$rc ref=$st; $(grep -a 'regen' "$H/.amux/logs/land.log" | tail -3)"
{ [ -n "$st" ] && [ "${st##*/}" = "$(git --git-dir="$H/origin.git" rev-parse "$st^^{tree}")" ]; } && ok "regen store: keyed by the composed tree it renders" || bad "regen key ${st##*/} is not its parent's tree"
kill $PIDS 2>/dev/null; wait 2>/dev/null
done_case

# --- regen reuse: a holder whose composed tree has a stored render uses it
# (its own generator would fail here); the control without one pushes unrendered
for mode in stored none; do
  setup; git config --add amux.landRegenerable 'gen/*'; git config amux.landRegenerate 'exit 9'
  commit_file h x
  if [ "$mode" = stored ]; then
    tr="$(git rev-parse 'HEAD^{tree}')"
    W="$(mktemp -d)"; git --work-tree="$W" checkout -q HEAD -- . ; mkdir -p "$W/gen"; echo rendered > "$W/gen/out"
    idx="$(mktemp)"; GIT_INDEX_FILE="$idx" git read-tree HEAD; GIT_INDEX_FILE="$idx" git --work-tree="$W" add gen/out
    rt="$(GIT_INDEX_FILE="$idx" git write-tree)"; rc_="$(git commit-tree "$rt" -p HEAD -m render)"; rm -rf "$W" "$idx"
    git push -q origin "$rc_:refs/amux/land-regen/$tr" 2>/dev/null
  fi
  land; rc=$?
  if [ "$mode" = stored ]; then
    { [ "$rc" = 0 ] && [ "$(git --git-dir="$H/origin.git" show main:gen/out 2>/dev/null)" = rendered ] && grep -q 'verdict=land_regen_reused' "$H/.amux/logs/land.log"; } \
      && ok "regen reuse: the stored render for the composed tree is pushed, the generator not run" || bad "regen reuse rc=$rc; $(grep -a regen "$H/.amux/logs/land.log" | tail -3)"
  else
    { [ "$rc" = 0 ] && ! main_has gen/out && ! grep -q 'verdict=land_regen_reused' "$H/.amux/logs/land.log"; } \
      && ok "regen reuse control: with nothing stored the failing generator leaves the tree unrendered" || bad "regen control rc=$rc"
  fi
  done_case
done
# --- flake check (amux.landMergeQueueFlakeCheck): holder h, waiter w1 whose
# prefix is red on its first run only (a `flaky` file), waiter w2
flake_case() { # <check command or empty> <w1 file>
  setup; queue_on; commit_file h x
  [ -n "$1" ] && git config amux.landMergeQueueFlakeCheck "$1"
  key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
  q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
  plant w1 "$2"; plant w2 w2
  land; rc=$?
}
flake_case 'env | grep ^AMUX_LAND_ >> "$FAKE_GH_HOME/flake-env"; echo -- >> "$FAKE_GH_HOME/flake-env"; exit 0' flaky
sed '/^--$/q' "$H/flake-env" > "$H/flake-env1" 2>/dev/null
{ [ "$rc" = 0 ] && main_has h && main_has flaky && main_has w2; } && ok "flake check 0: the red prefix reruns green and the whole batch lands, nobody ejected" || bad "flake rerun rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -6)"
{ grep -q 'verdict=mq_bisect_flake_rerun' "$H/.amux/logs/land.log" && grep -q -- '-b1-f ' "$H/dispatched"; } && ok "flake check 0: land.log says so and the prefix is dispatched once more (-f)" || bad "no flake rerun: $(cat "$H/dispatched")"
! grep -q "refused the batch on your commit" "$H/.amux/locks/land-$key.r/"* 2>/dev/null && ok "flake check 0: no waiter is told it was refused" || bad "a waiter was refused"
{ grep -q '^AMUX_LAND_RUN=[0-9]' "$H/flake-env1" && grep -q '^AMUX_LAND_BATCH_RUN=[0-9]' "$H/flake-env1" \
  && grep -q "^AMUX_LAND_TIP=$(awk '/-b1 /{print $2}' "$H/dispatched" | tail -1)" "$H/flake-env1" \
  && grep -q "^AMUX_LAND_BASE=$(awk '/-b0 /{print $2}' "$H/dispatched" | tail -1)" "$H/flake-env1"; } \
  && ok "flake check: given the prefix run, the batch run, the longest green prefix as base and the red prefix as tip" || bad "flake env: $(tr '\n' ' ' < "$H/flake-env1" 2>/dev/null) dispatched: $(tr '\n' ' ' < "$H/dispatched")"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case

flake_case 'exit 0' bad
{ [ "$rc" = 0 ] && main_has h && ! main_has bad && grep -q 'verdict=mq_bisect_flake_rered' "$H/.amux/logs/land.log" \
  && grep -q "refused the batch on your commit" "$H/.amux/locks/land-$key.r/"* 2>/dev/null; } \
  && ok "flake check 0, red again on its rerun: the landing is ejected as before" || bad "flake rered rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -5)"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case

flake_case 'exit 1' flaky
{ [ "$rc" = 0 ] && ! main_has flaky && grep -q 'verdict=mq_bisect_flake_related rc=1' "$H/.amux/logs/land.log" && ! grep -q -- '-f ' "$H/dispatched"; } \
  && ok "flake check 1: related, so the landing is ejected with no rerun" || bad "flake related rc=$rc; $(grep -a 'merge queue' "$H/.amux/logs/land.log" | tail -4)"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case

flake_case 'exit 2' flaky
{ ! main_has flaky && grep -q 'verdict=mq_bisect_flake_related rc=2' "$H/.amux/logs/land.log"; } && ok "flake check 2: unreadable, so the red stands" || bad "flake unreadable; $(grep -a 'flake' "$H/.amux/logs/land.log" | tail -3)"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case

flake_case '' flaky
{ ! main_has flaky && ! grep -q 'flake' "$H/.amux/logs/land.log" && ! grep -q -- '-f ' "$H/dispatched"; } && ok "flake check unset: ejected as before, no check, no rerun" || bad "unset changed behaviour; $(grep -a 'flake' "$H/.amux/logs/land.log" | tail -3)"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case
# --- revert handover (promised to mixpeek-meta-worker 11-30): a --priority
# land whose reason names a revert, queued while the holder's candidate runs,
# makes the holder cancel that run and go after the revert.
setup; queue_on; commit_file h2 x
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; q="$lock.q"; mkdir -p "$q"; PIDS=""
cat > "$H/on-dispatch" <<REV
sleep 300 > /dev/null 2>&1 & p=\$!
t="$q/000000000001-\$p"
printf 'reverter\nx\nx\n0\nx\nrevert of a red landing (post-land CI)\n' > "\$t"
for _ in \$(seq 1 240); do [ ! -d "$lock" ] && ls -d "$lock".lent-* > /dev/null 2>&1 && break; sleep 0.25; done
mkdir "$lock" && echo \$\$ > "$lock/pid" && rm -f "\$t"
W="\$(mktemp -d)"; git clone -q "$H/origin.git" "\$W" 2>/dev/null
( cd "\$W" && git config user.email r@r && git config user.name r && echo r > reverted && git add reverted && git commit -qm "revert" && git push -q origin HEAD:main ) 2>/dev/null
rm -rf -- "\$W" "$lock"; kill \$p; touch "$H/revert-done"
REV
AMUX_LAND_PRIO_LOAN_POLL_S=1 land; rc=$?
L="$H/.amux/logs/land.log"
{ [ "$rc" = 0 ] && [ -e "$H/revert-done" ] && main_has h2 && main_has reverted; } \
  && ok "revert handover: the revert lands first and the holder's change lands on top of it" || bad "revert handover rc=$rc done=$([ -e "$H/revert-done" ] && echo y); $(grep -a 'merge queue\|revert' "$L" | tail -5); $(cat "$H/on-dispatch.out" 2>/dev/null | tail -3)"
grep -q 'verdict=land_revert_handover' "$L" && grep -q 'verdict=land_revert_handback' "$L" && ok "revert handover: the yield and the hand-back are logged" || bad "no land_revert_handover/handback lines"
grep -q '^run cancel' "$H/gh.log" && ok "revert handover: the holder's candidate run is cancelled" || bad "the candidate run was not cancelled: $(cat "$H/gh.log" | head -5)"
[ "$(git --git-dir="$H/origin.git" log --format=%s main | head -2 | tail -1)" = revert ] && ok "revert handover: the revert is under the holder's change on main" || bad "main order: $(git --git-dir="$H/origin.git" log --format=%s main | head -3 | tr '\n' ' ')"
kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case
# --- fast check (SA-9, cicd-p90's contract): the repository's verdict command
# judges the candidate on its mq ref; no CI run is dispatched before the land.
fast_case() { # <exit code or script body> -> rc in $rc, the check's env in $H/fast-env
  setup; queue_on; commit_file fc x
  cat > "$H/check.sh" <<CHK
#!/usr/bin/env bash
git --git-dir="$H/origin.git" rev-parse -q --verify "\$AMUX_LAND_MQ_REF" >/dev/null && ok=ref || ok=noref
printf 'base=%s tip=%s ref=%s %s\n' "\$AMUX_LAND_BASE" "\$AMUX_LAND_TIP" "\$AMUX_LAND_MQ_REF" "\$ok" >> "$H/fast-env"
$1
CHK
  chmod +x "$H/check.sh"
  git config amux.landFastVerdictCheck "$H/check.sh"
  AMUX_LAND_FAST_VERDICT_POLL_S=1 land; rc=$?
}
fast_case 'exit 0'
{ [ "$rc" = 0 ] && main_has fc && [ "$(dispatches)" = 0 ] && grep -q ' ref$' "$H/fast-env" && grep -q "tip=$(git --git-dir="$H/origin.git" rev-parse main) " "$H/fast-env"; } \
  && ok "fast check 0: lands with no CI dispatch; the check saw its mq ref, and main is the tip it judged" || bad "fast green rc=$rc; $(cat "$H/fast-env" 2>/dev/null); $(tail -3 "$H/out")"
grep -q 'verdict=land_fast_verdict rc=0' "$H/.amux/logs/land.log" && ok "fast check: its verdict is logged" || bad "no land_fast_verdict line"
done_case

fast_case 'exit 1'
{ [ "$rc" != 0 ] && ! main_has fc && [ "$(dispatches)" = 0 ]; } && ok "fast check 1: red, nothing pushed" || bad "fast red rc=$rc main_has=$(main_has fc && echo y)"
done_case

# A red fast check on a batch (mixpeek, 2026-12-26): it named the holder's own commit, the
# bisect asked the workflow, which ran green on it, and a waiter was ejected instead.
# The check here is red while the tree has a file `bad`, and names the commit that added it
# when `names` exists. Its last words name the batch's tip, as prejudge's do.
fast_batch() { # <holder's file> <names it? 1|0> <waiter files...> -> rc; H, L, q, key
  local hf="$1" names="$2" w n=0; shift 2
  setup; queue_on; commit_file "$hf" x; L="$H/.amux/logs/land.log"
  key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
  q="$H/.amux/locks/land-$key.q"; mkdir -p "$q"; PIDS=""
  for w in "$@"; do n=$((n + 1)); plant "w$n" "$w"; done
  [ "$names" = 0 ] || touch "$H/names"
  cat > "$H/check.sh" <<'CHK'
#!/usr/bin/env bash
D="$(dirname "$0")"; t="$AMUX_LAND_TIP"
git cat-file -e "$t:bad" 2>/dev/null || exit 0
[ ! -e "$D/names" ] || echo "precheck records: RED: enqueue records red for $(git log -1 --format=%H "$t" -- bad | cut -c1-10); batch gates red: none"
echo "prejudge: ${t:0:10} doesn't land"
exit 1
CHK
  chmod +x "$H/check.sh"; git config amux.landFastVerdictCheck "$H/check.sh"
  AMUX_LAND_FAST_VERDICT_POLL_S=1 land; rc=$?
}
batch_done() { kill $PIDS 2>/dev/null; wait 2>/dev/null; done_case; }
told() { grep -l "$1" "$H/.amux/locks/land-$key.r/"* 2>/dev/null | grep -c . ; }

fast_batch bad 1 w1 w2
{ [ "$rc" = 6 ] && ! main_has bad && ! main_has w1; } && ok "fast check names the holder's commit: the holder is refused (rc 6)" || bad "named holder rc=$rc; $(grep -a 'merge queue' "$L" | tail -4)"
[ "$(ls "$q" | grep -c '^0')" = 2 ] && [ "$(told 'named your commit\|refused the batch on your commit')" = 0 ] \
  && ok "  and both waiters keep their places, neither ejected" || bad "tickets: $(ls "$q"); told: $(cat "$H/.amux/locks/land-$key.r/"* 2>/dev/null)"
grep -q 'verdict=mq_eject_named by=fast lanes="lmq"' "$L" && [ "$(dispatches)" = 0 ] && ! grep -q 'bisecting' "$L" \
  && ok "  with no bisect and no workflow run, and the check that decided is logged" || bad "dispatches=$(dispatches); $(grep -a 'merge queue' "$L" | tail -4)"
batch_done

fast_batch h 1 w1 bad w3
{ [ "$rc" = 0 ] && main_has h && main_has w1 && main_has w3 && ! main_has bad; } \
  && ok "fast check names a passenger: it alone is ejected and the rest land" || bad "named passenger rc=$rc; $(grep -a 'merge queue' "$L" | tail -5)"
{ grep -q 'verdict=mq_eject_named by=fast lanes="w2"' "$L" && [ "$(told 'named your commit')" = 1 ] && [ "$(dispatches)" = 0 ]; } \
  && ok "  it is told so, with no bisect and no workflow run" || bad "dispatches=$(dispatches) told=$(told 'named your commit'); $(grep -a 'merge queue' "$L" | tail -4)"
batch_done

fast_batch h 0 bad
{ [ "$rc" = 0 ] && main_has h && ! main_has bad; } && ok "fast check names nobody: the bisect finds the waiter and the holder lands" || bad "unnamed rc=$rc; $(grep -a 'merge queue' "$L" | tail -5)"
{ grep -q 'verdict=mq_bisect_by=fast' "$L" && ! grep -q 'mq_eject_named' "$L" && [ "$(dispatches)" = 0 ] && grep -q "bisected to w1's commit" "$L"; } \
  && ok "  asking the fast check, never the workflow" || bad "dispatches=$(dispatches); $(grep -a 'merge queue' "$L" | tail -5)"
batch_done

fast_batch h 0 w1 bad w3
{ [ "$rc" = 0 ] && main_has h && main_has w1 && ! main_has bad && ! main_has w3 && [ "$(told 'refused the batch')" = 0 ] && [ "$(dispatches)" = 0 ]; } \
  && ok "  the tip it calls unlandable is the batch, so the last waiter is not blamed; the green prefix lands" || bad "unnamed 4 rc=$rc told=$(told 'refused the batch'); $(grep -a 'merge queue' "$L" | tail -5)"
batch_done

AMUX_LAND_FAST_VERDICT_WAIT_S=2 fast_case 'exit 2'
{ ! main_has fc && grep -q 'verdict=land_fast_verdict_unknown' "$H/.amux/logs/land.log"; } && ok "fast check 2: unknown past the bound, nothing pushed" || bad "fast unknown rc=$rc; $(grep -a 'fast check' "$H/.amux/logs/land.log" | tail -2)"
done_case

AMUX_LAND_FAST_VERDICT_WAIT_S=600 fast_case '/no/such/verdict-check'
{ ! main_has fc && grep -q 'verdict=land_fast_verdict_check_broken rc=127' "$H/.amux/logs/land.log" \
  && [ "$(grep -c 'verdict=land_fast_verdict rc=127' "$H/.amux/logs/land.log")" = 1 ]; } \
  && ok "fast check 127: a check that cannot run is unmeasured at once, not retried for the wait" || bad "broken check rc=$rc; $(grep -a 'fast check' "$H/.amux/logs/land.log" | tail -2)"
done_case

AMUX_LAND_FAST_VERDICT_WAIT_S=1 fast_case 'sleep 3; exit 0'
{ [ "$rc" = 0 ] && main_has fc; } && ok "fast check: a check still running at the bound finishes, and its exit is followed" || bad "slow check rc=$rc; $(tail -3 "$H/out")"
done_case

# An unknown verdict does not hold main (mixpeek-meta-worker for cicd, 12-06:
# 978 s on the lease with nothing pushed). Past the hold bound the lease goes,
# the check is asked again off it, and the lease is taken back for the push.
# Each ask records whether the lease was held while it ran.
# The check finds the test home from its own path ($H/check.sh), since fast_case
# makes a new home after these bodies are written.
LEASE_PROBE='D="$(dirname "$0")"; git --git-dir="$D/origin.git" rev-parse -q --verify refs/amux/land-lock/main >/dev/null && echo held >> "$D/lease-seen" || echo free >> "$D/lease-seen"'
unknown_then() { # <final exit> -> the check answers 2 for its first 4 s, then the final exit
  echo "$LEASE_PROBE"
  echo '[ -e "$D/t0" ] || date +%s > "$D/t0"'
  echo '[ $(( $(date +%s) - $(cat "$D/t0") )) -ge 4 ] || exit 2'
  echo "exit $1"
}
AMUX_LAND_FAST_UNKNOWN_HOLD_S=2 AMUX_LAND_FAST_VERDICT_WAIT_S=60 fast_case "$(unknown_then 0)"
L="$H/.amux/logs/land.log"
{ [ "$rc" = 0 ] && main_has fc; } && ok "fast unknown hold: lands once the check answers green off the lease" || bad "unknown-hold green rc=$rc; $(grep -a 'fast check' "$L" | tail -4)"
{ head -1 "$H/lease-seen" | grep -q held && grep -q free "$H/lease-seen"; } \
  && ok "fast unknown hold: the lease is held for the first asks and free once the bound passes" || bad "lease seen: $(tr '\n' ' ' < "$H/lease-seen" 2>/dev/null)"
grep -q 'verdict=land_fast_unknown_off_lease' "$L" && grep -q 'verdict=land_fast_unknown_lease_retake' "$L" \
  && ok "fast unknown hold: the release and the retake are logged" || bad "no off_lease/retake lines: $(grep -a 'fast check' "$L" | tail -3)"
! git --git-dir="$H/origin.git" rev-parse -q --verify refs/amux/land-lock/main >/dev/null \
  && ok "fast unknown hold: no lease is left behind after the land" || bad "a lease ref is left on origin"
done_case

AMUX_LAND_FAST_UNKNOWN_HOLD_S=2 AMUX_LAND_FAST_VERDICT_WAIT_S=60 fast_case "$(unknown_then 1)"
{ [ "$rc" != 0 ] && ! main_has fc && grep -q 'verdict=land_fast_unknown_off_lease' "$H/.amux/logs/land.log"; } \
  && ok "fast unknown hold: a red answer off the lease pushes nothing" || bad "unknown-hold red rc=$rc main_has=$(main_has fc && echo y)"
done_case

# Unset, the bound is 180 s, so a 2 s unknown never leaves the lease.
AMUX_LAND_FAST_VERDICT_WAIT_S=2 fast_case "$LEASE_PROBE; exit 2"
{ ! grep -q free "$H/lease-seen" && ! grep -q 'verdict=land_fast_unknown_off_lease' "$H/.amux/logs/land.log"; } \
  && ok "fast unknown hold: under the bound the lease stays with the holder" || bad "lease seen: $(tr '\n' ' ' < "$H/lease-seen" 2>/dev/null)"
done_case
fi

exit $fail
