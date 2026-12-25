# shellcheck shell=bash
# Is this image one amux's CI built and signed? Sourced by bootstrap.sh and update-pinned.sh, run as
# root from a root-owned file. (update.sh's own check for servers that follow main also accepts
# deploy-cloud.yml and can run in report mode; a pinned server accepts one workflow and has no
# report mode.)
#
#   amux_image_signed sha256:<digest> [commit]
#
# 0 only when Sigstore holds a signature on exactly this digest made by cloud-image-main.yml running on
# main, and, with a commit, when that run built that commit. Anything else, a check that could not run
# included, is a refusal.
COSIGN_BIN="${COSIGN_BIN:-/opt/amux/bin/cosign}"
COSIGN_VERSION=v3.1.6
AMUX_SIGNER='https://github.com/mixpeek/amux/.github/workflows/cloud-image-main.yml@refs/heads/main'

amux_cosign() {   # put the one cosign build this file names at COSIGN_BIN
  local want arch tmp
  case "$(uname -m)" in
    x86_64) arch=amd64; want=318a99ade4156a0c4113aa983b46c0a0830fa7896a096c63121ee47b610a94c6 ;;
    aarch64|arm64) arch=arm64; want=bbb2ebc765f483cf9fac42da8763dddc2b55b350ee12ea0c44a520a6d6d52334 ;;
    *) echo "verdict=cosign_unsupported_machine $(uname -m)" >&2; return 1 ;;
  esac
  # Checked every time, not only when it is downloaded: the file is what the whole decision rests on.
  if [[ -x "$COSIGN_BIN" && "$(sha256sum "$COSIGN_BIN" | cut -c1-64)" == "$want" ]]; then return 0; fi
  install -d -o root -g root -m 755 "$(dirname "$COSIGN_BIN")" || return 1
  tmp=$(mktemp "$COSIGN_BIN.XXXXXX") || return 1
  if ! curl -fsSL --max-time 120 -o "$tmp" "https://github.com/sigstore/cosign/releases/download/$COSIGN_VERSION/cosign-linux-$arch"; then
    rm -f "$tmp"; echo "verdict=cosign_unavailable" >&2; return 1
  fi
  if [[ "$(sha256sum "$tmp" | cut -c1-64)" != "$want" ]]; then
    rm -f "$tmp"; echo "verdict=cosign_checksum_mismatch" >&2; return 1
  fi
  chmod 755 "$tmp" && mv "$tmp" "$COSIGN_BIN"
}

amux_image_signed() {
  local digest="${1:-}" commit="${2:-}"
  [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "verdict=image_digest_malformed" >&2; return 1; }
  local -a built=()
  if [[ -n "$commit" ]]; then
    [[ "$commit" =~ ^[0-9a-f]{40}$ ]] || { echo "verdict=image_commit_malformed" >&2; return 1; }
    built=(--certificate-github-workflow-sha "$commit")
  fi
  amux_cosign || return 1
  "$COSIGN_BIN" verify --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    --certificate-identity "$AMUX_SIGNER" ${built[@]+"${built[@]}"} "ghcr.io/mixpeek/amux@$digest" >/dev/null 2>&1
}
