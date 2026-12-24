#!/usr/bin/env bash
# A deploy installs the CLI with the helpers it runs (2026-12-24: the new `amux`
# ran a day-old amux-box.py, which refused a provider that was on main and live).
# Runs the shipped sync_bash_cli from rust-auto-build.sh against a fixture repo.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "${TMP:?}"' EXIT
REPO="$TMP/repo"; LOG="$TMP/log"; BIN="$TMP/bin"
# Never the real installed copies, whatever the environment says.
export AMUX_CLI_INSTALL="$BIN/amux" AMUX_CLI_INSTALL_SYSTEM="$TMP/none/amux" AMUX_CLI_SYNC=1 TMPDIR="$TMP"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
PASS=0; FAIL=0
ok() { if "${@:2}"; then PASS=$((PASS + 1)); else FAIL=$((FAIL + 1)); echo "FAIL: $1"; fi; }


eval "$(sed -n '/^CLI_FILES=/,/^}/p' "$ROOT/scripts/rust-auto-build.sh")"
ok "the shipped function was found" declare -F sync_bash_cli

# Both installers ship the same files.
for f in $CLI_FILES; do ok "install-cli.sh installs $f" grep -q "$(basename "$f")" "$ROOT/scripts/install-cli.sh"; done
named=$(grep -oE '/scripts/[A-Za-z0-9_-]+\.(sh|py)"\)' "$ROOT/scripts/install-cli.sh" | sort -u | wc -l | tr -d ' ')
ok "install-cli.sh installs no script this list lacks (it names $named)" [ "$named" = 3 ]

commit() { git -C "$REPO" add amux amux-remote scripts; git -C "$REPO" commit -qm x; git -C "$REPO" rev-parse HEAD; }
mkdir -p "$REPO/scripts" "$BIN/scripts"
git init -q "$REPO"
echo 'echo amux 1' > "$REPO/amux"; echo 'echo grid 1' > "$REPO/scripts/amux-grid.sh"
echo 'print("box 1")' > "$REPO/scripts/amux-box.py"; echo 'print(1)' > "$REPO/scripts/vision_review.py"
echo 'echo remote 1' > "$REPO/amux-remote"
one=$(commit)
echo 'echo old' > "$BIN/amux"; echo 'print("old")' > "$BIN/scripts/amux-box.py"; echo mine > "$BIN/amux-cloud"

sync_bash_cli "$one"
ok "amux is installed" cmp -s "$REPO/amux" "$BIN/amux"
ok "a stale helper is replaced with it" cmp -s "$REPO/scripts/amux-box.py" "$BIN/scripts/amux-box.py"
ok "a helper not installed yet is added" cmp -s "$REPO/scripts/amux-grid.sh" "$BIN/scripts/amux-grid.sh"
ok "a file the commit lacks is left alone" grep -q mine "$BIN/amux-cloud"
ok "it can be run" [ -x "$BIN/amux" ]

: > "$LOG"
sync_bash_cli "$one"
ok "a second run changes nothing" [ ! -s "$LOG" ]

# A broken helper holds everything back, so amux never runs ahead of it.
echo 'echo amux 2' > "$REPO/amux"; echo 'def (' > "$REPO/scripts/amux-box.py"
two=$(commit)
sync_bash_cli "$two"
ok "a broken helper is not installed" grep -q 'box 1' "$BIN/scripts/amux-box.py"
ok "and neither is the amux that came with it" grep -q 'amux 1' "$BIN/amux"
ok "the skip names the file" grep -q 'file=scripts/amux-box.py verdict=bash_cli_sync_invalid' "$LOG"

echo 'print("box 3")' > "$REPO/scripts/amux-box.py"
three=$(commit)
AMUX_CLI_SYNC=0 sync_bash_cli "$three"
ok "the switch turns it off" grep -q 'amux 1' "$BIN/amux"
ln -s "$REPO/amux" "$TMP/linked"
mv -f "$TMP/linked" "$BIN/amux"
sync_bash_cli "$three"
ok "a linked amux keeps its helpers" grep -q 'box 1' "$BIN/scripts/amux-box.py"
left=$(find "$BIN" "$TMP" -name '*.new.*' -o -name 'amux-cli-sync.*' | wc -l | tr -d ' ')
ok "nothing is left behind ($left)" [ "$left" = 0 ]

echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" = 0 ]
