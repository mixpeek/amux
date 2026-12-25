#!/usr/bin/env python3
"""Build, delete and check one customer's amux server in an AWS account that starts empty. README.md is the runbook.

  stack.py quota      VALUES   can this account start the server? Read-only
  stack.py bootstrap  VALUES   as the administrator: the audit record, Terraform's state, the deploy role, the account defaults
  stack.py account    VALUES   as the deploy role: detectors, alarms, budget
  stack.py server     VALUES   as the deploy role: network, front door, sign-in, the machine, backups
  stack.py delete     VALUES server|account|bootstrap     a rehearsal only, in that order
  stack.py delete     VALUES server --finish              a day later: the locked ledger bucket
  stack.py leftovers  VALUES   everything still in the account, in every region. Read-only

VALUES is a folder of your own, outside this repository, with bootstrap.json, account.tfvars and server.tfvars
(README.md has one to copy). Every command may be run again: it goes on from where things stand.

Sign in as the account's administrator first and name that sign-in with --profile. It has to be a short session: a stored
access key is refused. The commands that build take the deploy role from there, with --mfa-serial and --mfa-code when it asks
for a second factor.
"""
import argparse
import datetime as dt
import json
import os
import re
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from awsread import Reader, Unread  # noqa: E402

STANDARD_VCPUS = "L-1216C47A"   # "Running On-Demand Standard (A, C, D, H, I, M, R, T, Z) instances", counted in vCPUs


class Stop(Exception):
    """Something the operator has to do or decide. Printed as it is, with exit status 2."""


def say(text=""):
    print(text, flush=True)


# ── the values folder ───────────────────────────────────────────────────────

def load_values(folder):
    path = os.path.join(folder, "bootstrap.json")
    try:
        with open(path) as f:
            v = json.load(f)
    except FileNotFoundError:
        raise Stop("%s is not there. README.md has one to copy." % path)
    for k in ("account_id", "region", "name", "environment", "deploy_principals", "deploy_session_names"):
        if not v.get(k):
            raise Stop("%s needs %s" % (path, k))
    if not re.fullmatch(r"\d{12}", v["account_id"]):
        raise Stop("account_id is 12 digits")
    if v["environment"] not in ("rehearsal", "live"):
        raise Stop("environment is rehearsal or live")
    v.setdefault("deploy_requires_mfa", True)
    if v["environment"] == "live" and v["deploy_requires_mfa"] is not True:
        raise Stop("A live account needs deploy_requires_mfa = true")
    v.setdefault("audit_principal", "")
    v.setdefault("organization_account", "")   # the account that manages this one, when it is in an organization
    v.setdefault("keep_record_days", 400)
    v["folder"] = os.path.abspath(folder)
    return v


def tfvar(folder, stage, name, default=None):
    """One plain string out of a .tfvars file."""
    try:
        with open(os.path.join(folder, stage + ".tfvars")) as f:
            m = re.search(r'(?m)^\s*%s\s*=\s*"([^"]*)"' % re.escape(name), f.read())
    except FileNotFoundError:
        raise Stop("%s.tfvars is not in %s. README.md has one to copy." % (stage, folder))
    return m.group(1) if m else default


def staff_principals(folder):
    """Who the server's values let open a session: the ARNs in its staff block."""
    try:
        with open(os.path.join(folder, "server.tfvars")) as f:
            return re.findall(r'(?m)\bprincipal\s*=\s*"([^"]+)"', f.read())
    except FileNotFoundError:
        return []


# ── who is asking ───────────────────────────────────────────────────────────

def administrator(values, profile):
    import boto3
    s = boto3.Session(profile_name=profile, region_name=values["region"])
    check_short(s.get_credentials())
    me = s.client("sts").get_caller_identity()
    check_identity(values, me)
    return s


def check_short(credentials):
    if credentials is None:
        raise Stop("No sign-in was found. Run `aws login`, or name one with --profile.")
    if not credentials.get_frozen_credentials().token:
        raise Stop("That is a stored access key, which never expires. Use a short session: `aws login --profile <name>`, or `aws sts get-session-token` with your second factor.")


def check_identity(values, me):
    if me["Account"] != values["account_id"]:
        raise Stop("This sign-in is for account %s, and the values are for %s. Nothing was done." % (me["Account"], values["account_id"]))
    if me["Arn"].endswith(":root"):
        raise Stop("This is the root user. Make an administrator with a second factor, sign in as that, and put root away.")


def deploy_session(admin, values, args):
    """The deploy role, taken from the administrator's sign-in."""
    import boto3
    # Signed in as the deploy role already: nothing more to take, so building needs no administrator at all.
    if ":assumed-role/%s-deploy/" % values["name"] in admin.client("sts").get_caller_identity()["Arn"]:
        return admin
    name = args.session_name or values["deploy_session_names"][0]
    kw = {"RoleArn": "arn:aws:iam::%s:role/%s-deploy" % (values["account_id"], values["name"]), "RoleSessionName": name, "DurationSeconds": 3600}
    if args.mfa_serial:
        kw.update(SerialNumber=args.mfa_serial, TokenCode=args.mfa_code or input("Second-factor code: ").strip())
    import botocore.exceptions as bx
    try:
        c = admin.client("sts").assume_role(**kw)["Credentials"]
    except bx.ClientError as e:
        hint = " It asks for a second factor: add --mfa-serial <the device's ARN>." if values["deploy_requires_mfa"] and not args.mfa_serial else ""
        raise Stop("The deploy role refused this sign-in: %s.%s" % (e, hint))
    return boto3.Session(aws_access_key_id=c["AccessKeyId"], aws_secret_access_key=c["SecretAccessKey"],
                         aws_session_token=c["SessionToken"], region_name=values["region"])


# ── quota ───────────────────────────────────────────────────────────────────

