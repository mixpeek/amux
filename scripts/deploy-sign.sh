#!/usr/bin/env bash
# The one place that signs the Mac server. rust-auto-build.sh and deploy_ready.py both call it, so a
# copy signed ahead is signed exactly as the builder signs one.
#
#   deploy-sign.sh sign <file>   0: signed. 2: this Mac has no such identity. 1: codesign failed.
#   deploy-sign.sh how           one word for the identity and identifier a signature is made with;
#                                a copy signed another way is signed again.
#
# AMUX_CODESIGN_IDENTITY names the identity (default amux-dev, scripts/create-codesign-identity.sh).
set -uo pipefail
CS_ID="${AMUX_CODESIGN_IDENTITY:-amux-dev}"
# --identifier IS LOAD-BEARING, and leaving it out silently defeats the
# whole fix. Measured: signing two copies of the same binary produced
# `amux-server-rs-55554944c0c5…` for one and `amux_server-f10e2da7…` for
# the other — codesign derives the identifier from the file when it has
# no better source, so it drifts with the filename and with whatever
# rustc last embedded. TCC matches on identifier AND certificate, so a
# drifting identifier re-prompts exactly like a drifting cdhash, and the
# signing would look like it was working. Pinned, both copies came back
# `com.amux.server-rs` regardless of filename or content.
IDENTIFIER=com.amux.server-rs
case "${1:-}" in
  how) printf '%s/%s\n' "${CS_ID// /_}" "$IDENTIFIER" ;;
  sign)
    if ! security find-identity -v -p codesigning 2>/dev/null | grep -qF "$CS_ID"; then
      echo "== WARN binary is ADHOC-signed (no '$CS_ID' codesigning identity): macOS treats" \
           "every rebuild as a new program, so TCC re-prompts and 'Allow' cannot stick." \
           "Create the identity (see AMUX-3527) or set AMUX_CODESIGN_IDENTITY."
      exit 2
    fi
    if codesign --force --sign "$CS_ID" --identifier "$IDENTIFIER" --timestamp=none "${2:?a file}" 2>&1; then
      echo "== signed as '$CS_ID' — TCC approvals survive this rebuild"
    else
      echo "== WARN codesign as '$CS_ID' FAILED; binary stays adhoc and macOS will re-prompt"
      exit 1
    fi ;;
  *) echo "usage: deploy-sign.sh sign <file> | how" >&2; exit 64 ;;
esac
