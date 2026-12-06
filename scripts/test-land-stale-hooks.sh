#!/usr/bin/env bash
# test-land-stale-hooks.sh [amux]: under the fast gate, land skips its own
# precheck because the push hook runs the same legs. That holds only when the
# checkout's .githooks are the branch's committed ones. A shared checkout far
# behind origin had a stub land-precheck, so a commit landed on held GS-12 rows
# (mixpeek, 2026-11-27 12:33Z). With stale hooks, land must run the committed
# precheck itself and refuse; with fresh hooks it still skips.
# A checkout whose core.hooksPath is .githooks, on a branch that commits a
# pre-push, instead pushes with the branch's committed hooks, as a fresh
# checkout's push would, and runs nothing in the hold: that precheck held main
# up to 444 s a land on 2026-12-05. AMUX_LAND_PUSH_COMMITTED_HOOKS=0 restores
# the precheck in the hold.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lsh.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
git config user.email t@t; git config user.name t
mkdir -p .githooks
# The committed check refuses any stack that changes `held`, but only when land
# itself runs it on the stack (batch mode); the enqueue check passes, as it did
# for a commit made after enqueue.
cat > .githooks/land-precheck <<'EOF'
#!/bin/sh
if [ "${AMUX_LAND_PRECHECK_MODE:-}" = batch ] && git diff --name-only "$1" "$2" | grep -qx held; then
  echo "land-precheck: refused: held row changed"; exit 1
fi
echo "land-precheck: passed"; exit 0
EOF
chmod +x .githooks/land-precheck
# The committed pre-push refuses a push that changes `held`. It runs only once
# the checkout's core.hooksPath is .githooks (the cases at the end); until then
# git runs .git/hooks.
cat > .githooks/pre-push <<'EOF'
#!/bin/sh
echo committed >> "$LSH_MARK"
while read -r _l ls _r rs; do
  if git diff --name-only "$rs" "$ls" | grep -qx held; then echo "pre-push: held changed"; exit 1; fi
done
exit 0
EOF
chmod +x .githooks/pre-push
git add .githooks/pre-push
echo a > held; echo a > free
git add .githooks/land-precheck held free; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
mkdir -p .git/hooks
printf '#!/bin/sh\nexit 0\n' > .git/hooks/pre-push; chmod +x .git/hooks/pre-push
git config amux.landFastGate true
fail=0

# Stale: the checkout's land-precheck is a stub, so the push hook would pass.
printf '#!/bin/sh\necho stub; exit 0\n' > .githooks/land-precheck
echo b > held; git commit -qm "touch held" -- held
HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lsh bash "$AM" land --tries 1 --no-batch >/dev/null 2>&1; rc=$?
git fetch -q origin
if [ "$rc" != 0 ] && [ "$(git show origin/main:held)" = a ]; then
  echo "ok   stale hooks: the committed precheck refused and nothing was pushed"
else
  echo "FAIL stale hooks pushed (rc=$rc)"; fail=1
fi
grep -q "verdict=land_hooks_stale" "$H/.amux/logs/land.log" && echo "ok   land.log names the stale hooks" || { echo "FAIL no land_hooks_stale line"; fail=1; }

# Fresh: the committed hooks again; the skip applies and a free change lands.
git checkout -q -- .githooks; git reset -q --hard origin/main
echo b > free; git commit -qm "touch free" -- free
HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lsh bash "$AM" land --tries 1 --no-batch >/dev/null 2>&1; rc=$?
git fetch -q origin
if [ "$rc" = 0 ] && [ "$(git show origin/main:free)" = b ]; then
  echo "ok   fresh hooks: the land goes through"
else
  echo "FAIL fresh hooks rc=$rc"; fail=1
fi

# Committed hooks at the push: the checkout runs .githooks, and its working
# tree carries an older pre-push that passes everything.
LOG="$H/.amux/logs/land.log"
export LSH_MARK="$H/mark"
T="$H/tmp"; mkdir -p "$T"  # land's own TMPDIR, so no other land's extract is read here
git config core.hooksPath .githooks
stale() { printf '#!/bin/sh\necho stale >> "$LSH_MARK"\nexit 0\n' > .githooks/pre-push; }
checks() { ls "$H/.amux/logs/land/" 2>/dev/null | grep -c -- '-batchcheck\.log$'; }
land() { HOME="$H" TMPDIR="$T" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lsh bash "$AM" land --tries 1 --no-batch >/dev/null 2>&1; }

