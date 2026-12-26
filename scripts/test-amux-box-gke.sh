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
  *"auth whoami"*) echo "${FAKE_WHOAMI:-system:admin}" ;;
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
  *"create -f -"*) cat > "$FAKE_STDIN"; python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); json.dump({"metadata": d["metadata"], "spec": d["spec"], "status": {"active": 1, "ready": 1, "startTime": "2020-01-01T00:00:00Z"}}, open(sys.argv[2], "w")); print("job.batch/" + d["metadata"]["name"] + " created")' "$FAKE_STDIN" "$FAKE_JOB" ;;
  *"delete job"*"--dry-run=server"*) echo "job.batch/$(sed -E 's/.*delete job ([^ ]+).*/\1/' <<< "$*")" ;;
  *"delete job"*) rm -f "$FAKE_JOB"; echo "job.batch deleted" ;;
  *" logs "*) echo "a line of the log" ;;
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
ok "amux box ls shows it beside other boxes, with its state and age read from the cluster" 'grep -q "^box-train-1 .*Running.*owner=bench-lane.* age=[0-9]*d" "$T/out"'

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
ok "down in a guarded namespace is refused while its gate refuses" '[[ $(cat "$T/rc") == 4 ]] && [[ $(calls " delete job ") == 0 ]] && [[ -f "$FAKE_JOB" ]]'
: > "$T/log"; gke down train-1 --dry-run
ok "down --dry-run runs the server preview only" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls " delete job ") == 1 ]] && grep -q "delete job box-train-1 --dry-run=server -o name" "$T/log" && [[ -f "$FAKE_JOB" ]]'
: > "$T/gate.open"
: > "$T/log"; gke down train-1 --config "$T/gke.json" --why "test over"
ok "down previews on the server, then deletes, as two kubectl calls in that order" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls " delete job ") == 2 ]] && [[ "$(grep " delete job " "$T/log" | sed -n 1p)" == *"--dry-run=server -o name" ]] && [[ "$(grep " delete job " "$T/log" | sed -n 2p)" == *"delete job box-train-1 --wait=false" ]] && [[ ! -f "$FAKE_JOB" ]]'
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
ok "ls --provider gke lists the cluster's Jobs by label" 'grep -q "get jobs -l amux.io/box -o json" "$T/log" && grep -q "^box-old .*delete_after=2020-01-02 (past)" "$T/out" && grep -q "^box-new .*Active .*age=" "$T/out" && grep -q "^box-old .*Pending" "$T/out"'
: > "$T/log"; gke reap --provider gke --context ctx-a --namespace team-a
ok "reap deletes this worker's box past its delete-after, previewed first, and no other" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls " delete job box-old") == 2 && $(calls " delete job box-theirs") == 0 && $(calls " delete job box-new") == 0 ]] && grep -q "verdict=box_reaped namespace=team-a due=1 failed=0" "$T/out"'

# 10. quote says what it is.
gke quote --provider gke --config "$T/gke.json" --cpu 8 --memory 32Gi --gpu 1 --ttl 2h
ok "quote prints an hourly estimate from the config's prices" '[[ $(cat "$T/rc") == 0 ]] && grep -q "about 1.068 USD/h, at most about 2.14 USD over 2 h. This is an estimate" "$T/out"'
gke quote --provider gke --cpu 8 --memory 32Gi
ok "quote with no prices says unmeasured, never 0 USD" '[[ $(cat "$T/rc") == 1 ]] && grep -q "cost: unmeasured (no prices in the gke config" "$T/out"'

