#!/usr/bin/env bash
# test-land-app-credential.sh: during amux land, git over https to github.com
# asks a GitHub App installation token minted at each request, and falls back
# to the stored gh login (mixpeek-meta-worker, 2026-12-08: the owner's gh
# OAuth grant behind the stored login is being revoked). Drives the shipped
# function, _land_app_credential_env, through `git credential fill`, which is
# what git push runs.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/test-land-app-cred.XXXXXX")
trap 'rm -rf -- "$T"' EXIT
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
F="$T/fn.sh"
sed -n '/^_land_app_credential_env() {/,/^}/p' "$ROOT/amux" > "$F"
[ -s "$F" ] || { echo "FAIL _land_app_credential_env is not in amux"; exit 1; }

H="$T/home"; mkdir -p "$H/.amux/github-app" "$T/bin"
# A stub mint that counts its calls, so the test can see a token is minted
# when git asks, not once up front.
cat > "$H/.amux/github-app/get-token.sh" <<'SH'
#!/bin/sh
n=$(cat "$COUNT" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$COUNT"
[ -n "${MINT_FAIL:-}" ] && exit 1
printf 'APPTOKEN%s' "$n"
SH
chmod +x "$H/.amux/github-app/get-token.sh"
cat > "$T/bin/gh" <<'SH'
#!/bin/sh
[ "$1 $2 $3" = "auth git-credential get" ] || exit 0
echo username=esteininger; echo password=STOREDLOGIN
SH
chmod +x "$T/bin/gh"

# fill [env...]: what git's credential helpers answer for github.com, with the
# function's exports in force and the user's own git config ignored.
fill() {
  env -i PATH="$T/bin:/usr/bin:/bin" HOME="$H" COUNT="$T/count" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 "$@" bash -c '
    . "$1"; _land_app_credential_env; echo "$_LAND_CRED_VERDICT" > "$2"
    printf "protocol=https\nhost=github.com\npath=mixpeek/mixpeek.git\n\n" | git credential fill 2>/dev/null || true' _ "$F" "$T/verdict"
}

out=$(fill)
printf '%s' "$out" | grep -qx 'password=APPTOKEN1' && printf '%s' "$out" | grep -qx 'username=x-access-token' \
  && ok "git is answered with a freshly minted App token" || bad "app token: $out"
grep -q 'verdict=land_push_credential_app' "$T/verdict" && ok "and the land logs verdict=land_push_credential_app" || bad "verdict: $(cat "$T/verdict")"
out=$(fill)
printf '%s' "$out" | grep -qx 'password=APPTOKEN2' && ok "a second request mints again (nothing minted up front can expire while the land waits)" || bad "second mint: $out"

out=$(fill MINT_FAIL=1)
printf '%s' "$out" | grep -qx 'password=STOREDLOGIN' && ok "a failed mint falls back to the stored gh login" || bad "fallback: $out"

out=$(fill AMUX_LAND_APP_CREDENTIAL=0)
printf '%s' "$out" | grep -q 'APPTOKEN' && bad "AMUX_LAND_APP_CREDENTIAL=0 still minted: $out" || ok "AMUX_LAND_APP_CREDENTIAL=0 leaves git's own configuration"
grep -q 'verdict=land_push_credential_stored' "$T/verdict" && ok "and says so" || bad "off verdict: $(cat "$T/verdict")"

# An existing GIT_CONFIG_COUNT is extended, not overwritten.
out=$(fill GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=keepme bash -c 'true' 2>/dev/null; \
  env -i PATH="$T/bin:/usr/bin:/bin" HOME="$H" COUNT="$T/count" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=keepme \
  bash -c '. "$1"; _land_app_credential_env; git config user.name' _ "$F")
[ "$out" = keepme ] && ok "a GIT_CONFIG_COUNT already set is extended, its entries kept" || bad "existing config: $out"

grep -q '_land_app_credential_env; _land_log "$_LAND_CRED_VERDICT"' "$ROOT/amux" && ok "cmd_land calls it outside a subshell" || bad "cmd_land does not call it in place"

[ "$fail" = 0 ] && echo "PASS: test-land-app-credential" || echo "FAILED: test-land-app-credential"
exit "$fail"
