#!/usr/bin/env bash
# The server and CLI that CI built, for a machine that should not compile them.
#
#   amux-prebuilt.sh fetch <dir>   newest published build into <dir>/{amux-server,amux-rs};
#                                  prints its commit. Exit 1: none for this machine.
#   amux-prebuilt.sh <sha>         green when <sha> is the published build and it is here,
#                                  verified; else none. This is AMUX_CI_VERDICT_CMD for the
#                                  updater (rust-auto-build-authority.sh), so an install that
#                                  began prebuilt only ever moves to a commit it can download.
#
# Compiling amux-server takes 7 to 11 GB of memory whatever the job count, so most laptops
# could not install or update amux at all (measured 2026-12-25: a 12 GB Ubuntu machine was
# killed at 10.7 GB, eight minutes in). .github/workflows/server-binaries.yml publishes a
# main commit, once it installs on clean machines, to `server-latest`: a manifest.json naming the
# commit and each file's sha256, and one tar.gz per platform.
#
#   amux-prebuilt.sh update <cmd…> the updater's timer job: runs <cmd…> (the launcher) only
#                                  when a build this machine does not run is published.
#
#   AMUX_PREBUILT_URL          where manifest.json is (file:// works; the tests use it)
#   AMUX_PREBUILT_REFRESH_S    how often the updater reads it (900)
set -euo pipefail

URL="${AMUX_PREBUILT_URL:-https://github.com/mixpeek/amux/releases/download/server-latest}"
HOME_DIR="${AMUX_HOME:-$HOME/.amux}"
DIR="${AMUX_DEPLOY_PREBUILT_DIR:-$HOME_DIR/prebuilt}"
note() { echo "amux-prebuilt: $*" >&2; }

platform() {
  local os arch
  case "$(uname -s)" in Darwin) os=macos ;; Linux) os=linux ;; *) return 1 ;; esac
  arch="$(uname -m)"
  # A shell under Rosetta says x86_64 on Apple silicon.
  if [ "$os" = macos ] && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then arch=arm64; fi
  case "$arch" in arm64|aarch64) arch=arm64 ;; x86_64|amd64) arch=x86_64 ;; *) return 1 ;; esac
  echo "$os-$arch"
}

# <manifest>: "commit file sha256" for this platform, or nothing. Every field is checked
# here, since it goes on to name files and a URL.
entry() {
  python3 -I -c '
import json, re, sys
m = json.load(open(sys.argv[1])); f = (m.get("files") or {}).get(sys.argv[2]) or {}
c, n, s = str(m.get("commit")), str(f.get("name")), str(f.get("sha256"))
if re.fullmatch("[0-9a-f]{40}", c) and re.fullmatch(r"[A-Za-z0-9._-]+\.tar\.gz", n) and re.fullmatch("[0-9a-f]{64}", s):
    print(c, n, s)' "$1" "$2" 2>/dev/null
}

sha256() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }

# <file> <sha256> <into>: download, check, unpack exactly the two programs.
unpack() {
  local tmp rc=0
  tmp="$(mktemp -d "$3/.fetch.XXXXXX")" || return 1
  if ! curl -fsSL --retry 3 --connect-timeout 20 --max-time 900 "$URL/$1" -o "$tmp/a.tar.gz"; then
    note "could not download $URL/$1 verdict=prebuilt_download_failed"; rc=1
  elif [ "$(sha256 "$tmp/a.tar.gz")" != "$2" ]; then
    note "WARN $1 is not the file the manifest names verdict=prebuilt_checksum_mismatch"; rc=1
  elif ! tar -xzf "$tmp/a.tar.gz" -C "$tmp" amux-server amux-rs \
       || [ -L "$tmp/amux-server" ] || [ -L "$tmp/amux-rs" ]; then
    note "WARN $1 does not hold the two programs verdict=prebuilt_bad_archive"; rc=1
  # The CLI answers --version; a build for a newer glibc or another chip does not start.
  elif chmod 0755 "$tmp/amux-server" "$tmp/amux-rs" && ! "$tmp/amux-rs" --version >/dev/null 2>&1; then
    note "WARN the published build does not run on this machine verdict=prebuilt_does_not_run"; rc=1
  else
    mv -f "$tmp/amux-rs" "$3/amux-rs" && mv -f "$tmp/amux-server" "$3/amux-server" || rc=1
  fi
  rm -rf -- "${tmp:?}"
  return "$rc"
}