# 11. A named target: the Job holds what the cluster's admission rules ask of a pod. The example in
#     docs/design/examples is the target; only its gate is pointed at this test's own script.
EX="$HERE/../docs/design/examples/amux-box-gke-target.json"
python3 - "$EX" "$T/gate.sh" > "$T/targets.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
d["targets"]["research-a"]["mutation_gate_cmd"] = sys.argv[2] + " {context} {namespace} {what}"
print(json.dumps(d))
PY
TN=(--provider gke --config "$T/targets.json" --target research-a)
TG=("${TN[@]}" --label example.com/build=0123abc)
: > "$T/log"; gke up smoke-1 "${TG[@]}" --args smoke --delete-after 2099-01-31 --dry-run
python3 - "$T/out" > "$T/render" 2>&1 <<'PY' || true
import json, sys
text = open(sys.argv[1]).read()
d = json.loads(text[:text.rindex("\n}") + 2])
pod = d["spec"]["template"]["spec"]
c = pod["containers"][0]
tol = pod["tolerations"]
env = {e["name"]: e["value"] for e in c["env"]}
image = "us-east1-docker.pkg.dev/my-project/research/runner@sha256:" + "0" * 64
checks = {
    "namespace": d["metadata"]["namespace"] == "research-a",
    "service_account": pod["serviceAccountName"] == "research-a-job",
    "pool_selector": pod["nodeSelector"] == {"cloud.google.com/gke-nodepool": "research-a-gpu"},
    "gpu_toleration": {"key": "nvidia.com/gpu", "operator": "Equal", "value": "present", "effect": "NoSchedule"} in tol,
    "tenant_toleration": {"key": "example.com/tenant", "operator": "Equal", "value": "team-a", "effect": "NoSchedule"} in tol,
    "research_toleration": {"key": "example.com/research", "operator": "Equal", "value": "research-a", "effect": "NoSchedule"} in tol and len(tol) == 3,
    "gpu_limit": c["resources"]["limits"]["nvidia.com/gpu"] == "1",
    "cpu_memory_requests_and_limits": all(c["resources"][x].get(y) for x in ("requests", "limits") for y in ("cpu", "memory")),
    "host_aliases": pod["hostAliases"] == [{"ip": "199.36.153.8", "hostnames": ["storage.googleapis.com"]},
                                           {"ip": "169.254.169.254", "hostnames": ["metadata.google.internal"]}],
    "token_not_mounted": pod["automountServiceAccountToken"] is False,
    "labels": all(m["labels"].get("example.com/owner") == "research-lane" and m["labels"].get("example.com/cost-center") == "team-a"
                  for m in (d["metadata"], d["spec"]["template"]["metadata"])),
    "image_by_digest": c["image"] == image and c["imagePullPolicy"] == "IfNotPresent",
    "args_not_sleep": c.get("args") == ["smoke"] and "command" not in c and "workingDir" not in c,
    "env_filled": env["RUN_NAME"] == "smoke-1" and env["IMAGE_DIGEST"] == image and env["RESULTS"].endswith("/results/smoke-1"),
    "shm_and_scratch": {"name": "shm", "emptyDir": {"medium": "Memory", "sizeLimit": "2Gi"}} in pod["volumes"]
                       and {"name": "scratch", "emptyDir": {"sizeLimit": "10Gi"}} in pod["volumes"]
                       and {"name": "shm", "mountPath": "/dev/shm"} in c["volumeMounts"],
    "security_context": c["securityContext"] == {"allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}},
    "one_completion": d["spec"]["completions"] == 1 and d["spec"]["backoffLimit"] == 0,
    "service_links_off": pod["enableServiceLinks"] is False and pod["terminationGracePeriodSeconds"] == 60
                         and pod["dnsConfig"] == {"options": [{"name": "timeout", "value": "1"}, {"name": "attempts", "value": "1"}]},
}
for k, v in checks.items():
    print(k, v)
PY
for c in namespace service_account pool_selector gpu_toleration tenant_toleration research_toleration gpu_limit cpu_memory_requests_and_limits \
         host_aliases token_not_mounted labels image_by_digest args_not_sleep env_filled shm_and_scratch security_context one_completion service_links_off; do
  ok "a Job from the example target: $c" 'grep -q "^'"$c"' True$" "$T/render"'
done
ok "a target's dry run makes no kubectl call" '[[ $(cat "$T/rc") == 0 && ! -s "$T/log" ]]'

# 12. A flag wins over the target.
gke up smoke-1 "${TG[@]}" --delete-after 2099-01-31 --dry-run --cpu 2 --memory 6Gi --cpu-limit 4 --memory-limit 8Gi \
    --service-account other-job --host-alias 10.0.0.9=a.example,b.example --automount-token true --pod-label stage=smoke \
    --command python3 --command /app/run.py --working-dir /work --run-as-user 1000 --env RESULTS=gs://elsewhere/x --image-pull-policy Always
python3 - "$T/out" > "$T/render" 2>&1 <<'PY' || true
import json, sys
text = open(sys.argv[1]).read()
d = json.loads(text[:text.rindex("\n}") + 2])
pod = d["spec"]["template"]["spec"]; c = pod["containers"][0]
r = c["resources"]
print("override", r["requests"]["cpu"] == "2" and r["requests"]["memory"] == "6Gi" and r["limits"]["cpu"] == "4" and r["limits"]["memory"] == "8Gi"
      and pod["serviceAccountName"] == "other-job" and pod["hostAliases"] == [{"ip": "10.0.0.9", "hostnames": ["a.example", "b.example"]}]
      and pod["automountServiceAccountToken"] is True and d["spec"]["template"]["metadata"]["labels"]["stage"] == "smoke"
      and "stage" not in d["metadata"]["labels"] and c["command"] == ["python3", "/app/run.py"] and c["workingDir"] == "/work"
      and pod["securityContext"] == {"runAsUser": 1000, "runAsNonRoot": True} and c["imagePullPolicy"] == "Always"
      and {e["name"]: e["value"] for e in c["env"]}["RESULTS"] == "gs://elsewhere/x"
      and pod["nodeSelector"] == {"cloud.google.com/gke-nodepool": "research-a-gpu"})
PY
ok "a flag wins over the target, and what no flag names stays the target's" 'grep -q "^override True$" "$T/render"'
gke up smoke-1 "${TG[@]}" --dry-run --env HF_TOKEN=abc
ok "--env refuses a name that reads like a credential" '[[ $(cat "$T/rc") == 2 ]] && grep -q "reads like a credential" "$T/out"'
gke up smoke-1 "${TG[@]}" --dry-run --image registry.example/img:latest
ok "a target that takes images by digest refuses a tag" '[[ $(cat "$T/rc") == 2 ]] && grep -q "takes an image by digest" "$T/out"'
gke up smoke-1 --provider gke --config "$T/targets.json" --target nowhere --dry-run
ok "an unknown target is refused, naming the ones there are" '[[ $(cat "$T/rc") == 2 ]] && grep -q "no target nowhere .*targets: research-a" "$T/out"'
gke targets --config "$T/targets.json"
ok "amux box targets lists the target with what it pins" 'grep -q "^research-a .*namespace=research-a .*pool=research-a-gpu .*starts_as=team-a:starter .*node_usd_hour=0.85" "$T/out"'
gke ls --targets --config "$T/targets.json"
ok "ls --targets lists them too" 'grep -q "^research-a " "$T/out"'
gke quote --provider gke --config "$T/targets.json" --target research-a --ttl 2h
ok "a target's node price is the estimate" 'grep -q "about 0.850 USD/h, at most about 1.70 USD over 2 h. This is an estimate (one whole node of the pool" "$T/out"'

# 13. Who may start it. A caller the target does not name is refused before anything is made.
cat > "$T/nodes-a.json" <<'EOF'
{"items": [{"metadata": {"name": "gpu-a-1"}, "spec": {"taints": [{"key": "nvidia.com/gpu", "value": "present", "effect": "NoSchedule"},
  {"key": "example.com/tenant", "value": "team-a", "effect": "NoSchedule"}, {"key": "example.com/research", "value": "research-a", "effect": "NoSchedule"}]},
  "status": {"allocatable": {"nvidia.com/gpu": "1"}}}]}
EOF
rm -f "$FAKE_JOB"
: > "$T/log"; : > "$T/gate.calls"; FAKE_NODES="$T/nodes-a.json" gke up smoke-1 "${TG[@]}" --args smoke --delete-after 2099-01-31
ok "a caller the target does not name is refused, and nothing is created" '[[ $(cat "$T/rc") == 3 ]] && [[ $(calls "create -f") == 0 ]] && [[ ! -s "$T/gate.calls" ]] && [[ ! -e "$T/boxes/box-smoke-1.json" ]] && grep -q "Nothing was created" "$T/out"'
ok "the refusal names the caller, the identity the target expects, and who must start it" 'grep -q "you are:            system:admin (amux worker bench-lane)" "$T/out" && grep -q "the target expects: team-a:starter (target research-a); workers that may act as it: team-a-lane" "$T/out" && grep -q "The run must be started by team-a:starter" "$T/out" && grep -q "amux box request" "$T/out"'
ok "a caller the target does not name never acts as its identity" '! grep -q -- "--as " "$T/log" && grep -q "verdict=box_gke_identity_refused" "$T/out"'
: > "$T/log"; FAKE_CAN_I=no FAKE_NODES="$T/nodes.json" gke "${UP[@]}"
ok "a caller with no right to create Jobs is refused with who it is, and nothing is created" '[[ $(cat "$T/rc") == 3 ]] && grep -q "you are:            system:admin" "$T/out" && grep -q "kubectl auth can-i create jobs.batch: no" "$T/out" && [[ $(calls "create -f") == 0 ]]'
: > "$T/log"; FAKE_CAN_I=no AMUX_SESSION=team-a-lane FAKE_NODES="$T/nodes-a.json" gke up smoke-1 "${TG[@]}" --args smoke --owner bench-lane
ok "a starter the cluster refuses is stopped the same way" '[[ $(cat "$T/rc") == 3 ]] && grep -q "you are:            team-a:starter (amux worker team-a-lane) through kubectl --as" "$T/out" && [[ $(calls "create -f") == 0 ]]'

# 14. request: the Job and its start command in a folder, and nothing else.
printf 'gs://my-research-results/staged/models/_FILES.json  %064d\n# a comment\n%s\n' 7 "$T/nodes-a.json" > "$T/inputs.txt"
RQ=(request smoke-1 "${TG[@]}" --args smoke --cpu 2 --memory 6Gi --ttl 25m --delete-after 2099-01-31 --goal "one GPU smoke run"
    --input-list "$T/inputs.txt" --expect-output gs://my-research-results/results/smoke-1/smoke.json --out "$T/req")
: > "$T/log"; gke "${RQ[@]}"
ok "request writes the folder and creates nothing" '[[ $(cat "$T/rc") == 0 ]] && [[ -s "$T/req/job.json" && -s "$T/req/request.json" && -s "$T/req/START.md" ]] && [[ ! -s "$T/log" ]] && [[ ! -e "$T/boxes/box-smoke-1.json" ]] && grep -q "created=nothing" "$T/out"'
cat > "$T/check_request.py" <<'PY'
import hashlib, json, sys
root, local = sys.argv[1], sys.argv[2]
r = json.load(open(root + "/request.json"))
assert r["manifest_sha256"] == hashlib.sha256(open(root + "/job.json", "rb").read()).hexdigest()
assert r["image_digest"] == "sha256:" + "0" * 64 and r["start_identity"] == "team-a:starter"
assert r["inputs"][0] == {"name": "gs://my-research-results/staged/models/_FILES.json", "sha256": "0" * 63 + "7", "sha256_from": "given"}
assert r["inputs"][1]["sha256"] == hashlib.sha256(open(local, "rb").read()).hexdigest() and r["inputs"][1]["sha256_from"] == "hashed here"
assert r["expected_outputs"] == ["gs://my-research-results/results/smoke-1/smoke.json"]
assert r["start"]["kubectl"][:7] == ["kubectl", "--context", "gke_my-project_us-east1_my-cluster", "--as", "team-a:starter", "-n", "research-a"]
assert r["node_pool"] == {"name": "research-a-gpu", "project": "my-project", "location": "us-east1", "cluster": "my-cluster"}
assert r["checks"] is None
PY
ok "the request holds the manifest hash, image digest, inputs with sha256, outputs and the start command" 'python3 "$T/check_request.py" "$T/req" "$T/nodes-a.json" 2>> "$T/out"'
ok "START.md says who starts it, how, and how to see the pool back at zero" 'grep -q "team-a:starter" "$T/req/START.md" && grep -q "amux box up --provider gke --from-request" "$T/req/START.md" && grep -q -- "--as team-a:starter -n research-a create --dry-run=server" "$T/req/START.md" && grep -q "amux box verify smoke-1 --pool --target research-a" "$T/req/START.md" && grep -q "gcloud container node-pools describe research-a-gpu" "$T/req/START.md" && grep -q "amux box results smoke-1 --from gs://my-research-results/results/smoke-1/smoke.json" "$T/req/START.md"'
: > "$T/log"; gke "${RQ[@]}" --check
ok "request --check adds reads only" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls "create -f") == 0 && $(calls " delete job ") == 0 ]] && [[ $(calls "^kubectl ") == 3 ]] && grep -q "\"caller_may_start\": false" "$T/req/request.json" && grep -q "the requester may not start it" "$T/req/START.md"'

