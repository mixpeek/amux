#!/usr/bin/env bash
# rust-auto-build.sh and rust-prebuild.sh with the hosted build on (AMUX_DEPLOY_HOSTED=1):
# exit 10 of deploy_hosted.py installs the hosted file through the usual install, 0 installs
# the local one, anything else is a failed build and keeps what is live. Off, the race
# script is never run. deploy_hosted.py itself is tested by test-deploy-hosted.py; here a
# stand-in says who won.
set -euo pipefail
unset AMUX_DEPLOY_TARGET_DIR AMUX_DEPLOY_HOSTED AMUX_DEPLOY_HOSTED_HEADSTART_S AMUX_URL
export AMUX_DEPLOY_MIN_BIN_BYTES=0 AMUX_TEST_HOSTED_MAC=1
# The builder's heartbeat leaves its last `sleep` behind: one second of it, waited out at the
# end, so the push hook does not find this test's processes still running.
export AMUX_BUILD_HEARTBEAT_S=1
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d); fails=0
trap 'if [ "$fails" != 0 ]; then echo "logs kept in $TMP"; else rm -rf "${TMP:?}"; fi' EXIT
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; tail -15 "$T/build.log" 2>/dev/null || true; fails=$((fails + 1)); }

setup() { # <name>
  T="$TMP/$1"; REPO="$T/repo"; H="$T/home"; INSTALL="$T/bin/amux-server-rs"
  git init -q -b main "$REPO"
  mkdir -p "$REPO/crates" "$REPO/scripts" "$H/.amux" "$H/.cargo/bin" "$T/bin"
  # No signing identity: the builder's lookup otherwise asks this Mac's real keychain, and
  # hangs while that is locked (2026-12-25).
  printf '#!/bin/sh\nexit 1\n' > "$H/.cargo/bin/security"; chmod 0755 "$H/.cargo/bin/security"
  printf '[workspace]\n' > "$REPO/Cargo.toml"; printf 'fixture\n' > "$REPO/crates/input.rs"
  cat > "$REPO/scripts/safe-cargo.sh" <<'EOF'
#!/bin/sh
mkdir -p "$CARGO_TARGET_DIR/deploy"
printf '#!/bin/sh\necho local-build\n' > "$CARGO_TARGET_DIR/deploy/amux-server"
chmod 0755 "$CARGO_TARGET_DIR/deploy/amux-server"
EOF
  cat > "$REPO/scripts/deploy_hosted.py" <<'EOF'
import os, subprocess, sys
a = sys.argv[1:]; open(os.environ["RACE_CALLS"], "a").write(" ".join(a) + "\n")
rc = int(os.environ["RACE_RC"]); out = a[a.index("--out") + 1]
if rc == 10:
    os.makedirs(os.path.dirname(out), exist_ok=True)
    open(out, "w").write("#!/bin/sh\necho hosted-build\n"); os.chmod(out, 0o755)
if rc == 0:
    rc = subprocess.run(a[a.index("--") + 1:]).returncode
print("== deploy source=x verdict=deploy_source"); sys.exit(rc)
EOF
  chmod +x "$REPO/scripts/safe-cargo.sh"
  case "${SETTING:-shipped}" in
    shipped) cp "$ROOT/scripts/deploy-hosted-setting.sh" "$REPO/scripts/" ;;
    broken) echo 'deploy_hosted_head_start() { echo 0' > "$REPO/scripts/deploy-hosted-setting.sh" ;;
  esac
  (cd "$REPO" && git add -A && git -c user.name=t -c user.email=t@example.com commit -qm fixture)
  printf '#!/bin/sh\necho old-build\n' > "$INSTALL"; chmod 0755 "$INSTALL"
  : > "$T/calls"
}
build() { # <race exit> [ENV=...]
  local rc="$1"; shift
  env "$@" RACE_RC="$rc" RACE_CALLS="$T/calls" HOME="$H" AMUX_REPO="$REPO" AMUX_RS_INSTALL="$INSTALL" \
    AMUX_RS_BUILD_STAMP="$T/stamp" AMUX_RS_BUILD_LOG="$T/build.log" AMUX_RS_BUILD_LOCK="$T/lock" \
    AMUX_RS_BUILD_PROVENANCE="$T/prov.json" AMUX_RS_ACTIVATION_REF=HEAD AMUX_BUILD_MIN_FREE_GB=0 \
    AMUX_BUILD_DEBUG_MAX_GB=999999 AMUX_RS_SHELL_DEFER_MAX_S=0 AMUX_ACTIVATION_ROLLBACK=0 \
    AMUX_RS_RUNS_URL=http://127.0.0.1:9/none AMUX_RS_HEALTH_URL=http://127.0.0.1:9/none \
    bash "$ROOT/scripts/rust-auto-build.sh" > "$T/stdout" 2>&1 || true
}
runs() { "$INSTALL"; }

