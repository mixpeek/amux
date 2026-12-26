"""AWS as a cloud for boxes (owner, 2026-12-25: "make sure amux box works with modal, gcp and aws").

Loaded by scripts/amux-box.py, which owns what every cloud shares: the goal check, the reaper, the receipt,
the settings copy, files and grants. This file is what AWS does differently. `B` is that module.

A box is one EC2 machine in a named place (~/.amux/boxes/places.json). cloud/aws/boxes.yaml makes the place in
an account once: the network, and a role that can start and end boxes and nothing else.

- Nothing connects in. Its security group admits tcp:22 from the account's EC2 Instance Connect endpoint, which
  opens a tunnel only for a caller AWS has signed in. The key is made for this box and deleted with it.
- It has no AWS permissions and no public address.
- It ends on its own twice over: a sweeper in that account ends it at the time in its tag with no part of amux
  running, and the machine shuts itself down (which deletes it) at that time or when idle. The role that starts
  boxes can't change a running box's tag or reach the sweeper.
- It is never made in another account: the place names the account, and that is checked first.
"""

import json
import os
import re
import shutil
import subprocess
import time
from pathlib import Path

SIZES = {"xs": "t3.large", "s": "t3.xlarge", "m": "m7i.2xlarge", "hm": "r7i.2xlarge", "l": "m7i.4xlarge",
         "gpu": "g6.2xlarge", "gpu4": "g6.12xlarge"}
UBUNTU = "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
_SIGNED_IN = {}


def aws(args, check=True, stdin=None, timeout=180):
    r = subprocess.run(["aws", *args, "--output", "json"], input=stdin, capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        if check:
            raise RuntimeError(f"aws {' '.join(args[:2])} failed: {r.stderr.strip()[-700:]}")
        return None
    return json.loads(r.stdout) if r.stdout.strip() else {}


def sign_in(B):
    """This process, and every ssh and aws it starts, acts in the place's account. The keys last an hour and
    are only ever in memory."""
    if not B._PLACE or B._PLACE["provider"] != "aws":
        raise SystemExit("amux box: a box on AWS runs in a named place (--place NAME, or AMUX_BOX_PLACE): amux box places")
    name = B._PLACE["name"]
    if _SIGNED_IN.get(name):
        return _SIGNED_IN[name]
    e = os.environ
    for k in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE", "AWS_DEFAULT_PROFILE"):
        e.pop(k, None)
    e.update(AWS_REGION=B.env("AMUX_BOX_AWS_REGION"), AWS_DEFAULT_REGION=B.env("AMUX_BOX_AWS_REGION"), AWS_PAGER="")
    if B.env("AMUX_BOX_AWS_CONFIG_FILE"):
        e["AWS_CONFIG_FILE"] = str(Path(B.env("AMUX_BOX_AWS_CONFIG_FILE")).expanduser())
    if B.env("AMUX_BOX_AWS_PROFILE"):
        e["AWS_PROFILE"] = B.env("AMUX_BOX_AWS_PROFILE")
    if B.env("AMUX_BOX_AWS_ROLE"):
        ext = B.env("AMUX_BOX_AWS_EXTERNAL_ID")
        c = aws(["sts", "assume-role", "--role-arn", B.env("AMUX_BOX_AWS_ROLE"), "--role-session-name",
                 "amux-box-" + B.slug(B.env("AMUX_SESSION"), 40), "--duration-seconds", "3600"] + (["--external-id", ext] if ext else []))["Credentials"]
        e.pop("AWS_PROFILE", None)
        e.update(AWS_ACCESS_KEY_ID=c["AccessKeyId"], AWS_SECRET_ACCESS_KEY=c["SecretAccessKey"], AWS_SESSION_TOKEN=c["SessionToken"])
    who = aws(["sts", "get-caller-identity"])
    want = B.env("AMUX_BOX_AWS_ACCOUNT")
    if who["Account"] != want:
        B.say(f"WARN verdict=box_wrong_account place={name} want={want} got={who['Account']}")
        raise SystemExit(f"amux box: place {name} is AWS account {want}, and these credentials are for {who['Account']}; nothing was done")
    _SIGNED_IN[name] = who
    return who


# ── Price ──

def quote(B, machine, spot, disk_gb):
    """USD an hour from AWS's price list (and the current spot price), or measured=false with the reason."""
    region = B.env("AMUX_BOX_AWS_REGION")
    try:
        sign_in(B)
        def product(filters):
            r = aws(["pricing", "get-products", "--region", "us-east-1", "--service-code", "AmazonEC2", "--max-items", "20", "--filters",
                     *[f"Type=TERM_MATCH,Field={k},Value={v}" for k, v in filters.items()]])
            for p in map(json.loads, r.get("PriceList", [])):
                for t in p.get("terms", {}).get("OnDemand", {}).values():
                    for d in t["priceDimensions"].values():
                        if float(d["pricePerUnit"].get("USD", 0)) > 0:
                            return float(d["pricePerUnit"]["USD"]), p["product"]["attributes"]
            return None, {}
        usd, at = product({"regionCode": region, "instanceType": machine, "operatingSystem": "Linux", "tenancy": "Shared",
                           "preInstalledSw": "NA", "capacitystatus": "Used"})
        disk, _ = product({"regionCode": region, "productFamily": "Storage", "volumeApiName": "gp3"})
        if spot:
            h = aws(["ec2", "describe-spot-price-history", "--instance-types", machine, "--product-descriptions", "Linux/UNIX",
                     "--start-time", time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())]).get("SpotPriceHistory", [])
            usd = max((float(x["SpotPrice"]) for x in h), default=None)
    except (RuntimeError, SystemExit, KeyError, ValueError) as e:
        return {"measured": False, "why_unmeasured": f"AWS's prices could not be read: {str(e)[-300:]}"}
    if usd is None or disk is None:
        return {"measured": False, "why_unmeasured": f"AWS lists no {'spot ' if spot else ''}price for {machine} in {region}"}
    return {"measured": True, "usd_hour": round(usd + disk_gb * disk / B.HOURS_PER_MONTH, 4),
            "vcpus": int(at.get("vcpu") or 0) or None, "ram_gb": at.get("memory"), "source": f"AWS price list, {region}, {'spot (now)' if spot else 'on-demand'}"}


