#!/usr/bin/env bash
# A finished prebuild goes live before a newer commit is compiled (2026-12-26: 7 of 11
# finished builds in 48 h were thrown away for a newer tip). The shipped launcher, builder and
# prebuild, in a scratch HOME with its own repository, a server that reports what is
# installed, and a compiler that, like cargo, does nothing for a source it has built.
set -euo pipefail
unset AMUX_DEPLOY_TARGET_DIR AMUX_URL AMUX_REMOTE_BUILD_HOST
for v in $(compgen -v AMUX_ | grep -E '^AMUX_(CI|RS|DEPLOY|ACTIVATION|AUTHORITY|PREBUILD|BUILD)_' || true); do unset "$v"; done
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TMP=$(mktemp -d); fails=0; HP=""
cleanup() { [ -z "$HP" ] || { kill "$HP" 2>/dev/null; wait "$HP" 2>/dev/null; } || true; if [ "$fails" = 0 ]; then rm -rf "${TMP:?}"; else echo "kept $TMP"; tail -30 "$TMP/log" 2>/dev/null | cut -c1-220; fi; }
trap cleanup EXIT
ok() { echo "ok   $1"; }; bad() { echo "FAIL $1"; fails=$((fails + 1)); }
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export HOME="$TMP/home"; REPO="$TMP/repo"; INSTALL="$TMP/bin/server"
mkdir -p "$HOME/.cargo/bin" "$HOME/.amux" "$TMP/bin" "$REPO/crates" "$REPO/scripts"
printf '#!/bin/sh\nexit 1\n' > "$HOME/.cargo/bin/security"; chmod +x "$HOME/.cargo/bin/security"
git init -q -b main "$REPO"
cp "$ROOT"/scripts/{rust-auto-build.sh,rust-prebuild.sh,deploy-hosted-setting.sh,deploy-sign.sh,deploy_urgent.py,release_priority.py,worker_priority.py} "$REPO/scripts/"
cat > "$REPO/scripts/safe-cargo.sh" <<'EOF'
#!/bin/bash
d="$CARGO_TARGET_DIR/deploy"; mkdir -p "$d"; src=$(cat crates/*.rs)
[ "$(cat "$d/src" 2>/dev/null)" = "$src" ] && exit 0
echo "$(git rev-parse HEAD)" >> "$COMPILES"; printf '%s' "$src" > "$d/src"
printf '#!/bin/sh\necho "%s"\n' "$(tail -1 crates/a.rs)" > "$d/amux-server"; chmod +x "$d/amux-server"
EOF
# GitHub's side, for case 10: it has a file for the commit named in $HOSTED_READY and for no other.
cat > "$REPO/scripts/deploy_hosted.py" <<'EOF'
import os, sys
a = sys.argv; get = lambda k: a[a.index(k) + 1]
ready = open(os.environ["HOSTED_READY"]).read().split() if os.path.exists(os.environ["HOSTED_READY"]) else []
if a[1] == "newest":
    t = get("--target")
    if t in ready:
        d = os.path.expanduser("~/.amux/hosted-server/" + t); os.makedirs(d, exist_ok=True); open(d + "/amux-server.zst", "w").write("x")
        print(t, t)
elif get("--sha") in ready:
    os.makedirs(os.path.dirname(get("--out")), exist_ok=True)
    open(get("--out"), "w").write("#!/bin/sh\necho hosted\n"); os.chmod(get("--out"), 0o755); sys.exit(10)
else:
    os.execvp(a[a.index("--") + 1], a[a.index("--") + 1:])
EOF
export HOSTED_READY="$TMP/hosted-ready"
# The copy got ready while a build waits (deploy_ready.py has tests of its own): for the commit in
# $READY_FOR, a program that says so. $READY_CHANGES: its bytes change after they were handed over.
cat > "$REPO/scripts/deploy_ready.py" <<'EOF'
import hashlib, os, sys
a = sys.argv; get = lambda k: a[a.index(k) + 1]; f = os.environ.get("READY_FOR", "")
if a[1] == "prepare": print("== PREPARE %s live %s" % (get("--sha"), get("--live"))); sys.exit(0)
if not (f and os.path.exists(f) and open(f).read().strip() == get("--sha")): sys.exit(1)
b = b"#!/bin/sh\necho ready\n"; os.makedirs(os.path.dirname(get("--out")), exist_ok=True); os.unlink(f)
open(get("--out"), "wb").write(b + (b"#\n" if os.environ.get("READY_CHANGES") else b"")); os.chmod(get("--out"), 0o755)
print(hashlib.sha256(b).hexdigest(), "amux-dev/com.amux.server-rs", get("--sha"))
EOF
export READY_FOR="$TMP/ready-for"
chmod +x "$REPO"/scripts/*.sh; printf '[workspace]\n' > "$REPO/Cargo.toml"
commit() { # <file> <text>: a commit on main, now what origin/main names; prints it
  printf '%s\n' "$2" > "$REPO/$1"; git -C "$REPO" add -A; git -C "$REPO" commit -qm "$2"
  git -C "$REPO" update-ref refs/remotes/origin/main HEAD; git -C "$REPO" rev-parse HEAD; }
mkdir -p "$REPO/docs"
# The server: what the receipt beside the installed binary names, or $TMP/stuck.
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
python3 - "$PORT" "$INSTALL.identity.json" "$TMP/stuck" <<'PY' &
import http.server, json, os, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        try: c = open(sys.argv[3]).read().strip() if os.path.exists(sys.argv[3]) else json.load(open(sys.argv[2]))["sha"]
        except (OSError, ValueError): c = ""
        b = json.dumps({"status": "ok", "commit": c[:12], "commit_full": c}).encode()
        self.send_response(200); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
HP=$!
printf '#!/bin/bash\nawk -v s="$1" '"'"'$1==s {v=$2} END{print v ? v : "green"}'"'"' "%s"\n' "$TMP/verdicts" > "$TMP/verdict"; chmod +x "$TMP/verdict"; : > "$TMP/verdicts"
export COMPILES="$TMP/compiles"; : > "$COMPILES"
E=(AMUX_SERVER_ENV=/dev/null AMUX_RS_INSTALL="$INSTALL" AMUX_RS_BUILD_STAMP="$TMP/stamp" AMUX_RS_BUILD_LOG="$TMP/log" AMUX_AUTHORITY_LOG="$TMP/log"
   AMUX_RS_BUILD_LOCK="$TMP/lock" AMUX_RS_BUILD_PROVENANCE="$TMP/prov" AMUX_DEPLOY_SRC="$TMP/src" AMUX_DEPLOY_TARGET_DIR="$TMP/target"
   AMUX_AUTHORITY_REPO="$REPO" AMUX_AUTHORITY_WORKTREE="$TMP/work" AMUX_RS_ACTIVATION_REF=origin/main AMUX_AUTHORITY_FETCH=0 AMUX_AUTHORITY_SELF_HEAL=0
   AMUX_CI_VERDICT_CMD="$TMP/verdict" AMUX_CI_PUSHED_AT_DIR="$TMP/pushed" AMUX_ACTIVATION_GATE_STATE="$TMP/gate.json" AMUX_DEPLOY_LOCAL_GATE=0
   AMUX_RS_HEALTH_URL="http://127.0.0.1:$PORT/health" AMUX_RS_RUNS_URL="http://127.0.0.1:$PORT/runs" AMUX_BUILD_MIN_FREE_GB=0 AMUX_BUILD_DEBUG_MAX_GB=999999
   AMUX_RS_SHELL_DEFER_MAX_S=0 AMUX_RS_BUILD_COOLDOWN=0 AMUX_ACTIVATION_HEALTH_S=4 AMUX_DEPLOY_MIN_BIN_BYTES=0 AMUX_BUILD_HEARTBEAT_S=1
   AMUX_DEPLOY_LATENCY_LOG="$TMP/latency")
launch() { env "${E[@]}" "$@" bash "$ROOT/scripts/rust-auto-build-authority.sh" >> "$TMP/out" 2>&1 || true; }
prebuild() { env "${E[@]}" bash "$ROOT/scripts/rust-prebuild.sh" "$REPO" "$1"; }
live() { curl -s "http://127.0.0.1:$PORT/health" | python3 -c 'import json,sys; print(json.load(sys.stdin)["commit_full"])'; }
healthy() { grep -a 'ACTIVATION HEALTHY' "$TMP/log" | sed 's/.*sha=\([0-9a-f]*\).*/\1/' | tr '\n' ' '; }

for _ in $(seq 50); do curl -s "http://127.0.0.1:$PORT/health" >/dev/null 2>&1 && break; sleep 0.1; done
mkdir -p "$TMP/pushed"; M=$(commit crates/a.rs "// one"); launch
[ "$(live)" = "$M" ] || bad "the first deploy: $(live)"

# 1. A's build finishes; B, which changes the server again, is main's tip by then.
A=$(commit crates/a.rs "// two"); prebuild "$A"; B=$(commit crates/a.rs "// three"); : > "$COMPILES"; : > "$TMP/log"
echo $(( $(date +%s) - 900 )) > "$TMP/pushed/$A"
launch
[ "$(healthy)" = "$A $B " ] && ok "the finished build goes live first, then the newest commit" || bad "went live: $(healthy)"
[ "$(cat "$COMPILES")" = "$B" ] && ok "nothing is compiled again for the finished one" || bad "compiled: $(cat "$COMPILES")"
grep -Eq "PREBUILT $A is live push_to_live_s=9[0-9][0-9] counted from the push verdict=deploy_from_prebuild" "$TMP/log" && ok "and the log says so, with push_to_live_s" || bad "no deploy_from_prebuild line"
grep -Eq "deploy stages before the build sha=$B fetch_s=[0-9]+ gate_s=[0-9]+ checkout_s=[0-9]+ lock_s=[0-9]+ sync_s=[0-9]+ permit_s=[0-9]+ restamp_s=[0-9]+ verdict=deploy_stages_before" "$TMP/log" && ok "and where the time before a build went is logged" || bad "no deploy_stages_before line"
[ "$("$INSTALL")" = "// three" ] && [ "$(live)" = "$B" ] || bad "the newest is not live at the end"

# 2. The newest is only a restamp past the build: straight to it, one restart.
A=$(commit crates/a.rs "// four"); prebuild "$A"; B=$(commit docs/x.md "docs"); : > "$COMPILES"; : > "$TMP/log"; launch
[ "$(healthy)" = "$B " ] && [ ! -s "$COMPILES" ] && ok "a tip with no other source goes live directly, compiling nothing" || bad "restamp tip: live $(healthy) compiled $(cat "$COMPILES")"

# 3. Red, unmerged or older than the live server: never installed.
A=$(commit crates/a.rs "// red"); prebuild "$A"; echo "$A red" >> "$TMP/verdicts"; B=$(commit crates/a.rs "// five"); : > "$TMP/log"; launch
[ "$(healthy)" = "$B " ] && ok "a finished build whose checks failed is not installed" || bad "red: $(healthy)"
git -C "$REPO" checkout -q --detach; printf '// side\n' > "$REPO/crates/a.rs"; git -C "$REPO" commit -qam side; X=$(git -C "$REPO" rev-parse HEAD); git -C "$REPO" checkout -q main
prebuild "$X"; B=$(commit crates/a.rs "// six"); : > "$TMP/log"; launch
[ "$(healthy)" = "$B " ] && ok "nor one that is not on main" || bad "off main: $(healthy)"
echo "$A" > "$HOME/.amux/prebuild-done"; rm -f "$HOME/.amux/prebuild-done.deployed"; git -C "$TMP/src" checkout -q --detach "$A"; echo "$A green" >> "$TMP/verdicts"; B=$(commit crates/a.rs "// seven"); : > "$TMP/log"; launch
[ "$(healthy)" = "$B " ] && ok "nor one the live server already contains" || bad "older: $(healthy)"

# 4. A build folder that has moved on, and the switch off: today's path.
A=$(commit crates/a.rs "// eight"); prebuild "$A"; B=$(commit crates/a.rs "// nine"); git -C "$TMP/src" checkout -q --detach "$B"; : > "$TMP/log"; launch
[ "$(healthy)" = "$B " ] && ok "a build folder that has moved on is not trusted" || bad "moved folder: $(healthy)"
A=$(commit crates/a.rs "// ten"); prebuild "$A"; B=$(commit crates/a.rs "// eleven"); : > "$TMP/log"; launch AMUX_DEPLOY_FROM_PREBUILD=0
[ "$(healthy)" = "$B " ] && ok "AMUX_DEPLOY_FROM_PREBUILD=0 turns it off" || bad "off: $(healthy)"

# 5. It installs but never comes up: rolled back, tried once, and the newest still gets its turn.
A=$(commit crates/a.rs "// twelve"); prebuild "$A"; live > "$TMP/stuck.new"; B=$(commit crates/a.rs "// thirteen"); mv "$TMP/stuck.new" "$TMP/stuck"; : > "$TMP/log"; launch
grep -q "ACTIVATION ROLLED BACK sha=$A" "$TMP/log" && grep -q "PREBUILT $A did not go live .*verdict=deploy_from_prebuild_failed" "$TMP/log" && ok "an unhealthy one is rolled back and named" || bad "no rollback of $A"
grep -q "ACTIVATION ROLLED BACK sha=$B" "$TMP/log" && ok "and the newest is tried after it" || bad "the newest never got its turn"
rm -f "$TMP/stuck"; : > "$TMP/log"; launch; launch
[ "$(grep -c deploy_from_prebuild_started "$TMP/log")" = 0 ] && ok "a finished build is tried once: at most one restart each" || bad "tried again"

# 6. Held after a restart: it waits, and is not tried. Nothing newer is compiled meanwhile, a tip
# whose checks still run included. When its time comes it goes live, compiling nothing.
hold() { launch AMUX_RS_BUILD_COOLDOWN=1800 "$@"; }
restarted() { echo $(( $(date +%s) - $1 )) > "$TMP/stamp.adopted_at"; }
was=$(live); A=$(commit crates/a.rs "// fourteen"); prebuild "$A"; B=$(commit crates/a.rs "// fifteen"); echo "$B pending" >> "$TMP/verdicts"
: > "$COMPILES"; : > "$TMP/log"; restarted 60; hold; hold; sleep 3
[ "$(live)" = "$was" ] && [ "$(grep -c "PREBUILT $A waits for its time .*verdict=deploy_from_prebuild_waits" "$TMP/log")" = 2 ] && ok "a held build waits, pass after pass" || bad "held: live $(live), $(grep -c waits "$TMP/log") waits"
[ "$(cat "$HOME/.amux/prebuild-done.deployed" 2>/dev/null)" != "$A" ] && ok "and is not marked as tried" || bad "marked as tried while it was held"
[ ! -s "$COMPILES" ] && ! grep -q "PREBUILD $B" "$TMP/log" && ok "no compile of a newer commit starts meanwhile" || bad "compiled meanwhile: $(cat "$COMPILES")"
echo "$B green" >> "$TMP/verdicts"; restarted 2000; hold
[ "$(healthy)" = "$A " ] && [ ! -s "$COMPILES" ] && ok "when its time comes it goes live, and nothing was compiled" || bad "after the hold: $(healthy) compiled $(cat "$COMPILES")"
restarted 2000; hold; [ "$(live)" = "$B" ] && ok "and the newest follows" || bad "the newest: $(live)"

# 7. A revert lands while it waits: the newest goes out at once, the held build does not.
A=$(commit crates/a.rs "// sixteen"); prebuild "$A"; B=$(commit crates/a.rs "Revert \"sixteen\""); : > "$TMP/log"; restarted 60; hold
[ "$(healthy)" = "$B " ] && grep -q "verdict=deploy_from_prebuild_urgent" "$TMP/log" && ok "something urgent past it is not kept waiting" || bad "urgent: $(healthy)"

# 8. A compile gave way to GitHub's file of a newer commit: that file is the finished build, though
# the build folder holds the older one.
A=$(commit crates/a.rs "// eighteen"); C=$(commit crates/a.rs "// nineteen"); git -C "$TMP/src" checkout -q --detach "$A"
mkdir -p "$HOME/.amux/hosted-server/$C"; echo x > "$HOME/.amux/hosted-server/$C/amux-server.zst"; echo "$C" > "$HOME/.amux/prebuild-done"; echo "$C $C" > "$HOME/.amux/prebuild-done.hosted"
B=$(commit crates/a.rs "// twenty"); echo "$B pending" >> "$TMP/verdicts"; : > "$COMPILES"; : > "$TMP/log"; restarted 60; hold; sleep 2
grep -q "PREBUILT $C waits for its time" "$TMP/log" && [ ! -s "$COMPILES" ] && ok "a file from GitHub that a compile gave way to waits the same way" || bad "hosted file: compiled $(cat "$COMPILES")"

# 9. Never for ever.
hold AMUX_DEPLOY_PREBUILT_HOLD_MAX_S=0; sleep 2; grep -q "$C was never started on .*verdict=deploy_from_prebuild_wait_expired" "$TMP/log" && ok "a build nothing starts on lets the others go after a bound" || bad "no bound"

# 10. GitHub finishes a later commit while a build waits: it takes the same wait over, and goes live
# when that ends, in one restart. Not one that has no verified file, or whose checks have not passed.
H=(AMUX_DEPLOY_HOSTED=1 AMUX_TEST_HOSTED_MAC=1 AMUX_DEPLOY_NEWER_ASK_S=0)
A=$(commit crates/a.rs "// twenty-one"); prebuild "$A"; B=$(commit crates/a.rs "// twenty-two"); C=$(commit crates/a.rs "// twenty-three"); echo "$C pending" >> "$TMP/verdicts"
: > "$COMPILES"; : > "$TMP/log"; restarted 60; hold "${H[@]}"
[ "$(cat "$HOME/.amux/prebuild-done")" = "$A" ] && ok "without a verified file nothing takes its place" || bad "taken by $(cat "$HOME/.amux/prebuild-done")"
echo "$A 1000" > "$HOME/.amux/prebuild-done.waiting"; echo "$B $C" > "$HOSTED_READY"; hold "${H[@]}" AMUX_DEPLOY_PREBUILT_HOLD_MAX_S=9999999999
[ "$(cat "$HOME/.amux/prebuild-done")" = "$B" ] && grep -q "PREBUILT $B takes the place of $A, .*verdict=deploy_from_prebuild_newer" "$TMP/log" && ok "the newest green one takes its place, and a pending one does not" || bad "place: $(cat "$HOME/.amux/prebuild-done")"
[ "$(cat "$HOME/.amux/prebuild-done.waiting")" = "$B 1000" ] && ok "and the wait does not start again" || bad "waiting: $(cat "$HOME/.amux/prebuild-done.waiting")"
restarted 2000; hold "${H[@]}" AMUX_DEPLOY_PREBUILT_HOLD_MAX_S=9999999999
sleep 2   # the pending tip may be compiled from here on: nothing waits any more
[ "$(healthy)" = "$B " ] && ! grep -qE "$A|$B" "$COMPILES" && [ "$("$INSTALL")" = hosted ] && ok "it goes live in one restart, and nothing was compiled" || bad "takeover: $(healthy) compiled $(cat "$COMPILES")"

# 11. Got ready while it waits: a held pass starts that, and the install then only hashes and swaps.
CLI=(AMUX_CLI_INSTALL="$TMP/cli/amux" AMUX_CLI_INSTALL_SYSTEM="$TMP/none/amux"); mkdir -p "$TMP/cli"; commit amux "true # the CLI" > /dev/null
A=$(commit crates/a.rs "// thirty"); prebuild "$A"; B=$(commit crates/a.rs "// thirty-one"); was=$(live)
: > "$COMPILES"; : > "$TMP/log"; restarted 60; hold "${CLI[@]}"; sleep 1
grep -q "== PREPARE $A live $was" "$TMP/log" && ok "a held pass gets the build ready" || bad "nothing was got ready"
: > "$TMP/log"; hold "${CLI[@]}" AMUX_DEPLOY_READY=0; sleep 1
grep -q "== PREPARE" "$TMP/log" && bad "got ready although AMUX_DEPLOY_READY=0" || ok "AMUX_DEPLOY_READY=0: a held pass gets nothing ready"
echo "$A" > "$READY_FOR"; git -C "$TMP/src" rev-parse HEAD > "$TMP/src.was"; cp "$INSTALL" "$TMP/installed.was"
restarted 2000; hold READY_CHANGES=1
cmp -s "$INSTALL" "$TMP/installed.was" && grep -q "verdict=deploy_ready_changed" "$TMP/log" && [ "$(live)" = "$was" ] && ok "bytes that changed before the swap are not installed" || bad "changed bytes: live $(live)"
[ "$(cat "$HOME/.amux/prebuild-done.deployed" 2>/dev/null)" != "$A" ] && ok "and that was no try" || bad "marked as tried"
echo "$A" > "$READY_FOR"; : > "$TMP/log"; restarted 2000; echo "true # an older one" > "$TMP/cli/amux"; hold "${CLI[@]}"
[ "$(healthy)" = "$A " ] && [ "$("$INSTALL")" = ready ] && grep -q "verdict=deploy_ready_used" "$TMP/log" && ok "the ready copy goes live" || bad "ready copy: $(healthy)"
A2=$(commit crates/a.rs "// thirty-two"); prebuild "$A2"; commit crates/a.rs "// thirty-three" > /dev/null; echo "$A2" > "$READY_FOR"; cp "$TMP/log" "$TMP/log.ready"; : > "$TMP/log"; restarted 2000; hold "${CLI[@]}" AMUX_DEPLOY_READY=0
grep -q "ACTIVATION HEALTHY sha=$A2" "$TMP/log" && [ -f "$READY_FOR" ] && ! grep -q "deploy_ready" "$TMP/log" && ok "AMUX_DEPLOY_READY=0: a copy that is ready is left alone and every step runs" || bad "off switch: $(healthy)"
rm -f "$READY_FOR"; cp "$TMP/log.ready" "$TMP/log"
[ "$(grep -c "CLI SYNCED sha=$A\|RESTAMP NOT APPLICABLE sha=$A" "$TMP/log")" = 0 ] && grep -q "CLI SYNCED sha=$B" "$TMP/log" && ok "without another sync or restamp check" || bad "did them again"
[ "$fails" = 0 ] && echo "test-deploy-from-prebuild: passed"
exit "$fails"
