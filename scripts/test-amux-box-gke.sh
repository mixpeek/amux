#!/usr/bin/env bash
# amux box --provider gke against a fake kubectl on PATH: every kubectl call is recorded with its
# stdin, so each case asserts what the Job holds, what was created, what was refused, and the order
# of the calls. No cluster is reached.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BOX="$HERE/amux-box.py"
for v in $(env | sed -n 's/^\(AMUX_BOX_[A-Z0-9_]*\)=.*/\1/p'); do unset "$v"; done
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/boxes" "$T/home"
fail=0; n=0
ok() { n=$((n + 1)); if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; tail -n 6 "$T/out" 2>/dev/null | sed "s/^/      | /"; fail=1; fi; }

cat > "$T/bin/kubectl" <<'EOF'
#!/usr/bin/env bash
echo "kubectl $*" >> "$FAKE_LOG"
case "$*" in
  *"get namespace"*)
    [[ -n "${FAKE_NS_MISSING:-}" ]] && { echo 'Error from server (NotFound): namespaces "team-a" not found' >&2; exit 1; }
    echo "namespace/team-a" ;;
  *"auth can-i"*) echo "${FAKE_CAN_I:-yes}" ;;
  *"get serviceaccount"*)
    [[ -n "${FAKE_SA_MISSING:-}" ]] && { echo 'Error from server (NotFound): serviceaccounts "runner" not found' >&2; exit 1; }
    echo "serviceaccount/runner" ;;
  *"get secret"*)
    [[ "$*" == *" -o"* ]] && { echo "a Secret was read with -o" >> "$FAKE_LOG.violations"; }
    echo "NAME TYPE DATA AGE" ;;
  *"get nodes"*) cat "${FAKE_NODES:-/dev/null}" ;;
  *"get jobs"*) cat "$FAKE_JOBS" ;;
  *"get job "*)
    [[ -f "$FAKE_JOB" ]] || { echo 'Error from server (NotFound): jobs.batch not found' >&2; exit 1; }
    if [[ "$*" == *"-o json"* ]]; then cat "$FAKE_JOB"; else echo "job.batch/x"; fi ;;
  *"get pods"*) echo '{"items": [{"spec": {"nodeName": "gpu-node-1"}, "status": {"phase": "Running"}}]}' ;;
  *"create -f -"*) cat > "$FAKE_STDIN"; python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); json.dump({"metadata": d["metadata"], "spec": d["spec"], "status": {"active": 1}}, open(sys.argv[2], "w")); print("job.batch/" + d["metadata"]["name"] + " created")' "$FAKE_STDIN" "$FAKE_JOB" ;;
  *"delete job"*"--dry-run=server"*) echo "job.batch/$(sed -E 's/.*delete job ([^ ]+).*/\1/' <<< "$*")" ;;
  *"delete job"*) rm -f "$FAKE_JOB"; echo "job.batch deleted" ;;
  *" exec "*"tar -cf -"*) COPYFILE_DISABLE=1 tar -cf - -C "$FAKE_ROOT" -- $(sed -E 's/.* -- tar -cf - -C \/ -- //' <<< "$*") ;;
  *" exec "*) cat > "$FAKE_STDIN" 2>/dev/null || true; echo "ran" ;;
  *) echo "fake kubectl: unhandled $*" >&2; exit 9 ;;
esac
EOF
chmod +x "$T/bin/kubectl"
export PATH="$T/bin:$PATH" FAKE_LOG="$T/log" FAKE_STDIN="$T/stdin" FAKE_JOB="$T/job.json" FAKE_JOBS="$T/jobs.json" FAKE_ROOT="$T/root"
export AMUX_BOX_DIR="$T/boxes" AMUX_HOME="$T/home" AMUX_SESSION="bench-lane" AMUX_BOX_SCOPE=0
gke_in() { python3 "$BOX" "$@" > "$T/out" 2> "$T/err" && echo 0 > "$T/rc" || echo $? > "$T/rc"; cat "$T/err" >> "$T/out"; }
gke() { gke_in "$@" < /dev/null; }
calls() { grep -c "$1" "$T/log" 2>/dev/null || true; }
cat > "$T/nodes.json" <<'EOF'
{"items": [{"metadata": {"name": "gpu-node-1"}, "spec": {"taints": [{"key": "dedicated", "value": "gpu", "effect": "NoSchedule"}]},
            "status": {"allocatable": {"nvidia.com/gpu": "1"}}}]}
