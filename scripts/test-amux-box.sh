#!/usr/bin/env bash
# amux box against a fake gcloud, curl and amux on PATH: every cloud and amux call is
# recorded, so each case asserts what was created, what was refused and what teardown removed.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BOX="$HERE/amux-box.py"
# Nothing from the caller's box settings reaches the test: a worker started after AMUX_BOX_* were
# set for everyone carries them in its environment (an inherited AMUX_BOX_ACCOUNT failed a case).
for v in $(env | sed -n 's/^\(AMUX_BOX_[A-Z0-9_]*\)=.*/\1/p'); do unset "$v"; done
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/boxes"
fail=0; n=0
ok() { n=$((n + 1)); if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; tail -n 4 "$T/out" 2>/dev/null | sed "s/^/      | /"; fail=1; fi; }

cat > "$T/bin/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "gcloud $*" >> "$FAKE_LOG"
case "$*" in
  *"machine-types describe"*)
    [[ -n "${FAKE_MT_REFUSE:-}" ]] && { echo "ERROR: (gcloud.compute.machine-types.describe) PERMISSION_DENIED: Failed to impersonate [amux-box-provisioner@p1]" >&2; exit 1; }
    if [[ -n "${FAKE_MT_JSON:-}" ]]; then echo "$FAKE_MT_JSON"
    elif [[ -n "${FAKE_MT_BY_NAME:-}" ]]; then python3 -c 'import json, re, sys
m = next(a for a in sys.argv[1:] if re.match(r"^[a-z][a-z0-9]*-[a-z]+-", a))
n = int(re.findall(r"\d+", m.split("-")[-1])[0]); fam = m.split("-")[0]
d = {"guestCpus": n * (12 if fam == "a2" else 1) if fam != "a2" else 12, "memoryMb": n * (8 if "highmem" in m else 4) * 1024}
if fam == "g2": d["accelerators"] = [{"guestAcceleratorCount": 1, "guestAcceleratorType": "nvidia-l4"}]
print(json.dumps(d))' $*
    else echo '{"guestCpus": 8, "memoryMb": 32768}'; fi ;;
  *"auth print-access-token"*) echo tok ;;
  *"instances describe"*)
    st=$(cat "$FAKE_STATE" 2>/dev/null)
    [[ "$st" == missing ]] && { echo "NOT_FOUND" >&2; exit 1; }
    python3 -c 'import datetime as d, json, os, sys; n = d.datetime.now(d.timezone.utc)
nic = {"accessConfigs": [{"natIP": "34.1.2.3"}]} if os.environ.get("FAKE_PUBLIC_IP") else {}
nic["network"] = "https://www.googleapis.com/compute/v1/projects/p1/global/networks/default"
print(json.dumps({"status": sys.argv[1], "tags": {"items": os.environ.get("FAKE_TAGS", "amux-box").split(",")}, "lastStartTimestamp": (n - d.timedelta(hours=2)).isoformat(), "lastStopTimestamp": n.isoformat(),
  "networkInterfaces": [nic], "scheduling": {"maxRunDuration": {"seconds": "14400"}, "instanceTerminationAction": "DELETE", "provisioningModel": "SPOT"},
  "metadata": {"items": [{"key": "enable-oslogin", "value": "TRUE"}, {"key": "block-project-ssh-keys", "value": "TRUE"}]},
  "serviceAccounts": [{"email": os.environ.get("FAKE_SA", "")}], "labels": {"owner": "bench-lane", "end-date": "x", "amux-box": "x"}}))' "$st" ;;
  *"get-iam-policy"*) python3 -c 'import json, os; m = "serviceAccount:" + os.environ.get("FAKE_SA", "")
print(json.dumps({"bindings": [{"role": "roles/storage.objectViewer", "members": [m]}, {"role": "roles/artifactregistry.writer", "members": [m]}]}))' ;;
  *"firewall-rules list"*) python3 -c 'import json, os
n = "projects/p1/global/networks/default"
r = [{"name": "allow-iap-ssh", "network": n, "direction": "INGRESS", "sourceRanges": ["35.235.240.0/20"], "targetTags": ["amux-box"],
      "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}]},
     {"name": "web-only", "network": n, "direction": "INGRESS", "sourceRanges": ["0.0.0.0/0"], "targetTags": ["web"],
      "allowed": [{"IPProtocol": "tcp", "ports": ["443"]}]}]
if os.environ.get("FAKE_FW_OPEN"):
    r.append({"name": "default-allow-internal", "network": n, "direction": "INGRESS", "sourceRanges": ["10.128.0.0/9"], "allowed": [{"IPProtocol": "all"}]})
print(json.dumps(r))' ;;
  *"compute ssh"*" -L "*)
    # An SSH forward. Remote 443 stands in for the box's Caddy + door (TLS, /_door/status); any
    # other remote port for the sign-in browser's DevTools. Serves until terminated.
    lp=$(sed -E 's/.*-L 127.0.0.1:([0-9]+):127.0.0.1:([0-9]+).*/\1/' <<< "$*")
    rp=$(sed -E 's/.*-L 127.0.0.1:([0-9]+):127.0.0.1:([0-9]+).*/\2/' <<< "$*")
    echo "forward $lp $rp" >> "$FAKE_ACCT"
    exec python3 -c 'import http.server, json, os, ssl, sys
lp, rp = int(sys.argv[1]), int(sys.argv[2])
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/_door/status":
            ready = not os.environ.get("FAKE_DOOR_NOT_READY")
            body = {"verdict": "updated" if ready else "unknown", "live_commit": "abc1234" if ready else "",
                    "dashboard": ready, "tls_days_left": 30, "measured": True}
        else:
            body = {"Browser": "box-chrome"}
        self.send_response(200); self.end_headers(); self.wfile.write(json.dumps(body).encode())
    def log_message(self, *a): pass
srv = http.server.HTTPServer(("127.0.0.1", lp), H)
if rp == 443:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(os.environ["FAKE_CERT"], os.environ["FAKE_KEY"])
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()' "$lp" "$rp" ;;
  *"secrets describe"*) [[ -n "${FAKE_NO_SECRET:-}" ]] && { echo "NOT_FOUND" >&2; exit 1; }; echo "projects/p1/secrets/x" ;;
  *"storage cp - gs://"*) cat > "$(dirname "$FAKE_LOG")/bucket.tgz" ;;
  *"compute ssh"*"tar -czf - --"*) tar -czf - -C "$(dirname "$FAKE_LOG")/boxhome" out ;;
  *"compute ssh"*)
    # Every remote call carries its input on stdin; keep it, so a case can prove where values went.
    raw=$(mktemp); cat > "$raw"; { echo "=== $*"; cat "$raw"; echo; } >> "$FAKE_STDIN"
    case "$*" in
      *"--command true") rm -f "$raw"; exit "${FAKE_SSH_RC:-0}" ;;
      *"echo signin_browser=up"*) echo "browser-start $*" >> "$FAKE_ACCT"; echo signin_browser=up ;;
      *"echo signin_browser=stopped"*) echo "browser-stop" >> "$FAKE_ACCT"; echo signin_browser=stopped ;;
      *"cat > /opt/amux/bootstrap.sh"*) echo "bootstrap rerun"; rm -f "$raw"; exit "${FAKE_BOOTSTRAP_RC:-0}" ;;
      *"grep -q BOOTSTRAP_FAILED"*) rm -f "$raw"; [[ -n "${FAKE_BOOT_FAILED:-}" ]] && { echo "E: Unable to locate package xrdp"; echo BOOTSTRAP_FAILED; exit 0; }; exit 1 ;;
      *"tar -xzf"*) mv "$raw" "$FAKE_STDIN.tgz" ;;
      *"amux start goal --detach"*) [[ -n "${FAKE_CLAUDE_OUT:-}" ]] && { echo CLAUDE_SIGNED_OUT; exit 5; }; [[ -n "${FAKE_NO_WORKER:-}" ]] && { echo NO_WORKER; exit 3; }; echo BRIEF_TYPED ;;
      *"python3 -"*) grep -q GITHUB_ON_BOX_MARK "$raw" 2>/dev/null; grep -q '"repo"' "$raw" && echo 'AMUX_BOX_GITHUB {"repo": "x", "file": "f"}'; echo 'AMUX_BOX_APPLY {"server_env_keys": 3, "codex_login": "ok", "server_restart": "ok", "health": "ok", "prefs_set": 1, "prefs_wanted": 1}' ;;
      *"--command bash -s")
        echo idle_watchdog=ok; echo external_ip=none; echo static_keys=none; echo amux_box_host_verify=1; echo amux_health=ok
        if [[ -n "${FAKE_HOST_PUBLIC:-}" ]]; then echo listen_8824=0.0.0.0:8824; echo listen_public=0.0.0.0:8824
        else echo listen_8824=127.0.0.1:8824; echo listen_public=; fi
        for p in claude codex gemini grok; do echo "cli_$p=installed"; done
        echo "claude_accounts_signed=${FAKE_ACCOUNTS_SIGNED:-2}"
        echo login_claude=yes:oauth; echo login_codex=yes:codex_login; echo "login_gemini=${FAKE_GEMINI_LOGIN:-yes:api_key_env}" ;;
      *) echo idle_watchdog=ok; echo external_ip=none; echo static_keys=none ;;
    esac ;;
  *"instances create"*) [[ -n "${FAKE_CREATE_FAIL:-}" ]] && { echo "quota exceeded" >&2; exit 1; } ;;
