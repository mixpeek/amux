#!/usr/bin/env bash
# The nightly complaints run's `when` gate (docs/ops/complaints.md): exit 0 when
# an open complaint is addressed to this lane, 1 otherwise, so a night with none
# costs no model turn (ethos rule 9). Prints the count it measured either way.
set -uo pipefail
ROOT="${AMUX_HOME:-$HOME/.amux}/complaints"
TO="${1:-${AMUX_COMPLAINTS_TO:-amux-frustrations}}"
n=$(ROOT="$ROOT" TO="$TO" python3 - <<'PY'
import os, json, pathlib
n = 0
for p in pathlib.Path(os.environ["ROOT"]).glob("*/*.json"):
    try:
        d = json.loads(p.read_text())
    except Exception:
        continue
    if d.get("status") == "open" and d.get("to") == os.environ["TO"]:
        n += 1
print(n)
PY
)
echo "complaints_pending to=$TO open=$n measured=true"
[[ "${n:-0}" -gt 0 ]]
