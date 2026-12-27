#!/bin/bash
# The contributor agreement has one wording and one version. CLA.md names the version, the pull
# request template holds the box, `amux contribute` copies the box from the template, and
# .github/workflows/cla.yml accepts exactly that box. This runs the workflow's own step, so a
# change to one of them without the others fails here and not on a contributor's pull request.
set -euo pipefail
cd "$(dirname "$0")/.."
T=$(mktemp -d); trap 'rm -rf -- "${T:?}"' EXIT
fails=0
ok() { if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1 (expected $2, got $3)"; fails=$((fails+1)); fi; }
python3 - > "$T/step.sh" <<'PY'
# The block under `run: |` of the only step, read as text so the test needs no YAML library.
L = open(".github/workflows/cla.yml").read().splitlines(); i = next(k for k, l in enumerate(L) if l.strip() == "run: |")
pad = len(L[i]) - len(L[i].lstrip()) + 2
print("\n".join(l[pad:] for l in L[i + 1:]))
PY
step() { local rc=0; WHO="$1" KIND=User BODY="$2" bash "$T/step.sh" >"$T/out" 2>&1 || rc=$?; echo "$rc"; }
TPL=.github/PULL_REQUEST_TEMPLATE.md
VERSION=$(sed -n 's/^Version \([0-9.]*\)$/\1/p' CLA.md)
BOX=$(grep 'Contributor License Agreement' "$TPL")
ok "CLA.md names one version" 1 "$(printf '%s' "$VERSION" | grep -cE '^[0-9]+\.[0-9]+$' || true)"
ok "the template has one box, with that version" "1/1" "$(printf '%s\n' "$BOX" | wc -l | tr -d ' ')/$(printf '%s\n' "$BOX" | grep -cF "version $VERSION" || true)"
ok "the template as it comes is refused" 1 "$(step someone "$(cat "$TPL")")"
ok "the template with its box ticked passes" 0 "$(step someone "$(sed '/Contributor License Agreement/s/\[ \]/[x]/' "$TPL")")"
ok "every other box ticked is refused" 1 "$(step someone "$(sed '/Contributor License Agreement/!s/\[ \]/[x]/' "$TPL")")"
ok "another version is refused" 1 "$(step someone "$(printf '%s' "$BOX" | sed "s/\[ \]/[x]/; s/version $VERSION/version 0.9/")")"
ok "an empty description is refused" 1 "$(step someone "")"
ok "a ticked box with Windows line ends passes" 0 "$(step someone "$(printf '%s\r\n' "$(printf '%s' "$BOX" | sed 's/\[ \]/[X]/')")")"
ok "an organization member needs the box too" 1 "$(step Dygreens "")"
ok "the owner does not" 0 "$(step esteininger "")"
step someone "" >/dev/null
ok "the refusal names the current version" 1 "$(grep -cF "version $VERSION" "$T/out" || true)"
ok "amux contribute keeps no copy of the box" 0 "$(grep -c 'I agree to the amux' amux || true)"
[ "$fails" = 0 ] && echo "test-cla: all passed" || { echo "test-cla: $fails failed"; exit 1; }
