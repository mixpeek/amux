#!/usr/bin/env bash
# test-main-ci-watch.sh: the red-main watcher says WHY the board refused its
# card, and a failed fallback send is retried once with its error kept.
#
# 2026-10-16 13:23 (SCHED-713): two HTTP 400s and "could not message the amux
# lane either", and nothing said why. The 400s were the lane's WIP gate; the
# send went through from a bare environment minutes later. Every input here is
# a stub on PATH: no network, no board, no real lane.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
FIX=$(mktemp -d "${TMPDIR:-/tmp}/mciw.XXXXXX")
trap 'rm -rf -- "${FIX:?}"' EXIT
fails=0
check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected '$2', got '$3'"; fails=$((fails+1)); fi; }
has() { printf '%s' "$1" | grep -qF -- "$2" && echo yes || echo no; }

BIN="$FIX/bin"; mkdir -p "$BIN" "$FIX/home/.amux/github-app"
printf '#!/bin/sh\necho "export GH_TOKEN=stub"\n' > "$FIX/home/.amux/github-app/get-token.sh"
cat > "$BIN/gh" <<'EOF'
#!/bin/sh
case "$*" in
  *workflows/rust.yml/runs*) printf '%s\n' "${RUST_ROW:-$(printf '101\tfailure\tabc123def456\thttps://example/run/101')}" ;;
  *workflows/checks.yml/runs*) printf '' ;;
  *rerun-failed-jobs*) echo "$*" >> "${RERUNS:-/dev/null}"; printf '{}' ;;
  *'(e2e|test$)'*) [ -n "${OTHER_JOBS:-}" ] && printf '%s\n' "$OTHER_JOBS" ;;
  *runs/*/jobs*.name*) printf '%s\n' "${JOB_NAMES:-test-shards (1)}" ;;
  *jobs/8/logs*) printf '2026-12-14T11:58:10.0353385Z ##[error]The runner has received a shutdown signal. This can happen when the runner service is stopped.\n' ;;
  *runs/*/jobs*) printf '7\n' ;;
  # "1) [ios-safari] " is 16 bytes and the filler 72, so the 3-byte "›" sits at
  # bytes 89-91: a byte-counting cut at 90 splits it (the 13:31 failure).
  *jobs/7/logs*) printf '2026-10-16T17:00:00.0000000Z   1) [ios-safari] e2e/draw-tab.spec.ts:460:5 Draw live mode is zen mode inside the amux sh\342\200\272 tail\n' ;;
  *) printf '' ;;
esac
EOF
cat > "$BIN/curl" <<'EOF'
#!/bin/sh
out=""; body=""; while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift ;; -d) body=$2; shift ;; esac; shift; done
[ "${CURL_TIMEOUT:-0}" = 1 ] && { printf 000; exit 28; }
# Parse the body strictly, as the board does: a lone surrogate is a 400.
if ! printf '%s' "$body" | python3 -c 'import sys,json; json.loads(sys.stdin.buffer.read().decode("utf-8")); s=sys.stdin' 2>/dev/null \
   || printf '%s' "$body" | grep -q '\\ud[89a-f]'; then
  printf 'Failed to parse the request body as JSON: lone leading surrogate' > "$out"; printf 400; exit 0