# ── Start ──

def key_path(B, box_id):
    return B.box_dir() / f"{box_id}.key"


def startup(B, st, pub):
    """The first boot: this box's key, and the clock and idle rule that end it from inside. No secret is here:
    whoever may describe the machine can read this."""
    base, n = re.subn(r"(?m)^IDLE_MIN=.*$", "IDLE_MIN=" + str(int(B.env("AMUX_BOX_IDLE_MIN", "30"))), B.STARTUP, count=1)
    if n != 1:
        raise RuntimeError("the startup script changed shape: the idle limit could not be set")
    return base + ("\n# the end time, from inside as well\ncat > /usr/local/sbin/amux-box-end <<'EOF'\n#!/bin/bash\n"
                   f"[ $(date +%s) -ge {st['expires']} ] && {{ logger -t amux-box verdict=box_ttl_poweroff; shutdown -h now; }}\nEOF\n"
                   "chmod 755 /usr/local/sbin/amux-box-end\necho '* * * * * root /usr/local/sbin/amux-box-end' > /etc/cron.d/amux-box-end\n"
                   f"install -d -m 700 -o ubuntu -g ubuntu /home/ubuntu/.ssh\necho '{pub}' > /home/ubuntu/.ssh/authorized_keys\n"
                   "chown ubuntu:ubuntu /home/ubuntu/.ssh/authorized_keys; chmod 600 /home/ubuntu/.ssh/authorized_keys\n")


