# shellcheck shell=bash
# Is an image newer than the amux this server runs? Sourced by update.sh. A server that follows tested
# builds can be offered one older than what it runs (a red main, or a server that followed :main
# before), and older amux on a database a newer one has already changed is not safe, so only a build
# that comes after the running one is installed.
#
#   image_order <running commit> <image commit> <git command...>
#
# Prints newer, same, older (behind it, or on another line) or unknown (could not be decided).
image_order() {
  local run="$1" img="$2" r i; shift 2
  [[ "$run" =~ ^[0-9a-f]{7,40}$ && "$img" =~ ^[0-9a-f]{40}$ ]] || { echo unknown; return; }
  r=$("$@" rev-parse -q --verify "$run^{commit}" 2>/dev/null) && i=$("$@" rev-parse -q --verify "$img^{commit}" 2>/dev/null) \
    || { echo unknown; return; }
  [[ "$r" == "$i" ]] && { echo same; return; }
  "$@" merge-base --is-ancestor "$r" "$i" 2>/dev/null
  case $? in 0) echo newer ;; 1) echo older ;; *) echo unknown ;; esac
}
