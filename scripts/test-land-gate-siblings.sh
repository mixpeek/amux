#!/usr/bin/env bash
# test-land-gate-siblings.sh [amux]: the land gate runs with origin/main's
# scripts/ beside it, so it finds safe-cargo.sh and safe-cargo finds its own
# helpers. Before, only land_gate.py was copied out; the gate fell back to bare
# cargo and its builds ran unniced, uncapped and without lib-tests-first (two
# amux_server rustc processes at 15.6 GB, family RCA 20261202-213701).
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lgs.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
git config user.email t@t; git config user.name t
mkdir -p scripts
# A stand-in gate that records which of its siblings it can see, as the real
# gate's SAFE_CARGO = os.path.join(HERE, "safe-cargo.sh") does.
cat > scripts/land_gate.py <<'PY'
import os
here = os.path.dirname(os.path.abspath(__file__))
seen = [n for n in ("safe-cargo.sh", "cargo-budget.py", "land_review.py") if os.path.exists(os.path.join(here, n))]
x = os.access(os.path.join(here, "safe-cargo.sh"), os.X_OK)
open(os.environ["LGS_MARK"], "a").write(" ".join(seen) + (" exec" if x else "") + "\n")
PY
: > scripts/land_review.py
printf '#!/bin/sh\nexit 0\n' > scripts/safe-cargo.sh; chmod +x scripts/safe-cargo.sh
: > scripts/cargo-budget.py
echo a > f; git add f scripts; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
run() {
  HOME="$H" LGS_MARK="$H/mark" AMUX_LAND_NOTIFY=0 AMUX_LAND_CLIENT=1 AMUX_WORKER=lgs \
    bash "$AM" land --tries 1 --no-batch "$@" > "$H/out" 2>&1
}
fail=0
echo b > f; git commit -qm one -- f
: > "$H/mark"
run; rc=$?
grep -qx 'safe-cargo.sh cargo-budget.py land_review.py exec' "$H/mark" \
  && echo "ok   the gate sees origin/main's safe-cargo.sh (executable), its helpers and land_review.py" \
  || { echo "FAIL the gate saw: '$(cat "$H/mark")' (rc $rc): $(tail -3 "$H/out")"; fail=1; }
[ "$rc" = 0 ] && [ "$(git --git-dir="$H/origin.git" show main:f 2>/dev/null)" = b ] && echo "ok   and it lands" || { echo "FAIL rc $rc, not landed: $(tail -3 "$H/out")"; fail=1; }
# Without safe-cargo.sh on origin/main the gate still runs, and says its cargo is bare.
git fetch -q origin; git reset -q --hard origin/main
git rm -q scripts/safe-cargo.sh; git commit -qm 'drop safe-cargo'; git push -q origin HEAD:main 2>/dev/null
echo c > f; git commit -qm two -- f
: > "$H/mark"
run; rc=$?
grep -q 'verdict=land_gate_bare_cargo' "$H/out" && echo "ok   no safe-cargo.sh on origin/main: the gate says its cargo runs bare" \
  || { echo "FAIL no land_gate_bare_cargo line (rc $rc): $(tail -3 "$H/out")"; fail=1; }
cd / && rm -rf -- "${H:?}"
exit $fail