def request(B, st, image):
    """The machine, as RunInstances takes it."""
    tags = [{"Key": k, "Value": v} for k, v in st["labels"].items()]
    disk = {"VolumeSize": st["disk_gb"], "VolumeType": "gp3", "Encrypted": True, "DeleteOnTermination": True}
    if B.env("AMUX_BOX_AWS_KMS_KEY"):
        disk["KmsKeyId"] = B.env("AMUX_BOX_AWS_KMS_KEY")
    return {"ImageId": image, "InstanceType": st["machine"], "MinCount": 1, "MaxCount": 1, "ClientToken": st["id"],
            "InstanceInitiatedShutdownBehavior": "terminate",
            "MetadataOptions": {"HttpTokens": "required", "HttpPutResponseHopLimit": 1, "HttpEndpoint": "enabled"},
            "BlockDeviceMappings": [{"DeviceName": "/dev/sda1", "Ebs": disk}],
            "NetworkInterfaces": [{"DeviceIndex": 0, "SubnetId": B.env("AMUX_BOX_AWS_SUBNET"), "Groups": [B.env("AMUX_BOX_AWS_SECURITY_GROUP")],
                                   "AssociatePublicIpAddress": False, "DeleteOnTermination": True}],
            "TagSpecifications": [{"ResourceType": r, "Tags": tags} for r in ("instance", "volume", "network-interface")],
            **({"InstanceMarketOptions": {"MarketType": "spot", "SpotOptions": {"SpotInstanceType": "one-time", "InstanceInterruptionBehavior": "terminate"}}}
               if st["spot"] else {})}