esac
exit 0
EOF
cat > "$T/bin/amux" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  send) echo "amux send $2 $(cat)" >> "$FAKE_LOG" ;;
  export) echo "export $*" >> "$FAKE_MOVE"; echo '{"format": "amuxmove"}' > "$2"; echo "exported 12 rows (schema 400, commit abc)"
          echo "left out (--no-workers): issues 9, schedules 3, workers 4" ;;
  import) # Who it reaches, and whether the door login came with it; the password itself is never written.
          to=""; user=""; a=("$@"); for ((i=0; i<${#a[@]}; i++)); do case "${a[$i]}" in --to) to="${a[$((i+1))]}";; --user) user="${a[$((i+1))]}";; esac; done
          { echo "import $*"; echo "import_pw_set=$([[ -n "${AMUX_IMPORT_PASSWORD:-}" ]] && echo 1 || echo 0)"
            echo "import_lane_token=${AMUX_WORKER_TOKEN:-none} session=${AMUX_SESSION:-none}"
            echo "import_door=$(curl -sk -m 5 "$to/_door/status")"; } >> "$FAKE_MOVE"
          [[ -n "${FAKE_IMPORT_FAIL:-}" ]] && { echo "amux import: refused the sign-in (HTTP 401)" >&2; exit 1; }
          echo "imported 12 rows" ;;
  box) [[ "$2" == _api ]] || exit 9
       echo "api $3 $4 $(cat)" >> "$FAKE_LOG"
       if [[ "$3" == POST && "$4" == /api/board ]]; then
         [[ -n "${FAKE_NO_BOARD:-}" ]] && { printf '{"error":"board_off"}\n403'; exit 0; }
         printf '{"id":"AMUX-77","card_created":true}\n201'
       elif [[ "$3" == GET && "$4" == /api/board/* ]]; then
         [[ "$4" == /api/board/AMUX-404 ]] && { printf '{"error":"not found"}\n404'; exit 0; }; printf '{"id":"x"}\n200'
       elif [[ "$3" == PATCH && "$4" == /api/board/* ]]; then printf '{"ok":true}\n200'
       elif [[ "$3" == GET && "$4" == /api/schedules ]]; then
         printf '[{"id":"SCHED-77","command":"env AMUX_BOX_DIR=/x python3 /b.py reap box-gone-1"},{"id":"SCHED-78","command":"python3 /b.py reap box-other-2"}]\n200'
       elif [[ "$3" == POST ]]; then printf '{"id":"SCHED-9"}\n201'
       elif [[ "$4" == /api/prefs ]]; then printf '{"helper_model":"sonnet","commit_nudge:w1:7":"state"}\n200'
       else printf '{}\n200'; fi ;;
esac
EOF
# claude-accounts.sh stand-in: records what it was asked to sign in, and over which ssh.
cat > "$T/bin/fake-claude-accounts.sh" <<'EOF'
#!/usr/bin/env bash
{ echo "SSH_CMD=$SSH_CMD"; echo "BOX_USER=$BOX_USER"; echo "ARGS=$*"; echo "CDP_PORT=$CDP_PORT"
  echo "CDP=$(curl -s -m 5 "http://127.0.0.1:$CDP_PORT/json/version")"; } >> "$FAKE_ACCT"
echo "done: $(($# - 1)) signed in, 0 failed"
EOF
chmod +x "$T/bin/"*
export PATH="$T/bin:$PATH" FAKE_LOG="$T/log" FAKE_STATE="$T/state" AMUX_BOX_DIR="$T/boxes"
export FAKE_STDIN="$T/stdin" FAKE_ACCT="$T/acct" FAKE_MOVE="$T/move" AMUX_BOX_ACCOUNTS_SCRIPT="$T/bin/fake-claude-accounts.sh"
export AMUX_BOX_CLI="$T/bin/amux" AMUX_BOX_POLL_S=1 AMUX_BOX_READY_WAIT_S=5 FAKE_CERT="$T/cert.pem" FAKE_KEY="$T/key.pem"
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$FAKE_KEY" -out "$FAKE_CERT" -subj /CN=localhost -days 1 >/dev/null 2>&1
# The repo's own cloud/desktop files, from this worktree (not origin/main), and a fake home
# standing in for this Mac's ~/.amux, ~/.claude, ~/.codex and ~/.gemini.
export AMUX_BOX_REPO="$(cd "$HERE/.." && pwd)" AMUX_BOX_REPO_WORKTREE=1 AMUX_BOX_LOCAL_HOME="$T/home" AMUX_BOX_SSH_WAIT_S=0
H="$T/home"; mkdir -p "$H/.amux/env" "$H/.amux/sessions" "$H/.amux/skills" "$H/.amux/claude-usage" "$H/.amux/claude-accounts/work" \
  "$H/.claude/commands" "$H/.claude/skills/big/node_modules" "$H/.codex" "$H/.gemini"
cat > "$H/.amux/server.env" <<'EOF'
OPENAI_API_KEY=sk-SECRET-openai-123
GOOGLE_API_KEY=gk-SECRET-google-456
AMUX_MAX_CONCURRENT_ACTIVE=6
AMUX_PUBLIC_URL=https://mac.example.test
X_REFRESH_TOKEN_ETHAN=xr-DENIED-789
GOOGLE_SA_KEY_FILE=/Users/someone/key.json
AMUX_OWNER_PHONE=+15550000000
AMUX_OWNER_EMAIL=owner@example.test
XAI_API_KEY=xai-SECRET-xyz
GOOGLE_CLOUD_PROJECT=vx-proj
HCLOUD_TOKEN=hc-SECRET-1
CLOUDFLARE_API_TOKEN=cf-SECRET-2
NETSUITE_LOGIN_PASSWORD=ns-SECRET-3
AMUX_GODMODE_PASSWORD=gm-SECRET-4
AMUX_MIXPEEK_OPS_TOKEN=ops-SECRET-5
AMUX_QA_EMAIL=qa@example.test
AMUX_SOCIAL_GCLOUD_ACCOUNT=someone
SOME_TOOL_SETTING=x
AMUX_BOX_CAP_CHECK=exit 0
EOF
printf 'AMUX_GLOBAL_SETTING=g1\nGDRIVE_REFRESH_TOKEN=gd-DENIED-000\n' > "$H/.amux/amux.env"
printf 'AMUX_GROUP_SETTING=t1\nGROUP_TOOL_TOKEN=gt-SECRET-6\n' > "$H/.amux/env/team.env"
mkdir -p "$H/.claude/skills/s"; echo "a skill" > "$H/.claude/skills/s/SKILL.md"; echo "X=1" > "$H/.claude/skills/s/.env"
echo "api_key = abcdefghijklmnopqrstuvwxyz" > "$H/.claude/skills/s/creds.md"; echo "pem" > "$H/.claude/skills/s/deploy.pem"
printf 'WORKER_ONLY=sess-NOT-COPIED\n' > "$H/.amux/sessions/w1.env"
echo '{"accounts": {"a@work.com": {}, "b@home.org": {}}}' > "$H/.amux/claude-usage/accounts.json"
echo '{"oauthAccount": {"emailAddress": "a@work.com"}}' > "$H/.amux/claude-accounts/work/.claude.json"
echo "skill" > "$H/.amux/skills/s1.md"; echo "global rules" > "$H/.claude/CLAUDE.md"; echo "cmd" > "$H/.claude/commands/c.md"
echo "dep" > "$H/.claude/skills/big/node_modules/x.js"; echo '{"hooks": "mac"}' > "$H/.claude/settings.json"
printf 'model = "gpt-5.5"\nnotify = ["/Users/someone/notify.sh"]\n[projects."/Users/someone/Dev"]\ntrust_level = "trusted"\n' > "$H/.codex/config.toml"
echo '{"auth_mode": "chatgpt"}' > "$H/.codex/auth.json"; echo '{"selectedAuthType": "gemini-api-key"}' > "$H/.gemini/settings.json"
export AMUX_BOX_PROJECT=p1 AMUX_BOX_ZONE=us-east1-b AMUX_BOX_LABELS="cost-center=ci" AMUX_SESSION=box-tester
# The scope layers (amux.env, group and worker env files) come from here, never this machine's ~/.amux.
export AMUX_HOME="$T/home"; mkdir -p "$T/home/env" "$T/home/sessions"
unset AMUX_GOAL_CHECK AMUX_BOX_CAP_CHECK AMUX_BOX_TAILSCALE_CLIENT_ID AMUX_BOX_TAILSCALE_CLIENT_SECRET
# A price table fresh enough that no catalog call is made.
python3 - "$T/boxes/prices-us-east1.json" <<'EOF'
import json, sys
json.dump({"Spot Preemptible N2 Instance Core running in Americas": 0.02, "Spot Preemptible N2 Instance Ram running in Americas": 0.0025,
           "N2 Instance Core running in Americas": 0.0316, "N2 Instance Ram running in Americas": 0.0042, "Balanced PD Capacity": 0.1,
           # G4 is named by region, not "Americas" (catalog, 12-14).
           "Spot Preemptible G4 Instance Core running in South Carolina": 0.01396, "Spot Preemptible G4 Instance Ram running in South Carolina": 0.001677,
           "Hyperdisk Balanced Capacity in South Carolina": 0.09,
           # G2 bills its L4 on a separate SKU (catalog, 12-15).
           "G2 Instance Core running in Americas": 0.02499, "G2 Instance Ram running in Americas": 0.00293,
           "Spot Preemptible G2 Instance Core running in Americas": 0.01, "Spot Preemptible G2 Instance Ram running in Americas": 0.001,
           "Nvidia L4 GPU running in Americas": 0.56, "Nvidia L4 GPU attached to Spot Preemptible VMs running in Americas": 0.3352,
           "Commitment v1: Nvidia L4 GPU running in Americas for 3 Years": 0.252,
           "Spot Preemptible A2 Instance Core running in Americas": 0.019, "Spot Preemptible A2 Instance Ram running in Americas": 0.0025}, open(sys.argv[1], "w"))
EOF
# Sections 1 to 10 exercise the cloud side, so their boxes are bare; the host cases come after.
up_host() { : > "$T/log"; : > "$FAKE_STDIN"; : > "$FAKE_ACCT"; : > "$FAKE_MOVE"; python3 "$BOX" up --goal "run the bench, then stop" --ttl 4h --size m --grant bucket:b1:read --grant registry:us-east1/r1:push --owner bench-lane "$@" > "$T/out" 2>&1 && echo 0 > "$T/rc" || echo $? > "$T/rc"; }
up() { up_host --bare "$@"; }
box_id() { sed -n 's/.*verdict=box_up id=\([^ ]*\).*/\1/p' "$T/out"; }

# GPU (owner, 12-14): a gpu box is a G4 (RTX PRO 6000) that boots from Hyperdisk
# (G4 takes no Persistent Disk), stops for host maintenance, boots the NVIDIA image,
# and is priced from G4's own regional SKUs. A CPU box is unchanged.
echo RUNNING > "$T/state"; up --check "exit 1" --size gpu
create=$(grep "instances create" "$T/log")
ok "a gpu box is a g4-standard-48 on Hyperdisk that stops for maintenance" \
  '[[ "$create" == *"--machine-type=g4-standard-48"* && "$create" == *"--boot-disk-type=hyperdisk-balanced"* && "$create" == *"--maintenance-policy=TERMINATE"* ]]'
ok "a gpu box boots the NVIDIA driver image" '[[ "$create" == *"--image=projects/deeplearning-platform-release/global/images/family/common-cu129-ubuntu-2404-nvidia-580"* ]]'
ok "a gpu box is priced from G4 regional SKUs, disk on Hyperdisk" 'grep -qE "cost: [0-9.]+ USD/h" "$T/out" && ! grep -q "price unmeasured" "$T/out"'
echo RUNNING > "$T/state"; up --check "exit 1"
create=$(grep "instances create" "$T/log")
ok "a cpu box keeps pd-balanced, live migration and Debian" \
  '[[ "$create" == *"--boot-disk-type=pd-balanced"* && "$create" != *"maintenance-policy"* && "$create" == *"debian-12"* ]]'
ok "the startup script reports whether the GPU driver loaded" 'grep -q "verdict=box_gpu_ready" "$BOX" && grep -q "verdict=box_gpu_missing" "$BOX"'

# Quote (mxp-presales, 12-15): a refused describe says what gcloud said, never "not found",
# and an attached GPU is priced on its own SKU.
FAKE_MT_REFUSE=1 python3 "$BOX" quote --size m > "$T/q" 2>&1 || true
ok "a refused describe names gcloud's error, not a missing machine type" \
  'grep -q "PERMISSION_DENIED: Failed to impersonate" "$T/q" && ! grep -q "not found in" "$T/q" && grep -q "verdict=box_quote_gcloud_refused" "$T/q"'
L4='{"guestCpus": 8, "memoryMb": 32768, "accelerators": [{"guestAcceleratorCount": 1, "guestAcceleratorType": "nvidia-l4"}]}'
FAKE_MT_JSON="$L4" python3 "$BOX" quote --size g2-standard-8 --standard > "$T/q" 2>&1 || true
ok "an on-demand g2-standard-8 includes its L4 (0.56 USD/h)" \
  'python3 -c "import json,sys; q=json.loads(open(sys.argv[1]).read().strip().splitlines()[-1]); assert q[\"measured\"] and abs(q[\"usd_hour\"]-(8*0.02499+32*0.00293+0.56+50*0.1/730))<1e-3, q; assert \"1 x nvidia-l4\" in q[\"gpus\"][0]" "$T/q"'
FAKE_MT_JSON="$L4" python3 "$BOX" quote --size g2-standard-8 > "$T/q" 2>&1 || true
ok "a spot g2-standard-8 adds the spot L4 SKU, not a commitment price" \
  'python3 -c "import json,sys; q=json.loads(open(sys.argv[1]).read().strip().splitlines()[-1]); assert q[\"measured\"] and abs(q[\"usd_hour\"]-(8*0.01+32*0.001+0.3352+50*0.1/730))<1e-3, q" "$T/q"'
FAKE_MT_JSON='{"guestCpus": 12, "memoryMb": 87040, "accelerators": [{"guestAcceleratorCount": 1, "guestAcceleratorType": "nvidia-tesla-a100"}]}' \
  python3 "$BOX" quote --size a2-highgpu-1g > "$T/q" 2>&1 || true
ok "a GPU with no SKU in the catalog is unmeasured, never quoted without it" \
  'grep -q "\"measured\": false" "$T/q" && grep -q "nvidia-tesla-a100" "$T/q"'
FAKE_MT_BY_NAME=1 python3 "$BOX" quote --cpus 8 --ram-gb 32 --standard --ttl 10h > "$T/q" 2>&1 || true
ok "sizing a CPU job picks the cheapest priced fit, never a GPU machine" \
  'python3 -c "import json,sys; q=json.loads([l for l in open(sys.argv[1]) if l.startswith(\"{\")][-1]); r=q[\"recommended\"]; assert r[\"machine\"]==\"n2-standard-8\" and r[\"size\"]==\"m\", q; assert not any(x[\"gpu\"] for x in q[\"quotes\"]); assert all(x[\"vcpus\"]>=8 and x[\"ram_gb\"]>=32 for x in q[\"quotes\"]); assert r[\"usd_for_ttl\"]==round(r[\"usd_hour\"]*10,2)" "$T/q" && grep -q "verdict=box_quote_sized" "$T/q"'
FAKE_MT_BY_NAME=1 python3 "$BOX" quote --gpu l4 --cpus 8 --standard > "$T/q" 2>&1 || true
ok "sizing an L4 job picks the smallest g2 that fits, its GPU priced in" \
  'python3 -c "import json,sys; q=json.loads([l for l in open(sys.argv[1]) if l.startswith(\"{\")][-1]); r=q[\"recommended\"]; assert r[\"machine\"]==\"g2-standard-8\", q; assert r[\"usd_hour\"]>0.56" "$T/q"'
FAKE_MT_BY_NAME=1 python3 "$BOX" quote --gpu h100 > "$T/q" 2>&1 || true
ok "sizing that finds no priced fit says so and recommends nothing" \
  'grep -qE "verdict=box_quote_(unpriced|no_fit)" "$T/q" && grep -q "\"recommended\": null" "$T/q"'
FAKE_MT_BY_NAME=1 python3 "$BOX" quote --all > "$T/q" 2>&1 || true
ok "quote --all prices every named size or names why not" \
  'python3 -c "import json,sys; q=json.loads([l for l in open(sys.argv[1]) if l.startswith(\"{\")][-1]); n=len(q[\"quotes\"])+len(q[\"unmeasured\"]); assert n==9, n; assert any(x[\"size\"]==\"m\" for x in q[\"quotes\"])" "$T/q"'


# 1. Over its cap: refused before anything exists.
AMUX_BOX_CAP_CHECK='echo "bench-lane at 104% of its daily cap"; exit 1' up
ok "a box over its owner's cap is refused with exit 3" '[[ $(cat "$T/rc") == 3 ]] && grep -q "verdict=box_refused_over_cap owner=bench-lane" "$T/out"'
ok "a refused box makes no cloud resource" '! grep -qE "service-accounts create|instances create|add-iam-policy-binding" "$T/log"'
ok "the cap check hears the owner and the quoted USD a day" \
  'AMUX_BOX_CAP_CHECK="[[ \$AMUX_BOX_OWNER == bench-lane && \$AMUX_BOX_USD_DAY == 5.92 ]] || exit 9" up; grep -q "verdict=box_cap_ok" "$T/out"'

# 2. Up: private, expiring, labelled, its own narrow account, and a reaper.
echo RUNNING > "$T/state"; up --check "exit 1"
ID=$(box_id)
ok "up succeeds and names the box" '[[ $(cat "$T/rc") == 0 && -n "$ID" ]]'
C=$(grep "instances create" "$T/log")
ok "no public IP" '[[ "$C" == *--no-address* ]]'
ok "spot, deleted by GCP at the TTL" '[[ "$C" == *--provisioning-model=SPOT* && "$C" == *--instance-termination-action=DELETE* && "$C" == *--max-run-duration=14400s* ]]'
ok "OS Login, no project SSH keys" '[[ "$C" == *enable-oslogin=TRUE* && "$C" == *block-project-ssh-keys=TRUE* ]]'
ok "labels: owner, cost-center, end-date, cost per day" '[[ "$C" == *owner=bench-lane* && "$C" == *cost-center=ci* && "$C" == *end-date=* && "$C" == *cost-per-day-usd-cents=592* ]]'
ok "runs as its own service account" 'grep -q "iam service-accounts create amux-" "$T/log" && [[ "$C" == *--service-account=amux-* ]]'
ok "holds only the named grants" '[[ $(grep -c "add-iam-policy-binding" "$T/log") == 2 ]] && grep -q "buckets add-iam-policy-binding gs://b1 .*roles/storage.objectViewer" "$T/log" && grep -q "repositories add-iam-policy-binding r1 --location=us-east1 .*roles/artifactregistry.writer" "$T/log"'
ok "a shell reaper schedule is created for the owner, through the CLI" 'L=$(grep "^api POST /api/schedules" "$T/log"); [[ "$L" == *\"kind\":\ \"shell\"* && "$L" == *\"session\":\ \"bench-lane\"* && "$L" == *"reap $ID"* ]]'
ok "the reaper names the box folder it was made with, since the scheduler runs it with the server's env" \
  'L=$(grep "^api POST /api/schedules" "$T/log" | tail -1); [[ "$L" == *"env AMUX_BOX_DIR="* ]]'
ok "a reap of a box with no record exits 0, says so, and removes only that box's reaper" \
  ': > "$T/log"; python3 "$BOX" reap box-gone-1 > "$T/out" 2>&1 && grep -q "verdict=box_record_missing id=box-gone-1" "$T/out" && grep -q "^api DELETE /api/schedules/SCHED-77" "$T/log" && ! grep -q "SCHED-78" "$T/log"'
ok "standard on request" 'up --standard; grep "instances create" "$T/log" | grep -q -- "--provisioning-model=STANDARD"'

# 3. Reap while busy: nothing removed.
up --check "exit 1"; ID=$(box_id); : > "$T/log"; echo RUNNING > "$T/state"
python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "a running box whose check fails is left alone" 'grep -q "verdict=box_alive" "$T/out" && ! grep -qE "delete|remove-iam" "$T/log"'

# 4. Goal met: everything it made is removed and a receipt goes to the owner.
up --check "exit 0"; ID=$(box_id); : > "$T/log"; echo RUNNING > "$T/state"
python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "goal met deletes the instance" 'grep -q "instances delete $ID" "$T/log"'
ok "goal met removes both grants and the service account" '[[ $(grep -c "remove-iam-policy-binding" "$T/log") == 2 ]] && grep -q "service-accounts delete amux-" "$T/log"'
ok "goal met removes the reaper schedule" 'grep -q "^api DELETE /api/schedules/SCHED-9" "$T/log"'
ok "the receipt reaches the owner with hours and USD" 'grep -qE "amux send bench-lane amux box receipt: $ID ended \(goal_met\) after 2.00 h, 0.49 USD" "$T/log"'
ok "the receipt is recorded" 'python3 "$BOX" receipts | grep -q "$ID .*goal_met"'
ok "a second reap does nothing" 'python3 "$BOX" reap "$ID" | grep -q verdict=box_already_gone'

# 5. TTL: GCP already deleted it; teardown still removes the account and grants.
up; ID=$(box_id); : > "$T/log"; echo missing > "$T/state"
python3 - "$T/boxes/$ID.json" <<'EOF'
import json, sys, time
s = json.load(open(sys.argv[1])); s["created"] = int(time.time()) - 4 * 3600; s["expires"] = int(time.time()) - 10
json.dump(s, open(sys.argv[1], "w"))
EOF
python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "after the TTL the reason is ttl and no delete is sent for a gone instance" 'grep -q "\"why\": \"ttl\"" "$T/out" && ! grep -q "instances delete" "$T/log" && grep -q "service-accounts delete" "$T/log"'
ok "a TTL receipt bills the TTL" 'grep -q "\"hours\": 4.0" "$T/out"'

# 6. Idle: the box powered itself off; the reaper deletes it.
up; ID=$(box_id); : > "$T/log"; echo TERMINATED > "$T/state"
python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "an idle box that powered off is deleted with reason idle" 'grep -q "\"why\": \"idle\"" "$T/out" && grep -q "instances delete $ID" "$T/log"'

# 7. Verify reads the live box and names each promise; a public IP fails it by name.
echo RUNNING > "$T/state"; up; ID=$(box_id)
export FAKE_SA=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["service_account"])' "$T/boxes/$ID.json")
python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "verify passes every check on a correct box" '[[ $rc == 0 ]] && grep -q "verdict=box_verified id=$ID ok=True checks=15" "$T/out" && ! grep -q "^FAIL" "$T/out"'
FAKE_PUBLIC_IP=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "verify fails a box with a public IP and names it" '[[ $rc == 1 ]] && grep -q "^FAIL  no public IP  (34.1.2.3)" "$T/out"'
ok "verify --json carries measured and the checks" 'python3 "$BOX" verify "$ID" --json | python3 -c "import json,sys; d=json.load(sys.stdin); assert d[\"measured\"] and d[\"n_considered\"] == 15 and d[\"ok\"]"'
ok "reap records what it saw" 'python3 "$BOX" reap "$ID" >/dev/null; python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"last_seen\"][\"status\"] == \"RUNNING\"" "$T/boxes/$ID.json"'

# 8. A project role is removed from the box's own project, whatever the reaper's environment says.
echo RUNNING > "$T/state"; up --grant role:logging.logWriter --check "exit 0"; ID=$(box_id); : > "$T/log"
env -u AMUX_BOX_PROJECT python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "a role grant is removed from the saved project when the reaper has no AMUX_BOX_PROJECT" 'grep -q "projects remove-iam-policy-binding p1 .*roles/logging.logWriter" "$T/log" && grep -q verdict=box_deleted "$T/out"'

# 9. A failed create removes what was already made.
FAKE_CREATE_FAIL=1 up
ok "a failed create exits 1 and undoes the account and grants" '[[ $(cat "$T/rc") == 1 ]] && grep -q "verdict=box_create_failed" "$T/out" && grep -q "service-accounts delete" "$T/log" && [[ $(grep -c "remove-iam-policy-binding" "$T/log") == 2 ]]'
ok "a failed create keeps its error on the box record" 'grep -h "quota exceeded" "$T"/boxes/box-*.json >/dev/null'

# 10. A command reaches the box as ONE remote command line on both transports (the dashboard sends bash -lc "<cmd>").
printf '#!/bin/bash\nfor a in "$@"; do echo "ARG<$a>"; done > "$FAKE_LOG.ts"\n' > "$T/bin/tailscale"; chmod +x "$T/bin/tailscale"
python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["transport"]="tailscale"; json.dump(d,open(p,"w"))' "$T/boxes/$ID.json"
python3 "$BOX" ssh "$ID" bash -lc 'uptime; df -h /' > "$T/out" 2>&1 || true
ok "tailscale ssh gets the command as one quoted argument" '[[ $(grep -c ARG "$FAKE_LOG.ts") == 3 ]] && grep -qF "ARG<bash -lc '"'"'uptime; df -h /'"'"'>" "$FAKE_LOG.ts"'

python3 "$BOX" ssh "$ID" -- 'cd /tmp; ls' > "$T/out" 2>&1 || true
ok "one argument is a command line for the remote shell, as with ssh" 'grep -qF "ARG<cd /tmp; ls>" "$FAKE_LOG.ts"'

# A project that reserves account creation: AMUX_BOX_SERVICE_ACCOUNT, made ahead of time.
export AMUX_BOX_SERVICE_ACCOUNT=ci-box@proj.iam.gserviceaccount.com
echo RUNNING > "$T/state"; up --check "exit 0"; ID=$(box_id)
ok "a fixed account: the box runs as it and none is created" '[[ $(cat "$T/rc") == 0 ]] && ! grep -q "service-accounts create" "$T/log" && grep "instances create" "$T/log" | grep -q -- "--service-account=ci-box@proj.iam.gserviceaccount.com"'
up --check "exit 0"
ok "a fixed account holds one box at a time" '[[ $(cat "$T/rc") == 4 ]] && grep -q "verdict=box_refused_account_held account=ci-box@proj.iam.gserviceaccount.com held_by=$ID" "$T/out" && ! grep -q "instances create" "$T/log"'
: > "$T/log"; python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "teardown removes the grants and leaves the fixed account" '[[ $(grep -c "remove-iam-policy-binding" "$T/log") == 2 ]] && ! grep -q "service-accounts delete" "$T/log" && grep -q "verdict=box_deleted" "$T/out"'
unset AMUX_BOX_SERVICE_ACCOUNT

# A resource-manager tag (security gates the runner's create on a tag, not a label).
export AMUX_BOX_RM_TAGS="example-project/amux-box=ci"
echo RUNNING > "$T/state"; up --check "exit 1"
ok "the resource-manager tag is set at create" 'grep "instances create" "$T/log" | grep -q -- "--resource-manager-tags=example-project/amux-box=ci"'
unset AMUX_BOX_RM_TAGS
up --check "exit 1"
ok "no tag flag when none is configured" '! grep "instances create" "$T/log" | grep -q -- "--resource-manager-tags"'

# A setting made in the Scope tab after a worker started reaches `amux box` without a restart:
# process env first, then the worker's file, its groups, then global (2026-12-14, mxp-presales).
printf 'AMUX_BOX_PROJECT=from-global\n' > "$T/home/amux.env"
printf 'CC_TAGS="grp"\n' > "$T/home/sessions/box-tester.env"
env -u AMUX_BOX_PROJECT python3 "$BOX" up --goal g --check "exit 1" --dry-run > "$T/out" 2>&1 || true
ok "a global Scope setting reaches a running worker" 'grep -q "from-global" "$T/out" || grep -q "from-global" "$T/log"'
printf 'AMUX_BOX_PROJECT=from-group\n' > "$T/home/env/grp.env"
env -u AMUX_BOX_PROJECT python3 "$BOX" up --goal g --check "exit 1" --dry-run > "$T/out" 2>&1 || true
ok "a group setting wins over global" '(grep -q "from-group" "$T/out" || grep -q "from-group" "$T/log") && ! grep -q "from-global" "$T/out"'
printf 'CC_TAGS="grp"\nAMUX_BOX_PROJECT=from-worker\n' > "$T/home/sessions/box-tester.env"
env -u AMUX_BOX_PROJECT python3 "$BOX" up --goal g --check "exit 1" --dry-run > "$T/out" 2>&1 || true
ok "the worker's own setting wins over its group" 'grep -q "from-worker" "$T/out" || grep -q "from-worker" "$T/log"'
AMUX_BOX_PROJECT=from-process python3 "$BOX" up --goal g --check "exit 1" --dry-run > "$T/out" 2>&1 || true
ok "the process env wins over every scope layer" '(grep -q "from-process" "$T/out" || grep -q "from-process" "$T/log") && ! grep -q "from-worker" "$T/out"'
env -u AMUX_BOX_PROJECT AMUX_BOX_SCOPE=0 python3 "$BOX" up --goal g --check "exit 1" --dry-run > "$T/out" 2>&1 || true
ok "AMUX_BOX_SCOPE=0 reads the process env only" 'grep -q "set AMUX_BOX_PROJECT" "$T/out"'
rm -f "$T/home/amux.env" "$T/home/env/grp.env" "$T/home/sessions/box-tester.env"

# 11. A box is made the amux.io/start way: cloud-init writes standalone.env and runs worker.mjs's
#     BOOT (AMUX_PRIVATE=1), ready is /_door/status over the tunnel, the move bundle without its
#     workers goes in through the door, then what the bundle lacks, then the Claude sign-ins.
echo RUNNING > "$T/state"; unset FAKE_SA; up_host --check "exit 1"; ID=$(box_id)
export FAKE_SA=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["service_account"])' "$T/boxes/$ID.json")
ok "a default box is provisioned and up exits 0" '[[ $(cat "$T/rc") == 0 ]] && grep -q "verdict=box_provisioned id=$ID steps=reach,ready,import,config,accounts,switches,worker" "$T/out"'
ok "the instance carries cloud-init user-data and bootstrap.sh as metadata" 'grep "instances create" "$T/log" | grep -q -- "--metadata-from-file=startup-script=.*,user-data=$T/boxes/$ID.user-data,amux-bootstrap=$T/boxes/$ID.bootstrap.sh"'
UD="$T/boxes/$ID.user-data"
ok "user-data writes standalone.env 0600 with the owner login hashed, and AMUX_PRIVATE" 'grep -q "path: /etc/amux/standalone.env" "$UD" && grep -q "permissions: .0600." "$UD" && grep -q "AMUX_WEB_USERS=.owner@example.test:scrypt\\\$[A-Za-z0-9+/=]*\\\$[A-Za-z0-9+/=]*:owner@example.test:owner." "$UD" && grep -q "AMUX_PRIVATE=1" "$UD" && grep -q "AMUX_DOMAIN=.localhost." "$UD"'
# The BOOT line of worker.mjs, extracted from the module, must appear in user-data unchanged.
BOOT_JS=$(node -e 'const s=require("fs").readFileSync(process.argv[1],"utf8"); const m=s.match(/const BOOT = \[([\s\S]*?)\]\.join\(.; .\);/); console.log(eval("["+m[1]+"]").join("; "))' "$HERE/../cloud/start/worker.mjs")
ok "runcmd runs worker.mjs's BOOT byte for byte" '[[ -n "$BOOT_JS" ]] && grep -qF -- "$BOOT_JS\"]" "$UD"'
LOGIN="$T/boxes/secrets/$ID.login"
PW=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["password"])' "$LOGIN")
ok "the plaintext password lives only in a 0600 file here" '[[ $(stat -c %a "$LOGIN" 2>/dev/null || stat -f %Lp "$LOGIN") == 600 ]] && [[ ${#PW} -ge 24 ]] && ! grep -rqF -- "$PW" "$T/log" "$T/out" "$UD" "$FAKE_STDIN" "$T/boxes/$ID.json"'
ok "the login lives outside every box-record glob, in a 0700 directory" '[[ ! -e "$T/boxes/$ID.login.json" ]] && [[ $(stat -c %a "$T/boxes/secrets" 2>/dev/null || stat -f %Lp "$T/boxes/secrets") == 700 ]] && ! ls "$T/boxes"/box-*.json | xargs grep -l "\"password\"" >/dev/null 2>&1'
echo '{"email": "stray@example.test", "password": "x"}' > "$T/boxes/box-stray.login.json"
ok "amux box ls skips a file that is not a box record instead of crashing" 'python3 "$BOX" ls > "$T/ls" 2> "$T/ls.err" && grep -q "$ID" "$T/ls" && grep -q "verdict=box_record_skipped file=box-stray.login.json" "$T/ls.err"'
rm -f "$T/boxes/box-stray.login.json"
ok "the hash in user-data checks against that password with door.py's own verifier" 'python3 - "$UD" "$PW" "$HERE/../cloud/desktop/door.py" <<'"'"'PY'"'"'
import importlib.util, re, sys
ud, pw, door = sys.argv[1:4]
h = re.search(r"AMUX_WEB_USERS='"'"'[^:]+:(scrypt\$[^:]+):", open(ud).read())[1]
spec = importlib.util.spec_from_file_location("door", door); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
salt = __import__("base64").b64decode(h.split("$")[1])
assert m.scrypt_hash(pw, salt) == h
PY'
ok "the bootstrap.sh metadata is this checkout's, with AMUX_PRIVATE" 'grep -q "AMUX_PRIVATE" "$T/boxes/$ID.bootstrap.sh" && grep -q "x.ai/cli/install.sh" "$T/boxes/$ID.bootstrap.sh"'
ok "ready is /_door/status over an IAP forward to the box's 443" 'grep -q "step=ready: /_door/status: commit abc1234, dashboard True, update verdict updated" "$T/out" && grep "compute ssh $ID" "$T/log" | grep -q -- "--tunnel-through-iap -- -N -o ExitOnForwardFailure=yes -L 127.0.0.1:[0-9]*:127.0.0.1:443"'
ok "export leaves the workers out" 'grep -q "^export export .* --no-workers --settings-only$" "$FAKE_MOVE" && grep -q "step=import: exported 12 rows .* left out (--no-workers): issues 9, schedules 3, workers 4" "$T/out"'
ok "import goes to the door over the tunnel as the owner, password by env" 'grep -q "^import import .* --to https://localhost:[0-9]* --user owner@example.test --yes$" "$FAKE_MOVE" && grep -q "^import_pw_set=1$" "$FAKE_MOVE" && grep -q "^import_door=.*\"verdict\": \"updated\"" "$FAKE_MOVE"'
ok "no lane identity rides to the box" 'grep -q "^import_lane_token=none session=none$" "$FAKE_MOVE"'
ok "no secret value is in any gcloud argv or the instance metadata" '! grep -qE "sk-SECRET-openai-123|gk-SECRET-google-456" "$T/log" "$UD" "$T/boxes/$ID.bootstrap.sh"'
PAY=$(grep -a "^PAYLOAD = " "$FAKE_STDIN" | head -1 | sed "s/^PAYLOAD = '\(.*\)'$/\1/")
dec() { printf '%s' "$PAY" | python3 -c "import base64,json,sys; d=json.loads(base64.b64decode(sys.stdin.read())); $1"; }
ok "the provider keys the bundle lacks reach the box on stdin, with the loopback bind forced" 'dec "assert d[\"server_env\"][\"OPENAI_API_KEY\"] == \"sk-SECRET-openai-123\" and d[\"server_env\"][\"GOOGLE_API_KEY\"] and d[\"server_env\"][\"AMUX_MAX_CONCURRENT_ACTIVE\"] == \"6\" and d[\"forced\"] == {\"AMUX_RS_BIND\": \"127.0.0.1\"}"'
ok "this Mac's address, rotating OAuth tokens, owner alerts and Mac paths stay here" 'dec "s = d[\"server_env\"]; assert not {\"AMUX_PUBLIC_URL\", \"X_REFRESH_TOKEN_ETHAN\", \"GOOGLE_SA_KEY_FILE\", \"AMUX_OWNER_PHONE\"} & set(s)" && ! grep -aq "xr-DENIED-789" "$FAKE_STDIN"'
ok "settings prefs are copied, state prefs are not" 'dec "assert d[\"prefs\"] == {\"helper_model\": \"sonnet\"}"'
TL=$(python3 -c 'import sys, tarfile; t = tarfile.open(sys.argv[1]); print("\n".join(f"{m.name} {oct(m.mode)}" for m in t.getmembers()))' "$FAKE_STDIN.tgz")
TX() { python3 -c 'import sys, tarfile; print(tarfile.open(sys.argv[1]).extractfile(sys.argv[2]).read().decode())' "$FAKE_STDIN.tgz" "$1"; }
ok "the files the bundle lacks go: scope env, skills, CLAUDE.md, commands, gemini and codex settings" 'for f in .amux/amux.env .amux/env/team.env .amux/skills/s1.md .claude/CLAUDE.md .claude/commands/c.md .gemini/settings.json .codex/config.toml; do grep -q "^$f 0o600$" <<< "$TL" || exit 1; done'
ok "worker env files, Claude settings hooks, codex login and node_modules stay here" '! grep -qE "sessions/|\.claude/settings.json|auth.json|node_modules" <<< "$TL"'
ok "a scope file is filtered by the same deny list" '[[ "$(TX .amux/amux.env)" == *AMUX_GLOBAL_SETTING=g1* && "$(TX .amux/amux.env)" != *gd-DENIED* ]]'
ok "codex gets its model line only, none of this Mac's paths" '[[ "$(TX .codex/config.toml)" == "model = \"gpt-5.5\"" ]]'
ok "every local Claude account is signed in over the box's IAP ssh" 'grep -q "^ARGS=$ID work=a@work.com home=b@home.org$" "$FAKE_ACCT" && grep -q "^SSH_CMD=gcloud --quiet --project=p1 compute ssh $ID --zone=us-east1-b --tunnel-through-iap --command$" "$FAKE_ACCT" && grep -q "^BOX_USER=amux$" "$FAKE_ACCT"'
ok "the sign-in browser runs on the box: Xvfb Chrome, DevTools on the box's loopback" 'grep "^browser-start" "$FAKE_ACCT" | grep -q "xvfb-run" && grep "^browser-start" "$FAKE_ACCT" | grep -q -- "--remote-debugging-address=127.0.0.1"'
ok "claude-accounts.sh drives it through an IAP forward on the same port" 'p=$(sed -n "s/^CDP_PORT=//p" "$FAKE_ACCT"); [[ -n "$p" ]] && grep -q "^forward $p $p$" "$FAKE_ACCT" && grep -q "^CDP={\"Browser\": \"box-chrome\"}$" "$FAKE_ACCT"'
ok "afterwards the browser is stopped and the forward is closed" 'grep -q "^browser-stop$" "$FAKE_ACCT" && grep -q "verdict=box_signin_browser_stopped id=$ID forward=closed" "$T/out" && p=$(sed -n "s/^CDP_PORT=//p" "$FAKE_ACCT") && ! curl -s -m 2 "http://127.0.0.1:$p/json/version" >/dev/null'
ok "the box record keeps what was copied, what was kept here, and the door status" 'python3 -c "import json,sys; s=json.load(open(sys.argv[1])); c=s[\"config\"]; assert \"AMUX_PUBLIC_URL\" in c[\"denied\"] and \"OPENAI_API_KEY\" in c[\"server_env_keys\"] and s[\"door_status\"][\"live_commit\"] == \"abc1234\" and s[\"owner_login\"][\"email\"] == \"owner@example.test\" and \"password\" not in json.dumps(s)" "$T/boxes/$ID.json"'

# 12. Verify on a host box: door status over the tunnel, per-provider status, loopback-only, firewall.
python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "verify passes a correct host box with every host check" '[[ $rc == 0 ]] && grep -q "verdict=box_verified id=$ID ok=True checks=27" "$T/out" && ! grep -q "^FAIL" "$T/out"'
ok "verify reads /_door/status over the tunnel" 'grep -q "^PASS  door ready over the tunnel (/_door/status, the amux.io/start check)  (commit abc1234, dashboard True, update verdict updated)" "$T/out"'
ok "verify names each provider, and grok is not one on a box" '! grep -q "grok" "$T/out" && for p in claude codex gemini; do grep -q "^PASS  $p CLI installed" "$T/out" && grep -q "^PASS  $p signed in as it is here" "$T/out" || exit 1; done'
ok "verify --json reports providers, Claude accounts and the door, measured" 'python3 "$BOX" verify "$ID" --json | python3 -c "import json,sys; d=json.load(sys.stdin); p=d[\"providers\"]; assert p[\"measured\"] and p[\"codex\"][\"how\"] == \"codex_login\" and \"grok\" not in p and p[\"claude_accounts\"] == {\"signed_on_box\": 2, \"local\": 2, \"measured\": True} and d[\"door_status\"][\"verdict\"] == \"updated\""'
FAKE_GEMINI_LOGIN=no python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a provider signed in here but not on the box fails verify by name" '[[ $rc == 1 ]] && grep -q "^FAIL  gemini signed in as it is here  (box: no; here: signed in)" "$T/out"'
FAKE_DOOR_NOT_READY=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a door that is not ready fails verify" '[[ $rc == 1 ]] && grep -q "^FAIL  door ready over the tunnel" "$T/out"'
FAKE_HOST_PUBLIC=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "amux listening off loopback fails verify by name" '[[ $rc == 1 ]] && grep -q "^FAIL  amux listens on loopback only  (0.0.0.0:8824)" "$T/out" && grep -q "^FAIL  nothing but sshd listens off loopback  (0.0.0.0:8824)" "$T/out"'
FAKE_ACCOUNTS_SIGNED=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a missing Claude account fails verify with the count" '[[ $rc == 1 ]] && grep -q "^FAIL  Claude accounts signed in  (1 of 2 local account(s))" "$T/out"'
FAKE_FW_OPEN=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a firewall rule wider than IAP to 22 fails verify and is named" '[[ $rc == 1 ]] && grep -q "^FAIL  firewall: only IAP reaches tcp:22  (1 of 2 ingress rule(s) admit more than IAP to tcp:22: default-allow-internal (10.128.0.0/9 to all:all))" "$T/out"'
FAKE_TAGS=amux-box,http-server python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "an extra network tag fails verify" '[[ $rc == 1 ]] && grep -q "^FAIL  only the box.s network tag  (amux-box,http-server)" "$T/out"'

# 13. A failed step says so in up's output, on the box and in its receipt; provision resumes it.
FAKE_BOOT_FAILED=1 FAKE_DOOR_NOT_READY=1 up_host --check "exit 1"; ID=$(box_id)
ok "a failed first-boot bootstrap exits 5 and names it with the box's log" '[[ $(cat "$T/rc") == 5 ]] && grep -q "WARN verdict=box_step_failed id=$ID step=ready: bootstrap failed on the box: E: Unable to locate package xrdp | BOOTSTRAP_FAILED; resume: amux box provision $ID --only bootstrap" "$T/out" && grep -q "WARN verdict=box_provision_failed id=$ID failed=ready" "$T/out"'
ok "a failed bootstrap stops before import, config and accounts" '! grep -q "^import" "$FAKE_MOVE" && ! grep -q "tar -xzf" "$T/log" && ! grep -q "^ARGS=" "$FAKE_ACCT"'
python3 "$BOX" verify "$ID" --no-ssh > "$T/out" 2>&1 || true
ok "verify reports the unfinished provisioning" 'grep -q "^FAIL  host provisioning completed  (failed: ready)" "$T/out"'
: > "$T/log"; python3 "$BOX" down "$ID" > "$T/out" 2>&1 || true
ok "the receipt carries the failed step" 'tail -1 "$T/boxes/receipts.jsonl" | python3 -c "import json,sys; r=json.load(sys.stdin); assert r[\"host\"][\"failed_steps\"] == [\"ready\"]" && grep -q "Host provisioning failed at: ready" "$T/log"'
FAKE_BOOT_FAILED=1 FAKE_DOOR_NOT_READY=1 up_host --check "exit 1"; ID=$(box_id); : > "$T/log"; : > "$FAKE_STDIN"
python3 "$BOX" provision "$ID" --only bootstrap > "$T/out" 2>&1 && rc=0 || rc=$?
ok "provision --only bootstrap re-runs BOOT with this checkout's bootstrap.sh, then waits for ready" '[[ $rc == 0 ]] && grep -q "step=bootstrap: exit 0" "$T/out" && grep -q "step=ready:" "$T/out" && grep -aq "AMUX_PRIVATE" "$FAKE_STDIN" && grep "cat > /opt/amux/bootstrap.sh" "$T/log" | grep -qF "set -a; . /etc/amux/standalone.env; set +a"'
# The box's login shell reads that command first: a $H or $B it expands is empty by the time root runs it.
sudo_gets() { python3 - "$T/log" <<'PY2'
import re, subprocess, sys
line = [l for l in open(sys.argv[1], errors="replace") if "cat > /opt/amux/bootstrap.sh" in l][-1]
cmd = re.search(r"sudo bash -c .*?BOOTSTRAP_FAILED >>\$L['\"]", line.replace("\\'", "'"))
print(subprocess.run(["bash", "-c", "sudo() { printf '%s' \"$3\"; }; " + cmd[0]], capture_output=True, text=True).stdout)
PY2
}
ok "root on the box gets BOOT exactly as written" '[[ "$(sudo_gets)" == "$BOOT_JS" ]]'
python3 "$BOX" provision "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "amux box provision resumes a failed box to done" '[[ $rc == 0 ]] && grep -q "verdict=box_provisioned id=$ID" "$T/out" && python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"provision\"][\"ok\"]" "$T/boxes/$ID.json"'
python3 "$BOX" provision "$ID" --only accounts > "$T/out" 2>&1 && rc=0 || rc=$?
ok "--only accounts runs just the sign-ins" '[[ $rc == 0 ]] && grep -q "step=accounts" "$T/out" && ! grep -qE "step=(bootstrap|ready|import|config)" "$T/out"'
FAKE_IMPORT_FAIL=1 python3 "$BOX" provision "$ID" --only import > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a refused import fails the step with the CLI's reason" '[[ $rc == 5 ]] && grep -q "step=import: .*import exit 1: amux import: refused the sign-in (HTTP 401)" "$T/out"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true

# 14. --bare keeps the old empty machine; --no-accounts skips the sign-ins.
up_host --bare --check "exit 1"; ID=$(box_id)
export FAKE_SA=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["service_account"])' "$T/boxes/$ID.json")
ok "--bare makes no ssh call and provisions nothing" '[[ $(cat "$T/rc") == 0 ]] && ! grep -q "compute ssh" "$T/log" && grep -q "host: bare" "$T/out"'
ok "a bare box boots Debian" 'grep -q "image=projects/debian-cloud/global/images/family/debian-12" "$T/log"'
python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a bare box verifies without host checks" '[[ $rc == 0 ]] && grep -q "checks=15" "$T/out" && ! grep -q "CLI installed" "$T/out"'
: > "$T/log"; up_host --no-accounts --check "exit 1"
ok "a host box boots Ubuntu 24.04, which bootstrap.sh is written for" 'grep -q "image=projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64" "$T/log" && ! grep -q "debian-12" "$T/log"'
ok "--no-accounts provisions without sign-ins" '[[ $(cat "$T/rc") == 0 ]] && ! grep -q "^ARGS=" "$FAKE_ACCT" && grep -q "step=accounts: skipped (--no-accounts)" "$T/out"'
ok "--include-key copies a denied key on purpose" 'up_host --include-key AMUX_OWNER_PHONE --no-accounts --check "exit 1"; PAY=$(grep -a "^PAYLOAD = " "$FAKE_STDIN" | head -1 | sed "s/^PAYLOAD = '"'"'\(.*\)'"'"'$/\1/"); dec "assert d[\"server_env\"][\"AMUX_OWNER_PHONE\"]"'
ok "bootstrap.sh, update.sh and claude-accounts.sh parse" 'bash -n "$HERE/../cloud/desktop/bootstrap.sh" && bash -n "$HERE/../cloud/desktop/update.sh" && bash -n "$HERE/../cloud/desktop/claude-accounts.sh"'
ok "bootstrap.sh has no separate box mode: a box is a standalone server with AMUX_PRIVATE" '! grep -q "AMUX_BOX_MODE" "$HERE/../cloud/desktop/bootstrap.sh" "$HERE/amux-box.py" && grep -q "tls internal" "$HERE/../cloud/desktop/bootstrap.sh"'
ok "amux export --no-workers drops worker declarations and their work" 'python3 "$HERE/test-amux-export-no-workers.py" "$HERE/../amux"'
ok "amux import names amux's own refusal, and a wrong password as one" 'python3 "$HERE/test-amux-import-401.py" "$HERE/../amux"'
ok "a folder larger than Modal's buffer reaches a Modal box whole" 'python3 "$HERE/test-box-modal-stdin.py" 2>/dev/null'

# 15. Security review, 2026-12-14. The config copy is an allowlist: model-provider keys and amux
#     behaviour settings go; any other credential stays unless --include-key names it.
echo RUNNING > "$T/state"; up_host --no-accounts --check "exit 1"; ID=$(box_id)
PAY=$(grep -a "^PAYLOAD = " "$FAKE_STDIN" | head -1 | sed "s/^PAYLOAD = '\(.*\)'$/\1/")
ok "allowlisted keys reach the box: provider keys, provider settings, amux settings" 'dec "s = d[\"server_env\"]; assert s[\"OPENAI_API_KEY\"] and s[\"GOOGLE_API_KEY\"] and s[\"XAI_API_KEY\"] and s[\"GOOGLE_CLOUD_PROJECT\"] == \"vx-proj\" and s[\"AMUX_MAX_CONCURRENT_ACTIVE\"] == \"6\""'
ok "no secret-named or off-list key reaches the box payload" 'dec "s = d[\"server_env\"]; bad = {\"HCLOUD_TOKEN\", \"CLOUDFLARE_API_TOKEN\", \"NETSUITE_LOGIN_PASSWORD\", \"AMUX_GODMODE_PASSWORD\", \"AMUX_MIXPEEK_OPS_TOKEN\", \"AMUX_QA_EMAIL\", \"AMUX_SOCIAL_GCLOUD_ACCOUNT\", \"SOME_TOOL_SETTING\", \"AMUX_BOX_CAP_CHECK\"} & set(s); assert not bad, bad; assert \"hc-SECRET\" not in json.dumps(d)"'
ok "the box record names every key kept here, with the reason" 'python3 -c "import json,sys; c=json.load(open(sys.argv[1]))[\"config\"][\"denied\"]; assert c[\"HCLOUD_TOKEN\"].startswith(\"credential-shaped name\") and c[\"SOME_TOOL_SETTING\"].startswith(\"not on the box allowlist\") and c[\"AMUX_QA_EMAIL\"].startswith(\"names a person\")" "$T/boxes/$ID.json"'
TL=$(python3 -c 'import sys, tarfile; t = tarfile.open(sys.argv[1]); print("\n".join(m.name for m in t.getmembers()))' "$FAKE_STDIN.tgz")
ok "a copied folder never carries a file whose name or content looks like a credential" '! grep -qE "skills/s/(\.env|creds\.md|deploy\.pem)$" <<< "$TL" && grep -q "skills/s/SKILL.md$" <<< "$TL"'
ok "a scope file keeps only allowlisted keys" '[[ "$(TX .amux/env/team.env)" == *AMUX_GROUP_SETTING=t1* && "$(TX .amux/env/team.env)" != *GROUP_TOOL_TOKEN* ]]'
up_host --no-accounts --include-key HCLOUD_TOKEN --check "exit 1"
PAY=$(grep -a "^PAYLOAD = " "$FAKE_STDIN" | head -1 | sed "s/^PAYLOAD = '\(.*\)'$/\1/")
ok "--include-key copies one named key and no other" 'dec "s = d[\"server_env\"]; assert s[\"HCLOUD_TOKEN\"] == \"hc-SECRET-1\" and \"CLOUDFLARE_API_TOKEN\" not in s"'

# The move bundle: settings-type rows only by default; CRM, calendar and journal on --with-data.
ok "a box gets the bundle with --settings-only: no CRM, calendar or journal" 'grep -q "^export export .* --no-workers --settings-only$" "$FAKE_MOVE"'
up_host --no-accounts --with-data --check "exit 1"
ok "--with-data moves the data rows too" 'grep -q "^export export .* --no-workers$" "$FAKE_MOVE"'

# Project roles: an allowlist, and never a role that reaches the whole project or its identities.
for role in owner editor viewer iam.serviceAccountTokenCreator iam.serviceAccountUser resourcemanager.projectIamAdmin storage.admin secretmanager.secretAccessor compute.instanceAdmin.v1 container.developer; do
  up --grant "role:$role" --check "exit 1"
  ok "--grant role:$role is refused before anything is made" '[[ $(cat "$T/rc") != 0 ]] && grep -q "grant role:roles/$role refused" "$T/out" && ! grep -qE "service-accounts create|instances create" "$T/log"'
done
up --grant role:logging.logWriter --check "exit 1"
ok "an allowlisted role is granted" '[[ $(cat "$T/rc") == 0 ]] && grep -q "projects add-iam-policy-binding p1 .*--role=roles/logging.logWriter" "$T/log"'
AMUX_BOX_ROLE_ALLOW=container.developer up --grant role:container.developer --check "exit 1"
ok "AMUX_BOX_ROLE_ALLOW adds a role" '[[ $(cat "$T/rc") == 0 ]]'
AMUX_BOX_ROLE_ALLOW=iam.serviceAccountTokenCreator up --grant role:iam.serviceAccountTokenCreator --check "exit 1"
ok "AMUX_BOX_ROLE_ALLOW cannot add a role that reaches the project's identities" '[[ $(cat "$T/rc") != 0 ]]'

# Tailscale: the one-time key goes over the IAP SSH session's stdin, never metadata or argv.
: > "$T/log"; : > "$FAKE_STDIN"
python3 - "$BOX" > "$T/out" 2>&1 <<'PY' && echo 0 > "$T/rc" || echo $? > "$T/rc"
import importlib.util, sys
spec = importlib.util.spec_from_file_location("box", sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
m.tailscale_key = lambda ttl, name: "tskey-fake-SECRET-777"
sys.exit(m.main(["up", "--goal", "ts", "--check", "exit 1", "--bare", "--owner", "bench-lane"]))
PY
ID=$(box_id)
ok "the tailscale key is in no gcloud argv and no metadata file" '! grep -q "tskey-fake-SECRET-777" "$T/log" && ! grep -rq "tskey-fake-SECRET-777" "$T/boxes" && ! grep -q "amux-box-ts-key" "$T/log"'
ok "the tailscale key goes to the box on the IAP session's stdin and the box joins" 'grep -aq "tskey-fake-SECRET-777" "$FAKE_STDIN" && grep -q "verdict=box_tailscale_joined id=$ID" "$T/out" && python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"transport\"] == \"tailscale\"" "$T/boxes/$ID.json"'
ok "the startup script reads no tailscale key" '! grep -q "ts-key\|TS_KEY" "$T/boxes/$ID.startup.sh"'

# 15. Local folders, repos and pull (owner, 2026-12-14: "I have tons of files locally").
SRC="$T/src"; mkdir -p "$SRC/data"; git -C "$SRC" init -q
printf 'hello\n' > "$SRC/data/a.txt"; printf 'API_TOKEN=abcdefghijklmnopqrstuv\n' > "$SRC/notes.txt"
printf 'x\n' > "$SRC/.env"; printf 'ignored\n' > "$SRC/skip.log"; printf '*.log\n' > "$SRC/.gitignore"
rm -f "$FAKE_STDIN.tgz"
up_host --no-accounts --dir "$SRC:work/src" --check "exit 1"; ID=$(box_id)
LIST=$(tar -tzf "$FAKE_STDIN.tgz" 2>/dev/null | sort | tr '\n' ' ')
ok "a small folder goes over the tunnel into ~/work/src" 'grep -q "method=tunnel" "$T/out" && grep -q "work/src" "$T/log" && [[ "$LIST" == *data/a.txt* ]]'
ok "git-ignored and credential-shaped files stay here" '[[ "$LIST" != *skip.log* && "$LIST" != *.env* && "$LIST" != *notes.txt* ]] && grep -qE "skipped_secret=[1-9]" "$T/out"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true
AMUX_BOX_TUNNEL_MAX_MB=0 up_host --no-accounts --dir "$SRC" --check "exit 1"; ID=$(box_id)
ok "a folder over the tunnel limit goes through a bucket only this box reads, deleted after" 'grep -q "method=bucket" "$T/out" && grep -q "storage buckets create gs://amux-box-xfer-$ID" "$T/log" && grep -q "add-iam-policy-binding gs://amux-box-xfer-$ID .*objectViewer" "$T/log" && grep -q "storage rm -r gs://amux-box-xfer-$ID" "$T/log" && tar -tzf "$T/bucket.tgz" | grep -q data/a.txt'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true
printf '#!/bin/sh\necho fake-repo-token-value\n' > "$T/bin/fake-mint"; chmod +x "$T/bin/fake-mint"
AMUX_BOX_GITHUB_TOKEN_CMD="$T/bin/fake-mint" up_host --no-accounts --repo mixpeek/amux:code/amux --check "exit 1"; ID=$(box_id)
ok "a repo token travels on stdin only, never argv" '! grep -q "fake-repo-token-value" "$T/log" "$T/out" && grep -q "AMUX_BOX_CLONE\|python3 -" "$T/log"'
ok "a bad --repo or --dir destination is refused" '! python3 "$BOX" provision "$ID" --only files --repo "not a repo" >/dev/null 2>&1 && ! python3 "$BOX" provision "$ID" --only files --dir "$SRC:../escape" >/dev/null 2>&1'
mkdir -p "$T/boxhome/out"; printf 'result\n' > "$T/boxhome/out/r.txt"
python3 "$BOX" pull "$ID" out --dest "$T/pulled" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "pull brings a box path back" '[[ $rc == 0 ]] && [[ -f "$T/pulled/out/r.txt" ]] && grep -q verdict=box_pulled "$T/out"'
python3 "$BOX" pull "$ID" out --dest "$T/pulled" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "pull never writes over an existing folder without --force" '[[ $rc != 0 ]] && grep -q "exists" "$T/out"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true

# 16. One secret and one repo (owner via mxp-tailspin, 2026-12-14).
n_before=$(ls "$T"/boxes/box-*.json 2>/dev/null | wc -l)
FAKE_NO_SECRET=1 up_host --no-accounts --grant secret:nope --check "exit 1"
ok "a refused secret leaves no box record behind (review F1/F2)" '[[ $(ls "$T"/boxes/box-*.json 2>/dev/null | wc -l) == "$n_before" ]]'
ok "a secret that does not exist is refused before anything is made" '[[ $(cat "$T/rc") != 0 ]] && grep -q "no such secret" "$T/out" && ! grep -q "instances create\|service-accounts create" "$T/log"'
AMUX_BOX_GITHUB_TOKEN_CMD="$T/bin/fake-mint" up_host --no-accounts --grant secret:s1 --grant secret:s2@other-proj --grant github:mixpeek/mixpeek:push --check "exit 1"; ID=$(box_id)
ok "secret grants bind secretAccessor on each named secret only" 'grep -q "secrets add-iam-policy-binding projects/p1/secrets/s1 .*roles/secretmanager.secretAccessor" "$T/log" && grep -q "secrets add-iam-policy-binding projects/other-proj/secrets/s2" "$T/log" && ! grep -q "projects add-iam-policy-binding.*secretmanager" "$T/log"'
ok "the github token reaches the box on stdin, never argv, metadata or output" '! grep -q "fake-repo-token-value" "$T/log" "$T/out" "$T/boxes/$ID.json" && grep -q "verdict=box_step_ok .*step=github: mixpeek/mixpeek push token on the box" "$T/out"'
ok "a github grant is not a cloud IAM binding" '! grep -q "iam-policy-binding.*github" "$T/log"'
: > "$T/log"; python3 "$BOX" down "$ID" > "$T/out" 2>&1 || true
ok "every ending removes the secret bindings" 'grep -q "secrets remove-iam-policy-binding projects/p1/secrets/s1" "$T/log" && grep -q "secrets remove-iam-policy-binding projects/other-proj/secrets/s2" "$T/log"'
ok "the receipt lists the grants and no token" 'tail -1 "$T/boxes/receipts.jsonl" | grep -q "secret:s1" && tail -1 "$T/boxes/receipts.jsonl" | grep -q "github:mixpeek/mixpeek:push" && ! grep -q fake-repo-token-value "$T/boxes/receipts.jsonl"'
ok "a malformed secret or github grant is refused" '! python3 "$BOX" up --goal g --grant "secret:bad name" --dry-run >/dev/null 2>&1 && ! python3 "$BOX" up --goal g --grant github:nope:admin --dry-run >/dev/null 2>&1'

# 17. A dedicated provisioner account, acted as (owner, 2026-12-14); grok stays off boxes.
AMUX_BOX_IMPERSONATE=prov@p1.iam.gserviceaccount.com up --check "exit 1"; ID=$(box_id)
ok "every gcloud call acts as the provisioner when AMUX_BOX_IMPERSONATE is set" 'grep "instances create" "$T/log" | grep -q -- "--impersonate-service-account=prov@p1.iam.gserviceaccount.com"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true
up_host --no-accounts --check "exit 1"; ID=$(box_id)
ok "a host box is told to skip grok" 'grep -rq "AMUX_SKIP_GROK=1" "$T/boxes/$ID.user-data" 2>/dev/null || grep -aq "AMUX_SKIP_GROK=1" "$T/log" "$FAKE_STDIN"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true

# 18. Modal as the cloud (owner, 2026-12-14): the same box life on a Modal Sandbox.
cat > "$T/bin/fake-modal-python" <<'MEOF'
#!/usr/bin/env bash
shift   # the helper's path
echo "modal $*" >> "$FAKE_LOG"
case "$1" in
  create) [[ -n "${FAKE_MODAL_CREATE_FAIL:-}" ]] && { cat > /dev/null; echo "modal: no capacity in this region" >&2; exit 1; }
          cat > "$T_MODAL/create.json"; echo running > "$T_MODAL/state"
          echo '{"sandbox_id": "sb-fake1", "url": "https://fake.modal.host", "image_id": "im-fake", "image_reused": true}' ;;
  exec)   shift 3; cat >> "$T_MODAL/stdin"; echo "exec: $*" >> "$FAKE_LOG"; echo ok ;;
  status) [[ "$(cat "$T_MODAL/state" 2>/dev/null)" == running ]] && echo '{"running": true, "returncode": null}' || echo '{"running": false, "returncode": 137}' ;;
  terminate) echo stopped > "$T_MODAL/state"; echo '{"terminated": "sb-fake1"}' ;;
