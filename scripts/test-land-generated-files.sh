#!/usr/bin/env bash
# test-land-generated-files.sh: two dashboard changes that each add a control both land, on one gate
# run each. The dashboard's control registry and button audit are rendered from its source and list
# controls in order, so the two changes conflict in those files and nowhere else. On 2026-12-25 a
# change that had passed its gate went back twice for that.
#
# The real thing throughout: this repository's dashboard, .amux/land.conf, generators, `amux land` and
# land_gate.py's receipt and push check, in throwaway repositories. The gate's slow legs are stubbed.
# The control (NO_CONF=1) takes the declarations out, and the second change must then be refused.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NM="${AMUX_TEST_NODE_MODULES:-$ROOT/node_modules}"
[ -d "$NM/espree" ] || NM="$(dirname "$(git -C "$ROOT" rev-parse --path-format=absolute --git-common-dir)")/node_modules"
[ -d "$NM/espree" ] || { echo "CANNOT RUN: no node_modules with espree; run npm ci"; exit 77; }
T="$(mktemp -d "${TMPDIR:-/tmp}/lgf.XXXXXX")"; T="$(cd "$T" && pwd -P)"
trap 'rm -rf -- "${T:?}"' EXIT
for v in $(env | sed -n 's/^\(GIT_[A-Z_]*\)=.*/\1/p'); do unset "$v"; done
export HOME="$T/home" AMUX_LAND_GATE_HOME="$T/gate" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lgf AMUX_SESSION=lgf TMPDIR="$T/tmp"
mkdir -p "$HOME/.amux/logs/land" "$TMPDIR"
git config --global user.email t@t; git config --global user.name t; git config --global init.defaultBranch main
REG=crates/amux-dashboard/static/state/control-registry.json AUDIT=docs/ux/button-feedback-audit.md
APP=crates/amux-dashboard/static/app.js HTML=crates/amux-dashboard/static/index.html
n=0 bad=0
# has <commit> <file> <name>...: through a file, since grep -q closing a pipe early reads as a failure here.
has() { local at="$1:$2" x; shift 2; git show "$at" > "$T/f" || return 1; for x in "$@"; do grep -q -- "$x" "$T/f" || return 1; done; }
ok() { n=$((n+1)); if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; bad=1; fi; }

git init -q --bare "$T/origin.git"
git clone -q "$T/origin.git" "$T/repo" 2>/dev/null; cd "$T/repo"
(cd "$ROOT" && tar cf - .amux/land.conf package.json scripts "$AUDIT" crates/amux-dashboard/static) | tar xf -
if [ "${NO_CONF:-0}" = 1 ]; then grep -v 'landRegenera' .amux/land.conf > c; mv c .amux/land.conf; fi
printf 'node_modules\n__pycache__\n' > .gitignore
ln -s "$NM" node_modules
git add -A; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
# The push check, from main's copy of the gate, as scripts/git-hooks/pre-push runs it.
cat > .git/hooks/pre-push <<'EOF'
#!/bin/bash
d="$(mktemp -d)"; git archive origin/main scripts | tar -x -C "$d"
while read -r _ l ref r; do
  [ "$ref" = refs/heads/main ] || continue
  python3 "$d/scripts/land_gate.py" --pre-push --local "$l" --remote "$r" || exit 1
done
EOF
chmod +x .git/hooks/pre-push

# The gate itself, with the legs that need a compiler, a browser or a server left out.
cat > "$T/gate.py" <<'EOF'
import argparse, sys
sys.path.insert(0, sys.argv[1])
import land_gate as g
g.load_tiers = lambda repo: ({}, "test")
g.tier_for = lambda *a: "standard"
g.owner_leg = lambda *a, **k: {"verdict": "owner_not_needed"}
g.revert_leg = lambda *a, **k: {"verdict": "revert_ok", "missing": []}
g.checks_leg = lambda *a, **k: {"verdict": "checks_none"}
g.push_hooks_leg = lambda *a, **k: {"verdict": "push_hooks_pass", "measured": True}
g.wait_for_load = lambda: {"verdict": "load_ok"}
g.quarantine_update = lambda *a, **k: ([], [])
real = g.compose
def compose(*a):
    c = real(*a); print("COMPOSED", c); return c
g.compose = compose
sys.exit(g.gate(argparse.Namespace(head="HEAD", no_rust="test", no_e2e="test", no_review="test", model="", json=False)))
EOF
gate() { python3 "$T/gate.py" "$T/repo/scripts" 2>&1; }

# change <lane> <function> <where in app.js: the Nth top-level function> <sed for index.html>
change() {
  git worktree add -q --detach "$T/$1" origin/main; cd "$T/$1"; ln -s "$NM" node_modules
  python3 - "$2" "$3" "$4" <<'EOF'
import re, sys
fn, nth, at = sys.argv[1], int(sys.argv[2]), sys.argv[3]
p = "crates/amux-dashboard/static/app.js"; s = open(p).read()
m = list(re.finditer(r"(?m)^(?:async )?function \w+\(", s))[nth]
s = s[:m.start()] + "async function %s() {\n  await fetch(API + '/api/lgf', {method: 'POST'});\n}\n" % fn + s[m.start():]
open(p, "w").write(s)
p = "crates/amux-dashboard/static/index.html"; h = open(p).read()
i = h.index(">", h.index("<body")) + 1 if at == "top" else h.rindex("</body>")
open(p, "w").write(h[:i] + '\n<button class="btn" onclick="%s()">%s</button>\n' % (fn, fn) + h[i:])
EOF
  node scripts/build-state.mjs >/dev/null
  git commit -qam "$1: a control of its own"
}
change one _zzLaneOneSave 5 top
change two _zzLaneTwoSave 2500 bottom
cd "$T/one"; G1="$(gate)" || { echo "$G1"; }
cd "$T/two"; G2="$(gate)" || { echo "$G2"; }
case "$G1$G2" in *verdict=land_gate_pass*verdict=land_gate_pass*) ok 0 "each change passes its own gate";; *) ok 1 "each change passes its own gate";; esac

