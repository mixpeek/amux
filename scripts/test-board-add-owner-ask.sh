#!/usr/bin/env bash
# AF-1614: `amux board add` files an owner ask in one write, and says when a
# create was folded into an existing card.
#
# THE BUG. A lane filed owner asks as `board add "<title>"` and then
# `board needsyou <id>`. The add carried no structure, so semantic intake folded
# it into an open card (MI-6149) and answered with that card's id. The CLI
# printed it like a new card, and the needsyou that followed rewrote MI-6149's
# ask and moved it to needsyou. Two owner decisions never became cards.
#
# WHAT IS PINNED. A throwaway listener records each POST body and answers either
# as a create (201, card_created true) or as a fold (200, card_created false).
#   - add with --actor/--ask/--question/--unblocks posts ONE body in needsyou with
#     all four ask_* fields (ask_* are structured keys, so intake never folds it);
#   - a partial ask is refused before any request;
#   - a folded create prints a NOT-a-new-card warning naming the target card;
#   - a real create prints no such warning (control).
# Nothing here touches a real board.
set -euo pipefail
cd "$(dirname "$0")/.."
AMUX_BIN="${AMUX_BIN:-./amux}"
PASS=0; FAIL=0
ok(){ echo "  ok   $1"; PASS=$((PASS+1)); }
bad(){ echo "  FAIL $1"; echo "       $2"; FAIL=$((FAIL+1)); }

TMPD=$(mktemp -d)
trap 'kill $LPID 2>/dev/null; rm -rf "$TMPD"' EXIT

python3 - "$TMPD" <<'PY' &
import sys, json, os, http.server, socketserver
d = sys.argv[1]
mode_f, log_f, port_f = os.path.join(d, "mode"), os.path.join(d, "posts.log"), os.path.join(d, "port")
class H(http.server.BaseHTTPRequestHandler):
    def _send(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        with open(log_f, "a") as f: f.write(json.dumps(body) + "\n")
        if open(mode_f).read().strip() == "fold":
            return self._send(200, {"ok": True, "id": "MI-6149", "status": "backlog", "card_created": False,
                "intake": {"action": "append", "comparison": {"decision": {"action": "append",
                "reason": "Same work (retriever lifecycle rules)"}}}})
        self._send(201, {"ok": True, "id": "NEW-1", "status": body.get("status", "todo"), "card_created": True,
                         "intake": {"action": "create"}})
    def log_message(self, *a): pass
class S(socketserver.TCPServer):
    allow_reuse_address = True
with S(("127.0.0.1", 0), H) as srv:
    open(port_f, "w").write(str(srv.server_address[1]))
    srv.serve_forever()
PY
LPID=$!
disown $LPID 2>/dev/null || true
for _ in $(seq 1 50); do [ -s "$TMPD/port" ] && break; sleep 0.1; done
[ -s "$TMPD/port" ] || { echo "FAIL: listener never started"; exit 1; }
PORT=$(cat "$TMPD/port")

run_add() {  # run_add <create|fold> <args...> -> RC, OUT, POSTS (count), LAST (last body)
  local mode="$1"; shift
  echo "$mode" > "$TMPD/mode"; : > "$TMPD/posts.log"
  if OUT=$(timeout 30 env AMUX_API="http://127.0.0.1:$PORT" AMUX_SESSION=owner-ask-test CC_HOME="$TMPD" HOME="$TMPD" \
      bash "$AMUX_BIN" board add "$@" 2>&1); then RC=0; else RC=$?; fi
  POSTS=$(wc -l < "$TMPD/posts.log" | tr -d ' ')
  LAST=$(tail -1 "$TMPD/posts.log")
}
field() { printf '%s' "$LAST" | python3 -c "import json,sys; print(json.load(sys.stdin).get(sys.argv[1],''))" "$1"; }

echo "owner ask in one write"
run_add create "Expiry rule for cold tier" --actor the owner --ask decision \
  --question "Apply the 180-day expiry to the cold tier?" --unblocks "The rule ships or is dropped."
[ "$RC" = 0 ] && ok "exit 0" || bad "exit 0" "rc=$RC out=$OUT"
[ "$POSTS" = 1 ] && ok "exactly one POST" || bad "exactly one POST" "posts=$POSTS"
[ "$(field status)" = needsyou ] && ok "created in needsyou" || bad "created in needsyou" "$LAST"
[ "$(field ask_actor)" = the owner ] && [ "$(field ask_type)" = decision ] \
  && [ "$(field ask_question)" = "Apply the 180-day expiry to the cold tier?" ] \
  && [ "$(field ask_unblocks)" = "The rule ships or is dropped." ] \
  && ok "all four ask fields in the create body" || bad "all four ask fields in the create body" "$LAST"

echo "partial ask refused before any request"
run_add create "Half an ask" --actor the owner --question "Ship it?"
[ "$RC" != 0 ] && ok "non-zero exit" || bad "non-zero exit" "$OUT"
[ "$POSTS" = 0 ] && ok "no POST" || bad "no POST" "posts=$POSTS"
case "$OUT" in *"all four"*) ok "names the four flags" ;; *) bad "names the four flags" "$OUT" ;; esac

echo "a blank question is refused, not filed as a plain todo"
run_add create "Blank ask" --actor the owner --ask decision --question "   " --unblocks "x"
[ "$RC" != 0 ] && [ "$POSTS" = 0 ] && ok "refused before any POST" || bad "refused before any POST" "rc=$RC posts=$POSTS $LAST"

echo "a folded create says so"
run_add fold "Second owner decision on expiry"
case "$OUT" in *"NOT a new card"*"MI-6149"*) ok "warns and names the target" ;; *) bad "warns and names the target" "$OUT" ;; esac
case "$OUT" in *"verdict=board_create_folded"*) ok "carries the verdict" ;; *) bad "carries the verdict" "$OUT" ;; esac
case "$OUT" in *"Same work (retriever lifecycle rules)"*) ok "quotes the intake reason" ;; *) bad "quotes the intake reason" "$OUT" ;; esac

echo "control: a real create does not warn"
run_add create "An ordinary card"
[ "$(field status)" = todo ] && ok "plain add still files todo" || bad "plain add still files todo" "$LAST"
case "$OUT" in *"NOT a new card"*) bad "no fold warning" "$OUT" ;; *) ok "no fold warning" ;; esac

echo "passed=$PASS failed=$FAIL"
[ "$FAIL" = 0 ]