EOF
UP=(up train-1 --provider gke --context gke_p1_us-east1_c1 --namespace team-a --image registry.example/img:1
    --cpu 8 --memory 32 --gpu 1 --node-selector cloud.google.com/gke-nodepool=gpu-l4 --toleration dedicated=gpu:NoSchedule
    --toleration spot:NoExecute --service-account runner --env-from-secret hf-token --label team=vision
    --ttl 2h --keep-finished 30m --delete-after 2099-01-31 --pull-allow /scratch/out)

# 1. The manifest.
: > "$T/log"; gke "${UP[@]}" --dry-run
python3 - "$T/out" > "$T/render" 2>&1 <<'PY' || true
import json, sys
text = open(sys.argv[1]).read()
d = json.loads(text[:text.rindex("}") + 1])
s, pod = d["spec"], d["spec"]["template"]["spec"]
c = pod["containers"][0]
labels = d["metadata"]["labels"]
checks = {
    "kind": d["kind"] == "Job" and d["apiVersion"] == "batch/v1" and d["metadata"]["namespace"] == "team-a",
    "gpu_limit": c["resources"]["limits"]["nvidia.com/gpu"] == "1" and "nvidia.com/gpu" not in c["resources"]["requests"],
    "cpu_memory": c["resources"]["requests"] == {"cpu": "8", "memory": "32Gi"},
    "tolerations": pod["tolerations"] == [{"key": "dedicated", "operator": "Equal", "value": "gpu", "effect": "NoSchedule"},
                                          {"key": "spot", "operator": "Exists", "effect": "NoExecute"}],
    "selector": pod["nodeSelector"] == {"cloud.google.com/gke-nodepool": "gpu-l4"},
    "labels": labels == {"team": "vision", "amux.io/box": "box-train-1", "amux.io/owner": "bench-lane", "amux.io/delete-after": "2099-01-31"}
              and d["spec"]["template"]["metadata"]["labels"] == labels,
    "service_account": pod["serviceAccountName"] == "runner",
    "deadline": s["activeDeadlineSeconds"] == 7200,
    "ttl": s["ttlSecondsAfterFinished"] == 1800,
    "never_retried": s["backoffLimit"] == 0 and pod["restartPolicy"] == "Never",
    "scratch": pod["volumes"] == [{"name": "scratch", "emptyDir": {}}] and c["volumeMounts"] == [{"name": "scratch", "mountPath": "/scratch"}],
    "secret_by_name": c["envFrom"] == [{"secretRef": {"name": "hf-token"}}],
    "entry": c["command"] == ["sleep", "infinity"],
}
for k, v in checks.items():
    print(k, v)
PY
for c in kind gpu_limit cpu_memory tolerations selector labels service_account deadline ttl never_retried scratch secret_by_name entry; do
  ok "the Job's $c is as asked" 'grep -q "^'"$c"' True$" "$T/render"'
done

# 2. A dry run reaches no cluster and leaves no record.
ok "--dry-run makes no kubectl call and writes no box record" '[[ $(cat "$T/rc") == 0 && ! -s "$T/log" && -z "$(ls "$T/boxes")" ]] && grep -q "nothing was created" "$T/out"'

