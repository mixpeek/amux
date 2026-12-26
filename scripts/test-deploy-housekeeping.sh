#!/usr/bin/env bash
# Housekeeping never stands in a deploy's way: 351 s of 96c9494f0's 1,082 were spent pruning old
# trees between a verified build and its signing. The shipped builder, in a scratch HOME.
set -euo pipefail
unset AMUX_DEPLOY_TARGET_DIR AMUX_URL
for v in $(compgen -v AMUX_ | grep -E '^AMUX_(RS|DEPLOY|ACTIVATION|BUILD|PRUNE|INCREMENTAL|HOUSEKEEPING)_' || true); do unset "$v"; done
ROOT=$(cd "$(dirname "$0")/.." && pwd); TMP=$(mktemp -d); fails=0
trap '[ "$fails" != 0 ] && { echo "kept $TMP"; tail -25 "$TMP/log"; } || rm -rf "${TMP:?}"' EXIT
ok() { echo "ok   $1"; }; bad() { echo "FAIL $1"; fails=$((fails + 1)); }
export HOME="$TMP/home" GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
REPO="$TMP/repo"; T="$TMP/target"; INC="$T/deploy/incremental"; LOG="$TMP/log"
mkdir -p "$HOME/.cargo/bin" "$HOME/.amux" "$TMP/bin" "$REPO/crates" "$REPO/scripts" "$INC"
printf '#!/bin/sh\nexit 1\n' > "$HOME/.cargo/bin/security"; chmod +x "$HOME/.cargo/bin/security"
git init -q -b main "$REPO"; printf '[workspace]\n' > "$REPO/Cargo.toml"; echo one > "$REPO/crates/a.rs"
cp "$ROOT"/scripts/{prune-superseded-incremental.sh,deploy-reclaim.sh,cargo-target-guard.py} "$REPO/scripts/"
cat > "$REPO/scripts/safe-cargo.sh" <<'EOF'
#!/bin/bash
i="$CARGO_TARGET_DIR/deploy/incremental/amux_server-newnewnewnew"; mkdir -p "$i"; echo x > "$i/f"
ls "$CARGO_TARGET_DIR/deploy/incremental" | wc -l | tr -d ' ' > "$TREES"
printf '#!/bin/sh\necho %s\n' "$(cat crates/a.rs)" > "$CARGO_TARGET_DIR/deploy/amux-server"; chmod +x "$CARGO_TARGET_DIR/deploy/amux-server"
EOF
chmod +x "$REPO/scripts/safe-cargo.sh"; git -C "$REPO" add -A; git -C "$REPO" commit -qm one
trees() { # four old trees of the server's
  rm -rf "$INC"; for n in 1 2 3 4; do mkdir -p "$INC/amux_server-oldoldoldol$n"; echo y > "$INC/amux_server-oldoldoldol$n/f"; touch -t 20260101000$n "$INC/amux_server-oldoldoldol$n/f"; done; }