manifest_to() { curl -fsSL --retry 2 --connect-timeout 10 --max-time 30 "$URL/manifest.json" -o "$1"; }

# Keeps $DIR/manifest.json at most AMUX_PREBUILT_REFRESH_S old, and beside it the commit
# alone, so the updater's question about each of 300 commits is answered without a process.
refresh() {
  local t
  mkdir -p "$DIR"
  [ -z "$(find "$DIR/checked" -mmin "-$(( ${AMUX_PREBUILT_REFRESH_S:-900} / 60 ))" 2>/dev/null)" ] || return 0
  t="$(mktemp "$DIR/.manifest.XXXXXX")"
  if manifest_to "$t" 2>/dev/null; then
    { entry "$t" "$(platform || echo none)" || true; } > "$DIR/.entry.$$"
    mv -f "$t" "$DIR/manifest.json"; mv -f "$DIR/.entry.$$" "$DIR/entry"
  else
    rm -f -- "${t:?}"
  fi
  : > "$DIR/checked"
}

case "${1:-}" in
  update)
    shift
    refresh
    commit=""; [ ! -f "$DIR/entry" ] || read -r commit _ < "$DIR/entry" || true
    [ -n "$commit" ] || exit 0
    # Installed already, by the updater (the identity it writes beside the server; its
    # stamp names what triggered it, not what it installed) or by the installer.
    ! grep -qF "\"sha\": \"$commit\"" "${AMUX_RS_INSTALL:-$HOME/.local/bin/amux-server-rs}.identity.json" 2>/dev/null || exit 0
    [ "$(cat "$HOME_DIR/install-prebuilt" 2>/dev/null || true)" != "$commit" ] || exit 0
    note "a new build is published: ${commit:0:9} verdict=prebuilt_update_due"
    exec "$@"
    ;;
  fetch)
    into="${2:?usage: amux-prebuilt.sh fetch <dir>}"
    plat="$(platform)" || { note "no build for $(uname -sm) verdict=prebuilt_no_platform"; exit 1; }
    m="$(mktemp)"; trap 'rm -f -- "${m:?}"' EXIT
    manifest_to "$m" 2>/dev/null || { note "no published build could be read verdict=prebuilt_no_manifest"; exit 1; }
    read -r commit name sum <<< "$(entry "$m" "$plat")" || true
    [ -n "${sum:-}" ] || { note "no build for $plat verdict=prebuilt_no_platform"; exit 1; }
    unpack "$name" "$sum" "$into" || exit 1
    echo "$commit"
    ;;
  [0-9a-f]*)
    refresh
    commit=""; [ ! -f "$DIR/entry" ] || read -r commit name sum < "$DIR/entry" || true
    if [ "$commit" != "$1" ]; then echo none; exit 0; fi
    if [ ! -x "$DIR/$1/amux-server" ]; then
      mkdir -p "$DIR/$1"
      unpack "$name" "$sum" "$DIR/$1" || { rmdir "$DIR/$1" 2>/dev/null || true; echo none; exit 0; }
      note "downloaded $1 verdict=prebuilt_ready"
      # Only folders named by a commit, and only past the newest three.
      ls -1dt "$DIR"/[0-9a-f]*/ 2>/dev/null | tail -n +4 | while IFS= read -r old; do
        case "$(basename "$old")" in *[!0-9a-f]*|"") ;; *) rm -rf -- "${old:?}" ;; esac
      done
    fi
    echo green
    ;;
  platform) platform ;;
  *) echo "usage: amux-prebuilt.sh fetch <dir> | <commit> | platform" >&2; exit 2 ;;
esac