# 3. A missing namespace, service account or node stops it before anything is made.
: > "$T/log"; FAKE_NS_MISSING=1 gke "${UP[@]}"
ok "a missing namespace is refused, named, and nothing is created" '[[ $(cat "$T/rc") == 3 ]] && grep -q "namespace team-a does not exist in context gke_p1_us-east1_c1" "$T/out" && grep -q "never creates a namespace" "$T/out" && [[ $(calls "create -f") == 0 && ! -e "$T/boxes/box-train-1.json" ]]'
: > "$T/log"; FAKE_SA_MISSING=1 gke "${UP[@]}"
ok "a missing service account is refused and nothing is created" '[[ $(cat "$T/rc") == 3 ]] && grep -q "service account runner does not exist in namespace team-a" "$T/out" && [[ $(calls "create -f") == 0 ]]'
: > "$T/log"; echo '{"items": []}' > "$T/none.json"; FAKE_NODES="$T/none.json" PATH="$T/bin:/usr/bin:/bin" gke "${UP[@]}"
ok "no matching node and an unreadable pool is refused, saying which" '[[ $(cat "$T/rc") == 3 ]] && grep -q "no node matches cloud.google.com/gke-nodepool=gpu-l4, and whether a pool can scale up for it could not be read" "$T/out" && [[ $(calls "create -f") == 0 ]]'
: > "$T/log"; sed 's/"dedicated"/"reserved"/' "$T/nodes.json" > "$T/tainted.json"; FAKE_NODES="$T/tainted.json" gke "${UP[@]}"
ok "a node whose taint has no toleration is refused, naming the taint" '[[ $(cat "$T/rc") == 3 ]] && grep -q "taint reserved=gpu:NoSchedule has no --toleration" "$T/out" && [[ $(calls "create -f") == 0 ]]'

# 4. The mutation gate: this command runs it. A gate that refuses, or is missing, stops the create,
#    and --gate-ack cannot pass it.
printf '#!/bin/sh\necho "gate saw $*" >> "%s/gate.calls"\n[ -f "%s/gate.open" ]\n' "$T" "$T" > "$T/gate.sh"; chmod +x "$T/gate.sh"
cat > "$T/gke.json" <<EOF
{"mutation_gate_cmd": "$T/gate.sh {context} {namespace} {what}", "mutation_gate_namespaces": ["team-*"],
 "prices": {"cpu_hour": 0.03, "memory_gib_hour": 0.004, "gpu_hour": {"default": 0.7}}}
EOF
: > "$T/log"; : > "$T/gate.calls"; FAKE_NODES="$T/nodes.json" gke "${UP[@]}" --config "$T/gke.json" --gate-ack
ok "a gate that refuses stops the create, and --gate-ack does not pass it" "[[ \$(cat \"\$T/rc\") == 4 ]] && grep -q 'its gate refused (exit 1)' \"\$T/out\" && grep -qF \"gate saw gke_p1_us-east1_c1 team-a amux box up box-train-1\" \"\$T/gate.calls\" && [[ \$(calls 'create -f') == 0 ]]"
sed "s#$T/gate.sh#$T/absent-gate.sh#" "$T/gke.json" > "$T/gke-absent.json"
: > "$T/log"; FAKE_NODES="$T/nodes.json" gke "${UP[@]}" --config "$T/gke-absent.json" --gate-ack
ok "a configured gate that is not on the machine is a refusal" '[[ $(cat "$T/rc") == 4 ]] && grep -q "its gate is not on this machine" "$T/out" && [[ $(calls "create -f") == 0 ]]'
: > "$T/gate.open"

# 5. up creates the Job from stdin, and no Secret is read with -o.
: > "$T/log"; FAKE_NODES="$T/nodes.json" gke "${UP[@]}" --config "$T/gke.json"
ok "up creates the Job once, manifest on stdin, after the gate it ran passed" '[[ $(cat "$T/rc") == 0 ]] && grep -q "verdict=box_up id=box-train-1 owner=bench-lane provider=gke" "$T/out" && [[ $(calls "create -f -") == 1 ]] && python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"kind\"]==\"Job\"" "$FAKE_STDIN"'
ok "the Secret is looked up by name with default output only" 'grep -q "get secret hf-token$" "$T/log" && [[ ! -e "$T/log.violations" ]]'
ok "the price is printed as an estimate" 'grep -q "cost: about 1.068 USD/h" "$T/out" && grep -q "This is an estimate" "$T/out"'
ok "the record is one the Boxes tab reads" 'python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d[\"provider\"]==\"gke\" and d[\"state\"]==\"running\" and all(k in d for k in (\"id\",\"created\",\"expires\",\"machine\",\"owner\",\"goal\"))" "$T/boxes/box-train-1.json"'
python3 "$BOX" ls > "$T/out" 2>&1 < /dev/null
ok "amux box ls shows it beside other boxes" 'grep -q "^box-train-1 .*running.*owner=bench-lane" "$T/out"'

