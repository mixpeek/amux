#!/usr/bin/env bash
# A Caddyfile with the old static member map, after caddy_member_map_migrate.py, must hand amux
# the door's member token for everyone, a teammate who joined after setup included, and never a
# client's; the map's names must land in the door's members file. Runs real Caddy against a
# stand-in door and an echo upstream. Needs CADDY_BIN; prints "not run" and exits 2 without it.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CADDY="${CADDY_BIN:-}"
[[ -x "$CADDY" ]] || { echo "not run: set CADDY_BIN to a caddy binary"; exit 2; }
T="$(mktemp -d)"; P=$((20000 + RANDOM % 20000)); DP=$((P + 1)); UP=$((P + 2))
cp "$HERE/testdata/Caddyfile.static-member-map" "$T/old"
printf 'kept@example.com KEPT-TOKEN\n' > "$T/members"
v=$(python3 "$HERE/caddy_member_map_migrate.py" "$T/old" "$T/members" --write)
fail=0
[[ "$v" == "verdict=caddy_member_map_migrated names=2 members_changed=2" ]] || { echo "FAIL verdict: $v"; fail=1; }
grep -qx 'ethan ETHAN-TOKEN' "$T/members" && grep -qx 'dana@example.com MAP-TOKEN' "$T/members" && grep -qx 'kept@example.com KEPT-TOKEN' "$T/members" \
  || { echo "FAIL members file: $(cut -d' ' -f1 "$T/members" | tr '\n' ' ')"; fail=1; }
again=$(python3 "$HERE/caddy_member_map_migrate.py" "$T/old" "$T/members" --write)
[[ "$again" == "verdict=caddy_member_map_absent" ]] || { echo "FAIL second run not a no-op: $again"; fail=1; }
sed -e '/^[a-z.]*:8443 {/,$d' -e "s/^example.test {/:$P {/" -e "s#127.0.0.1:8890#127.0.0.1:$DP#g" \
    -e "s#reverse_proxy https://127.0.0.1:8824#reverse_proxy 127.0.0.1:$UP#" \
    -e '/transport http {/,/}/d' -e '/^  import \/etc\/caddy\//d' "$T/old" > "$T/Caddyfile"
printf '{\n  admin off\n  auto_https off\n}\n' | cat - "$T/Caddyfile" > "$T/C2" && mv "$T/C2" "$T/Caddyfile"
PORT=$DP python3 "$HERE/testdata/fake_door.py" & D=$!
PORT=$UP python3 "$HERE/testdata/echo_upstream.py" & U=$!
"$CADDY" run --config "$T/Caddyfile" --adapter caddyfile > "$T/caddy.log" 2>&1 & C=$!
trap 'kill $D $U $C 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do curl -s -o /dev/null "127.0.0.1:$P/" && break; sleep 0.1; done
j=$(curl -s -H 'Cookie: amux_door=joiner' "127.0.0.1:$P/api/x")
[[ "$j" == *'"cookie": "amux_member=LATE-TOKEN"'* ]] || { echo "FAIL late joiner: $j"; fail=1; }
m=$(curl -s -H 'Cookie: amux_door=member' -H 'X-Amux-Member: FORGED' "127.0.0.1:$P/api/x")
[[ "$m" == *'"cookie": "amux_member=REAL-TOKEN"'* ]] || { echo "FAIL member: $m"; fail=1; }
a=$(curl -s -o /dev/null -w '%{http_code}' -H 'X-Amux-Member: FORGED' "127.0.0.1:$P/api/x")
[[ "$a" == 401 ]] || { echo "FAIL anonymous got $a"; fail=1; }
o=$(curl -s -H 'Cookie: amux_door=password' -H 'X-Amux-Member: FORGED' "127.0.0.1:$P/api/x")
[[ "$o" == *'"x_amux_front_door_owner": "REAL-PROOF"'* && "$o" != *FORGED* ]] || { echo "FAIL owner proof: $o"; fail=1; }
[[ $fail == 0 ]] && echo "PASS 7 checks (verdict, members merged, idempotent, late joiner gets own token, forged header dropped, anonymous refused, owner proof forwarded)"
exit $fail