def quota(read, instance_type, server_name=None):
    """(ok, sentence). A new account often starts below what the server needs, and the create would fail an hour in."""
    if instance_type[0] not in "acdhimrtz":
        return False, "The quota for %s is not one this command knows. Check it in Service Quotas before you go on." % instance_type
    need = read.call("ec2", "describe_instance_types", InstanceTypes=[instance_type])["InstanceTypes"][0]["VCpuInfo"]["DefaultVCpus"]
    try:
        have = read.call("service-quotas", "get_service_quota", ServiceCode="ec2", QuotaCode=STANDARD_VCPUS)["Quota"]["Value"]
        how = "this account's limit"
    except Unread as e:
        if e.code != "NoSuchResourceException":
            raise
        have = read.call("service-quotas", "get_aws_default_service_quota", ServiceCode="ec2", QuotaCode=STANDARD_VCPUS)["Quota"]["Value"]
        how = "AWS's default, which a new account can be below"
    used = 0
    for r in read.call("ec2", "describe_instances").get("Reservations", []):
        for i in r["Instances"]:
            tags = {t["Key"]: t["Value"] for t in i.get("Tags", [])}
            if i["State"]["Name"] not in ("running", "pending") or i["InstanceType"][0] not in "acdhimrtz":
                continue
            if server_name and tags.get("amux:server") == server_name:
                continue   # the server itself, on a second run
            used += i.get("CpuOptions", {}).get("CoreCount", 0) * i.get("CpuOptions", {}).get("ThreadsPerCore", 1)
    free = have - used
    facts = "%s needs %d vCPUs. %d of %d are free (%s)." % (instance_type, need, free, have, how)
    if free >= need:
        note = "" if free >= 2 * need else " There is no room for a second one beside it, so a restore stops the old server first."
        return True, facts + note
    return False, (facts + "\nToo small: the server can't start. Ask AWS for more, which is free and can take a day on a new account:\n"
                   "  aws service-quotas request-service-quota-increase --service-code ec2 --quota-code %s --desired-value %d" % (STANDARD_VCPUS, max(16, used + 2 * need)))


# ── bootstrap ───────────────────────────────────────────────────────────────

def stack_name(values):
    return values["name"] + "-bootstrap"


def parameters(values):
    p = {
        "Name": values["name"],
        "KeepRecordDays": str(values["keep_record_days"]),
        "DeployPrincipals": ",".join(values["deploy_principals"]),
        "DeploySessionNames": ",".join(values["deploy_session_names"]),
        "DeployRequiresMfa": "true" if values["deploy_requires_mfa"] else "false",
        "AuditPrincipal": values["audit_principal"],
    }
    return [{"ParameterKey": k, "ParameterValue": v} for k, v in p.items()]


def account_defaults(admin, values):
    """What CloudFormation has no resource for. Each is read first and set only when it differs, so a second run changes nothing,
    and works in an organization whose policy (scp/) refuses every change to them. The deploy role can undo none of it."""
    read, did = Reader(admin, values["region"]), []

    def ask(service, op, **kw):
        try:
            return read.call(service, op, **kw)
        except Unread as e:
            if e.code in ("NoSuchPublicAccessBlockConfiguration", "NoSuchEntity"):
                return {}
            raise
    every = {"BlockPublicAcls": True, "IgnorePublicAcls": True, "BlockPublicPolicy": True, "RestrictPublicBuckets": True}
    if ask("s3control", "get_public_access_block", AccountId=values["account_id"]).get("PublicAccessBlockConfiguration") != every:
        admin.client("s3control").put_public_access_block(AccountId=values["account_id"], PublicAccessBlockConfiguration=every)
        did.append("no public buckets")
    ec2 = admin.client("ec2")
    if not ask("ec2", "get_ebs_encryption_by_default")["EbsEncryptionByDefault"]:
        ec2.enable_ebs_encryption_by_default()
        did.append("every new disk encrypted")
    if ask("ec2", "get_snapshot_block_public_access_state")["State"] != "block-all-sharing":
        ec2.enable_snapshot_block_public_access(State="block-all-sharing")
        did.append("no public disk copies")
    if ask("ec2", "get_image_block_public_access_state")["ImageBlockPublicAccessState"] != "block-new-sharing":
        ec2.enable_image_block_public_access(ImageBlockPublicAccessState="block-new-sharing")
        did.append("no public server images")
    m = ask("ec2", "get_instance_metadata_defaults").get("AccountLevel", {})
    if (m.get("HttpTokens"), m.get("HttpPutResponseHopLimit")) != ("required", 1):
        ec2.modify_instance_metadata_defaults(HttpTokens="required", HttpEndpoint="enabled", HttpPutResponseHopLimit=1)
        did.append("metadata by token only")
    if ask("ec2", "get_serial_console_access_status")["SerialConsoleAccessEnabled"]:
        ec2.disable_serial_console_access()
        did.append("no serial console")
    share = "/ssm/documents/console/public-sharing-permission"
    if ask("ssm", "get_service_setting", SettingId=share)["ServiceSetting"]["SettingValue"] != "Disable":
        admin.client("ssm").update_service_setting(SettingId=share, SettingValue="Disable")
        did.append("no public command documents")
    want = {"MinimumPasswordLength": 14, "RequireSymbols": True, "RequireNumbers": True, "RequireUppercaseCharacters": True, "RequireLowercaseCharacters": True,
            "AllowUsersToChangePassword": True, "MaxPasswordAge": 90, "PasswordReusePrevention": 24}
    have = ask("iam", "get_account_password_policy").get("PasswordPolicy", {})
    if any(have.get(k) != v for k, v in want.items()):
        admin.client("iam").update_account_password_policy(**want)
        did.append("passwords of 14 characters")
    say("Account defaults: %s" % (", ".join(did) or "already as they should be"))


def deploy_stack(cfn, values, body):
    """Create it, bring it up to date, or find nothing to do. Returns which."""
    import botocore.exceptions as bx
    name = stack_name(values)
    kw = {"StackName": name, "TemplateBody": body, "Parameters": parameters(values), "Capabilities": ["CAPABILITY_NAMED_IAM"]}
    try:
        status = cfn.describe_stacks(StackName=name)["Stacks"][0]["StackStatus"]
    except bx.ClientError as e:
        if "does not exist" not in str(e):
            raise
        status = None
    if status and status.endswith("_IN_PROGRESS"):
        raise Stop("The %s stack is busy (%s). Wait for it, then run this again." % (name, status))
    if status in ("ROLLBACK_COMPLETE", "REVIEW_IN_PROGRESS", "ROLLBACK_FAILED"):
        # A first create that failed leaves a husk that can only be deleted. There is no record in it to lose.
        say("Clearing what a failed first run left (%s)" % status)
        cfn.delete_stack(StackName=name)
        cfn.get_waiter("stack_delete_complete").wait(StackName=name)
        status = None
    if status is None:
        cfn.create_stack(OnFailure="ROLLBACK", EnableTerminationProtection=values["environment"] == "live", **kw)
        cfn.get_waiter("stack_create_complete").wait(StackName=name)
        return "created"
    try:
        cfn.update_stack(**kw)
    except bx.ClientError as e:
        if "No updates are to be performed" in str(e):
            return "already up to date"
        raise
    cfn.get_waiter("stack_update_complete").wait(StackName=name)
    return "updated"


