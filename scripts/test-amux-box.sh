#!/usr/bin/env bash
# amux box against a fake gcloud, curl and amux on PATH: every cloud and amux call is
# recorded, so each case asserts what was created, what was refused and what teardown removed.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BOX="$HERE/amux-box.py"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/boxes"
fail=0; n=0
ok() { n=$((n + 1)); if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; fail=1; fi; }

cat > "$T/bin/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "gcloud $*" >> "$FAKE_LOG"
case "$*" in
  *"machine-types describe"*) echo '{"guestCpus": 8, "memoryMb": 32768}' ;;
  *"auth print-access-token"*) echo tok ;;
  *"instances describe"*)
    st=$(cat "$FAKE_STATE" 2>/dev/null)
    [[ "$st" == missing ]] && { echo "NOT_FOUND" >&2; exit 1; }
    python3 -c 'import datetime as d, json, os, sys; n = d.datetime.now(d.timezone.utc)
nic = {"accessConfigs": [{"natIP": "34.1.2.3"}]} if os.environ.get("FAKE_PUBLIC_IP") else {}
print(json.dumps({"status": sys.argv[1], "lastStartTimestamp": (n - d.timedelta(hours=2)).isoformat(), "lastStopTimestamp": n.isoformat(),
  "networkInterfaces": [nic], "scheduling": {"maxRunDuration": {"seconds": "14400"}, "instanceTerminationAction": "DELETE", "provisioningModel": "SPOT"},
  "metadata": {"items": [{"key": "enable-oslogin", "value": "TRUE"}, {"key": "block-project-ssh-keys", "value": "TRUE"}]},
  "serviceAccounts": [{"email": os.environ.get("FAKE_SA", "")}], "labels": {"owner": "bench-lane", "end-date": "x", "amux-box": "x"}}))' "$st" ;;
  *"get-iam-policy"*) python3 -c 'import json, os; m = "serviceAccount:" + os.environ.get("FAKE_SA", "")
print(json.dumps({"bindings": [{"role": "roles/storage.objectViewer", "members": [m]}, {"role": "roles/artifactregistry.writer", "members": [m]}]}))' ;;
  *"compute ssh"*) echo idle_watchdog=ok; echo external_ip=none; echo static_keys=none ;;
  *"instances create"*) [[ -n "${FAKE_CREATE_FAIL:-}" ]] && { echo "quota exceeded" >&2; exit 1; } ;;
esac
exit 0
EOF
cat > "$T/bin/amux" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  send) echo "amux send $2 $(cat)" >> "$FAKE_LOG" ;;
  box) [[ "$2" == _api ]] || exit 9
       echo "api $3 $4 $(cat)" >> "$FAKE_LOG"
       if [[ "$3" == POST ]]; then printf '{"id":"SCHED-9"}\n201'; else printf '{}\n200'; fi ;;
esac
EOF
chmod +x "$T/bin/"*
export PATH="$T/bin:$PATH" FAKE_LOG="$T/log" FAKE_STATE="$T/state" AMUX_BOX_DIR="$T/boxes"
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
           "Hyperdisk Balanced Capacity in South Carolina": 0.09}, open(sys.argv[1], "w"))
EOF
up() { : > "$T/log"; python3 "$BOX" up --goal "run the bench, then stop" --ttl 4h --size m --grant bucket:b1:read --grant registry:us-east1/r1:push --owner bench-lane "$@" > "$T/out" 2>&1 && echo 0 > "$T/rc" || echo $? > "$T/rc"; }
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
ok "verify passes every check on a correct box" '[[ $rc == 0 ]] && grep -q "verdict=box_verified id=$ID ok=True checks=13" "$T/out" && ! grep -q "^FAIL" "$T/out"'
FAKE_PUBLIC_IP=1 python3 "$BOX" verify "$ID" > "$T/out" 2>&1 && rc=0 || rc=$?
ok "verify fails a box with a public IP and names it" '[[ $rc == 1 ]] && grep -q "^FAIL  no public IP  (34.1.2.3)" "$T/out"'
ok "verify --json carries measured and the checks" 'python3 "$BOX" verify "$ID" --json | python3 -c "import json,sys; d=json.load(sys.stdin); assert d[\"measured\"] and d[\"n_considered\"] == 13 and d[\"ok\"]"'
ok "reap records what it saw" 'python3 "$BOX" reap "$ID" >/dev/null; python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"last_seen\"][\"status\"] == \"RUNNING\"" "$T/boxes/$ID.json"'

# 8. A project role is removed from the box's own project, whatever the reaper's environment says.
echo RUNNING > "$T/state"; up --grant role:viewer --check "exit 0"; ID=$(box_id); : > "$T/log"
env -u AMUX_BOX_PROJECT python3 "$BOX" reap "$ID" > "$T/out" 2>&1 || true
ok "a role grant is removed from the saved project when the reaper has no AMUX_BOX_PROJECT" 'grep -q "projects remove-iam-policy-binding p1 .*roles/viewer" "$T/log" && grep -q verdict=box_deleted "$T/out"'

# 9. A failed create removes what was already made.
FAKE_CREATE_FAIL=1 up
ok "a failed create exits 1 and undoes the account and grants" '[[ $(cat "$T/rc") == 1 ]] && grep -q "verdict=box_create_failed" "$T/out" && grep -q "service-accounts delete" "$T/log" && [[ $(grep -c "remove-iam-policy-binding" "$T/log") == 2 ]]'

# 10. A command reaches the box as ONE remote command line on both transports (the dashboard sends bash -lc "<cmd>").
printf '#!/bin/bash\nfor a in "$@"; do echo "ARG<$a>"; done > "$FAKE_LOG.ts"\n' > "$T/bin/tailscale"; chmod +x "$T/bin/tailscale"
python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["transport"]="tailscale"; json.dump(d,open(p,"w"))' "$T/boxes/$ID.json"
python3 "$BOX" ssh "$ID" bash -lc 'uptime; df -h /' > "$T/out" 2>&1 || true
ok "tailscale ssh gets the command as one quoted argument" '[[ $(grep -c ARG "$FAKE_LOG.ts") == 3 ]] && grep -qF "ARG<bash -lc '"'"'uptime; df -h /'"'"'>" "$FAKE_LOG.ts"'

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

[[ $fail == 0 ]] && echo "PASS $n checks (amux box: cap refusal, isolation, expiry, grants, reaper, teardown, receipts)"
exit $fail