esac
MEOF
chmod +x "$T/bin/fake-modal-python"; export T_MODAL="$T/modal"; mkdir -p "$T_MODAL"
: > "$T/log"; AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" up --provider modal --goal "modal e2e" --check "exit 1" --ttl 1h --size s --owner bench-lane --grant github:mixpeek/amux:read > "$T/out" 2>&1 || true
ID=$(sed -n 's/.*verdict=box_up id=\([^ ]*\).*/\1/p' "$T/out" | head -1)
ok "a Modal box is created as a sandbox with the TTL, idle stop and size" '[[ -n "$ID" ]] && grep -q "provider=modal sandbox=sb-fake1" "$T/out" && python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d[\"ttl_s\"]==3600 and d[\"cpu\"]==2 and d[\"idle_s\"]==1800" "$T_MODAL/create.json"'
ok "the owner password reaches Modal only as its scrypt hash" 'PW=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))[\"password\"])" "$T/boxes/secrets/$ID.login"); grep -q "scrypt\\$" "$T_MODAL/create.json" && ! grep -qF -- "$PW" "$T_MODAL/create.json" "$T/log"'
ok "no gcloud call is made for a Modal box" '! grep -q "^gcloud" "$T/log"'
: > "$T/log"; FAKE_MODAL_CREATE_FAIL=1 AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" up --provider modal --goal "will not start" --check "exit 1" --ttl 1h --owner bench-lane > "$T/out" 2>&1 || true
ok "a Modal box that cannot be created puts its task card back to todo with why (review F1)" 'grep -q "box_create_failed" "$T/out" && grep -aq "api PATCH /api/board/AMUX-77 .*could not be created.*\"status\": \"todo\"" "$T/log"'
ok "Google Cloud grants are refused on Modal before anything is made" '! AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" up --provider modal --goal g --grant bucket:b1:read --owner bench-lane >/dev/null 2>&1'
AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" verify "$ID" --no-ssh > "$T/out" 2>&1 && rc=0 || rc=$?
ok "a Modal box records the Box tab's way in: the loopback relay to its address" 'python3 -c "import json,sys; d=json.load(open(sys.argv[1])); t=d[\"ui_tunnel\"]; assert \"ui-relay \"+d[\"id\"]+\" {port}\" in t and t.startswith(\"exec python3 \"), t" "$T/boxes/$ID.json"'
ok "verify reads a Modal box without Google Cloud checks (review F2)" '! grep -q Traceback "$T/out" && grep -q "PASS  sandbox running" "$T/out" && grep -q "verdict=box_verified id=$ID" "$T/out" && ! grep -q "service account" "$T/out"'
echo running > "$T_MODAL/state"; : > "$T/log"
AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" down "$ID" > "$T/out" 2>&1 || true
ok "ending a Modal box terminates the sandbox and checks it is gone" 'grep -q "modal terminate sb-fake1" "$T/log" && grep -q "modal status sb-fake1" "$T/log" && grep -q "verdict=box_deleted" "$T/out" && [[ "$(cat "$T_MODAL/state")" == stopped ]]'
python3 - "$T/boxes/$ID.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1])); r = d["receipt"]
r.update(started=1000, ended=1720, hours=0.2, why="goal_met", cleanup_errors=["modal sandbox still running"])
d["state"] = "cleanup_incomplete"; json.dump(d, open(sys.argv[1], "w"))
PY
AMUX_BOX_MODAL_PYTHON="$T/bin/fake-modal-python" python3 "$BOX" down "$ID" > "$T/out" 2>&1 || true
ok "finishing a cleanup later keeps when and why the box ended" 'python3 -c "import json,sys; r=json.load(open(sys.argv[1]))[\"receipt\"]; assert (r[\"ended\"], r[\"hours\"], r[\"why\"], r[\"cleanup_errors\"]) == (1720, 0.2, \"goal_met\", []), r" "$T/boxes/$ID.json"'

