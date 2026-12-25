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

# Who may act as whom: refused unless the owner granted it, and nothing reaches the box.
unset AMUX_WORKER; export AMUX_SESSION=w1
mkdir -p "$HOME/.amux/sessions" "$HOME/.amux/env"
W="$HOME/.amux/sessions/w1.env" G="$HOME/.amux/env/g1.env" A="$HOME/.amux/amux.env" J="$HOME/.amux/logs/remote-person.log"
grants() { echo "AMUX_REMOTE_PERSON_GRANTS=\"$1\""; }
try() { "$R" -r box --person ann whoami 2>&1; }
no="may not act as ann on box.test (verdict=remote_person_refused)"
echo 'CC_TAGS="g1"' > "$W"; : > "$LOG"
want "no grant: refused" "$(try)" "$no"
want "a grant in the caller's own environment does not count" "$(AMUX_REMOTE_PERSON_GRANTS=ann@box.test "$R" -r box --person ann whoami 2>&1)" "$no"
grants ann@other.test > "$A"; want "a grant for another box does not count" "$(try)" "$no"
grants bob@box.test > "$A"; want "a grant for another person does not count" "$(try)" "$no"
want "a refused dm says why" "$("$R" -r box --person ann dm bob hi 2>&1)" "$no"
out=$("$R" -r box --person ann stop w 2>&1); rc=$?
want "a refused stop says why" "$out" "$no"; gone "a refused stop shows no green check" "$out" "✓"
want "a refusal exits 5" "$rc" "5"
gone "a refused ls does not blame SSH" "$("$R" -r box --person ann ls 2>&1)" "SSH"
want "connect takes no --person" "$("$R" --person ann connect box2 root@box.test 2>&1)" "not with connect"
gone "a refusal never reaches the box" "$(cat "$LOG")" "args:"
want "a refusal is logged with who asked" "$(cat "$J")" "verdict=remote_person_refused ask=ann@box.test caller=w1"
grants ann@box.test > "$A"; want "a global grant allows it" "$(try)" "ann@x.io"
grants "" > "$G"; want "an empty group grant takes it away" "$(try)" "$no"
grants "bob@box.test, ann@box.test" > "$G"; want "a group grant allows it" "$(try)" "ann@x.io"
grants "" >> "$W"; want "an empty worker grant takes it away" "$(try)" "$no"
rm "$G" "$A"; { echo 'CC_TAGS="g1"'; grants "ann@box.test eve@box.test"; } > "$W"
want "a worker grant allows it" "$(try)" "ann@x.io"
want "it is that worker's alone" "$(AMUX_SESSION=w2 "$R" -r box --person ann whoami 2>&1)" "$no"
want "a use is logged" "$(cat "$J")" "verdict=remote_person_allowed ask=ann@box.test caller=w1 source=worker:w1"

want "a person is that person" "$("$R" -r box --person ann whoami 2>&1)" "ann@x.io"
want "without --person it is the owner" "$("$R" -r box whoami 2>&1)" "owner"
want "an unknown person is refused, naming the members" "$("$R" -r box --person eve whoami 2>&1)" "no member eve on this box; its members: ann bob"
out=$("$R" -r box --person eve stop w 2>&1)
want "a stop with no answer fails" "$out" "no answer from the remote"; gone "and shows no green check" "$out" "✓"
want "an answered stop still succeeds" "$("$R" -r box --person ann stop w 2>&1)" "✓"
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