# 6. send and ssh go through kubectl exec; verify checks the Job.
: > "$T/log"; echo "payload" | gke_in send train-1 --stdin -- sh -c 'cat > /scratch/in.txt'
ok "send runs the command by kubectl exec with stdin passed in" '[[ $(cat "$T/rc") == 0 ]] && grep -q "exec -i job/box-train-1 -c box -- sh -c cat > /scratch/in.txt" "$T/log" && grep -q payload "$FAKE_STDIN"'
: > "$T/log"; gke ssh box-train-1 -- bash -lc 'nvidia-smi'
ok "ssh with a command is kubectl exec in the box's context and namespace" 'grep -q "kubectl --context gke_p1_us-east1_c1 -n team-a exec .*job/box-train-1 -c box -- bash -lc nvidia-smi" "$T/log"'
gke verify train-1
ok "verify passes on a Job with its labels, deadline and a running pod" '[[ $(cat "$T/rc") == 0 ]] && grep -q "verdict=box_verified id=box-train-1 provider=gke" "$T/out"'
gke provision train-1
ok "provision says it is not supported for gke" '[[ $(cat "$T/rc") == 2 ]] && grep -q "not supported for gke" "$T/out"'

# 7. pull takes an allowlist and refuses anything outside it.
mkdir -p "$T/root/scratch/out/sub" "$T/root/etc"; echo result > "$T/root/scratch/out/sub/a.txt"; echo no > "$T/root/etc/passwd"
ln -s /etc/passwd "$T/root/scratch/out/link"
: > "$T/log"; gke pull train-1 /etc/passwd --dest "$T/pulled"
ok "pull refuses a path outside the allowlist without touching the box" '[[ $(cat "$T/rc") == 3 ]] && grep -q "/etc/passwd is outside the allowlist (/scratch/out)" "$T/out" && [[ $(calls " exec ") == 0 ]]'
: > "$T/log"; gke pull train-1 /scratch/out/../../etc/passwd --dest "$T/pulled"
ok "pull refuses a path that climbs out with .." '[[ $(cat "$T/rc") != 0 ]] && [[ $(calls " exec ") == 0 ]]'
python3 -c "import json,sys; p=sys.argv[1]; d=json.load(open(p)); d['pull_allow']=[]; json.dump(d, open(p,'w'))" "$T/boxes/box-train-1.json"
: > "$T/log"; gke pull train-1 /scratch/out --dest "$T/pulled"
ok "pull with no allowlist reads nothing" '[[ $(cat "$T/rc") != 0 ]] && grep -q "pull needs an allowlist" "$T/out" && [[ $(calls " exec ") == 0 ]]'
: > "$T/log"; gke pull train-1 /scratch/out --allow /scratch/out --dest "$T/pulled"
ok "pull brings an allowlisted folder back and leaves links on the box" '[[ $(cat "$T/rc") == 0 ]] && [[ $(cat "$T/pulled/scratch/out/sub/a.txt") == result ]] && [[ ! -e "$T/pulled/scratch/out/link" ]] && grep -q "files=1 .*skipped=1" "$T/out"'

