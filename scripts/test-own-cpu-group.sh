#!/usr/bin/env bash
# test-own-cpu-group.sh: safe-cargo.sh, `amux land` and the pre-push hook hand themselves to the
# worker's own CPU group (crates/amux-server/src/tool_host.rs) once, and run directly when they are
# already in one, when the helper is missing, and when the helper sends them back.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ "$(uname)" = Darwin ] || { echo "SKIP: macOS only"; exit 0; }
H="$(mktemp -d "${TMPDIR:-/tmp}/ocg.XXXXXX")"; trap 'rm -rf "${H:?}"' EXIT
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
mkdir -p "$H/.amux/bin" "$H/bin"
R="$H/.amux/bin/amux-tool-runner"
# A helper that records what it was asked and stops, or sends the program back to run here.
helper() {
  printf '#!/bin/bash\necho "asked: $*" >> "%s/asked"\n%s\n' "$H" "$1" > "$R"; chmod +x "$R"; : > "$H/asked"
}
# cargo stands in for the real one, so safe-cargo.sh ends quickly either way.
printf '#!/bin/bash\necho cargo-ran\n' > "$H/bin/cargo"; chmod +x "$H/bin/cargo"
run() { env -u AMUX_TOOL_IN_GROUP -u AMUX_TOOL_TRIED HOME="$H" PATH="$H/bin:$PATH" "$@" < /dev/null; }
asked() { grep -c "asked: tool-run --exec .*$1" "$H/asked" || true; }

for c in "scripts/safe-cargo.sh|bash $ROOT/scripts/safe-cargo.sh --version" \
         "amux land|bash $ROOT/amux land --help" \
         "pre-push|python3 $ROOT/scripts/git-hooks/pre-push origin url"; do
  name="${c%%|*}"; cmd="${c#*|}"; key="${name##* }"; key="${key##*/}"
  helper 'exit 0'
  run $cmd > "$H/out" 2>&1 || true  # its exit is not what is asked here
  [ "$(asked "$key")" = 1 ] && ok "$name asks for the group" || bad "$name: $(cat "$H/asked" "$H/out" | head -5)"
  helper 'exit 0'
  run env AMUX_TOOL_IN_GROUP=1 $cmd > "$H/out" 2>&1 || true  # its exit is not what is asked here
  [ "$(asked "$key")" = 0 ] && ok "$name inside a group does not ask again" || bad "$name asked from inside a group"
  # The helper that cannot start its host runs the program itself: `shift 2; exec "$@"`.
  helper 'shift 2; exec "$@"'
  run $cmd > "$H/out" 2>&1 || true  # its exit is not what is asked here
  [ "$(asked "$key")" = 1 ] && ok "$name sent back runs here, once" || bad "$name sent back asked $(asked "$key") times"
  rm -f "$R"
  run $cmd > "$H/out" 2>&1 || true  # its exit is not what is asked here
  [ "$(cat "$H/asked" | wc -l | tr -d ' ')" = 1 ] && ok "$name with no helper runs here" || bad "$name with no helper"
done
[ "$fail" = 0 ] && echo "PASS: own CPU group" || { echo "FAIL: own CPU group"; exit 1; }