def up(a, B):
    owner = B.slug(a.owner or B.env("AMUX_SESSION"), 50)
    if owner == "unknown":
        raise SystemExit("amux box: no owner (run it from a worker, or pass --owner)")
    grants = [B.parse_grant(x) for x in a.grant]
    other = [x for x in grants if x["kind"] != "github"]
    if other:
        raise SystemExit("amux box: on AWS only github: grants apply (bucket, registry, secret and role are Google Cloud's; "
                         "a box there has no AWS permissions); refused: " + ", ".join(B.grant_label(x) for x in other))
    if a.bare:
        raise SystemExit("amux box: a box on AWS is always an amux host (--bare is Google Cloud only)")
    who = sign_in(B)
    if not sweeper_on(B):   # before anything exists: a box nothing would end is not started
        B.say(f"WARN verdict=box_refused_no_sweeper place={B._PLACE['name']}")
        raise SystemExit(f"amux box: the rule that ends boxes in this account ({B.env('AMUX_BOX_AWS_END_RULE')}) is missing or off; nothing was made")
    ttl, now = B.parse_ttl(a.ttl), int(time.time())
    longest = float(B.env("AMUX_BOX_AWS_MAX_HOURS", "24"))
    if ttl > longest * 3600:   # the account would end it then, whatever the box's own time says
        raise SystemExit(f"amux box: place {B._PLACE['name']} ends every box after {longest:g} h; use --ttl {longest:g}h or less")
    machine, spot = SIZES.get(a.size, a.size), not a.standard
    disk_gb = int(B.env("AMUX_BOX_DISK_GB", "50"))
    q = quote(B, machine, spot, disk_gb)
    usd_day = round(q["usd_hour"] * 24, 2) if q.get("measured") else None
    if not B.cap_ok(owner, usd_day, "aws") or not (a.dry_run or B.day_limit_ok(owner, q, ttl, "aws")):
        return 3
    box_id = f"box-{B.slug(owner, 30)}-{os.urandom(3).hex()}"
    check = a.check if a.check is not None else B.env("AMUX_GOAL_CHECK")
    labels = {"amux-box": box_id, "Name": box_id, "owner": owner, "end": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now + ttl))}
    for kv in filter(None, B.env("AMUX_BOX_LABELS").split(",")):
        k, _, v = kv.partition("=")
        labels.setdefault(k.strip()[:120], v.strip()[:250])
    me = Path(B.__file__).resolve()
    st = {"id": box_id, "owner": owner, "goal": a.goal, "check": check or "", "cwd": os.getcwd(), "provider": "aws", "transport": "instance-connect",
          "goal_agent": "" if a.no_worker else (a.agent or B.env("AMUX_BOX_AGENT", "codex")), "check_on_box": a.check_on_box or "",
          "goal_workdir": a.workdir or "", "machine": machine, "spot": spot, "disk_gb": disk_gb, "ttl_s": ttl, "created": now, "expires": now + ttl,
          "grants": grants, "labels": labels, "quote": q, "state": "creating", "bare": False, "with_data": bool(a.with_data),
          "project": "", "zone": B.env("AMUX_BOX_AWS_REGION"), "account": who["Account"],
          "ui_tunnel": f"exec python3 {B.shlex.quote(str(me))} ui-relay {box_id} {{port}}"}
    if a.dry_run:
        B.say("dry-run: aws ec2 run-instances " + json.dumps(request(B, st, B.env("AMUX_BOX_IMAGE") or UBUNTU)))
        B.say(f"dry-run: ended by the account's sweeper at {labels['end']}, in account {who['Account']} ({B._PLACE['title']})")
        return 0
    B.box_task(st, getattr(a, "task", "") or "")
    if st["task"].get("id"):
        labels["task"] = st["task"]["id"]
    B.save(st)
    try:
        key = key_path(B, box_id)
        r = subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", box_id, "-f", str(key)], capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(f"no key for the box: {r.stderr.strip()[-200:]}")
        image = B.env("AMUX_BOX_IMAGE") or aws(["ssm", "get-parameter", "--name", UBUNTU])["Parameter"]["Value"]
        ud, body = B.box_dir() / f"{box_id}.startup.sh", B.box_dir() / f"{box_id}.request.json"
        ud.write_text(startup(B, st, Path(str(key) + ".pub").read_text().strip()))
        body.write_text(json.dumps(request(B, st, image)))
        got = aws(["ec2", "run-instances", "--cli-input-json", f"file://{body}", "--user-data", f"file://{ud}"])["Instances"][0]
        st.update(instance_id=got["InstanceId"], image=image)
        B.save(st)
    except (RuntimeError, OSError, KeyError, IndexError) as e:
        B.say(f"WARN verdict=box_create_failed id={box_id} error={e}")
        st["state"], st["error"] = "failed", str(e)[:2000]
        B.save(st)
        B.teardown(st, "create_failed")
        return 1
    st["state"] = "running"
    B.save(st)
    B.say(f"verdict=box_up id={box_id} owner={owner} provider=aws place={B._PLACE['name']} account={who['Account']} instance={st['instance_id']} "
          f"machine={machine} {'spot' if spot else 'on-demand'} ttl={ttl / 3600:g}h")
    B.say("cost: " + (f"{q['usd_hour']:.3f} USD/h, at most {q['usd_hour'] * ttl / 3600:.2f} USD" if q.get("measured") else f"price unmeasured ({q['why_unmeasured']})"))
    B.start_reaper(st, f"AWS still ends it within 5 minutes of {labels['end']}")
    B.say(f"connect: amux box ssh {box_id}   (EC2 Instance Connect: nothing on the box is open to the internet)")
    return 0 if B.provision(B.Gcloud(), st, a) else 5


# ── Reach, read, end ──

def sweeper_on(B):
    r = aws(["events", "describe-rule", "--name", B.env("AMUX_BOX_AWS_END_RULE")], check=False)
    return bool(r) and r.get("State") == "ENABLED"


