#!/usr/bin/env bash
# `amux register --yolo` stores each provider's own yolo spelling in CC_FLAGS.
# Runs the CLI in this checkout against a scratch CC_HOME; no server is reached.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
export CC_HOME="$TMP/home" AMUX_URL="https://127.0.0.1:1" AMUX_API="https://127.0.0.1:1"
mkdir -p "$CC_HOME/sessions" "$TMP/dir"
pass=0; fail=0
cell() { # name expected-flag register-args...
  local n="$1" want="$2"; shift 2
  "$ROOT/amux" register "$n" "$@" --dir "$TMP/dir" --yolo >/dev/null 2>&1 || true
  local got; got=$(sed -n 's/^CC_FLAGS="\(.*\)"$/\1/p' "$CC_HOME/sessions/$n.env")
  if [[ " $got " == *" $want "* && ( "$want" == "--dangerously-skip-permissions" || " $got " != *" --dangerously-skip-permissions "* ) ]]; then
    echo "  PASS  $n stores $want"; pass=$((pass+1))
  else
    echo "  FAIL  $n stored '$got', wanted $want"; fail=$((fail+1))
  fi
}
cell g1 --dangerously-skip-permissions
cell gem --yolo --provider gemini --model gemini-4-neon
cell cdx --dangerously-bypass-approvals-and-sandbox --provider codex
cell oc --auto --provider opencode
cell cl --dangerously-skip-permissions --provider claude
# re-register without --provider keeps the stored provider's spelling
printf 'CC_PROVIDER="gemini"\n' >> "$CC_HOME/sessions/gem.env"
cell gem --yolo --model gemini-4-neon
echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