# 19. The box works its goal by itself (owner, 2026-12-14: "issue amux box and then forget about it").
unset AMUX_BOX_MODAL_PYTHON
up_host --no-accounts --check "exit 1"; GID=$(box_id)
ok "a goal box switches needs-you and the guards off on itself" 'grep -q "step=switches: AMUX_NEEDS_YOU=0 and AMUX_GUARDS=0" "$T/out" && grep -aq "AMUX_NEEDS_YOU=0 AMUX_GUARDS=0" "$T/log"'
ok "the goal worker is registered, started and briefed on the box" 'grep -aq "amux register goal" "$T/log" && grep -aq "amux start goal --detach" "$T/log" && grep -aq "You are the only worker on an amux box" "$FAKE_STDIN" && grep -q "step=worker: codex worker" "$T/out"'
python3 "$BOX" down "$GID" >/dev/null 2>&1 || true
FAKE_CLAUDE_OUT=1 up_host --no-accounts --agent claude --check "exit 1"; CID=$(box_id)
ok "a Claude worker on a signed-out box fails the step and names the sign-in" 'grep -q "box_step_failed id=$CID step=worker: Claude is not signed in on the box" "$T/out" && grep -q "verdict=box_claude_signed_out" "$T/out" && grep -aq CLAUDE_SIGNED_OUT "$T/log"'
: > "$T/log"; python3 "$BOX" provision "$CID" --only worker > "$T/out" 2>&1 || true
ok "--only worker starts just the goal worker" 'grep -aq "amux start goal --detach" "$T/log" && ! grep -q "step=import" "$T/out" && grep -q "step=worker: claude worker" "$T/out"'
python3 "$BOX" down "$CID" >/dev/null 2>&1 || true
FAKE_NO_WORKER=1 up_host --no-accounts --check "exit 1"; NID=$(box_id)
ok "a worker that did not start fails the worker step, with what the box said" 'grep -q "step=worker" "$T/out" && grep -q "box_step_failed id=$NID step=worker" "$T/out" && grep -q NO_WORKER "$T/out"'
python3 "$BOX" down "$NID" >/dev/null 2>&1 || true
up_host --no-accounts --no-worker --check "exit 1"
ok "--no-worker starts no worker" '! grep -aq "amux register goal" "$T/log" && ! grep -q "step=worker" "$T/out"'
ID=$(box_id); : > "$T/log"
python3 "$BOX" send "$ID" goal "please also update the README" > "$T/out" 2>&1 || true
ok "amux box send reaches the box's worker through amux send there" 'grep -q "verdict=box_message_sent id=$ID to=goal" "$T/out" && grep -aq "amux send goal --stdin" "$T/log" && grep -aq "please also update the README" "$FAKE_STDIN"'
python3 "$BOX" down "$ID" >/dev/null 2>&1 || true