# 15. The identity the target names starts exactly the Job in the folder, acting as it.
: > "$T/log"; : > "$T/gate.calls"; AMUX_SESSION=team-a-lane FAKE_NODES="$T/nodes-a.json" gke up --provider gke --from-request "$T/req"
ok "up --from-request, by a starter, creates that exact Job as the target's identity after the gate" '[[ $(cat "$T/rc") == 0 ]] && grep -q "kubectl --context gke_my-project_us-east1_my-cluster --as team-a:starter -n research-a create -f -" "$T/log" && grep -q "gate saw gke_my-project_us-east1_my-cluster research-a amux box up box-smoke-1" "$T/gate.calls" && python3 -c "import json,sys; assert json.load(open(sys.argv[1]))==json.load(open(sys.argv[2]))" "$FAKE_STDIN" "$T/req/job.json" && grep -q "as=team-a:starter" "$T/out"'
cp -R "$T/req" "$T/req-edited"; sed -i.bak 's/"smoke"/"other"/' "$T/req-edited/job.json"
: > "$T/log"; AMUX_SESSION=team-a-lane gke up --provider gke --from-request "$T/req-edited"
ok "a request whose job.json was changed is refused" '[[ $(cat "$T/rc") == 3 ]] && grep -q "is not the file this request was written with" "$T/out" && [[ ! -s "$T/log" ]]'

