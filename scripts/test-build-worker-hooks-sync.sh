#!/usr/bin/env bash
# #573: worker hooks outside the checkout (the status report hook, the tenant
# gate, the shared checkout guard) follow the activated commit, so a landed fix
# reaches the machine without a manual install-hooks.sh. A hand-edited copy and
# the owner's boundary guard are left alone.
set -euo pipefail
unset AMUX_DEPLOY_TARGET_DIR
export AMUX_DEPLOY_MIN_BIN_BYTES=0

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILDER="$ROOT/scripts/rust-auto-build.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
REPO="$TMP/repo"
FAKE_HOME="$TMP/home"
INSTALL="$TMP/bin/amux-server-rs"
HK="$FAKE_HOME/.amux/hooks"
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }

git init -q -b main "$REPO"
mkdir -p "$REPO/crates" "$REPO/scripts/hooks" "$REPO/scripts/git-hooks" "$HK" "$FAKE_HOME/.cargo/bin" "$(dirname "$INSTALL")"
printf '[workspace]\n' > "$REPO/Cargo.toml"
printf 'fixture\n' > "$REPO/crates/input.rs"
printf '#!/bin/bash\necho report v1\n' > "$REPO/scripts/hooks/hook-report.sh"
printf '#!/bin/bash\necho gate v1\n' > "$REPO/scripts/tenant-gate.sh"
printf '#!/usr/bin/env python3\nprint("shared guard v1")\n' > "$REPO/scripts/git-hooks/git-shared-guard.py"
printf '#!/usr/bin/env python3\nprint("boundary v1")\n' > "$REPO/scripts/hooks/boundary-guard.py"
cat > "$REPO/scripts/safe-cargo.sh" <<'CARGO'
#!/bin/sh
out=release; prev=
for a in "$@"; do [ "$prev" = --profile ] && out="$a"; prev="$a"; done
mkdir -p "$CARGO_TARGET_DIR/$out"
printf '%s\n' '#!/bin/sh' 'printf "%s\\n" new-build' > "$CARGO_TARGET_DIR/$out/amux-server"
chmod 0755 "$CARGO_TARGET_DIR/$out/amux-server"
CARGO
chmod +x "$REPO/scripts/safe-cargo.sh"
commit() { (cd "$REPO" && git add -A && git -c user.name=t -c user.email=t@t commit -qm "$1"); }
commit fixture
printf '#!/bin/sh\nprintf old-build\\n\n' > "$INSTALL"; chmod 0755 "$INSTALL"

# Installed: the report hook and boundary guard at v1 (a committed version),
# the tenant gate edited by hand. The shared guard is not installed.
cp "$REPO/scripts/hooks/hook-report.sh" "$FAKE_HOME/.amux/hook-report.sh"
cp "$REPO/scripts/hooks/boundary-guard.py" "$HK/boundary-guard.py"
printf 'owner policy\n' > "$HK/boundaries.toml"
printf '#!/bin/bash\necho gate edited by hand\n' > "$HK/tenant-gate.sh"

# main moves on.
printf '#!/bin/bash\necho report v2\n' > "$REPO/scripts/hooks/hook-report.sh"
printf '#!/bin/bash\necho gate v2\n' > "$REPO/scripts/tenant-gate.sh"
printf '#!/usr/bin/env python3\nprint("shared guard v2")\n' > "$REPO/scripts/git-hooks/git-shared-guard.py"
printf '#!/usr/bin/env python3\nprint("boundary v2")\n' > "$REPO/scripts/hooks/boundary-guard.py"
commit "hooks v2"

run() {
  env -u AMUX_URL -u AMUX_REPORT_HOOK_DEST -u AMUX_TENANT_GATE_DEST -u AMUX_SHARED_GUARD_DEST \
  -u AMUX_POST_PUSH_VERIFY_DEST -u AMUX_READ_ROUTER_DEST -u AMUX_OBSERVED_HOOK_DIR -u AMUX_CLAUDE_COMMAND_DIR \
  HOME="$FAKE_HOME" AMUX_REPO="$REPO" AMUX_RS_INSTALL="$INSTALL" AMUX_RS_BUILD_STAMP="$TMP/stamp" \
  AMUX_RS_BUILD_LOG="$TMP/build.log" AMUX_RS_BUILD_LOCK="$TMP/build.lock" AMUX_RS_BUILD_PROVENANCE="$TMP/provenance.json" \
  AMUX_RS_ACTIVATION_REF=HEAD AMUX_BUILD_MIN_FREE_GB=0 AMUX_BUILD_DEBUG_MAX_GB=999999 AMUX_RS_SHELL_DEFER_MAX_S=0 \
  AMUX_ACTIVATION_ROLLBACK=0 AMUX_RS_RUNS_URL=http://127.0.0.1:9/none bash "$BUILDER" >/dev/null 2>&1 || true
}

# 1. A stale installed copy takes the activated commit's bytes, by rename.
run
grep -q 'report v2' "$FAKE_HOME/.amux/hook-report.sh" && ok "the report hook follows the activated commit" || bad "the report hook stayed old"
[ -x "$FAKE_HOME/.amux/hook-report.sh" ] && ok "it stays executable" || bad "it lost its mode"
grep -q 'hook=hook-report.sh verdict=worker_hook_synced' "$TMP/build.log" && ok "the sync is logged" || bad "no sync verdict"
# 2. A hand-edited copy is left alone and named once.
grep -q 'edited by hand' "$HK/tenant-gate.sh" && ok "a hand-edited tenant gate is untouched" || bad "a hand edit was overwritten"
grep -q 'hook=tenant-gate.sh .*verdict=worker_hook_hand_edited' "$TMP/build.log" && ok "the hand edit is named" || bad "no hand-edit verdict"
# 3. Nothing is installed that was not already.
[ ! -e "$HK/git-shared-guard.py" ] && ok "an uninstalled guard is left uninstalled" || bad "a guard appeared"
# 4. The owner's boundary guard and registry are never touched.
grep -q 'boundary v1' "$HK/boundary-guard.py" && ok "the boundary guard is untouched" || bad "the boundary guard was replaced"
[ "$(cat "$HK/boundaries.toml")" = "owner policy" ] && ok "boundaries.toml is untouched" || bad "boundaries.toml changed"
# 5. No change, no line; a known hand edit is not named again.
: > "$TMP/build.log"
run
grep -q 'worker_hook_' "$TMP/build.log" && bad "a quiet tick logged: $(cat "$TMP/build.log" | grep worker_hook_)" || ok "a quiet tick logs nothing"
# 6. A commit whose hook does not parse leaves the working one in place.
printf '#!/bin/bash\nif then fi (\n' > "$REPO/scripts/hooks/hook-report.sh"
commit "breaks the report hook"
run
grep -q 'report v2' "$FAKE_HOME/.amux/hook-report.sh" && ok "a hook that does not parse is not installed" || bad "a broken hook was installed"
grep -q 'hook=hook-report.sh verdict=worker_hook_source_invalid' "$TMP/build.log" && ok "and that is logged" || bad "no invalid verdict"
ls "$HK"/.worker-hook.* "$FAKE_HOME/.amux"/.worker-hook.* >/dev/null 2>&1 && bad "a temp file was left behind" || ok "no temp file is left behind"

echo "test-build-worker-hooks-sync: $fails failed"
exit "$fails"