setup off; build 10
[ "$(runs)" = local-build ] && [ ! -s "$T/calls" ] && ok "off by default: compiled here, no race" || bad "off by default"

setup hosted; printf 'AMUX_DEPLOY_HOSTED=1\n' > "$H/.amux/server.env"; build 10 AMUX_TEST_LOAD1=99 AMUX_TEST_CORES=8
[ "$(runs)" = hosted-build ] && ok "the hosted file is installed when it wins" || bad "hosted win"
SHA=$(git -C "$REPO" rev-parse HEAD)
grep -q -- "--sha $SHA .*--head-start 420 " "$T/calls" && ok "this commit, with a head start on a strained host" || bad "race arguments: $(cat "$T/calls")"
grep -q 'verdict=deploy_source' "$T/build.log" && grep -q 'kind=prebuilt verdict=deploy_stages' "$T/build.log" \
  && ok "the deploy line is in the builder's log" || bad "log lines"

setup local; build 0 AMUX_DEPLOY_HOSTED=1 AMUX_TEST_LOAD1=1 AMUX_TEST_CORES=8
[ "$(runs)" = local-build ] && ok "the local build is installed when it wins" || bad "local win"
grep -q -- '--head-start 0 ' "$T/calls" && ok "no head start on a quiet host" || bad "quiet head start"

setup fail; build 101 AMUX_DEPLOY_HOSTED=1
[ "$(runs)" = old-build ] && grep -q 'BUILD FAILED' "$T/build.log" && ok "neither: what is live stays" || bad "failed build"

# A checkout from before the setting's file, or with a broken one, compiles here and says why.
for SETTING in missing broken; do
  setup "$SETTING"; build 10 AMUX_DEPLOY_HOSTED=1
  [ "$(runs)" = local-build ] && [ ! -s "$T/calls" ] && grep -q 'verdict=deploy_hosted_setting_missing' "$T/build.log" \
    && ok "a $SETTING setting file means off, and the deploy still lands" || bad "$SETTING setting file"
done
unset SETTING

# As the launcher runs it: a temporary copy that removes itself, so nothing beside it is there.
prebuild() { # <race exit>
  mkdir -p "$T/tmp"; cp "$ROOT/scripts/rust-prebuild.sh" "$T/tmp/amux-prebuild-sh.x"
  env AMUX_PREBUILD_SELF="$T/tmp/amux-prebuild-sh.x" AMUX_DEPLOY_HOSTED=1 RACE_RC="$1" RACE_CALLS="$T/calls" HOME="$H" \
    AMUX_RS_BUILD_LOG="$T/build.log" AMUX_RS_BUILD_LOCK="$T/lock" AMUX_PREBUILD_DONE="$T/done" AMUX_BUILD_MIN_FREE_GB=0 \
    bash "$T/tmp/amux-prebuild-sh.x" "$REPO" "$(git -C "$REPO" rev-parse HEAD)" || true
}
SETTING=missing; setup preold; unset SETTING; printf 'x\n' > "$T/done"; prebuild 10
[ "$(cat "$T/done")" = "$(git -C "$REPO" rev-parse HEAD)" ] && [ ! -s "$T/calls" ] && [ -x "$H/.amux/rust-build-target/deploy/amux-server" ] \
  && grep -q 'PREBUILD .*verdict=deploy_hosted_setting_missing' "$T/build.log" \
  && ok "a prebuild of an older commit compiles here and says why" || bad "prebuild without the setting file"

setup pre; printf 'x\n' > "$T/done"
for rc in 10 0; do
  prebuild "$rc"
  [ ! -e "$T/tmp/amux-prebuild-sh.x" ] || bad "the prebuild's temporary copy stayed"
  [ "$(cat "$T/done")" = "$(git -C "$REPO" rev-parse HEAD)" ] && [ ! -d "$T/lock" ] && [ "$(runs)" = old-build ] \
    && ok "a prebuild (race exit $rc) ends, frees the lock and installs nothing" || bad "prebuild rc=$rc"
  printf 'x\n' > "$T/done"
done
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 2 ] && ok "a temporary copy finds the setting in its checkout" || bad "the race ran $(wc -l < "$T/calls") times, not 2"
grep -q 'source=hosted verdict=prebuild_done' "$T/build.log" && ok "a hosted prebuild says so" || bad "prebuild log"

sleep 1.5
[ "$fails" = 0 ] && echo "test-build-hosted: passed"
exit "$fails"
