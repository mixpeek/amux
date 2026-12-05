#!/usr/bin/env bash
# A lease, wait or ahead commit that is not in this clone reads as an empty
# field, and never ends a land: under set -euo pipefail a failing `git log` in
# the field reader exited a holder with rc 128 and no message (backend,
# 2026-12-04). And a land that does end non-zero says so with its last command.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
H="$(mktemp -d)"; trap 'rm -rf "${H:?}"' EXIT
fns="$H/fns.sh"
for f in _land_ahead_field _land_exit_note _land_ahead_say; do
  awk -v f="$f" '$0 ~ "^"f"\\(\\) \\{" {p=1} p {print} p && /^}/ {p=0} p && /; }$/ && $0 ~ "^"f {p=0}' "$AM" >> "$fns"
done
grep -q '^_land_ahead_field()' "$fns" && grep -q '^_land_exit_note()' "$fns" || { echo "FAIL the helpers were not found in $AM"; exit 1; }
git init -q "$H/r"; c="$(cd "$H/r" && printf 'amux land lease\n\nexpires_at=42\n' | git commit-tree "$(git mktree </dev/null)")"

out="$(cd "$H/r" && bash -c 'set -euo pipefail; source "$1"; v="$(_land_ahead_field 0123456789abcdef0123456789abcdef01234567 expires_at)"; echo "survived[$v]"' _ "$fns" 2>&1)"; rc=$?
[ "$rc" = 0 ] && [ "$out" = "survived[]" ] && ok "a commit that is not here reads as an empty field under set -euo pipefail" || bad "1: rc=$rc out=$out"

out="$(cd "$H/r" && bash -c 'set -euo pipefail; source "$1"; _land_ahead_field "$2" expires_at' _ "$fns" "$c" 2>&1)"
[ "$out" = 42 ] && ok "a commit that is here still reads its field" || bad "2: $out"

L="$H/land.log"
out="$(bash -c 'set -euo pipefail; source "$1"; _LAND_RL_LOG="$2"; _LAND_RL_ME=t; trap "_land_exit_note \$? \"\$BASH_COMMAND\"" EXIT; x="$(exit 128)"; echo unreachable' _ "$fns" "$L" 2>&1)"; rc=$?
[ "$rc" = 128 ] && grep -q 'verdict=land_exit_status rc=128: the land ended here; last command: x=' "$L" && printf '%s' "$out" | grep -q 'ended with rc 128' \
  && ok "a land ended by errexit says its rc and last command, in land.log and on stderr" || bad "3: rc=$rc log=$(cat "$L" 2>/dev/null) out=$out"

: > "$L"; bash -c 'set -euo pipefail; source "$1"; _LAND_RL_LOG="$2"; trap "_land_exit_note \$? \"\$BASH_COMMAND\"" EXIT; true' _ "$fns" "$L"
[ ! -s "$L" ] && ok "a land that ends with rc 0 adds nothing" || bad "4: $(cat "$L")"

grep -q '_land_rl_field() { _land_ahead_field "\$@"; }' "$AM" && ok "the lease's field reader is the same safe one" || bad "5: _land_rl_field is not _land_ahead_field"
# The trap captures the land's rc before anything else runs, then the exit
# note gets it first (7bdc40f80 added the ticket requeue after the note).
grep -q 'trap "_LAND_EXIT_RC=\\\$?; _land_exit_note \\\$_LAND_EXIT_RC \\"\\\$BASH_COMMAND\\"; _land_requeue' "$AM" && ok "the holder's EXIT trap calls the exit note first" || bad "6: the holder's EXIT trap does not call _land_exit_note"
grep -q 'land_ahead_publish_failed rc=' "$AM" && grep -B3 'land_ahead_publish_failed rc=' "$AM" | grep -q '_land_ahead_publish "\$stack_tip"' \
  && ok "a landed change's ahead publish cannot fail the land (it warns instead)" || bad "7: the post-land _land_ahead_publish is not guarded"
exit $fail
