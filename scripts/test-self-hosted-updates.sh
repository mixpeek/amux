#!/usr/bin/env bash
# test-self-hosted-updates.sh: the two installer halves of keeping a self-hosted
# install current (the builder's own fetch is tested in
# test-build-activation-launcher.sh).
#
#   1. install.sh records AMUX_REPO_DIR in server.env and never overwrites one.
#      record_repo_dir() is EXTRACTED from install.sh, so the test cannot pass
#      against a copy that drifted from what ships.
#   2. site/install.sh, run over an existing checkout, says how far behind it is
#      and how to update, and changes nothing in it.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T=$(mktemp -d) || exit 2
trap 'rm -rf "$T"' EXIT
PASS=0; FAILS=0
ok() { PASS=$((PASS + 1)); }
fail() { echo "FAIL: $1" >&2; FAILS=$((FAILS + 1)); }
check() { local what="$1"; shift; if "$@"; then ok; else fail "$what"; fi; }

# ---- 1. install.sh: record_repo_dir -------------------------------------------
awk '/^record_repo_dir\(\) \{/,/^\}/' "$ROOT/install.sh" > "$T/fn.sh"
if ! grep -q 'AMUX_REPO_DIR' "$T/fn.sh"; then
  fail "could not extract record_repo_dir() from install.sh; renamed or removed?"
  echo "test-self-hosted-updates: $PASS passed, $FAILS failed"; exit 1
fi
check "install.sh calls record_repo_dir with its own checkout" \
  grep -qE '^record_repo_dir "\$AMUX_HOME/server.env" "\$SCRIPT_DIR"$' "$ROOT/install.sh"
run_fn() { ( say() { echo "$*"; }; detail() { say "$@"; }; . "$T/fn.sh"; record_repo_dir "$1" "$2" ); }

# Absent file: created private, with the key.
run_fn "$T/a/server.env" /src/amux >/dev/null
check "a new server.env gets AMUX_REPO_DIR" grep -qx 'AMUX_REPO_DIR=/src/amux' "$T/a/server.env"
check "a new server.env is private (600)" \
  test "$(stat -c %a "$T/a/server.env" 2>/dev/null || stat -f %Lp "$T/a/server.env")" = 600

# Existing file without the key and without a trailing newline: appended on its own line.
mkdir -p "$T/b"; printf 'OTHER=1' > "$T/b/server.env"
run_fn "$T/b/server.env" /src/amux >/dev/null
check "appended after a last line with no newline" \
  test "$(cat "$T/b/server.env")" = "$(printf 'OTHER=1\nAMUX_REPO_DIR=/src/amux')"

# An existing value, plain or exported, is the owner's: byte for byte unchanged.
for form in 'AMUX_REPO_DIR=/mine' 'export AMUX_REPO_DIR=/mine'; do
  mkdir -p "$T/c"; printf 'X=1\n%s\nY=2\n' "$form" > "$T/c/server.env"
  before=$(cat "$T/c/server.env")
  out=$(run_fn "$T/c/server.env" /src/amux)
  check "an existing '$form' is left alone" test "$(cat "$T/c/server.env")" = "$before"
  check "it says it left it alone" grep -q 'already set' <<<"$out"
done
# Idempotent: a second install adds nothing.
run_fn "$T/a/server.env" /src/amux >/dev/null
check "a re-install does not add a second line" test "$(grep -c AMUX_REPO_DIR "$T/a/server.env")" = 1

# ---- 2. site/install.sh over an existing checkout -----------------------------
G() { git -c user.name=t -c user.email=t@example.com "$@"; }
mkdir -p "$T/up"; G -C "$T/up" init -q -b main
printf '#!/usr/bin/env bash\necho STUB_INSTALL_RAN\n' > "$T/up/install.sh"; chmod +x "$T/up/install.sh"
G -C "$T/up" add -A; G -C "$T/up" commit -qm one
git clone -q "$T/up" "$T/dest"
echo two > "$T/up/two.txt"; G -C "$T/up" add -A; G -C "$T/up" commit -qm two
echo mine > "$T/dest/local-edit.txt"; G -C "$T/dest" add local-edit.txt   # uncommitted, staged
head_before=$(git -C "$T/dest" rev-parse HEAD)
out=$(HOME="$T/home" AMUX_CHECKOUT="$T/dest" bash "$ROOT/site/install.sh" 2>&1)
check "it still runs the checkout's installer" grep -q STUB_INSTALL_RAN <<<"$out"
check "it says how far behind the checkout is" grep -q '1 commit(s) behind origin/main' <<<"$out"
check "it names the update command" grep -qF "git -C \"$T/dest\" pull --ff-only" <<<"$out"
check "it mentions the uncommitted changes" grep -q 'uncommitted changes' <<<"$out"
check "HEAD did not move" test "$(git -C "$T/dest" rev-parse HEAD)" = "$head_before"
check "the local edit is still staged" test "$(git -C "$T/dest" diff --cached --name-only)" = local-edit.txt
check "the upstream file was not pulled in" test ! -e "$T/dest/two.txt"
# Control: a current checkout gets no update advice.
G -C "$T/dest" reset -q --hard; G -C "$T/dest" merge -q --ff-only origin/main
out=$(HOME="$T/home" AMUX_CHECKOUT="$T/dest" bash "$ROOT/site/install.sh" 2>&1)
check "a current checkout is not told to update (the control)" test "$(grep -c 'pull --ff-only' <<<"$out")" = 0

echo "test-self-hosted-updates: $PASS passed, $FAILS failed"
[ "$FAILS" -eq 0 ]
