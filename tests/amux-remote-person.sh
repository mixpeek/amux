#!/usr/bin/env bash
# amux-remote --person: acts as one person with their own member token, read on the box.
# A fake ssh runs the command line here and a fake curl answers as amux; no network.
#   bash tests/amux-remote-person.sh
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT
export HOME="$T/home" DOOR_MEMBERS="$T/members" LOG="$T/curl.log"
mkdir -p "$HOME/.local/bin" "$HOME/.amux/remotes" "$T/bin"
printf 'ann tok-ann-secret\nbob tok-bob-secret\n' > "$DOOR_MEMBERS"
printf 'AMUX_VIA_SSH=1\nAMUX_SSH_HOST=box.test\nAMUX_SSH_ADDR=192.0.2.1\nAMUX_SSH_USER=root\nAMUX_REMOTE_PORT=8824\n' > "$HOME/.amux/remotes/box.env"
cat > "$T/bin/ssh" <<'E'
#!/usr/bin/env bash
exec bash -c "${@: -1}"
E
cat > "$HOME/.local/bin/curl" <<'E'
#!/usr/bin/env bash
echo "args: $*" >> "$LOG"
who=owner; url="${@: -1}"
if [[ "${1:-}" == -K ]]; then c=$(cat "$2"); case "$c" in *tok-ann-secret*) who=ann@x.io ;; *tok-bob-secret*) who=bob@x.io ;; esac; fi
echo "who: $who" >> "$LOG"
case "$url" in
  */posts) echo "body: $(cat)" >> "$LOG"; printf '{"author_name":"%s","conv":"p:ann@x.io|bob@x.io","id":7}\n201' "$who" ;;
  *) printf '{"me":{"email":"%s"},"people":[{"email":"ann@x.io","name":"ann","conv":"p:ann@x.io|bob@x.io","me":true},{"email":"bob@x.io","name":"bob","conv":"p:ann@x.io|bob@x.io"}]}' "$who" ;;
esac
E
chmod +x "$T/bin/ssh" "$HOME/.local/bin/curl"; export PATH="$T/bin:$PATH"
R="$HERE/amux-remote"; bad=0
want() { if [[ "$2" == *"$3"* ]]; then echo "ok   $1"; else echo "FAIL $1: wanted '$3', got '$2'"; bad=1; fi; }
gone() { if [[ "$2" == *"$3"* ]]; then echo "FAIL $1"; bad=1; else echo "ok   $1"; fi; }

want "a person is that person" "$("$R" -r box --person ann whoami 2>&1)" "ann@x.io"
want "without --person it is the owner" "$("$R" -r box whoami 2>&1)" "owner"
want "an unknown person is refused, naming the members" "$("$R" -r box --person eve whoami 2>&1)" "no member eve on this box; its members: ann bob"
want "a person's name cannot carry shell" "$("$R" -r box --person 'ann;id' whoami 2>&1)" "usage:"
: > "$LOG"
want "dm goes out from the person" "$(printf 'it'\''s "live" $(id) `x`\n\nline two' | "$R" -r box --person ann dm bob --stdin 2>&1)" "sent as ann@x.io in p:ann@x.io|bob@x.io (post 7)"
want "the text arrives byte for byte" "$(cat "$LOG")" 'body: it'\''s "live" $(id) `x`

line two'
gone "the token is never on a command line" "$(grep '^args:' "$LOG")" "tok-"
: > "$LOG"
want "dm without --person sends nothing" "$("$R" -r box dm bob hi 2>&1)" "Nothing was sent"
want "dm to someone unknown sends nothing" "$("$R" -r box --person ann dm eve hi 2>&1)" "nothing was sent"
gone "and no post was made" "$(cat "$LOG")" "body:"
[[ $bad == 0 ]] && echo "all passed"; exit $bad
