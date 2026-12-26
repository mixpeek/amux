# shellcheck shell=bash
# Sourced, never run: may this Mac install what GitHub built, and how long does its own compile
# wait for it? The one place for both, read by rust-auto-build.sh and rust-prebuild.sh from the
# checkout each builds, since the prebuild itself runs from a temporary copy. A checkout from
# before this file has none, and to both scripts that means "no".
# THE HOSTED BUILD (scripts/deploy_hosted.py, .github/workflows/mac-server.yml). Off unless
# AMUX_DEPLOY_HOSTED=1, in the environment or in server.env (read here because the installed
# launcher passes on only the keys it knows). Prints the head start in seconds and returns 0
# when this Mac may use it: none on a quiet Mac, where the local compile starts at once as it
# always did; AMUX_DEPLOY_HOSTED_HEADSTART_S (420) counted from the push on a strained one.
deploy_hosted_head_start() { # <1 when the host is strained>
  local k v f="${AMUX_SERVER_ENV:-$HOME/.amux/server.env}" on="${AMUX_DEPLOY_HOSTED:-}" hs="${AMUX_DEPLOY_HOSTED_HEADSTART_S:-}"
  if [ -r "$f" ]; then
    while IFS='=' read -r k v; do
      v="${v%\"}"; v="${v#\"}"
      case "$k" in
        AMUX_DEPLOY_HOSTED) on="${on:-$v}" ;;
        AMUX_DEPLOY_HOSTED_HEADSTART_S) hs="${hs:-$v}" ;;
      esac
    done < <(grep -E '^AMUX_DEPLOY_HOSTED(_HEADSTART_S)?=' "$f" 2>/dev/null || true)
  fi
  [ "$on" = 1 ] || return 1
  [ "${AMUX_TEST_HOSTED_MAC:-$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)}" = 1 ] || return 1
  case "$hs" in ''|*[!0-9]*) hs=420 ;; esac
  [ "${1:-0}" = 1 ] || hs=0
  echo "$hs"
}
