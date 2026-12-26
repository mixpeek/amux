#!/usr/bin/env bash
# image_order against a real git history: only a build after the running one counts as newer.
set -uo pipefail
. "$(cd "$(dirname "$0")" && pwd)/image-order.sh"
D=$(mktemp -d); trap 'rm -rf "$D"' EXIT
g() { git -C "$D" -c user.name=t -c user.email=t@example.test -c commit.gpgsign=false -c core.hooksPath=/dev/null "$@"; }
c() { g commit -q --allow-empty -m "$1" && g rev-parse HEAD; }
g init -q; A=$(c a); B=$(c b); g checkout -q -b side "$A"; S=$(c side)
fail=0; n=0
is() { n=$((n+1)); got=$(image_order "$2" "$3" git -C "${4:-$D}"); [[ "$got" == "$1" ]] || { echo "FAIL want $1 got $got: running=$2 image=$3"; fail=1; }; }
is newer "$A" "$B"; is newer "${A:0:9}" "$B"; is older "$B" "$A"; is older "$B" "$S"
is same "$B" "$B"; is same "${B:0:9}" "$B"
is unknown "" "$B"; is unknown "$A" none; is unknown "$A" ""; is unknown abc "$B"
is unknown "$A" 0123456789012345678901234567890123456789; is unknown "$A" "$B" "$D/nowhere"
[[ $fail == 0 ]] && echo "PASS $n checks"; exit $fail