fi
printf '%s' "$body" >> "$CARD_BODIES"
printf '{"blocked":true,"error":"WIP limit: holding 348, limit 20"}' > "$out"; printf 400
EOF
cat > "$BIN/amux" <<'EOF'
#!/bin/sh
[ "$1" = url ] && { echo https://stub; exit 0; }
n=$(cat "$AMUX_SEND_COUNT" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$AMUX_SEND_COUNT"
t=$(cat); printf '%s' "$t" | grep -q "$(printf '\357\277\275')" || true
[ "$n" -ge "${AMUX_SEND_OK_AT:-2}" ] && { echo "sent"; exit 0; }
echo "send refused: lane busy (stub)" >&2; exit 1
EOF
cat > "$BIN/sleep" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$BIN"/* "$FIX/home/.amux/github-app/get-token.sh"
run() { HOME="$FIX/home" PATH="$BIN:$PATH" MAIN_CI_WATCH_STATE="$FIX/state.json" AMUX_SEND_COUNT="$FIX/sends" CARD_BODIES="$FIX/bodies" \
  AMUX_SEND_OK_AT="$1" bash "$HERE/main-ci-watch.sh" 2>&1; }

echo "1. a refused card names its reason; a failed send is retried and lands"
rm -f "$FIX/state.json" "$FIX/sends"
out=$(run 2 || true)
check "the refusal body is printed"            yes "$(has "$out" 'HTTP 400: {"blocked":true,"error":"WIP limit: holding 348')"
check "the first send's own error is kept"     yes "$(has "$out" 'could not message the amux lane (try 1): send refused: lane busy')"
check "the retry lands, so nothing is lost"    yes "$(has "$out" '"alerts_not_delivered":0')"
check "two sends were made"                    2   "$(cat "$FIX/sends")"

check "the card body is valid JSON with the test name" yes "$(has "$(cat "$FIX/bodies" 2>/dev/null)" 'draw-tab.spec.ts:460:5 Draw live')"
check "no lone surrogate reached the board"   no  "$(has "$out" 'lone leading surrogate')"

echo "1b. a board that times out (curl exit 28) still falls through to the message"
rm -f "$FIX/state.json" "$FIX/sends"
out=$(CURL_TIMEOUT=1 run 1 || true)
check "the timeout is reported as a refusal"   yes "$(has "$out" 'board refused a todo card: HTTP 000')"
check "the alert still lands by message"       yes "$(has "$out" '"alerts_not_delivered":0')"

echo "2. two failed sends report the alert as not delivered"
rm -f "$FIX/state.json" "$FIX/sends"
out=$(run 9 || true)
check "both tries are named"                   yes "$(has "$out" '(try 2): send refused')"
check "it is counted undelivered"              yes "$(has "$out" '"alerts_not_delivered":1')"

echo "3. one card per red stretch: the next red run appends, the green run closes it"
# A board that accepts: POST makes AMUX-1, GET says it is open, PATCH is logged.
cat > "$BIN/curl" <<'CURL'
#!/bin/sh
out=""; body=""; method=GET; url=""; while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift ;; -d) body=$2; shift ;; -X) method=$2; shift ;; http*) url=$1 ;; esac; shift; done
case "$method" in
  POST) printf '%s\n' "$body" >> "$CARD_BODIES"; printf '{"id":"AMUX-1","card_created":true}' > "$out"; printf 201 ;;
  PATCH) printf '%s %s\n' "$url" "$body" >> "$PATCHES"; [ -n "$out" ] && printf '{}' > "$out"; printf 200 ;;
  GET) [ "${CARD_GET_FAIL:-0}" = 1 ] && { printf 000; exit 28; }
       printf '{"id":"AMUX-1","status":"%s"}' "$(cat "$CARD_STATUS")" > "$out"; printf 200 ;;
esac
CURL
chmod +x "$BIN/curl"
rm -f "$FIX/state.json" "$FIX/sends" "$FIX/bodies" "$FIX/patches"; echo todo > "$FIX/card_status"
run3() { PATCHES="$FIX/patches" CARD_STATUS="$FIX/card_status" RUST_ROW="$1" run 1; }
out=$(run3 "$(printf '201\tfailure\taaa111aaa111\thttps://example/run/201')")
check "the first red run files one card"      1 "$(grep -c . "$FIX/bodies")"
check "the card id is remembered"             AMUX-1 "$(python3 -c "import json; print(json.load(open('$FIX/state.json'))['rust.yml'].get('card',''))")"
out=$(run3 "$(printf '202\tfailure\tbbb222bbb222\thttps://example/run/202')")
check "a second red run files no new card"    1 "$(grep -c . "$FIX/bodies")"
check "it is appended to the open card"       yes "$(has "$(cat "$FIX/patches")" 'AMUX-1 {"desc_append": "Still red: rust on bbb222bbb')"
check "the append is counted"                 yes "$(has "$out" '"cards_appended":1')"
out=$(run3 "$(printf '203\tsuccess\tccc333ccc333\thttps://example/run/203')")
check "the green run closes the card"         yes "$(has "$(tail -1 "$FIX/patches")" '"status": "done", "evidence": "main rust is green again at ccc333ccc: https://example/run/203"')"
check "the close is counted"                  yes "$(has "$out" '"cards_closed":1')"
check "the stretch is forgotten"              "" "$(python3 -c "import json; print(json.load(open('$FIX/state.json'))['rust.yml'].get('card',''))")"
echo discarded > "$FIX/card_status"
python3 -c "import json; p='$FIX/state.json'; s=json.load(open(p)); s['rust.yml']['card']='AMUX-1'; json.dump(s,open(p,'w'))"
out=$(run3 "$(printf '204\tfailure\tddd444ddd444\thttps://example/run/204')")
check "a retired card is not written into"    2 "$(grep -c . "$FIX/bodies")"

echo "3b. a board that cannot be read is not a closed card"
rm -f "$FIX/state.json" "$FIX/bodies" "$FIX/patches"; echo todo > "$FIX/card_status"
out=$(run3 "$(printf '211\tfailure\taaa111aaa111\thttps://example/run/211')")
check "the stretch has its card"              AMUX-1 "$(python3 -c "import json; print(json.load(open('$FIX/state.json'))['rust.yml'].get('card',''))")"
out=$(CARD_GET_FAIL=1 run3 "$(printf '212\tfailure\tbbb222bbb222\thttps://example/run/212')" || true)
check "red + unreadable board: no duplicate"  1 "$(grep -c . "$FIX/bodies")"
check "it says the board was unreadable"      yes "$(has "$out" '"verdict":"main_ci_watch_board_unreadable"')"
check "the run stays unseen for a retry"      "211.1" "$(python3 -c "import json; print(json.load(open('$FIX/state.json'))['rust.yml'].get('seen',''))")"
out=$(CARD_GET_FAIL=1 run3 "$(printf '213\tsuccess\tccc333ccc333\thttps://example/run/213')" || true)
check "green + unreadable board: card kept"   AMUX-1 "$(python3 -c "import json; print(json.load(open('$FIX/state.json'))['rust.yml'].get('card',''))")"
check "and nothing was closed"                yes "$(has "$out" '"cards_closed":0')"
out=$(run3 "$(printf '213\tsuccess\tccc333ccc333\thttps://example/run/213')")
check "readable again: the green run closes it" yes "$(has "$out" '"cards_closed":1')"

