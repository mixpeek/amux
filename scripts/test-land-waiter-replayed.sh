#!/usr/bin/env bash
# A waiter recognizes a ticket a holder's batch REPLAYED under a new sha, and a
# waiter that ends on an error says so (mixpeek-frustrations, 12-07: abef081a7f5
# landed as 2bd55a800a0 in batch bf4612912c4 while its waiter exited rc 1 with
# no line). Temp repositories only.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
cd "$TMP" && git init -q -b main r && cd r
git config user.email t@t; git config user.name t
echo a > a; git add a; git commit -qm base
git checkout -qb lane; echo mine > m; git add m; git commit -qm "lane change"; tk_sha=$(git rev-parse HEAD)
git checkout -q -b other main
echo theirs > t; git add t; git commit -qm "peer change"
git checkout -qb main2; git cherry-pick "$tk_sha" >/dev/null   # the batch replays it under a new sha
git branch -f landed HEAD
git checkout -q other; echo x > x; git add x; git commit -qm "unrelated"; git branch -f notlanded HEAD

ok "an ancestor is on the remote" '_land_ticket_on_remote "$(git rev-parse landed~1)" landed'
ok "a replayed ticket is on the remote" '_land_ticket_on_remote "$tk_sha" landed'
ok "a ticket not carried is not" '! _land_ticket_on_remote "$tk_sha" notlanded'
ok "an empty sha is not" '! _land_ticket_on_remote "" landed'

log="$TMP/log"
# From an EXIT trap cmd_land's locals are gone: the note must not read them.
( unset me key; _land_waiter_exit_note 1 "git rev-parse --short bad" "$tk_sha" landed "$log" probe k 2>/dev/null ); note_rc=$?
ok "the note runs with no cmd_land locals set" '[ "$note_rc" = 0 ]'
# The trap keeps the waiter's own exit status (case 31 of the lease test saw 7 become 1).
( set -euo pipefail; trap "_land_waiter_exit_note \$? x '' landed '$log' probe k || true" EXIT; exit 7 ) 2>/dev/null; trap_rc=$?
ok "an exit through the note keeps its status" '[ "$trap_rc" = 7 ]'

ok "a waiter's error exit is logged with rc, command and verdict" 'grep -q "WARN the waiter ended with rc 1; last command: git rev-parse --short bad; ticket ${tk_sha:0:11}: its change IS on landed .*verdict=land_waiter_exit" "$log"'
: > "$log"; _land_waiter_exit_note 0 "x" "$tk_sha" landed "$log" probe k
ok "a clean exit logs nothing" '[ ! -s "$log" ]'

# The waiter's EXIT trap calls the note, and its already-landed check uses the
# patch-aware test. Read into a string: a pipe into grep -q fails under pipefail.
body="$(declare -f cmd_land)"
ok "the waiter's EXIT trap runs the note" 'grep -q "_land_waiter_exit_note" <<<"$body"'
ok "the already-landed check is patch-aware" 'grep -q "_land_ticket_on_remote \"\$_tk_sha\"" <<<"$body"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