# A change main's hook passes lands, its push ran the committed hook, and the
# hold ran no precheck.
git fetch -q origin; git reset -q --hard origin/main
stale; : > "$LSH_MARK"; n0="$(wc -l < "$LOG")"; c0="$(checks)"
echo c > free; git commit -qm "touch free again" -- free
land; rc=$?
git fetch -q origin
if [ "$rc" = 0 ] && [ "$(git show origin/main:free)" = c ] && [ "$(cat "$LSH_MARK")" = committed ]; then
  echo "ok   stale hooks, committed pre-push: the land went through and its push ran main's hook"
else
  echo "FAIL committed-hooks push (rc=$rc, mark=$(tr '\n' ' ' < "$LSH_MARK"))"; fail=1
fi
tail -n +"$((n0 + 1))" "$LOG" | grep -q "verdict=land_hooks_stale push=committed" && echo "ok   land.log names the committed-hooks push" || { echo "FAIL no push=committed line"; fail=1; }
[ "$(checks)" = "$c0" ] && echo "ok   no precheck ran in the hold" || { echo "FAIL a precheck ran in the hold"; fail=1; }
[ -z "$(ls -d "$T"/amux-land-hooks.* 2>/dev/null)" ] && echo "ok   the extract is gone after the push" || { echo "FAIL the hooks extract was left behind"; fail=1; }

# main's hook refuses at the push what the stale one would have passed.
git reset -q --hard origin/main; stale; : > "$LSH_MARK"
echo c > held; git commit -qm "touch held again" -- held
land; rc=$?
git fetch -q origin
if [ "$rc" != 0 ] && [ "$(git show origin/main:held)" = a ] && [ "$(cat "$LSH_MARK")" = committed ]; then
  echo "ok   the committed pre-push refused the held change and nothing was pushed"
else
  echo "FAIL held change with committed hooks (rc=$rc, held=$(git show origin/main:held), mark=$(tr '\n' ' ' < "$LSH_MARK"))"; fail=1
fi

# The kill switch: the precheck runs in the hold again and refuses before any push.
git reset -q --hard origin/main; stale; : > "$LSH_MARK"; n0="$(wc -l < "$LOG")"; c0="$(checks)"
echo d > held; git commit -qm "touch held a third time" -- held
AMUX_LAND_PUSH_COMMITTED_HOOKS=0 land; rc=$?
git fetch -q origin
if [ "$rc" != 0 ] && [ "$(git show origin/main:held)" = a ] && [ ! -s "$LSH_MARK" ] && [ "$(checks)" -gt "$c0" ]; then
  echo "ok   AMUX_LAND_PUSH_COMMITTED_HOOKS=0: the precheck in the hold refused and no push ran"
else
  echo "FAIL kill switch (rc=$rc, mark=$(tr '\n' ' ' < "$LSH_MARK"), checks $c0 -> $(checks))"; fail=1
fi
tail -n +"$((n0 + 1))" "$LOG" | grep "verdict=land_hooks_stale" | grep -vq "push=committed" && echo "ok   land.log names the old path" || { echo "FAIL no plain land_hooks_stale line"; fail=1; }

# The helper alone: it stands in only for the checkout's own .githooks, only
# when the ref commits a pre-push, and keeps git's modes.
F="$H/fn.sh"; awk '/^_land_committed_hooks\(\)/{on=1} on{print} on&&/^}/{exit}' "$AM" > "$F"
helper() { TMPDIR="$T" bash -c 'set -uo pipefail; . "$1"; shift; _land_committed_hooks "$@"' _ "$F" "$@"; }
if d="$(helper origin/main)" && [ -x "$d/pre-push" ] && cmp -s "$d/pre-push" <(git show origin/main:.githooks/pre-push); then
  echo "ok   helper: main's pre-push, executable"; rm -rf -- "${d%/.githooks}"
else
  echo "FAIL helper on origin/main (${d:-nothing printed})"; fail=1
fi
if AMUX_LAND_PUSH_COMMITTED_HOOKS=0 helper origin/main >/dev/null; then echo "FAIL helper ignored the kill switch"; fail=1; else echo "ok   helper: the kill switch"; fi
git config core.hooksPath .git/hooks
if helper origin/main >/dev/null; then echo "FAIL helper stood in for a checkout that doesn't run .githooks"; fail=1; else echo "ok   helper: only for a checkout on .githooks"; fi
git config core.hooksPath "$(git rev-parse --show-toplevel)/.githooks/"
if d="$(helper origin/main)"; then echo "ok   helper: an absolute core.hooksPath to .githooks counts"; rm -rf -- "${d%/.githooks}"; else echo "FAIL helper on an absolute hooksPath"; fail=1; fi
bare="$(git commit-tree "$(git mktree < /dev/null)" -m "no hooks")"
if helper "$bare" >/dev/null; then echo "FAIL helper with no committed pre-push"; fail=1; else echo "ok   helper: no committed pre-push, no stand-in"; fi
cd / && rm -rf -- "${H:?}"
exit $fail