def outputs(cfn, values):
    import botocore.exceptions as bx
    try:
        rows = cfn.describe_stacks(StackName=stack_name(values))["Stacks"][0].get("Outputs", [])
    except bx.ClientError as e:
        if "does not exist" in str(e):
            raise Stop("Run `stack.py bootstrap` first: the %s stack is not in this account." % stack_name(values))
        raise
    return {o["OutputKey"]: o["OutputValue"] for o in rows}


def bootstrap(admin, values, args):
    ok, text = quota(Reader(admin, values["region"]), tfvar(values["folder"], "server", "instance_type", "t3.xlarge"))
    say(text)
    with open(os.path.join(HERE, "bootstrap.yaml")) as f:
        did = deploy_stack(admin.client("cloudformation"), values, f.read())
    say("Bootstrap stack: %s" % did)
    account_defaults(admin, values)   # after the trail is on, so these are on the record too
    for k, v in sorted(outputs(admin.client("cloudformation"), values).items()):
        say("  %-15s %s" % (k, v))
    if not ok:
        raise Stop("The account is ready, but its quota is too small for the server. See the first lines above.")


# ── terraform ───────────────────────────────────────────────────────────────

class Terraform:
    def __init__(self, stage, session, values, made, extra=None, run=subprocess.run):
        self.dir, self.stage, self.values, self.run_ = os.path.join(HERE, stage), stage, values, run
        c = session.get_credentials().get_frozen_credentials()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("AWS_")}
        self.env.update(AWS_ACCESS_KEY_ID=c.access_key, AWS_SECRET_ACCESS_KEY=c.secret_key, AWS_REGION=values["region"], TF_IN_AUTOMATION="1")
        if c.token:
            self.env["AWS_SESSION_TOKEN"] = c.token
        self.made = made
        self.vars = ["-var-file=" + os.path.join(values["folder"], stage + ".tfvars")]
        for k, v in dict({"account_id": values["account_id"], "region": values["region"]}, **(extra or {})).items():
            self.vars.append("-var=%s=%s" % (k, v if isinstance(v, str) else json.dumps(v)))

    def __call__(self, *args, capture=False, check=True):
        r = self.run_([os.environ.get("TERRAFORM", "terraform"), *args], cwd=self.dir, env=self.env,
                      stdout=subprocess.PIPE if capture else None, text=True)
        if check and r.returncode:
            raise Stop("terraform %s failed in %s (above). Fix it and run the same command again." % (args[0], self.stage))
        return r.stdout if capture else r.returncode

    def init(self):
        name = tfvar(self.values["folder"], "server", "name") if self.stage == "server" else self.values["name"]
        back = {"bucket": self.made["StateBucket"], "dynamodb_table": self.made["LockTable"], "kms_key_id": self.made["KeyArn"],
                "region": self.values["region"], "encrypt": "true", "key": "%s/%s.tfstate" % (self.stage, name)}
        self("init", "-input=false", "-reconfigure", "-lockfile=readonly", *["-backend-config=%s=%s" % kv for kv in back.items()])

    def apply_plan(self, plan, last):
        r = self.run_([os.environ.get("TERRAFORM", "terraform"), "apply", "-input=false", plan], cwd=self.dir, env=self.env, stderr=subprocess.PIPE, text=True)
        said = getattr(r, "stderr", None) or ""
        sys.stderr.write(said)
        if r.returncode and (last or "Provider produced inconsistent final plan" not in said):
            raise Stop("terraform apply failed in %s (above). Fix it and run the same command again." % self.stage)
        return not r.returncode

    def apply_only(self, *addresses):
        self("apply", "-auto-approve", "-input=false", *["-target=" + a for a in addresses], *self.vars)

    def apply(self, yes):
        """Show a plan, apply exactly that plan, and write down what it made for verify.py to hold AWS to."""
        with tempfile.TemporaryDirectory() as t:   # readable by this user alone
            plan = os.path.join(t, "plan")
            for last in (False, True):
                self("plan", "-input=false", "-out=" + plan, *self.vars)
                planned = json.loads(self("show", "-json", plan, capture=True))
                if not yes and input("\nBuild this? Type yes: ").strip() != "yes":
                    raise Stop("Nothing was changed.")
                if self.apply_plan(plan, last):
                    break
                # The AWS plugin can't finish a plan in which an alarm watches something the same run changes. What it did
                # stays, and a new plan from there works. The new plan is shown and asked about like the first.
                say("The AWS plugin could not finish that plan in one run. Planning the rest.")
        write_built(self.values["folder"], self.stage, planned, json.loads(self("show", "-json", capture=True)))

    def state(self):
        out = self("state", "list", capture=True, check=False) or ""
        return set(out.split())

    def output(self, name):
        try:
            return json.loads(self("output", "-json", capture=True) or "{}").get(name, {}).get("value")
        except ValueError:
            return None


def _resources(module):
    for r in module.get("resources", []):
        if r.get("mode") == "managed":
            yield r
    for m in module.get("child_modules", []):
        yield from _resources(m)


