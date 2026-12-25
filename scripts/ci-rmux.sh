#!/usr/bin/env bash
# Put amux's own terminals (crates/rmux) on PATH as `tmux`, for tests that start
# real workers. The server does this for itself; a test process has no server yet.
#   scripts/ci-rmux.sh [DIR]     DIR defaults to a folder added to $GITHUB_PATH
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build -q -p rmux
dir="${1:-${RUNNER_TEMP:-/tmp}/rmux-bin}"
mkdir -p "$dir"
ln -sfn "$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/debug/rmux" "$dir/tmux"
[[ -z "${GITHUB_PATH:-}" ]] || echo "$dir" >> "$GITHUB_PATH"
"$dir/tmux" -V