# 20. An installed CLI (amux-box.py alone, as make install-cli ships it) still runs the Modal helper.
mkdir -p "$T/installed/scripts" && cp "$BOX" "$T/installed/scripts/amux-box.py"
python3 - "$T/installed/scripts/amux-box.py" "$(cd "$(dirname "$BOX")/.." && pwd)" > "$T/out" 2>&1 <<'PY' && rc=0 || rc=$?
import importlib.util, os, subprocess, sys
os.environ["AMUX_BOX_REPO"] = sys.argv[2]
spec = importlib.util.spec_from_file_location("installed_box", sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
h = m.modal_helper()
root = os.path.dirname(os.path.dirname(h))
want = m.repo_bytes("scripts/amux-box-modal.py")   # origin/main when the checkout has it, else the file
print("helper", h, "same_as_main", open(h, "rb").read() == want,
      "entry", os.path.exists(os.path.join(root, "cloud/modal/box-entry.sh")), "door", os.path.exists(os.path.join(root, "cloud/desktop/door.py")))
PY
ok "an installed amux-box.py runs the committed Modal helper with box-entry.sh and door.py beside it" '[[ $rc == 0 ]] && grep -q "same_as_main True entry True door True" "$T/out"'

# 21. Every box names its responsible worker and a task (owner, 2026-12-15).
up_host --no-accounts --no-worker --check "exit 1"; TID=$(box_id)
ok "a box files a doing card on its owner's board and records it" 'grep -q "verdict=box_task id=$TID owner=bench-lane task=AMUX-77 (filed)" "$T/out" && grep -aq "api POST /api/board .*\"status\": \"doing\".*\"session\": \"bench-lane\"" "$T/log" && python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d[\"task\"][\"id\"]==\"AMUX-77\" and d[\"labels\"][\"task\"]==\"amux-77\"" "$T/boxes/$TID.json"'
: > "$T/log"; python3 "$BOX" down "$TID" > "$T/out" 2>&1 || true
ok "its receipt is appended to that card when it ends" 'grep -aq "api PATCH /api/board/AMUX-77 .*desc_append.*ended" "$T/log" && grep -q "verdict=box_task_updated id=$TID task=AMUX-77" "$T/out"'
FAKE_NO_BOARD=1 up_host --no-accounts --no-worker --check "exit 1"; NB=$(box_id)
ok "a worker with no board gets the reason recorded and the box still starts" 'grep -q "box_task_missing id=$NB owner=bench-lane: no card filed: the board answered 403" "$T/out" && [[ $(cat "$T/rc") == 0 ]]'
python3 "$BOX" down "$NB" >/dev/null 2>&1 || true
up_host --no-accounts --no-worker --check "exit 1" --task AMUX-404; NT=$(box_id)
ok "--task naming a card that does not exist says so" 'grep -q "box_task_missing id=$NT.*--task AMUX-404: the board answered 404" "$T/out"'
python3 "$BOX" down "$NT" >/dev/null 2>&1 || true

# 22. The Box tab's relay into a Modal box ends with the box (it outlived a dashboard Stop, 2026-12-15).
RB="box-bench-lane-relay1"
python3 -c "import json,sys; json.dump({'id': sys.argv[1], 'owner': 'bench-lane', 'state': 'running', 'provider': 'modal', 'url': 'https://example.invalid'}, open(sys.argv[2], 'w'))" "$RB" "$T/boxes/$RB.json"
RP=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
AMUX_BOX_RELAY_WATCH_S=1 python3 "$BOX" ui-relay "$RB" "$RP" > "$T/relay.out" 2>&1 & RPID=$!
sleep 2; python3 -c "import json,sys; p=sys.argv[1]; d=json.load(open(p)); d['state']='deleted'; json.dump(d, open(p,'w'))" "$T/boxes/$RB.json"
for _ in 1 2 3 4 5 6; do kill -0 $RPID 2>/dev/null || break; sleep 1; done
ok "the relay ends once its box is no longer running" '! kill -0 $RPID 2>/dev/null && grep -q "verdict=box_ui_relay_ended id=$RB state=deleted" "$T/relay.out"'
kill $RPID 2>/dev/null || true

# The error a refused create leaves (2026-12-22: the record read "... failed: WARNING").
python3 - "$BOX" > "$T/out" <<'PYEOF'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("box_err", sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
W = "WARNING: This command is using service account impersonation. All API calls will be executed as [p@x].\n"
print("deny=" + m.gcloud_error(W + "ERROR: (gcloud.compute.instances.create) Required 'compute.instances.create' permission for 'projects/x'"))
print("other=" + m.gcloud_error(W + "ERROR: (gcloud.compute.instances.create) Quota 'CPUS' exceeded"))
print("plain=" + m.gcloud_error("something else\n  broke"))
import os
os.environ["AMUX_BOX_IMPERSONATE"] = "prov@p.iam.gserviceaccount.com"
g = m.Gcloud(); g.project, g.account = "proj-x", "ops@p.iam.gserviceaccount.com"
print("who=" + g.identity())
PYEOF
ok "a refused create names the permission, not the impersonation warning" 'grep -q "^deny=(a role is missing, or an IAM deny policy.*compute.instances.create" "$T/out" && ! grep -q "WARNING" "$T/out"'
ok "another refusal is shown as gcloud said it" 'grep -q "^other=ERROR: .*Quota .CPUS. exceeded" "$T/out"'
ok "a refusal names the account it ran as and the project" 'grep -q "^who=\[ran impersonating prov@p.iam.gserviceaccount.com from ops@p.iam.gserviceaccount.com in project proj-x" "$T/out"'
ok "an error with no ERROR line is kept whole" 'grep -q "^plain=something else broke$" "$T/out"'

[[ $fail == 0 ]] && echo "PASS $n checks (amux box: cap refusal, isolation, expiry, grants, reaper, teardown, receipts, host provisioning, config allowlist, settings-only bundle, role allowlist, tailscale key off metadata, provider verify)"
exit $fail