def write_built(folder, stage, planned, state):
    """VALUES/<stage>.built.json: what the plan listed, what the state now holds, and every name AWS knows those things by. Names
    only. verify.py compares it with what is really in the account."""
    want = sorted(r["address"] for r in _resources(planned.get("planned_values", {}).get("root_module", {})))
    made, ids, tagged = [], set(), []
    for r in _resources(state.get("values", {}).get("root_module", {})):
        made.append(r["address"])
        v = r.get("values", {})
        ids |= {v[k] for k in ("id", "arn", "name", "bucket", "key_id", "allocation_id") if isinstance(v.get(k), str) and v[k]}
        if v.get("tags_all", {}) and isinstance(v.get("arn"), str):
            tagged.append(v["arn"])
    path = os.path.join(folder, stage + ".built.json")
    with open(path, "w") as f:
        json.dump({"at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "planned": want, "made": sorted(made), "ids": sorted(ids), "tagged": sorted(tagged)}, f, indent=1)
    say("Written: %s (%d planned, %d made)" % (path, len(want), len(made)))


def adopt(tf, found):
    """Take over what AWS allows only one of and somebody already turned on. {terraform address: AWS id}"""
    have = tf.state()
    for address, ident in found.items():
        if address not in have:
            say("Already on in this account, taking it over: %s" % address)
            tf("import", "-input=false", *tf.vars, address, ident)


def already_on(read, values):
    """(terraform addresses to import, extra variables) for the account stage."""
    found, extra = {}, {}

    def ask(service, op, **kw):
        try:
            return read.call(service, op, **kw)
        except Unread as e:
            # Not turned on, in the words of the service that isn't.
            if e.code in ("InvalidAccessException", "ResourceNotFoundException", "NoSuchEntity"):
                return None
            raise

    d = ask("guardduty", "list_detectors")
    if d and d["DetectorIds"]:
        found["aws_guardduty_detector.account"] = d["DetectorIds"][0]
    rec = (ask("config", "describe_configuration_recorders") or {}).get("ConfigurationRecorders", [])
    rec = [r for r in rec if not r.get("servicePrincipal")]   # another AWS service's own recorder is not ours to take
    chan = (ask("config", "describe_delivery_channels") or {}).get("DeliveryChannels", [])
    extra["config_names"] = {"recorder": rec[0]["name"] if rec else "default", "channel": chan[0]["name"] if chan else "default"}
    if ask("iam", "get_role", RoleName="AWSServiceRoleForConfig"):
        found["aws_iam_service_linked_role.config"] = "arn:aws:iam::%s:role/aws-service-role/config.amazonaws.com/AWSServiceRoleForConfig" % values["account_id"]
    if rec:
        found["aws_config_configuration_recorder.account"] = rec[0]["name"]
        found["aws_config_configuration_recorder_status.account"] = rec[0]["name"]
    if chan:
        found["aws_config_delivery_channel.account"] = chan[0]["name"]
    if ask("securityhub", "describe_hub"):
        found["aws_securityhub_account.account"] = values["account_id"]
        for s in (ask("securityhub", "get_enabled_standards") or {}).get("StandardsSubscriptions", []):
            short = s["StandardsArn"].split("standards/", 1)[-1]
            found['aws_securityhub_standards_subscription.account["%s"]' % short] = s["StandardsSubscriptionArn"]
    for a in (ask("accessanalyzer", "list_analyzers") or {}).get("analyzers", []):
        if a["name"] == values["name"]:
            found["aws_accessanalyzer_analyzer.account"] = a["name"]
    vpcs = read.call("ec2", "describe_vpcs", Filters=[{"Name": "is-default", "Values": ["true"]}])["Vpcs"]
    extra["manage_default_vpc"] = bool(vpcs)
    return found, extra


def account(admin, values, args):
    made = outputs(admin.client("cloudformation"), values)
    found, extra = already_on(Reader(admin, values["region"]), values)
    tf = Terraform("account", deploy_session(admin, values, args), values, made, account_vars(values, made, extra))
    tf.init()
    wanted = set(wanted_standards(values))
    adopt(tf, {a: i for a, i in found.items() if "standards_subscription" not in a or any(w in a for w in wanted)})
    tf.apply(args.yes)
    # Security Hub calls any port open to the world a failure but 80 and 443. Apps run on 8443, behind the same sign-in.
    admin_hub = deploy_session(admin, values, args).client("securityhub")
    admin_hub.update_security_control(SecurityControlId="EC2.18", LastUpdateReason="amux serves its apps on 8443 behind the same sign-in",
                                      Parameters={"authorizedTcpPorts": {"ValueType": "CUSTOM", "Value": {"IntegerList": [80, 443, 8443]}}})
    say("\nBy hand: each address in alert_emails has an email from AWS to confirm. Until then it gets no alarm.")


def wanted_standards(values):
    with open(os.path.join(values["folder"], "account.tfvars")) as f:
        m = re.search(r"(?ms)^\s*security_standards\s*=\s*\[(.*?)\]", f.read())
    if m:
        return re.findall(r'"([^"]+)"', m.group(1))
    return ["aws-foundational-security-best-practices/v/1.0.0", "cis-aws-foundations-benchmark/v/5.0.0"]   # account/variables.tf's default


def account_vars(values, made, extra):
    return dict(name=values["name"], key_arn=made["KeyArn"], record_bucket=made["RecordBucket"], trail_log_group=made["TrailLogGroup"], **extra)


def server_vars(values, made, topic):
    return dict(environment=values["environment"], deploy_role_arn=made["DeployRoleArn"], boundary_arn=made["BoundaryArn"], alert_topic_arn=topic)


def alert_topic(read, values):
    want = "arn:aws:sns:%s:%s:%s-alerts" % (values["region"], values["account_id"], values["name"])
    if want not in [t["TopicArn"] for t in read.call("sns", "list_topics").get("Topics", [])]:
        raise Stop("Run `stack.py account` first: the server's alarms have nowhere to go.")
    return want


def server(admin, values, args):
    read = Reader(admin, values["region"])
    made = outputs(admin.client("cloudformation"), values)
    ok, text = quota(read, tfvar(values["folder"], "server", "instance_type", "t3.xlarge"), tfvar(values["folder"], "server", "name"))
    say(text)
    if not ok:
        raise Stop("Nothing was made.")
    session = deploy_session(admin, values, args)
    tf = Terraform("server", session, values, made, server_vars(values, made, alert_topic(read, values)))
    tf.init()
    if "aws_ssm_document.session" not in tf.state():
        docs = read.call("ssm", "list_documents", Filters=[{"Key": "Owner", "Values": ["Self"]}])["DocumentIdentifiers"]
        if any(d["Name"] == "SSM-SessionManagerRunShell" for d in docs):
            adopt(tf, {"aws_ssm_document.session": "SSM-SessionManagerRunShell"})

    # The certificate first. Everything else waits for it, and it waits for the parent domain to hand this one over.
    domain = tfvar(values["folder"], "server", "domain")
    if not certificate_ready(read, domain):
        tf.apply_only("aws_route53_record.issuers", "aws_route53_record.certificate")
        for _ in range(4):
            if certificate_ready(read, domain):
                break
            time.sleep(15)
        else:
            say("\nBy hand: hand %s over to this account. In the parent domain's DNS, remove every record named %s, then add" % (domain, domain))
            for n in tf.output("name_servers") or []:
                say("  NS  %s  ->  %s" % (domain, n))
            say("Nothing else is set there, now or later. AWS checks every few minutes. Then run the same command again.")
            return 3
    tf.apply(args.yes)
    say("\nBy hand, once:")
    arns = tf.output("secret_arns") or {}
    say("  1. The secrets. The server waits an hour for them. Each command reads the value from a prompt, so it stays out of your history:")
    for k in sorted(arns):
        say("       read -rs V && printf '%%s' \"$V\" | aws secretsmanager put-secret-value --region %s --secret-id %s --secret-string file:///dev/stdin; unset V   # %s"
            % (values["region"], arns[k], "openssl rand -hex 32 is a good value" if k == "door-secret" else k))
    for who, arn in sorted((tf.output("staff_role_arns") or {}).items()):
        say("  Staff: %s opens a session with the role %s" % (who, arn))
    say("  2. People: aws cognito-idp admin-create-user --region %s --user-pool-id %s --username <email> --user-attributes Name=email,Value=<email> Name=email_verified,Value=true"
        % (values["region"], tf.output("user_pool_id")))
    return 0


def certificate_ready(read, domain):
    """Issued? Says why when AWS has refused, since the refusal is otherwise a silent half-hour wait."""
    for c in read.call("acm", "list_certificates").get("CertificateSummaryList", []):
        if c["DomainName"] != domain:
            continue
        d = read.call("acm", "describe_certificate", CertificateArn=c["CertificateArn"])["Certificate"]
        if d["Status"] == "ISSUED":
            return True
        if d["Status"] == "FAILED":
            why = d.get("FailureReason", "no reason given")
            raise Stop("AWS refused the certificate for %s: %s.%s\nDelete it (aws acm delete-certificate --certificate-arn %s) and run this again." % (
                domain, why, " Something other than this account answers for the domain: check its NS record at the parent." if why == "CAA_ERROR" else "", c["CertificateArn"]))
    return False


# ── delete ──────────────────────────────────────────────────────────────────

def lock_is_final(vault, now):
    """True when nobody can take the lock off any more and there are copies under it."""
    when = vault.get("LockDate")
    return bool(vault.get("Locked") and when and when <= now and vault.get("NumberOfRecoveryPoints", 0))


LOCKED = """
##############################################################################
 THE BACKUPS ARE LOCKED FOR GOOD. Nothing was deleted.

 The three days in which the lock could still be removed ended on {when}.
 Nobody can delete the {n} server copies before their time, AWS included.

 Stop new ones, wait for the last to expire (7 days after it was made), then
 run this again. An empty vault can be deleted, locked or not:

   aws backup list-backup-plans --region {region}
   aws backup list-backup-selections --region {region} --backup-plan-id <id>
   aws backup delete-backup-selection --region {region} --backup-plan-id <id> --selection-id <id>
##############################################################################"""


def delete(admin, values, args):
    if values["environment"] != "rehearsal":
        raise Stop("This is a live account. delete works on a rehearsal only: README.md, \"When an agreement ends\", has the steps for a live one.")
    if args.finish:
        return finish(admin.client("s3"), values)
    cfn, read = admin.client("cloudformation"), Reader(admin, values["region"])
    made = outputs(cfn, values)
    if args.stage == "server":
        deploy = deploy_session(admin, values, args)
        tf = Terraform("server", deploy, values, made, server_vars(values, made, "arn:aws:sns:%s:%s:%s-alerts" % (values["region"], values["account_id"], values["name"])))
        tf.init()
        vault = tf.output("backup_vault")
        if vault:
            v = read.call("backup", "describe_backup_vault", BackupVaultName=vault)
            if lock_is_final(v, dt.datetime.now(dt.timezone.utc)):
                raise Stop(LOCKED.format(when=v["LockDate"], n=v["NumberOfRecoveryPoints"], region=values["region"]))
        groups = tf.output("log_groups") or []
        if not args.yes and input("This deletes the server, its data and every backup. Type the server's name to go on: ").strip() != tfvar(values["folder"], "server", "name"):
            raise Stop("Nothing was done.")
        let_go_of_ledger(tf, deploy.client("s3"))
        tf("destroy", "-auto-approve", "-input=false", "-target=aws_instance.server", *tf.vars)
        guardduty_leaves(deploy.client("ec2"), tf.output("vpc_id"))
        tf("destroy", "-auto-approve", "-input=false", *tf.vars)
        sweep_logs(admin.client("logs"), groups)
    elif args.stage == "account":
        # As the administrator: the deploy role's boundary refuses to turn a detector off.
        _, extra = already_on(read, values)
        tf = Terraform("account", admin, values, made, account_vars(values, made, extra))
        tf.init()
        tf("destroy", *(["-auto-approve", "-input=false"] if args.yes else []), *tf.vars)
    else:
        left = states_in_use(admin.client("s3"), made["StateBucket"])
        if left:
            raise Stop("Terraform still looks after things here: %s. Delete those first, or nothing will know about them." % ", ".join(left))
        if not args.yes and input("This erases the account's audit record. Type the account id to go on: ").strip() != values["account_id"]:
            raise Stop("Nothing was done.")
        admin.client("cloudtrail").stop_logging(Name=made["TrailName"])
        for b in (made["RecordBucket"], made["StateBucket"]):
            empty_bucket(admin.client("s3"), b)
        # The key's policy refuses its own deletion to everyone. This is the administrator taking that sentence out.
        kms = admin.client("kms")
        p = json.loads(kms.get_key_policy(KeyId=made["KeyArn"], PolicyName="default")["Policy"])
        p["Statement"] = [x for x in p["Statement"] if x.get("Sid") != "NobodyEndsIt"]
        kms.put_key_policy(KeyId=made["KeyArn"], PolicyName="default", Policy=json.dumps(p))
        cfn.delete_stack(StackName=stack_name(values))
        cfn.get_waiter("stack_delete_complete").wait(StackName=stack_name(values))
        say("Deleted. Its key is destroyed in 7 days, the shortest AWS allows. The account defaults stay as they are.")
    say("Check with: stack.py leftovers")


def guardduty_leaves(ec2, vpc, tries=40, wait=15, sleep=time.sleep):
    """GuardDuty puts an endpoint and a security group of its own in the network for its agent. AWS leaves both behind, and the
    network can't be deleted around them."""
    if not vpc:
        return
    mine = [{"Name": "vpc-id", "Values": [vpc]}, {"Name": "tag:GuardDutyManaged", "Values": ["true"]}]
    for i in range(tries):
        ends = [e for e in ec2.describe_vpc_endpoints(Filters=mine)["VpcEndpoints"] if e["State"].lower() != "deleted"]
        ready = [e["VpcEndpointId"] for e in ends if e["State"].lower() != "deleting"]
        if ready:
            ec2.delete_vpc_endpoints(VpcEndpointIds=ready)
        if not ends:
            break
        sleep(wait)
    else:
        raise Stop("GuardDuty's endpoint in %s is still being deleted. Run the same command again in a few minutes." % vpc)
    for g in ec2.describe_security_groups(Filters=mine)["SecurityGroups"]:
        ec2.delete_security_group(GroupId=g["GroupId"])


LEDGER_PARTS = ("aws_s3_bucket.ledger", "aws_s3_bucket_object_lock_configuration.ledger", "aws_s3_bucket_server_side_encryption_configuration.ledger",
                "aws_s3_bucket_lifecycle_configuration.ledger", "aws_s3_bucket_policy.ledger", 'aws_s3_bucket_public_access_block.all["ledger"]',
                'aws_s3_bucket_ownership_controls.all["ledger"]', 'aws_s3_bucket_versioning.all["ledger"]')


def let_go_of_ledger(tf, s3):
    """The ledger's bucket can't be deleted while its lock holds, so Terraform stops looking after it and `--finish` removes it
    later. Its policy lets only the deploy role change it. That role may be gone by then, so the policy goes now; the lock itself
    needs no policy."""
    bucket = tf.output("ledger_bucket")
    have = tf.state()
    parts = [x for x in LEDGER_PARTS if x in have]
    if bucket:
        s3.delete_bucket_policy(Bucket=bucket)
    if parts:
        tf("state", "rm", *parts)
        say("%s is locked. Delete it after its day is up: stack.py delete VALUES server --finish" % bucket)


def ledger_buckets(names, server):
    return [b for b in names if re.fullmatch(re.escape(server) + r"-[0-9a-f]{6}-ledger", b)]


def finish(s3, values):
    """Delete the ledger buckets whose locks have run out. Says when, for one whose lock has not."""
    server = tfvar(values["folder"], "server", "name")
    todo = ledger_buckets([b["Name"] for b in s3.list_buckets()["Buckets"]], server)
    if not todo:
        say("No ledger bucket is left for %s" % server)
        return 0
    waiting = 0
    for b in todo:
        free = lock_ends(s3, b)
        if free and free > dt.datetime.now(dt.timezone.utc):
            say("%s: locked until %s. Run this again after that." % (b, free.strftime("%Y-%m-%d %H:%M UTC")))
            waiting = 3
            continue
        empty_bucket(s3, b)
        s3.delete_bucket(Bucket=b)
        say("Deleted %s" % b)
    return waiting


def lock_ends(s3, bucket):
    """When the last version's lock ends, or None for an empty bucket. A bucket's lock counts from each version's own write."""
    rule = s3.get_object_lock_configuration(Bucket=bucket)["ObjectLockConfiguration"]["Rule"]["DefaultRetention"]
    newest = None
    for page in s3.get_paginator("list_object_versions").paginate(Bucket=bucket):
        for v in page.get("Versions", []):
            newest = max(newest or v["LastModified"], v["LastModified"])
    return newest + dt.timedelta(days=rule["Days"]) if newest else None


def sweep_logs(logs, groups, tries=4, wait=30, sleep=time.sleep):
    """A last delivery from the network or the firewall can bring a deleted log group back, without its key or its expiry."""
    for n in range(tries):
        back = [g for g in groups if any(x["logGroupName"] == g for x in logs.describe_log_groups(logGroupNamePrefix=g)["logGroups"])]
        for g in back:
            logs.delete_log_group(logGroupName=g)
            say("A late delivery brought back %s: deleted again" % g)
        if n < tries - 1:
            sleep(wait)


def states_in_use(s3, bucket):
    out = []
    for page in s3.get_paginator("list_objects_v2").paginate(Bucket=bucket):
        for o in page.get("Contents", []):
            if o["Key"].endswith(".tfstate"):
                n = sum(1 for r in json.loads(s3.get_object(Bucket=bucket, Key=o["Key"])["Body"].read()).get("resources", []) if r.get("mode") == "managed")
                if n:
                    out.append("%s (%d resources)" % (o["Key"], n))
    return out


def empty_bucket(s3, bucket):
    """Every version. The bucket's own policy forbids it, so that goes first: this is the administrator's to do."""
    s3.delete_bucket_policy(Bucket=bucket)
    n = 0
    for page in s3.get_paginator("list_object_versions").paginate(Bucket=bucket):
        ids = [{"Key": v["Key"], "VersionId": v["VersionId"]} for v in page.get("Versions", []) + page.get("DeleteMarkers", [])]
        if ids:
            r = s3.delete_objects(Bucket=bucket, Delete={"Objects": ids, "Quiet": True})
            if r.get("Errors"):
                raise Stop("%s could not be emptied: %s" % (bucket, r["Errors"][0]))
            n += len(ids)
    say("Emptied %s: %d versions" % (bucket, n))


# ── leftovers ───────────────────────────────────────────────────────────────

LEFT, PENDING, WAITING, SETTING = "left", "pending", "waiting", "setting"


def _tag(x, key="Name"):
    return next((t["Value"] for t in x.get("Tags", []) if t.get("Key") == key), "")


def _state(x):
    return LEFT if x.get("State", x.get("state", "")) not in ("deleted", "deleting", "terminated") else None


# (service, call, arguments, where the list is, its id, what kind of leftover it is; None means none)
REGIONAL = [
    ("ec2", "describe_instances", {}, lambda r: [i for x in r["Reservations"] for i in x["Instances"]], "InstanceId", lambda x: None if x["State"]["Name"] == "terminated" else LEFT),
    ("ec2", "describe_volumes", {}, "Volumes", "VolumeId", None),
    ("ec2", "describe_snapshots", {"OwnerIds": ["self"]}, "Snapshots", "SnapshotId", None),
    ("ec2", "describe_images", {"Owners": ["self"]}, "Images", "ImageId", None),
    ("ec2", "describe_vpcs", {}, "Vpcs", "VpcId", lambda x: SETTING if x.get("IsDefault") else LEFT),
    ("ec2", "describe_addresses", {}, "Addresses", "AllocationId", None),
    ("ec2", "describe_nat_gateways", {}, "NatGateways", "NatGatewayId", _state),
    ("ec2", "describe_vpc_endpoints", {}, "VpcEndpoints", "VpcEndpointId", _state),
    ("ec2", "describe_network_interfaces", {}, "NetworkInterfaces", "NetworkInterfaceId", None),
    ("ec2", "describe_security_groups", {}, "SecurityGroups", "GroupId", lambda x: SETTING if x["GroupName"] == "default" else LEFT),
    ("ec2", "describe_key_pairs", {}, "KeyPairs", "KeyName", None),
    ("ec2", "describe_flow_logs", {}, "FlowLogs", "FlowLogId", None),
    ("ec2", "describe_launch_templates", {}, "LaunchTemplates", "LaunchTemplateName", None),
    ("elbv2", "describe_load_balancers", {}, "LoadBalancers", "LoadBalancerArn", None),
    ("elbv2", "describe_target_groups", {}, "TargetGroups", "TargetGroupArn", None),
    ("autoscaling", "describe_auto_scaling_groups", {}, "AutoScalingGroups", "AutoScalingGroupName", None),
    ("rds", "describe_db_instances", {}, "DBInstances", "DBInstanceIdentifier", None),
    ("rds", "describe_db_clusters", {}, "DBClusters", "DBClusterIdentifier", None),
    ("eks", "list_clusters", {}, "clusters", None, None),
    ("ecs", "list_clusters", {}, "clusterArns", None, None),
    ("ecr", "describe_repositories", {}, "repositories", "repositoryName", None),
    ("efs", "describe_file_systems", {}, "FileSystems", "FileSystemId", None),
    ("lambda", "list_functions", {}, "Functions", "FunctionName", None),
    ("dynamodb", "list_tables", {}, "TableNames", None, None),
    ("sqs", "list_queues", {}, "QueueUrls", None, None),
    ("sns", "list_topics", {}, "Topics", "TopicArn", None),
    ("events", "list_rules", {}, "Rules", "Name", lambda x: SETTING if x.get("ManagedBy") else LEFT),
    ("cloudformation", "list_stacks", {}, "StackSummaries", "StackName", lambda x: None if x["StackStatus"] == "DELETE_COMPLETE" else LEFT),
    ("cloudwatch", "describe_alarms", {}, "MetricAlarms", "AlarmName", None),
    ("logs", "describe_log_groups", {}, "logGroups", "logGroupName", None),
    ("cloudtrail", "describe_trails", {"includeShadowTrails": False}, "trailList", "TrailARN", None),
    ("secretsmanager", "list_secrets", {"IncludePlannedDeletion": True}, "SecretList", "Name", lambda x: WAITING if x.get("DeletedDate") else LEFT),
    ("ssm", "describe_parameters", {}, "Parameters", "Name", None),
    ("ssm", "list_documents", {"Filters": [{"Key": "Owner", "Values": ["Self"]}]}, "DocumentIdentifiers", "Name", None),
    ("cognito-idp", "list_user_pools", {"MaxResults": 60}, "UserPools", "Id", None),
    ("wafv2", "list_web_acls", {"Scope": "REGIONAL"}, "WebACLs", "Name", None),
    ("acm", "list_certificates", {}, "CertificateSummaryList", "CertificateArn", None),
    ("backup", "list_backup_plans", {}, "BackupPlansList", "BackupPlanName", None),
    ("route53resolver", "list_firewall_rule_groups", {}, "FirewallRuleGroups", "Name", lambda x: LEFT if x.get("ShareStatus") != "SHARED_WITH_ME" else SETTING),
    ("route53resolver", "list_resolver_query_log_configs", {}, "ResolverQueryLogConfigs", "Name", None),
    ("guardduty", "list_detectors", {}, "DetectorIds", None, None),
    ("config", "describe_configuration_recorders", {}, "ConfigurationRecorders", "name", None),
    ("accessanalyzer", "list_analyzers", {}, "analyzers", "arn", None),
    ("resourcegroupstaggingapi", "get_resources", {}, "ResourceTagMappingList", "ResourceARN", None),   # anything tagged that no line above names
]
GLOBAL = [
    ("iam", "list_roles", {}, "Roles", "RoleName", lambda x: SETTING if x["Path"].startswith("/aws-service-role/") else LEFT),
    ("iam", "list_policies", {"Scope": "Local"}, "Policies", "PolicyName", None),
    ("iam", "list_users", {}, "Users", "UserName", None),
    ("iam", "list_instance_profiles", {}, "InstanceProfiles", "InstanceProfileName", None),
    ("route53", "list_hosted_zones", {}, lambda r: [dict(z, Id=z["Id"].split("/")[-1]) for z in r.get("HostedZones") or []], "Id", None),
    ("cloudfront", "list_distributions", {}, lambda r: r.get("DistributionList", {}).get("Items", []), "Id", None),
]


def _rows(read, region, line):
    service, op, kw, where, ident, kind = line
    got = read.call(service, op, region, **kw)
    items = where(got) if callable(where) else got.get(where) or []
    out = []
    for x in items:
        k = kind(x) if kind else LEFT
        if k:
            out.append({"kind": k, "service": service, "region": region, "id": x if ident is None else x.get(ident, "?"), "name": _tag(x) if isinstance(x, dict) else "", "of": _of(x)})
    return out


def _of(x):
    """What this belongs to, when AWS or another resource made it: an instance id, or "AWS"."""
    if not isinstance(x, dict):
        return ""
    for a in [x.get("Attachment") or {}] + (x.get("Attachments") or []):
        if isinstance(a, dict) and a.get("InstanceId"):
            return a["InstanceId"]
    if x.get("RequesterManaged") or any(t.get("Key", "").startswith("aws:") for t in x.get("Tags", []) if isinstance(t, dict)):
        return "AWS"
    return ""


def _buckets(read):
    out = []
    for b in read.call("s3", "list_buckets")["Buckets"]:
        row = {"kind": LEFT, "service": "s3", "region": "global", "id": b["Name"], "name": "", "of": ""}
        if re.fullmatch(r"[a-z0-9-]+-[0-9a-f]{6}-ledger", b["Name"]):
            r = read.call("s3", "get_object_lock_configuration", Bucket=b["Name"])["ObjectLockConfiguration"].get("Rule", {}).get("DefaultRetention", {})
            row.update(kind=PENDING, name="locked %s day(s) from its last write. Then: stack.py delete VALUES server --finish" % r.get("Days", "?"))
        out.append(row)
    return out


def _keys(read, region):
    out = []
    for k in read.call("kms", "list_keys", region)["Keys"]:
        m = read.call("kms", "describe_key", region, KeyId=k["KeyId"])["KeyMetadata"]
        if m.get("KeyManager") == "CUSTOMER":
            out.append({"kind": WAITING if m["KeyState"] == "PendingDeletion" else LEFT, "service": "kms", "region": region, "id": m["KeyId"], "name": m.get("Description", "")})
    return out


def _vaults(read, region):
    out = []
    for v in read.call("backup", "list_backup_vaults", region)["BackupVaultList"]:
        name = v["BackupVaultName"]
        points = v.get("NumberOfRecoveryPoints", 0)
        ours = name not in ("Default", "aws/efs/automatic-backup-vault")
        if ours or points:
            out.append({"kind": LEFT, "service": "backup", "region": region, "id": name, "name": "%d recovery points" % points})
    return out


def _hub(read, region):
    try:
        return [{"kind": LEFT, "service": "securityhub", "region": region, "id": read.call("securityhub", "describe_hub", region)["HubArn"], "name": ""}]
    except Unread as e:
        if e.code == "InvalidAccessException":   # its way of saying it is not on
            return []
        raise


def _inspector(read, region):
    s = read.call("inspector2", "batch_get_account_status", region)["accounts"]
    return [{"kind": LEFT, "service": "inspector2", "region": region, "id": a["accountId"], "name": "on"} for a in s if a["state"]["status"] not in ("DISABLED", "DISABLING")]


def leftovers(read, account_id, workers=16):
    """Everything still there, and everything that could not be read. Neither list being empty is claimed by the other."""
    from concurrent.futures import ThreadPoolExecutor
    unread, jobs = [], []
    try:
        regions = sorted(r["RegionName"] for r in read.call("ec2", "describe_regions")["Regions"])
    except Unread as e:
        return {"regions": [], "found": [], "unread": [{"service": "ec2", "region": "every region", "code": e.code}], "asked": 0}
    for r in regions:
        jobs += [(line[0], r, lambda r=r, line=line: _rows(read, r, line)) for line in REGIONAL]
        jobs += [("kms", r, lambda r=r: _keys(read, r)), ("backup", r, lambda r=r: _vaults(read, r)),
                 ("securityhub", r, lambda r=r: _hub(read, r)), ("inspector2", r, lambda r=r: _inspector(read, r))]
    jobs = [j for j in jobs if read.offered(j[0], j[1])]
    jobs += [(line[0], read.region, lambda line=line: _rows(read, read.region, line)) for line in GLOBAL]
    jobs.append(("s3", read.region, lambda: _buckets(read)))
    jobs.append(("budgets", read.region, lambda: [{"kind": LEFT, "service": "budgets", "region": "global", "id": b["BudgetName"], "name": ""}
                                                  for b in read.call("budgets", "describe_budgets", AccountId=account_id).get("Budgets", [])]))
    found = []

    def one(job):
        try:
            return job[2](), None
        except Unread as e:
            return [], {"service": e.service, "region": e.region, "code": e.code}
        except (KeyError, TypeError, AttributeError) as e:   # an answer in a shape this does not know is not an empty one
            return [], {"service": job[0], "region": job[1], "code": "unexpected answer: %r" % e}
    with ThreadPoolExecutor(workers) as pool:
        for rows, miss in pool.map(one, jobs):
            found += rows
            if miss:
                unread.append(miss)
    named = [x["id"] for x in found if x["service"] != "resourcegroupstaggingapi"]
    waiting = [x["id"] for x in found if x["kind"] == WAITING]
    kept = []
    for x in found:
        if x["service"] == "resourcegroupstaggingapi":
            tail = re.split(r"[:/]", x["id"])[-1]
            if x["id"] in named or tail in named or tail in waiting:
                continue   # listed already, under its own service
            x["name"] = "tagged. AWS keeps listing a deleted thing here for a while"
        kept.append(x)
    order = {LEFT: 0, PENDING: 1, WAITING: 2, SETTING: 3}
    kept.sort(key=lambda x: (order[x["kind"]], x["service"], x["region"], str(x["id"])))
    return {"regions": regions, "found": kept, "unread": unread, "asked": len(jobs)}


def print_leftovers(r):
    heads = {LEFT: "Still there", PENDING: "Pending: one more step, once its lock has run out", WAITING: "Deleted, waiting out the time AWS keeps it (nothing to do)", SETTING: "Came with the account"}
    for kind, head in heads.items():
        rows = [x for x in r["found"] if x["kind"] == kind]
        say("\n%s: %d" % (head, len(rows)))
        for x in rows if kind != SETTING else []:
            say("  %-24s %-15s %s  %s" % (x["service"], x["region"], x["id"], x["name"]))
    say("\nRead %d lists in %d regions. Could not read: %d" % (r["asked"], len(r["regions"]), len(r["unread"])))
    by = {}
    for u in r["unread"]:
        by.setdefault((u["service"], u["code"]), []).append(u["region"])
    for (service, code), where in sorted(by.items()):
        say("  %-24s %-28s %s" % (service, code, ", ".join(sorted(set(where)))))
    say("Not looked for: services this list does not name, unless what they hold is tagged. The bill is the last word.")


# ── the command ─────────────────────────────────────────────────────────────

def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("command", choices=["quota", "bootstrap", "account", "server", "delete", "leftovers"])
    p.add_argument("values", help="your folder of values")
    p.add_argument("stage", nargs="?", choices=["server", "account", "bootstrap"], help="for delete")
    p.add_argument("--profile", help="the AWS CLI sign-in of the account's administrator")
    p.add_argument("--mfa-serial")
    p.add_argument("--mfa-code")
    p.add_argument("--session-name", help="who you are, one of deploy_session_names")
    p.add_argument("--yes", action="store_true", help="don't stop to show the plan and ask")
    p.add_argument("--json", action="store_true", help="leftovers as JSON")
    p.add_argument("--finish", action="store_true", help="delete server: the ledger bucket, the day after")
    args = p.parse_args(argv)
    try:
        if args.command == "delete" and not args.stage:
            raise Stop("Say what to delete: server, then account, then bootstrap.")
        values = load_values(args.values)
        admin = administrator(values, args.profile)
        if args.command == "quota":
            ok, text = quota(Reader(admin, values["region"]), tfvar(values["folder"], "server", "instance_type", "t3.xlarge"), tfvar(values["folder"], "server", "name"))
            say(text)
            return 0 if ok else 2
        if args.command == "leftovers":
            r = leftovers(Reader(admin, values["region"]), values["account_id"])
            say(json.dumps(r, indent=1)) if args.json else print_leftovers(r)
            return 2 if r["unread"] else 1 if any(x["kind"] in (LEFT, PENDING) for x in r["found"]) else 0
        return {"bootstrap": bootstrap, "account": account, "server": server, "delete": delete}[args.command](admin, values, args) or 0
    except (Stop, Unread) as e:
        print("\n%s" % e, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
