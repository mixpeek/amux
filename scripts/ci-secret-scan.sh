#!/bin/bash
# The repo-wide secret scan: checks.yml and gate.yml both run it.
set -euo pipefail
PATTERNS=(
  "sk-ant-api[0-9a-zA-Z-]{20,}" "AKIA[0-9A-Z]{16}" "ghp_[A-Za-z0-9]{36}"
  "sk_(test|live)_[A-Za-z0-9]{20,}"
  "(R2|AWS)_SECRET(_ACCESS)?_KEY[[:space:]]*=[[:space:]]*[A-Za-z0-9/+]{32,}"
  "CLERK_SECRET_KEY[[:space:]]*=[[:space:]]*[A-Za-z0-9_-]{20,}"
  "xox[baprs]-[A-Za-z0-9-]{10,}" "glpat-[A-Za-z0-9_-]{20,}"
)
# Self-test FIRST: a planted secret must be caught, or a green run
# here means nothing (the scanner that missed AC-239 was also green).
# Built at RUNTIME, never written literally in this file — a literal
# here would be found by the scan below and fail the repo on its own
# self-test, forever. (Caught before shipping: the first cut did
# exactly that.)
probe=$(mktemp -d)
trap 'rm -rf -- "${probe:?}"' EXIT
printf 'CLERK_SECRET_KEY=sk_%s_%s\n' "test" "$(printf 'A%.0s' $(seq 28))" > "$probe/probe.sh"
GLOBS=('*.py' '*.sh' '*.yml' '*.yaml' '*.json' '*.ts' '*.js' '*.rs' '*.toml')
# git grep in a checkout: one threaded pass over every pattern. BSD grep on the
# Mac that deploys took 44.7 s for the eight passes (2026-12-25, load 113), the
# largest part of the local deploy gate; git grep took 2 s. --untracked keeps
# files nobody added yet in the scan. Outside a checkout, grep as before.
in_git=0
[ "$(git rev-parse --is-inside-work-tree 2>/dev/null)" = true ] && in_git=1
# PCRE reads these patterns the same way and is the faster engine; a git built
# without it uses extended regular expressions.
eng=-E
(cd "$probe" && git grep --no-index -qP -e "${PATTERNS[3]}" -- '*.sh') 2>/dev/null && eng=-P
scan() { # <pattern...>: matching lines; 0 found, 1 clean, anything else an error
  local args=() p
  for p in "$@"; do args+=(-e "$p"); done
  if [ "$in_git" = 1 ]; then
    git grep --untracked -In "$eng" "${args[@]}" -- "${GLOBS[@]}"
  else
    local inc=(); for p in "${GLOBS[@]}"; do inc+=(--include="$p"); done
    grep -REn "${args[@]}" "${inc[@]}" .
  fi
}
# The self-test uses the engine the scan below uses.
if [ "$in_git" = 1 ]; then
  (cd "$probe" && git grep --no-index -q "$eng" -e "${PATTERNS[3]}" -- '*.sh')
else
  grep -Eq -e "${PATTERNS[3]}" "$probe/probe.sh"
fi || { echo "SELF-TEST FAILED: scanner cannot catch a planted secret"; exit 1; }
rc=0
scan "${PATTERNS[@]}" > "$probe/hits" 2> "$probe/err" || rc=$?
case "$rc" in
  1) echo "secret scan clean" ;;
  0) for p in "${PATTERNS[@]}"; do
       if out=$(scan "$p" 2>/dev/null); then
         echo "SECRET PATTERN MATCHED: $p"; echo "$out" | head -3 | cut -c1-120
       fi
     done
     exit 1 ;;
  *) echo "SECRET SCAN DID NOT RUN (exit $rc): $(head -2 "$probe/err")"; exit 1 ;;
esac