def ssh(st, B, *opts):
    sign_in(B)
    proxy = ("aws ec2-instance-connect open-tunnel --max-tunnel-duration 3600 --remote-port 22 "
             f"--instance-id {st['instance_id']} --instance-connect-endpoint-id {B.env('AMUX_BOX_AWS_ENDPOINT')}")
    return ["ssh", "-i", str(key_path(B, st["id"])), "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "LogLevel=ERROR",
            "-o", "StrictHostKeyChecking=accept-new", "-o", f"UserKnownHostsFile={B.box_dir() / (st['id'] + '.known_hosts')}",
            "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "-o", f"ProxyCommand={proxy}", *opts, f"ubuntu@{st['id']}"]


def find(st):
    """The box's machine. Found by its tag when the record has no id (a start that lost its answer)."""
    how = (["--instance-ids", st["instance_id"]] if st.get("instance_id") else ["--filters", f"Name=tag:amux-box,Values={st['id']}"])
    try:
        r = aws(["ec2", "describe-instances", *how])
    except RuntimeError as e:
        if "InvalidInstanceID.NotFound" in str(e):
            return None
        raise   # an answer we could not get is not a machine that is gone
    got = [i for x in r.get("Reservations", []) for i in x["Instances"]]
    live = [i for i in got if i["State"]["Name"] not in ("shutting-down", "terminated")]
    return (live or [None])[0]


def instance(st, B):
    """The machine in the shape the shared code reads, or None once it is gone."""
    sign_in(B)
    i = find(st)
    if not i:
        return None
    state = {"running": "RUNNING", "pending": "PROVISIONING"}.get(i["State"]["Name"], "TERMINATED")
    return {"status": state, "lastStartTimestamp": i["LaunchTime"], "aws": i}


def end(st, inst, B):
    """The machine and its key. Returns what is left behind."""
    errors = []
    try:
        sign_in(B)
        i = (inst or {}).get("aws") or find(st)
        if i:
            aws(["ec2", "terminate-instances", "--instance-ids", i["InstanceId"]])
            for _ in range(30):
                if not find({**st, "instance_id": i["InstanceId"]}):
                    break
                time.sleep(4)
            else:
                errors.append(f"instance {i['InstanceId']} still running 2 minutes after it was ended")
    except (RuntimeError, SystemExit) as e:
        errors.append(f"instance: {e}")
    if not errors:
        for p in B.box_dir().glob(st["id"] + ".*"):
            if p.name in (st["id"] + ".key", st["id"] + ".key.pub", st["id"] + ".known_hosts"):
                p.unlink()
    return errors


# ── Check ──

def cloud_checks(st, inst, check, B):
    """Each promise, read from AWS."""
    i = inst["aws"]
    check("running", inst["status"] == "RUNNING", i["State"]["Name"])
    check("in the account this place names", sign_in(B)["Account"] == B.env("AMUX_BOX_AWS_ACCOUNT"), f"{B._PLACE['title']}: {B.env('AMUX_BOX_AWS_ACCOUNT')} {B.env('AMUX_BOX_AWS_REGION')}")
    groups = [g["GroupId"] for n in i.get("NetworkInterfaces", []) for g in n["Groups"]]
    rules = aws(["ec2", "describe-security-group-rules", "--filters", "Name=group-id,Values=" + ",".join(groups)])["SecurityGroupRules"]
    into = [r for r in rules if not r["IsEgress"]]
    ok = all(r.get("ReferencedGroupInfo") and r["IpProtocol"] == "tcp" and r["FromPort"] == r["ToPort"] == 22 for r in into)
    ep = aws(["ec2", "describe-instance-connect-endpoints", "--instance-connect-endpoint-ids", B.env("AMUX_BOX_AWS_ENDPOINT")])["InstanceConnectEndpoints"][0]
    ok = ok and all(r["ReferencedGroupInfo"]["GroupId"] in ep["SecurityGroupIds"] for r in into)
    check("nothing connects in but AWS's signed-in tunnel, on tcp:22", bool(into) and ok and groups == [B.env("AMUX_BOX_AWS_SECURITY_GROUP")],
          ",".join(groups) + f", {len(into)} rule(s) in")
    check("AWS ends it at its time, with no part of amux running", sweeper_on(B), f"rule {B.env('AMUX_BOX_AWS_END_RULE')}, every 5 minutes")
    check("no public address", not i.get("PublicIpAddress"), i.get("PublicIpAddress") or "none")
    how = aws(["ec2", "describe-instance-attribute", "--instance-id", st["instance_id"], "--attribute", "instanceInitiatedShutdownBehavior"])
    check("shutting down deletes it", how["InstanceInitiatedShutdownBehavior"].get("Value") == "terminate")
    vols = [m["Ebs"]["VolumeId"] for m in i.get("BlockDeviceMappings", [])]
    v = aws(["ec2", "describe-volumes", "--volume-ids", *vols])["Volumes"] if vols else []
    check("its disk is encrypted, and deleted with it", bool(v) and all(x["Encrypted"] for x in v) and all(m["Ebs"]["DeleteOnTermination"] for m in i["BlockDeviceMappings"]))
    check("metadata by token only", i["MetadataOptions"]["HttpTokens"] == "required")
    prof = (i.get("IamInstanceProfile") or {}).get("Arn", "").split("/")[-1]
    check("no AWS permissions", not prof, prof or "none")
    tags = {t["Key"]: t["Value"] for t in i.get("Tags", [])}
    check("owner and end tags", all(tags.get(k) == st["labels"][k] for k in ("amux-box", "owner", "end")))


def check(B):
    """`amux box places --check`: signed in to the right account, the network is there, and a start is allowed."""
    who = sign_in(B)
    aws(["ec2", "describe-instance-connect-endpoints", "--instance-connect-endpoint-ids", B.env("AMUX_BOX_AWS_ENDPOINT")])
    st = {"id": "box-check-000000", "labels": {"amux-box": "box-check-000000", "owner": "check", "end": "2000-01-01T00:00:00Z"}, "machine": SIZES["xs"], "spot": False, "disk_gb": 50}
    image = B.env("AMUX_BOX_IMAGE") or aws(["ssm", "get-parameter", "--name", UBUNTU])["Parameter"]["Value"]
    try:
        aws(["ec2", "run-instances", "--dry-run", "--cli-input-json", json.dumps(request(B, st, image))])
    except RuntimeError as e:
        if "DryRunOperation" not in str(e):
            return False, str(e)[-300:]
    if not sweeper_on(B):
        return False, "the rule that ends boxes there is missing or off"
    return True, f"{who['Arn']} may start boxes in {who['Account']} {B.env('AMUX_BOX_AWS_REGION')}"


def from_stack(B, a):
    """`amux box places NAME --aws-stack STACK`: the place cloud/aws/boxes.yaml made, written to places.json."""
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,39}", a.name or ""):
        raise SystemExit("amux box: name the place: lowercase letters, digits and hyphens")
    # Read as whoever runs this now; --aws-profile is who will use the role it made.
    env = {**os.environ, "AWS_REGION": a.aws_region, "AWS_DEFAULT_REGION": a.aws_region, "AWS_PAGER": ""}
    r = subprocess.run(["aws", "cloudformation", "describe-stacks", "--stack-name", a.aws_stack, "--output", "json"], capture_output=True, text=True, env=env)
    if r.returncode != 0:
        raise SystemExit(f"amux box: the stack could not be read: {r.stderr.strip()[-300:]}")
    out = {o["OutputKey"]: o["OutputValue"] for o in json.loads(r.stdout)["Stacks"][0].get("Outputs", [])}
    s = {"AMUX_BOX_AWS_" + k: out[v] for k, v in {"ACCOUNT": "Account", "REGION": "Region", "SUBNET": "Subnet", "SECURITY_GROUP": "SecurityGroup",
                                                 "ENDPOINT": "Endpoint", "END_RULE": "EndRule", "MAX_HOURS": "MaxHours", "ROLE": "LaunchRole"}.items() if v in out}
    s.update({k: v for k, v in {"AMUX_BOX_AWS_PROFILE": a.aws_profile, "AMUX_BOX_AWS_EXTERNAL_ID": Path(a.aws_external_id_file).expanduser().read_text().strip() if a.aws_external_id_file else "",
                                "AMUX_BOX_AWS_CONFIG_FILE": os.environ.get("AWS_CONFIG_FILE", "")}.items() if v})
    have = B.places()
    have[a.name] = {"provider": "aws", "title": a.title or a.name, "ours": bool(a.ours), "settings": s}
    tmp = B.places_file().with_suffix(".tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(have, f, indent=2)
    os.replace(tmp, B.places_file())
    B.say(f"verdict=box_place_saved name={a.name} account={s['AMUX_BOX_AWS_ACCOUNT']} region={s['AMUX_BOX_AWS_REGION']}")
