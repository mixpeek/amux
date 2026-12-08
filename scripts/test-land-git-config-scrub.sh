#!/usr/bin/env bash
# amux land drops an inherited GIT_CONFIG block's blank core.sshCommand (the
# one Gemini CLI exports into its shell tools) and keeps every other entry.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
git init -q "$TMP/r"

# The shape reported from the gemini session: a blank sshCommand among others.
(
  export GIT_CONFIG_COUNT=3 \
    GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=probe \
    GIT_CONFIG_KEY_1=core.sshCommand GIT_CONFIG_VALUE_1= \
    GIT_CONFIG_KEY_2=color.ui GIT_CONFIG_VALUE_2=never
  git -C "$TMP/r" config --get core.sshCommand >/dev/null || { echo "precondition: git did not see the blank entry"; exit 3; }
  _land_scrub_git_config_env 2>"$TMP/err"
  git -C "$TMP/r" config --get core.sshCommand >/dev/null; echo "ssh_rc=$?"
  echo "count=${GIT_CONFIG_COUNT:-unset} name=$(git -C "$TMP/r" config --get user.name) color=$(git -C "$TMP/r" config --get color.ui)"
  grep -c "verdict=land_blank_ssh_command_scrubbed dropped=1 kept=2" "$TMP/err"
) > "$TMP/a" 2>&1
ok "a blank core.sshCommand is dropped" 'grep -q "^ssh_rc=1$" "$TMP/a"'
ok "the other entries survive, renumbered" 'grep -q "^count=2 name=probe color=never$" "$TMP/a"'
ok "the drop is logged with a verdict" 'grep -q "^1$" "$TMP/a"'

# A real sshCommand is the owner's and stays.
(
  export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.sshCommand GIT_CONFIG_VALUE_0="ssh -i k"
  _land_scrub_git_config_env 2>"$TMP/err2"
  echo "cmd=$(git -C "$TMP/r" config --get core.sshCommand) err=$(wc -c < "$TMP/err2" | tr -d ' ')"
) > "$TMP/b" 2>&1
ok "a non-empty core.sshCommand is kept, silently" 'grep -q "^cmd=ssh -i k err=0$" "$TMP/b"'

# Only a blank sshCommand: the whole block goes.
(
  export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.sshcommand GIT_CONFIG_VALUE_0=
  _land_scrub_git_config_env 2>/dev/null
  echo "count=${GIT_CONFIG_COUNT:-unset} k0=${GIT_CONFIG_KEY_0:-unset}"
) > "$TMP/c" 2>&1
ok "a block holding only the blank entry is removed" 'grep -q "^count=unset k0=unset$" "$TMP/c"'

# cmd_land calls the scrub before anything else. Read the body into a string
# first: under pipefail, `declare -f cmd_land | grep -q` fails with 141 once the
# body (135 KB) outgrows the pipe and grep -q exits before declare finishes.
ok "cmd_land runs the scrub" 'grep -q "_land_scrub_git_config_env" <<<"$(declare -f cmd_land)"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
