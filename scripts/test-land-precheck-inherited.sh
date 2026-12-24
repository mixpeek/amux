#!/usr/bin/env bash
# test-land-precheck-inherited.sh: the land precheck refuses a range that adds
# an unguarded e2e teardown, and lets through one that adds none while main is
# already over the baseline. On 2026-12-22 a peer's commit put main at 48
# against 47 (9536aaa41) and the precheck refused every land in the repository.
# A fake ratchet counts lines marked UNGUARDED under e2e/, baseline 0.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
PC="$ROOT/.githooks/land-precheck"
T=$(mktemp -d "${TMPDIR:-/tmp}/lpi.XXXXXX")
trap 'rm -rf "$T"' EXIT
pass=0; fail=0
ok() { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1"; sed 's/^/    /' "$T/out" | tail -6; }

cd "$T" && git init -q r && cd r || exit 1
git config user.email t@t; git config user.name t
mkdir -p tests e2e
cat > tests/e2e-teardown-ratchet.test.mjs <<'EOF'
import { test } from 'node:test';
import fs from 'node:fs';
import path from 'node:path';
const dir = path.join(path.dirname(new URL(import.meta.url).pathname), '..', 'e2e');
test('teardowns', () => {
  let n = 0;
  for (const f of fs.readdirSync(dir)) n += fs.readFileSync(path.join(dir, f), 'utf8').split('\n').filter(l => l.includes('UNGUARDED')).length;
  if (n > 0) throw new Error(`unguarded teardowns rose to ${n} (baseline 0).`);
});
EOF
echo "ok" > e2e/a.spec.ts
git add -A && git commit -qm base
clean=$(git rev-parse HEAD)

# 1. A range that adds one to a clean main is refused.
echo "UNGUARDED" > e2e/b.spec.ts; git add -A; git commit -qm adds
if bash "$PC" "$clean" HEAD > "$T/out" 2>&1; then bad "a range that adds one is refused"; else
  grep -q 'FAIL e2e teardown ratchet' "$T/out" && ok "a range that adds one is refused" || bad "a range that adds one is refused (named)"; fi
red=$(git rev-parse HEAD)

# 2. Main already has one; a range that touches e2e and adds none passes, named inherited.
echo "still ok" > e2e/a.spec.ts; git add -A; git commit -qm other
if bash "$PC" "$red" HEAD > "$T/out" 2>&1; then
  grep -q 'verdict=land_precheck_inherited' "$T/out" && ok "a red main is inherited, not refused" || bad "inherited without its verdict"
else bad "a red main is inherited, not refused"; fi

# 3. Main already has one; a range that adds another is still refused.
echo "UNGUARDED" > e2e/c.spec.ts; git add -A; git commit -qm adds-another
if bash "$PC" "$red" HEAD > "$T/out" 2>&1; then bad "adding to a red main is still refused"; else ok "adding to a red main is still refused"; fi

# 4. Main has since removed one. A range that forked before that, and touches only
# another spec, added nothing: it is judged from its own fork point.
old=$(git rev-parse HEAD)
git rm -q e2e/c.spec.ts; git commit -qm "a peer removes one"; main=$(git rev-parse HEAD)
git checkout -q --detach "$old"; echo "ok again" > e2e/a.spec.ts; git add -A; git commit -qm stale
if bash "$PC" "$main" HEAD > "$T/out" 2>&1; then ok "a range behind main is not charged with what main removed"; else bad "a range behind main is not charged with what main removed"; fi
# ... and the ratchet is handed that fork point, with the script main has.
git checkout -q --detach "$main"; mkdir -p scripts
printf 'import sys\nprint("RATCHET", *sys.argv[1:])\n' > scripts/check_slop_ratchet.py; git add -A; git commit -qm ratchet; withratchet=$(git rev-parse HEAD)
git checkout -q --detach "$old"; echo x > f; git add f; git commit -qm stale2
bash "$PC" "$withratchet" HEAD > "$T/out" 2>&1
grep -q "RATCHET --base $old " "$T/out" && ok "the slop ratchet compares from the fork point" || bad "the slop ratchet compares from the fork point"

echo "land-precheck inherited: $pass passed, $fail failed"
[ "$fail" = 0 ]