cd "$T/one"; rc=0; bash "$ROOT/amux" land --no-gate > "$T/one.out" 2>&1 || rc=$?
git fetch -q origin; [ "$rc" = 0 ] && has origin/main "$REG" _zzLaneOneSave && r=0 || r=1; ok "$r" "the first one lands"
[ "$r" = 0 ] || tail -20 "$T/one.out"
cd "$T/two"
c="$(git merge-tree --write-tree --name-only origin/main HEAD 2>/dev/null | sed -n '2,/^$/p' | sed '/^$/d' | sort | tr '\n' ' ')" || true
case " $c" in *" $REG "*) ok 0 "the second now conflicts with main in: $c";; *) ok 1 "the second now conflicts with main in: $c";; esac
printf '%s' "$c" | tr ' ' '\n' | sed '/^$/d' | grep -vqxF -e "$REG" -e "$AUDIT" && ok 1 "and in generated files only" || ok 0 "and in generated files only"
receipts="$(ls "$AMUX_LAND_GATE_HOME/receipts" | wc -l | tr -d ' ')"
main="$(git rev-parse origin/main)"
rc=0; bash "$ROOT/amux" land --no-gate > "$T/two.out" 2>&1 || rc=$?
git fetch -q origin
if [ "${NO_CONF:-0}" = 1 ]; then
  [ "$rc" != 0 ] && [ "$(git rev-parse origin/main)" = "$main" ] && grep -q "conflicts with origin/main on: .*control-registry" "$T/two.out" && r=0 || r=1
  ok "$r" "control: without the declarations the second is refused as a conflict"
  [ "$bad" = 0 ] && echo "PASS: control, $n cases" || { cat "$T/two.out"; exit 1; }
  exit 0
fi
ok "$rc" "the second lands on its own gate's receipt, not gated again ($receipts receipts)"
[ "$rc" = 0 ] || tail -30 "$T/two.out"
render() { # does this commit hold what its own source renders?
  local d; d="$(mktemp -d)"; git archive "$1" | tar -x -C "$d"; ln -s "$NM" "$d/node_modules"
  (cd "$d" && node scripts/build-state.mjs --check >/dev/null 2>&1)
}
for f in "$REG" "$AUDIT" "$APP"; do
  has origin/main "$f" _zzLaneOneSave _zzLaneTwoSave && r=0 || r=1; ok "$r" "main's $(basename "$f") holds both controls"
done
render origin/main && r=0 || r=1; ok "$r" "and both generated files are what main's source renders"
grep -q "verdict=pre_push_receipt_ok_rendered" "$HOME/.amux/logs/land-gate.log" && r=0 || r=1; ok "$r" "the push check rendered them itself before it accepted the receipt"

# Behind main, the gate composes the change the same way instead of calling it a conflict.
cd "$T/repo"; git fetch -q origin; git worktree add -q --detach "$T/four" "$main~1" ; cd "$T/four"; ln -s "$NM" node_modules
python3 - <<'EOF'
import re
p = "crates/amux-dashboard/static/app.js"; s = open(p).read()
m = list(re.finditer(r"(?m)^(?:async )?function \w+\(", s))[1200]
open(p, "w").write(s[:m.start()] + "async function _zzLaneSixSave() {\n  await fetch(API + '/api/lgf', {method: 'POST'});\n}\n" + s[m.start():])
EOF
node scripts/build-state.mjs >/dev/null; git commit -qam "four: written before the others landed"
G4="$(gate)" || true; C4="$(printf '%s\n' "$G4" | sed -n 's/^COMPOSED //p')"
[ -n "$C4" ] && has "$C4" "$REG" _zzLaneOneSave _zzLaneTwoSave _zzLaneSixSave && render "$C4" && r=0 || r=1
ok "$r" "a gate run behind main composes and renders all three controls"
[ -n "$C4" ] || printf '%s\n' "$G4" | tail -5

# Nothing written by hand gets in this way: same receipt, an edited registry.
git checkout -q --detach "$C4"; before="$(git rev-parse origin/main)"
python3 - "$REG" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1])); d["command_handlers"]["_byHand"] = {"kind": "command._byHand"}
open(sys.argv[1], "w").write(json.dumps(d, indent=2) + "\n")
EOF
git commit -qam "a registry entry nobody rendered"
rc=0; git push -q origin HEAD:main > "$T/hand.out" 2>&1 || rc=$?
git fetch -q origin
[ "$rc" != 0 ] && [ "$(git rev-parse origin/main)" = "$before" ] && grep -q "verdict=pre_push_generated_stale" "$T/hand.out" && r=0 || r=1
ok "$r" "a generated file edited by hand is refused"
[ "$bad" = 0 ] && echo "PASS: land generated files, $n cases" || { tail -20 "$T/hand.out"; exit 1; }