# 16. ls, logs, verify and results for a finished Job, from the target alone (another worker's view:
#     it has no record of the box).
mv "$T/boxes/box-smoke-1.json" "$T/box-smoke-1.record"
python3 - "$FAKE_JOB" "$FAKE_JOBS" <<'PY'
import json, sys
j = json.load(open(sys.argv[1]))
j["metadata"]["creationTimestamp"] = "2020-01-01T00:00:00Z"
j["status"] = {"succeeded": 1, "startTime": "2020-01-01T00:00:00Z", "completionTime": "2020-01-01T00:10:00Z",
               "conditions": [{"type": "Complete", "status": "True"}]}
json.dump(j, open(sys.argv[1], "w")); json.dump({"items": [j]}, open(sys.argv[2], "w"))
PY
: > "$T/log"; gke ls "${TN[@]}"
ok "ls --target shows the finished Job as Succeeded with its age" 'grep -q "^box-smoke-1 .*Succeeded .*age=[0-9]*d" "$T/out" && ! grep -q -- "--as " "$T/log"'
: > "$T/log"; gke logs smoke-1 --target research-a --config "$T/targets.json" --tail 5
ok "logs reads the pod log of the Job with kubectl logs" 'grep -q "kubectl --context gke_my-project_us-east1_my-cluster -n research-a logs job/box-smoke-1 -c box --tail=5" "$T/log" && grep -q "a line of the log" "$T/out"'
mkdir -p "$T/gbin"
cat > "$T/gbin/gcloud" <<'EOF'
#!/usr/bin/env bash
echo "gcloud $*" >> "$FAKE_LOG"
case "$*" in
  "storage cp --recursive "*) src="$4"; mkdir -p "$5/$(basename "$src")"; echo '{"ok": true}' > "$5/$(basename "$src")/smoke.json" ;;
  "container node-pools describe "*) echo '{"autoscaling": {"enabled": true, "maxNodeCount": 1}, "instanceGroupUrls": ["https://www.googleapis.com/compute/v1/projects/my-project/zones/us-east1-b/instanceGroupManagers/gke-a-grp"]}' ;;
  "compute instance-groups managed describe "*) echo "{\"targetSize\": ${FAKE_GROUP_SIZE:-0}}" ;;
  *) echo "fake gcloud: unhandled $*" >&2; exit 9 ;;