# 8. down: the gate, then the server's preview and the delete as two calls, in that order.
rm -f "$T/gate.open"
: > "$T/log"; gke down train-1 --config "$T/gke.json" --gate-ack
ok "down in a guarded namespace is refused while its gate refuses" '[[ $(cat "$T/rc") == 4 ]] && [[ $(calls "delete") == 0 ]] && [[ -f "$FAKE_JOB" ]]'
: > "$T/log"; gke down train-1 --dry-run
ok "down --dry-run runs the server preview only" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls "delete job") == 1 ]] && grep -q "delete job box-train-1 --dry-run=server -o name" "$T/log" && [[ -f "$FAKE_JOB" ]]'
: > "$T/gate.open"
: > "$T/log"; gke down train-1 --config "$T/gke.json" --why "test over"
ok "down previews on the server, then deletes, as two kubectl calls in that order" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls "delete job") == 2 ]] && [[ "$(grep "delete job" "$T/log" | sed -n 1p)" == *"--dry-run=server -o name" ]] && [[ "$(grep "delete job" "$T/log" | sed -n 2p)" == *"delete job box-train-1 --wait=false" ]] && [[ ! -f "$FAKE_JOB" ]]'
ok "down writes a receipt with an estimated price and marks the box deleted" 'grep -q "\"id\": \"box-train-1\".*\"why\": \"test over\".*\"provider\": \"gke\"" "$T/boxes/receipts.jsonl" && python3 -c "import json,sys; assert json.load(open(sys.argv[1]))[\"state\"]==\"deleted\"" "$T/boxes/box-train-1.json"'
python3 "$BOX" receipts > "$T/out" 2>&1 < /dev/null
ok "amux box receipts lists it" 'grep -q "^box-train-1 .*test over" "$T/out"'

# 9. reap deletes only boxes past their delete-after, and only this worker's unless asked.
cat > "$FAKE_JOBS" <<'EOF'
{"items": [
 {"metadata": {"name": "box-old", "creationTimestamp": "2020-01-01T00:00:00Z", "labels": {"amux.io/box": "box-old", "amux.io/owner": "bench-lane", "amux.io/delete-after": "2020-01-02"}}, "status": {}},
 {"metadata": {"name": "box-theirs", "creationTimestamp": "2020-01-01T00:00:00Z", "labels": {"amux.io/box": "box-theirs", "amux.io/owner": "other-lane", "amux.io/delete-after": "2020-01-02"}}, "status": {}},
 {"metadata": {"name": "box-new", "creationTimestamp": "2020-01-01T00:00:00Z", "labels": {"amux.io/box": "box-new", "amux.io/owner": "bench-lane", "amux.io/delete-after": "2099-01-01"}}, "status": {"active": 1}}]}
EOF
: > "$T/log"; gke ls --provider gke --context ctx-a --namespace team-a
ok "ls --provider gke lists the cluster's Jobs by label" 'grep -q "get jobs -l amux.io/box -o json" "$T/log" && grep -q "^box-old .*delete_after=2020-01-02 (past)" "$T/out" && grep -q "^box-new .*active" "$T/out"'
: > "$T/log"; gke reap --provider gke --context ctx-a --namespace team-a
ok "reap deletes this worker's box past its delete-after, previewed first, and no other" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls "delete job box-old") == 2 && $(calls "delete job box-theirs") == 0 && $(calls "delete job box-new") == 0 ]] && grep -q "verdict=box_reaped namespace=team-a due=1 failed=0" "$T/out"'

# 10. quote says what it is.
gke quote --provider gke --config "$T/gke.json" --cpu 8 --memory 32Gi --gpu 1 --ttl 2h
ok "quote prints an hourly estimate from the config's prices" '[[ $(cat "$T/rc") == 0 ]] && grep -q "about 1.068 USD/h, at most about 2.14 USD over 2 h. This is an estimate" "$T/out"'
gke quote --provider gke --cpu 8 --memory 32Gi
ok "quote with no prices says unmeasured, never 0 USD" '[[ $(cat "$T/rc") == 1 ]] && grep -q "cost: unmeasured (no prices in the gke config" "$T/out"'

echo
echo "$n cases, $([[ $fail == 0 ]] && echo "all passed" || echo "FAILURES")"
exit $fail