echo "4. a first attempt that failed only in e2e is re-run once; a second failure is reported"
rm -f "$FIX/state.json" "$FIX/bodies" "$FIX/patches" "$FIX/reruns"; echo todo > "$FIX/card_status"
run4() { RERUNS="$FIX/reruns" JOB_NAMES="$2" run3 "$1"; }
out=$(run4 "$(printf '301\tfailure\teee555eee555\thttps://example/run/301\t1')" "e2e-shards (7)")
check "the e2e-only failure is re-run"        1 "$(grep -c rerun-failed-jobs "$FIX/reruns" 2>/dev/null || echo 0)"
check "no card for a first e2e failure"       0 "$(grep -c . "$FIX/bodies" 2>/dev/null || echo 0)"
check "the flaky test is named in the tick"   yes "$(has "$out" '"verdict":"flaky_rerun","workflow":"rust","sha":"eee555eee"')"
out=$(run4 "$(printf '301\tfailure\teee555eee555\thttps://example/run/301\t1')" "e2e-shards (7)")
check "the same attempt is not re-run twice"  1 "$(grep -c rerun-failed-jobs "$FIX/reruns")"
out=$(run4 "$(printf '301\tfailure\teee555eee555\thttps://example/run/301\t2')" "e2e-shards (7)")
check "attempt 2 failing again files a card"  1 "$(grep -c . "$FIX/bodies")"
check "attempt 2 is never re-run"             1 "$(grep -c rerun-failed-jobs "$FIX/reruns")"
rm -f "$FIX/state.json" "$FIX/bodies" "$FIX/reruns"
out=$(run4 "$(printf '302\tfailure\tfff666fff666\thttps://example/run/302\t1')" "$(printf 'e2e-shards (2)\ntest-shards (1)')")
check "a non-e2e failure is reported at once" 1 "$(grep -c . "$FIX/bodies")"
check "and is not re-run"                     0 "$(grep -c rerun-failed-jobs "$FIX/reruns" 2>/dev/null || echo 0)"

echo "5. a job the runner was shut down under is re-run once, named; a real failure beside it is not"
rm -f "$FIX/state.json" "$FIX/bodies" "$FIX/reruns"; echo todo > "$FIX/card_status"
run5() { OTHER_JOBS="$3" run4 "$1" "$2"; }
out=$(run5 "$(printf '401\tfailure\tggg777ggg777\thttps://example/run/401\t1')" "$(printf 'test-build\ntest')" "$(printf '8\ttest-build')")
check "a killed test-build is re-run"          1 "$(grep -c rerun-failed-jobs "$FIX/reruns" 2>/dev/null || echo 0)"
check "no card for a killed runner"           0 "$(grep -c . "$FIX/bodies" 2>/dev/null || echo 0)"
check "the tick names the killed job"         yes "$(has "$out" '"verdict":"runner_shutdown_rerun","workflow":"rust","sha":"ggg777ggg","run":"https://example/run/401","jobs":"test-build"')"
out=$(run5 "$(printf '401\tfailure\tggg777ggg777\thttps://example/run/401\t2')" "$(printf 'test-build\ntest')" "$(printf '8\ttest-build')")
check "a second kill files a card"            1 "$(grep -c . "$FIX/bodies")"
check "and is not re-run again"               1 "$(grep -c rerun-failed-jobs "$FIX/reruns")"
rm -f "$FIX/state.json" "$FIX/bodies" "$FIX/reruns"
out=$(run5 "$(printf '402\tfailure\thhh888hhh888\thttps://example/run/402\t1')" "$(printf 'test-build\ntest-shards (3)\ntest')" "$(printf '8\ttest-build\n7\ttest-shards (3)')")
check "a real failure beside a kill is reported" 1 "$(grep -c . "$FIX/bodies")"
check "and nothing is re-run"                 0 "$(grep -c rerun-failed-jobs "$FIX/reruns" 2>/dev/null || echo 0)"

[ "$fails" = 0 ] || { echo "--- last script output ---"; printf '%s\n' "$out" | tail -20; }
if [ "$fails" = 0 ]; then echo "PASS: main-ci-watch — all checks passed"; else echo "main-ci-watch: $fails check(s) FAILED"; exit 1; fi
