#!/usr/bin/env bash
# Pre-commit: on a critical host, or behind a long build line, a Rust commit does not
# wait for the workspace lint run; it logs verdict=precommit_rust_deferred_critical and the land gate
# and CI judge it. On a calm host, or with AMUX_PRECOMMIT_RUST_AT_CRITICAL=run,
# the Rust check still starts. Runs the real hook in a scratch repo.
#   scripts/test-pre-commit-rust-at-critical.sh
set -uo pipefail
HOOK="$(cd "$(dirname "$0")" && pwd)/git-hooks/pre-commit"
TMP=$(mktemp -d "${TMPDIR:-/tmp}/rust-crit.XXXXXX")
trap 'rm -rf "${TMP:?}"' EXIT
pass=0 fail=0
ok() { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1"; }
run() { (cd "$TMP/r" && HOME="$TMP/home" bash "$HOOK" 2>&1); }

mkdir -p "$TMP/home"
git init -q "$TMP/r" && cd "$TMP/r" || exit 1
git config user.email t@t && git config user.name t
mkdir -p crates/x/src && echo "fn a() {}" > crates/x/src/lib.rs
git add -A && git commit -qm base --no-verify
git update-ref refs/remotes/origin/main HEAD
echo "fn b() {}" >> crates/x/src/lib.rs && git add crates/x/src/lib.rs

out=$(AMUX_PRECOMMIT_PRESSURE=critical run)
{ grep -q 'verdict=precommit_rust_deferred_critical' <<<"$out" && ! grep -q 'Checking Rust' <<<"$out"; } \
  && ok "critical: the Rust check is deferred and says so" || bad "critical: $(tail -5 <<<"$out")"
grep -q 'verdict=precommit_rust_deferred_critical' "$TMP/home/.amux/logs/precommit.log" 2>/dev/null \
  && ok "critical: the deferral is logged" || bad "no precommit.log line"

out=$(AMUX_PRECOMMIT_PRESSURE=ok run)
grep -q 'Checking Rust' <<<"$out" && ok "calm: the Rust check starts" || bad "calm: $(tail -5 <<<"$out")"

out=$(AMUX_PRECOMMIT_PRESSURE=critical AMUX_PRECOMMIT_RUST_AT_CRITICAL=run run)
grep -q 'Checking Rust' <<<"$out" && ok "critical with =run: the Rust check starts" || bad "=run: $(tail -5 <<<"$out")"

# Builds already waiting for a turn, as scripts/safe-cargo.sh marks them.
line="$TMP/home/.amux/cargo-throttle"; mkdir -p "$line"
sleep 120 & w1=$!; sleep 120 & w2=$!; sleep 0 & gone=$!; wait "$gone"
touch "$line/prio-waiting-3-$w1" "$line/prio-waiting-3-$gone"
out=$(AMUX_PRECOMMIT_PRESSURE=ok run)
grep -q 'Checking Rust' <<<"$out" && ok "one live waiter and a dead one's marker: the Rust check starts" || bad "short line: $(tail -5 <<<"$out")"
touch "$line/prio-waiting-2-$w2"
out=$(AMUX_PRECOMMIT_PRESSURE=ok run)
{ grep -q '2 builds already wait.*verdict=precommit_rust_deferred_build_line' <<<"$out" && ! grep -q 'Checking Rust' <<<"$out" \
  && grep -q 'verdict=precommit_rust_deferred_build_line .*waiting=2' "$TMP/home/.amux/logs/precommit.log"; } \
  && ok "two live waiters: the check is deferred, said and logged" || bad "long line: $(tail -5 <<<"$out")"
out=$(AMUX_PRECOMMIT_PRESSURE=ok AMUX_PRECOMMIT_RUST_AT_CRITICAL=run run)
grep -q 'Checking Rust' <<<"$out" && ok "a long line with =run: the Rust check starts" || bad "line =run: $(tail -5 <<<"$out")"
kill "$w1" "$w2" 2>/dev/null

git reset -q && echo "x" > notes.md && git add notes.md
out=$(AMUX_PRECOMMIT_PRESSURE=critical run)
! grep -qE 'precommit_rust_deferred|Checking Rust' <<<"$out" && ok "no Rust staged: neither" || bad "non-Rust: $(tail -5 <<<"$out")"

echo "pre-commit-rust-at-critical: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