export TREES="$TMP/trees"
build() { env "$@" AMUX_REPO="$REPO" AMUX_RS_INSTALL="$TMP/bin/server" AMUX_RS_BUILD_STAMP="$TMP/stamp" AMUX_RS_BUILD_LOG="$LOG" AMUX_RS_BUILD_LOCK="$TMP/lock" \
  AMUX_RS_BUILD_PROVENANCE="$TMP/prov" AMUX_RS_ACTIVATION_REF=HEAD AMUX_DEPLOY_SRC="$TMP/src" AMUX_DEPLOY_TARGET_DIR="$T" AMUX_BUILD_MIN_FREE_GB="${FREE:-0}" \
  AMUX_RS_SHELL_DEFER_MAX_S=0 AMUX_ACTIVATION_ROLLBACK=0 AMUX_RS_BUILD_COOLDOWN=0 AMUX_DEPLOY_MIN_BIN_BYTES=0 AMUX_BUILD_HEARTBEAT_S=1 \
  AMUX_RS_RUNS_URL=http://127.0.0.1:9/n AMUX_RS_HEALTH_URL=http://127.0.0.1:9/n bash "$ROOT/scripts/rust-auto-build.sh" > "$TMP/out" 2>&1 || true; }
settled() { for _ in $(seq 150); do grep -q "verdict=deploy_housekeeping_done" "$LOG" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
at() { grep -an "$1" "$LOG" | head -1 | cut -d: -f1; }

trees; : > "$LOG"; build
[ "$("$TMP/bin/server")" = one ] && ok "the deploy is installed" || bad "not installed"
[ ! -d "$TMP/lock" ] && ok "the build lock is back when the builder ends" || bad "the lock is still held"
grep -Eq 'install_s=[0-9]+ copy_s=[0-9]+ sign_s=[0-9]+ receipt_s=[0-9]+ kind=compiled verdict=deploy_stages' "$LOG" && ok "the install's parts are logged" || bad "no parts in deploy_stages"
settled && [ "$(at 'verdict=incremental_pruned')" -gt "$(at 'verdict=deploy_stages$')" ] && ok "the prune runs after the install, and says so" || bad "prune order: $(at incremental_pruned) stages $(at deploy_stages)"
[ "$(ls "$INC" | wc -l | tr -d ' ')" = 2 ] && ok "and still leaves the two newest trees" || bad "trees: $(ls "$INC")"

# A build that starts meanwhile finds nothing in its way.
trees; mkdir -p "$INC/amux_server-newnewnewnew"; echo x > "$INC/amux_server-newnewnewnew/f"; mkdir "$TMP/lock"; : > "$LOG"
bash "$ROOT/scripts/deploy-housekeeping.sh" "$REPO" "$T" "$(( $(date +%s) - 60 ))" abc "$LOG" "$TMP/lock"; rmdir "$TMP/lock"
[ "$(ls "$INC" | wc -l | tr -d ' ')" = 5 ] && grep -q "verdict=incremental_yielded" "$LOG" && grep -q "yielded_to_a_build=1" "$LOG" && ok "it leaves everything alone while a build holds the lock" || bad "it did not yield"

# Short of space: pruned before the compile, on a statfs alone.
echo two > "$REPO/crates/a.rs"; git -C "$REPO" commit -qam two; trees; : > "$LOG"; FREE=999999 build AMUX_RS_DISK_CLEAR_DRYRUN=1
[ "$(cat "$TREES")" = 3 ] && grep -q "before the build, disk short: .*verdict=incremental_pruned" "$LOG" && ok "short of space, it prunes before the build" || bad "short of space: $(cat "$TREES") trees at the compile"
[ "$("$TMP/bin/server")" = two ] || bad "that deploy did not land"
settled || bad "its housekeeping never finished"

# The guard gives the lease back before it deletes.
mkdir -p "$TMP/gt/debug/deps" "$TMP/gt/.reclaimed.999999"; echo z > "$TMP/gt/debug/deps/f"; : > "$TMP/gt/debug/.cargo-lock"
python3 - "$ROOT/scripts/cargo-target-guard.py" "$TMP/gt" <<'PY' && ok "a cleared cache is deleted with the lease already given back" || bad "deleted under the lease"
import fcntl, importlib.util, os, pathlib, sys
s = importlib.util.spec_from_file_location("g", sys.argv[1]); g = importlib.util.module_from_spec(s); s.loader.exec_module(g)
root = pathlib.Path(sys.argv[2]).resolve(); real, free = g.shutil.rmtree, []
def rmtree(p, *a, **k):
    f = os.open(g.lease_path(root), os.O_RDWR | os.O_CREAT)
    try: fcntl.flock(f, fcntl.LOCK_SH | fcntl.LOCK_NB); free.append(True)
    except OSError: free.append(False)
    os.close(f); return real(p, *a, **k)
g.shutil.rmtree = rmtree
r = g.mutate("clear", root / "debug", None, [root], process_probe=lambda _: ([], 1))
assert r["verdict"] == "reclaimed" and free and all(free), (r, free)
assert os.path.exists(root / "debug/.cargo-lock") and not os.path.exists(root / "debug/deps") and not list(root.glob(".reclaimed.*"))
PY
[ "$fails" = 0 ] && echo "test-deploy-housekeeping: passed"
exit "$fails"
