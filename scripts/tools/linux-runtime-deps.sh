#!/usr/bin/env bash
# The system libraries the Craft apps' Linux command-line builds load, installed
# with apt (docs/design/external-tools.md). Run as root on a Debian or Ubuntu
# box: cloud/desktop/bootstrap.sh and cloud/docker/Dockerfile call it, and the
# installer (scripts/tools/sync.py) names it when a CLI's check finds a library
# missing (verdict tool_cli_missing_libs). These are the runtime halves of
# amux_tools.LINUX_BUILD_PACKAGES, the packages the apps build against.
#
# Idempotent. AMUX_DEPS_DRY_RUN=1 prints the package list and installs nothing.
set -euo pipefail

pkgs=(libxkbcommon0 libwayland-client0 libx11-6 libxcb1 libxcursor1 libxrandr2 libxi6
      libfontconfig1 libfreetype6 libgl1 libegl1)

# ALSA was renamed for the 64-bit time_t move: libasound2t64 on Ubuntu 24.04 and
# Debian 13, libasound2 before. Ask apt which one this release has.
have() { [ -n "$(apt-cache policy "$1" 2>/dev/null | awk '/Candidate:/ {print $2}' | grep -v '(none)')" ]; }

if [[ "${AMUX_DEPS_DRY_RUN:-0}" == 1 ]]; then
  echo "${pkgs[*]} libasound2t64|libasound2"
  exit 0
fi
command -v apt-get >/dev/null || { echo "linux-runtime-deps: no apt-get here; install the libraries for: ${pkgs[*]} libasound2" >&2; exit 2; }
[[ $(id -u) == 0 ]] || { echo "linux-runtime-deps: run as root (sudo)" >&2; exit 1; }

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
if have libasound2t64; then pkgs+=(libasound2t64); else pkgs+=(libasound2); fi
apt-get install -y -qq --no-install-recommends "${pkgs[@]}"
echo "linux-runtime-deps: installed ${pkgs[*]}"