esac
EOF
chmod +x "$T/gbin/gcloud"
RT=(--target research-a --config "$T/targets.json")
: > "$T/log"; PATH="$T/gbin:$PATH" gke results smoke-1 --from gs://my-research-results/staged/models "${RT[@]}" --dest "$T/res"
ok "results refuses a prefix outside the allowlist of the target and reads nothing" '[[ $(cat "$T/rc") == 3 ]] && grep -q "gs://my-research-results/staged/models is outside the allowed result prefixes (gs://my-research-results/results)" "$T/out" && [[ $(calls gcloud) == 0 ]] && [[ ! -e "$T/res" ]]'
: > "$T/log"; PATH="$T/gbin:$PATH" gke results smoke-1 --from gs://my-research-results/results-other/x "${RT[@]}" --dest "$T/res"
ok "results refuses a bucket path that only starts like an allowed one" '[[ $(cat "$T/rc") == 3 ]] && [[ $(calls gcloud) == 0 ]]'
: > "$T/log"; PATH="$T/gbin:$PATH" gke results smoke-1 --from "gs://my-research-results/results/*" "${RT[@]}" --dest "$T/res"
ok "results refuses a wildcard" '[[ $(cat "$T/rc") == 2 ]] && [[ $(calls gcloud) == 0 ]]'
: > "$T/log"; PATH="$T/gbin:$PATH" gke results smoke-1 --from gs://my-research-results/results/smoke-1 "${RT[@]}" --dest "$T/res"
ok "results copies an allowed prefix with a read-only gcloud storage cp" '[[ $(cat "$T/rc") == 0 ]] && grep -q "^gcloud storage cp --recursive gs://my-research-results/results/smoke-1 " "$T/log" && [[ -s "$T/res/smoke-1/smoke.json" ]] && grep -q "verdict=box_results id=box-smoke-1 .*files=1" "$T/out"'
echo '{"items": []}' > "$T/none.json"
: > "$T/log"; FAKE_NODES="$T/none.json" PATH="$T/gbin:$PATH" gke verify smoke-1 "${RT[@]}"
ok "verify on a finished Job reports the pool back at zero, from the cluster and from gcloud" '[[ $(cat "$T/rc") == 0 ]] && grep -q "PASS  the Job ended well" "$T/out" && grep -q "PASS  node pool research-a-gpu is back to zero nodes  \[the cluster lists 0 node(s); its instance groups are set to 0 node(s)\]" "$T/out" && grep -q "gcloud container node-pools describe research-a-gpu --cluster=my-cluster --location=us-east1 --project=my-project" "$T/log" && [[ ! -e "$T/boxes/box-smoke-1.json" ]]'
: > "$T/log"; FAKE_NODES="$T/nodes-a.json" FAKE_GROUP_SIZE=1 PATH="$T/gbin:$PATH" gke verify smoke-1 "${RT[@]}" --pool
ok "verify --pool fails while a node is still up, and says to read it again" '[[ $(cat "$T/rc") == 1 ]] && grep -q "FAIL  node pool research-a-gpu is back to zero nodes  \[the cluster lists 1 node(s); its instance groups are set to 1 node(s). A pool takes some minutes" "$T/out" && [[ $(calls "get job ") == 0 ]]'
# Everything in /usr/bin and /bin but gcloud, which GitHub's Ubuntu image keeps there.
mkdir -p "$T/nogcloud"; ln -sf /usr/bin/* "$T/nogcloud/"; ln -sf /bin/* "$T/nogcloud/"; rm -f "$T/nogcloud/gcloud"
: > "$T/log"; FAKE_NODES="$T/none.json" PATH="$T/bin:$T/nogcloud" gke verify smoke-1 "${RT[@]}" --pool
ok "with no gcloud the pool is read from the cluster alone, and the gap is said" '[[ $(cat "$T/rc") == 0 ]] && grep -q "the cluster lists 0 node(s); gcloud is not on PATH, so the node pool.s own size was not read" "$T/out"'

# 17. down by a caller the target does not name is refused too; the starter's down acts as the identity.
: > "$T/log"; gke down smoke-1 "${RT[@]}"
ok "down by a caller the target does not name deletes nothing" '[[ $(cat "$T/rc") == 3 ]] && grep -q "The run must be started by team-a:starter. Nothing was deleted" "$T/out" && [[ $(calls " delete job ") == 0 ]] && [[ -f "$FAKE_JOB" ]]'
mv "$T/box-smoke-1.record" "$T/boxes/box-smoke-1.json"
: > "$T/log"; : > "$T/gate.calls"; AMUX_SESSION=team-a-lane gke down smoke-1 --why "smoke read"
ok "the down of a starter previews then deletes as the identity of the target, through the gate" '[[ $(cat "$T/rc") == 0 ]] && [[ $(calls "as team-a:starter -n research-a delete job box-smoke-1") == 2 ]] && grep -q "gate saw .* amux box down box-smoke-1" "$T/gate.calls" && [[ ! -f "$FAKE_JOB" ]]'

# 18. Annotations, the end-time annotation, the longest run and the labels a target requires.
gke up smoke-2 "${TN[@]}" --dry-run
ok "a target's required label that nobody set is refused, naming it" '[[ $(cat "$T/rc") == 2 ]] && grep -q "needs label example.com/build on every Job" "$T/out" && grep -q "Pass --label example.com/build=<value>" "$T/out"'
: > "$T/log"; gke request smoke-2 "${TN[@]}" --out "$T/req2"
ok "request refuses the same way and writes no folder" '[[ $(cat "$T/rc") == 2 ]] && [[ ! -e "$T/req2" ]] && [[ ! -s "$T/log" ]]'
sed 's/"168h"/"6h"/' "$T/targets.json" > "$T/targets-short.json"
gke up smoke-2 --provider gke --config "$T/targets-short.json" --target research-a --label example.com/build=0123abc --dry-run --ttl 7h
ok "a --ttl over the target's longest run is refused" '[[ $(cat "$T/rc") == 2 ]] && grep -q "ttl 7h is over this target.s longest run, 6h" "$T/out"'
gke up smoke-2 "${TG[@]}" --dry-run --annotation example.com/ttl-until=2099-01-01T00:00:00Z
ok "a caller cannot state the end-time annotation" '[[ $(cat "$T/rc") == 2 ]] && grep -q "example.com/ttl-until is set by amux box from --ttl" "$T/out"'
gke up smoke-2 "${TG[@]}" --dry-run --ttl 2h --annotation example.com/ticket=T-1 --pod-annotation example.com/pod-only=yes
python3 - "$T/out" > "$T/render" 2>&1 <<'PY' || true
import datetime as dt, json, sys
text = open(sys.argv[1]).read()
d = json.loads(text[:text.rindex("\n}") + 2])
ja, pa = d["metadata"]["annotations"], d["spec"]["template"]["metadata"]["annotations"]
until = dt.datetime.strptime(ja["example.com/ttl-until"], "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)
off = (until - dt.datetime.now(dt.timezone.utc)).total_seconds()
print("annotations", ja["example.com/ticket"] == "T-1" and pa["example.com/ticket"] == "T-1")
print("pod_only", pa["example.com/pod-only"] == "yes" and "example.com/pod-only" not in ja)
print("ttl_until", 7200 - 120 < off <= 7200 and pa["example.com/ttl-until"] == ja["example.com/ttl-until"]
      and d["spec"]["activeDeadlineSeconds"] == 7200)
print("build_label", d["metadata"]["labels"]["example.com/build"] == "0123abc"
      and d["spec"]["template"]["metadata"]["labels"]["example.com/build"] == "0123abc")
PY
ok "--annotation is on the Job and its pod" 'grep -q "^annotations True$" "$T/render"'
ok "--pod-annotation is on the pod only" 'grep -q "^pod_only True$" "$T/render"'
ok "the end-time annotation is now plus --ttl in RFC 3339 UTC, on the Job and its pod, and agrees with the deadline" 'grep -q "^ttl_until True$" "$T/render"'
ok "a required label given by a flag is on the Job and its pod" 'grep -q "^build_label True$" "$T/render"'
gke request smoke-2 "${TG[@]}" --args smoke --ttl 1h --start-within 2h --out "$T/req2"
ok "a request's end time allows for the wait before its start" 'python3 -c "
import datetime as dt, json, sys
u = json.load(open(sys.argv[1]))[\"metadata\"][\"annotations\"][\"example.com/ttl-until\"]
off = (dt.datetime.strptime(u, \"%Y-%m-%dT%H:%M:%SZ\").replace(tzinfo=dt.timezone.utc) - dt.datetime.now(dt.timezone.utc)).total_seconds()
assert 10800 - 120 < off <= 10800, off" "$T/req2/job.json" && grep -q "Start it before" "$T/req2/START.md"'
gke request smoke-3 "${TG[@]}" --ttl 100h --start-within 100h --out "$T/req3"
ok "a wait plus a run over the longest run is refused" '[[ $(cat "$T/rc") == 2 ]] && grep -q "plus --ttl is over this target.s longest run" "$T/out" && [[ ! -e "$T/req3" ]]'
python3 - "$T/req2" <<'PY'
import hashlib, json, sys
root = sys.argv[1]
j = json.load(open(root + "/job.json")); r = json.load(open(root + "/request.json"))
j["metadata"]["annotations"]["example.com/ttl-until"] = "2020-01-01T00:00:00Z"
raw = (json.dumps(j, indent=2) + "\n").encode()
open(root + "/job.json", "wb").write(raw)
r["manifest_sha256"] = hashlib.sha256(raw).hexdigest()
json.dump(r, open(root + "/request.json", "w"))
PY
: > "$T/log"; AMUX_SESSION=team-a-lane gke up --provider gke --from-request "$T/req2"
ok "a request whose end time has passed is refused before any call" '[[ $(cat "$T/rc") == 3 ]] && grep -q "has passed. Write the request again" "$T/out" && [[ ! -s "$T/log" ]]'

echo
echo "$n cases, $([[ $fail == 0 ]] && echo "all passed" || echo "FAILURES")"
exit $fail
