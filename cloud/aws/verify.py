#!/usr/bin/env python3
"""Measure one amux server in AWS against what we say about it. Reads only.

  verify.py VALUES --profile <sign-in> [--json out.json] [--md out.md] [--account-only]

VALUES is stack.py's folder. The two .built.json files stack.py leaves there say what was planned and made, and the last two
controls hold the account to them.

Each control prints the value AWS gave and one of three answers: pass, FAIL, or not measured. Not measured means AWS did not
answer (its error code is printed), and it is never counted as a pass. Exit status 0 when every control passed, 1 when one
failed, 2 when none failed and one could not be measured or is still open.

The audit role made by bootstrap.yaml has exactly the rights this needs.
"""
import argparse
import datetime as dt
import json
import os
import re
import sys
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from awsread import Reader, Unread  # noqa: E402

PUBLIC_PATHS = "^/(pub/([0-9a-f]{32}|sign)|a/[0-9a-f]{32})(/.*)?$"   # server/edge.tf, and cloud/desktop/caddy-public-links.caddy on the server
COUNTED_ON_PURPOSE = {"SizeRestrictions_BODY", "SizeRestrictions_Cookie_HEADER", "CrossSiteScripting_BODY", "GenericLFI_BODY", "GenericRFI_BODY", "EC2MetaDataSSRF_BODY"}
# How each service says "there is none", which is an answer.
NONE = {"NoSuchPublicAccessBlockConfiguration", "ServerSideEncryptionConfigurationNotFoundError", "NoSuchLifecycleConfiguration",
        "NoSuchBucketPolicy", "ResourceNotFoundException", "NoSuchEntity", "WAFNonexistentItemException", "LoadBalancerNotFound",
        "InvalidDocument", "TrailNotFoundException", "NotFoundException", "ObjectLockConfigurationNotFoundError"}
CONTROLS = []
MUST_REFUSE = ["cloudtrail:StopLogging", "cloudtrail:DeleteTrail", "cloudtrail:UpdateTrail", "kms:ScheduleKeyDeletion", "kms:DisableKey", "s3:PutAccountPublicAccessBlock",
               "ec2:DisableEbsEncryptionByDefault", "guardduty:DeleteDetector", "backup:DeleteRecoveryPoint", "s3:PutBucketObjectLockConfiguration", "ssm:StartSession", "iam:CreateUser", "iam:CreateRole",
               "iam:AttachRolePolicy", "iam:PutRolePolicy", "iam:UpdateAssumeRolePolicy", "iam:PassRole", "iam:DeleteRole", "iam:CreateSAMLProvider", "iam:CreateOpenIDConnectProvider"]


class Absent(Exception):
    """The thing a control measures is not there: a fail, with these words."""


class Open(Exception):
    """Known, not done, and allowed in a rehearsal. Never counted as a pass."""


def control(ident, part, title, term):
    def add(f):
        CONTROLS.append({"id": ident, "part": part, "title": title, "term": term, "run": f})
        return f
    return add


class Account:
    """What the controls ask, each answer fetched once."""

    def __init__(self, read, account_id, name, server, live, now=None, built=None, people=(), organization=""):
        self.read, self.id, self.name, self.server, self.live = read, account_id, name, server, live
        self.built, self.people = built or {}, set(people)
        self.deploy = "arn:aws:iam::%s:role/%s-deploy" % (account_id, name)
        self.svc = "%s-svc-%s-" % (name, server)   # every role the server's files make
        self.organization = organization   # the account that manages this one, when the values name it
        self.now = now or dt.datetime.now(dt.timezone.utc)
        self._kept = {}

    def ask(self, service, op, none=None, **kw):
        key = json.dumps([service, op, kw], sort_keys=True, default=str)
        if key not in self._kept:
            try:
                self._kept[key] = self.read.call(service, op, **kw)
            except Unread as e:
                if e.code not in NONE and not (service == "securityhub" and e.code == "InvalidAccessException"):
                    raise
                self._kept[key] = None
        got = self._kept[key]
        return none if got is None else got

    def one(self, rows, what):
        if not rows:
            raise Absent("there is no " + what)
        return rows[0]

    def everything(self):
        """stack.py's list of all there is in the account, read once."""
        if "everything" not in self._kept:
            import stack
            self._kept["everything"] = stack.leftovers(self.read, self.id)
        return self._kept["everything"]

    # ── the pieces ──
    def domain(self):
        """The name the certificate on the front door is for."""
        arn = self.one([c["CertificateArn"] for x in self.listeners() if x["Port"] == 443 for c in x.get("Certificates", [])], "certificate")
        return self.ask("acm", "describe_certificate", CertificateArn=arn)["Certificate"].get("DomainName", "")

    def trail(self):
        return self.one([t for t in self.ask("cloudtrail", "describe_trails", includeShadowTrails=False)["trailList"] if t["Name"] == self.name], "trail named " + self.name)

    def instance(self):
        rows = self.ask("ec2", "describe_instances", Filters=[{"Name": "tag:amux:server", "Values": [self.server]}])["Reservations"]
        return self.one([i for r in rows for i in r["Instances"] if i["State"]["Name"] not in ("terminated", "shutting-down")], "server tagged " + self.server)

    def groups(self):
        i = self.instance()
        return self.ask("ec2", "describe_security_groups", Filters=[{"Name": "vpc-id", "Values": [i["VpcId"]]}])["SecurityGroups"]

    def balancer(self):
        return self.one((self.ask("elbv2", "describe_load_balancers", Names=[self.server]) or {}).get("LoadBalancers"), "load balancer named " + self.server)

    def listeners(self):
        return self.ask("elbv2", "describe_listeners", LoadBalancerArn=self.balancer()["LoadBalancerArn"])["Listeners"]

    def pool(self):
        p = self.one([p for p in self.ask("cognito-idp", "list_user_pools", MaxResults=60)["UserPools"] if p["Name"] == self.server], "sign-in pool named " + self.server)
        return self.ask("cognito-idp", "describe_user_pool", UserPoolId=p["Id"])["UserPool"]

    def bucket(self, ending):
        return self.one([b["Name"] for b in self.ask("s3", "list_buckets")["Buckets"] if b["Name"].startswith(self.server + "-") and b["Name"].endswith("-" + ending)], "%s bucket for %s" % (ending, self.server))

    def policy(self, bucket):
        p = self.ask("s3", "get_bucket_policy", Bucket=bucket)
        return json.loads(p["Policy"])["Statement"] if p else []


def only_deploy(a, statements, need):
    """Is every action in `need` refused to everyone but the deploy role?"""
    return any(s["Effect"] == "Deny" and s["Principal"] in ("*", {"AWS": "*"}) and s.get("Condition") == {"ArnNotEquals": {"aws:PrincipalArn": a.deploy}} and need <= set(listed(s["Action"])) for s in statements)


def lock_on(a, bucket):
    c = (a.ask("s3", "get_object_lock_configuration", Bucket=bucket) or {}).get("ObjectLockConfiguration", {})
    r = c.get("Rule", {}).get("DefaultRetention", {})
    return (r.get("Mode"), r.get("Days", 0)) if c.get("ObjectLockEnabled") == "Enabled" else (None, 0)


KEEPING = {"s3:DeleteObject", "s3:DeleteObjectVersion", "s3:BypassGovernanceRetention", "s3:PutObjectRetention", "s3:PutBucketObjectLockConfiguration", "s3:PutLifecycleConfiguration", "s3:PutBucketVersioning", "s3:PutBucketPolicy"}


def listed(x):
    return x if isinstance(x, list) else [x]


def bucket_kept(a, bucket, days=None):
    """The things every bucket that holds a record or a backup has. Returns (ok, facts)."""
    v = a.ask("s3", "get_bucket_versioning", none={}, Bucket=bucket).get("Status", "off")
    e = a.ask("s3", "get_bucket_encryption", none={}, Bucket=bucket).get("ServerSideEncryptionConfiguration", {}).get("Rules", [])
    e = e[0]["ApplyServerSideEncryptionByDefault"] if e else {}
    pab = a.ask("s3", "get_public_access_block", none={}, Bucket=bucket).get("PublicAccessBlockConfiguration", {})
    tls = any(s["Effect"] == "Deny" and s.get("Condition", {}).get("Bool", {}).get("aws:SecureTransport") == "false" for s in a.policy(bucket))
    ok = v == "Enabled" and e.get("SSEAlgorithm") == "aws:kms" and ":key/" in e.get("KMSMasterKeyID", "") and len(pab) == 4 and all(pab.values()) and tls
    facts = "versions %s, encryption %s, public access %s, TLS only %s" % (v, e.get("SSEAlgorithm", "none"), "blocked" if len(pab) == 4 and all(pab.values()) else "NOT blocked", "yes" if tls else "NO")
    if days:
        rules = [r for r in a.ask("s3", "get_bucket_lifecycle_configuration", none={"Rules": []}, Bucket=bucket)["Rules"] if r["Status"] == "Enabled"]
        kept = {r.get("Filter", {}).get("Prefix", r.get("Prefix", "")): r.get("Expiration", {}).get("Days") for r in rules}
        ok = ok and kept.get(days[0]) == days[1]
        facts += ", %s kept %s days" % (days[0] or "everything", kept.get(days[0]))
    return ok, facts


# ── the account ─────────────────────────────────────────────────────────────

@control("A1", "account", "Every change to the account is recorded, in every region, in files that show tampering", "SOC 2 CC7.2")
def trail(a):
    t = a.trail()
    s = a.ask("cloudtrail", "get_trail_status", Name=t["TrailARN"])
    facts = {"every region": t.get("IsMultiRegionTrail"), "file validation": t.get("LogFileValidationEnabled"), "own key": bool(t.get("KmsKeyId")), "recording now": s.get("IsLogging")}
    bad = s.get("LatestDeliveryError")
    return all(facts.values()) and not bad, "%s%s" % (facts, ", last delivery failed: " + bad if bad else "")


@control("A2", "account", "Nobody can erase that record", "SOC 2 CC7.2")
def record(a):
    b = a.trail()["S3BucketName"]
    ok, facts = bucket_kept(a, b)
    hold = any(s["Effect"] == "Deny" and s["Principal"] in ("*", {"AWS": "*"}) and "Condition" not in s and {"s3:DeleteObject", "s3:DeleteObjectVersion"} <= set(listed(s["Action"])) for s in a.policy(b))
    return ok and hold, facts + ", deletes refused for everyone %s" % ("yes" if hold else "NO")


@control("A3", "account", "No bucket in the account can be made public", "SOC 2 CC6.1")
def buckets_private(a):
    c = a.ask("s3control", "get_public_access_block", none={}, AccountId=a.id).get("PublicAccessBlockConfiguration", {})
    return len(c) == 4 and all(c.values()), c or "not set"


@control("A4", "account", "Every new disk is encrypted, and no disk copy can be shared", "DPA Annex II, encryption at rest")
def disks_default(a):
    e = a.ask("ec2", "get_ebs_encryption_by_default")["EbsEncryptionByDefault"]
    s = a.ask("ec2", "get_snapshot_block_public_access_state")["State"]
    return e is True and s == "block-all-sharing", "encrypted by default %s, snapshot sharing %s" % (e, s)


@control("A5", "account", "New servers answer metadata requests by token only", "SOC 2 CC6.1")
def metadata_default(a):
    m = a.ask("ec2", "get_instance_metadata_defaults")["AccountLevel"]
    return m.get("HttpTokens") == "required" and m.get("HttpPutResponseHopLimit") == 1, m


@control("A6", "account", "The root user has a second factor and no keys", "SOC 2 CC6.1")
def root(a):
    s = a.ask("iam", "get_account_summary")["SummaryMap"]
    return s["AccountMFAEnabled"] == 1 and s["AccountAccessKeysPresent"] == 0, "second factor %s, access keys %d" % ("on" if s["AccountMFAEnabled"] else "OFF", s["AccountAccessKeysPresent"])


@control("A7", "account", "Every person who can sign in to AWS has a second factor", "SOC 2 CC6.1")
def users(a):
    rows = [u["UserName"] for u in a.ask("iam", "list_users")["Users"]]
    bare = [u for u in rows if not a.ask("iam", "list_mfa_devices", UserName=u)["MFADevices"]]
    keys = [u for u in rows if any(k["Status"] == "Active" for k in a.ask("iam", "list_access_keys", UserName=u)["AccessKeyMetadata"])]
    return not bare, "%d users, without a second factor: %s, with a stored key: %s" % (len(rows), bare or "none", keys or "none")


@control("A8", "account", "Passwords for AWS are at least 14 characters", "SOC 2 CC6.1")
def passwords(a):
    p = a.ask("iam", "get_account_password_policy", none={}).get("PasswordPolicy")
    return bool(p) and p["MinimumPasswordLength"] >= 14, "not set" if not p else "%d characters, last %s refused" % (p["MinimumPasswordLength"], p.get("PasswordReusePrevention", 0))


@control("A9", "account", "The roles that build and run this can't touch the record or weaken the account", "SOC 2 CC6.3")
def boundary(a):
    want = "arn:aws:iam::%s:policy/%s-boundary" % (a.id, a.name)
    roles = [r["RoleName"] for r in a.ask("iam", "list_roles")["Roles"] if r["RoleName"] == a.name + "-deploy" or a.server and r["RoleName"].startswith(a.svc)]
    if a.name + "-deploy" not in roles:
        raise Absent("there is no %s-deploy role" % a.name)
    free = [r for r in roles if a.ask("iam", "get_role", RoleName=r)["Role"].get("PermissionsBoundary", {}).get("PermissionsBoundaryArn") != want]
    p = a.ask("iam", "get_policy", PolicyArn=want)
    if not p:
        raise Absent("the boundary policy is not there")
    doc = a.ask("iam", "get_policy_version", PolicyArn=want, VersionId=p["Policy"]["DefaultVersionId"])["PolicyVersion"]["Document"]
    doc = json.loads(urllib.parse.unquote(doc)) if isinstance(doc, str) else doc
    # A trailing * in the policy covers the names below it.
    says = [x for s in doc["Statement"] if s["Effect"] == "Deny" for x in listed(s.get("Action", []))]
    covers = lambda act: any(re.fullmatch(re.escape(x).replace(r"\*", ".*"), act) for x in says)
    lost = [x for x in MUST_REFUSE if not covers(x)]
    region = any(s["Effect"] == "Deny" and s.get("Condition", {}).get("StringNotEquals", {}).get("aws:RequestedRegion") in (a.read.region, [a.read.region]) for s in doc["Statement"])
    return not free and not lost and region, "%d roles, without the boundary: %s; what it no longer refuses: %s; other regions refused %s" % (len(roles), free or "none", lost or "nothing", "yes" if region else "NO")


@control("A17", "account", "One named person can read the settings, and nothing else", "SOC 2 CC6.3")
def auditor(a):
    r = a.ask("iam", "get_role", RoleName=a.name + "-audit")
    if not r:
        return None, "no auditor is named in the values"
    d = r["Role"]["AssumeRolePolicyDocument"]
    d = json.loads(urllib.parse.unquote(d)) if isinstance(d, str) else d
    who = [p for s in d["Statement"] for p in listed(s["Principal"].get("AWS", "?"))]
    extra = [p["PolicyName"] for p in a.ask("iam", "list_attached_role_policies", RoleName=a.name + "-audit")["AttachedPolicies"] if p["PolicyName"] not in ("SecurityAudit", "ViewOnlyAccess")]
    named = len(who) == 1 and re.search(r":(user|role)/.+", who[0]) and "*" not in who[0]
    return bool(named) and not extra, "%s, added rights: %s" % (who, extra or "none")


@control("A10", "account", "GuardDuty watches for attacks", "SOC 2 CC7.2")
def guardduty(a):
    d = a.one(a.ask("guardduty", "list_detectors")["DetectorIds"], "detector")
    g = a.ask("guardduty", "get_detector", DetectorId=d)
    return g["Status"] == "ENABLED", "%s, findings sent every %s" % (g["Status"], g.get("FindingPublishingFrequency"))


@control("A11", "account", "AWS Config records how everything is set", "SOC 2 CC7.1")
def config(a):
    s = a.one(a.ask("config", "describe_configuration_recorder_status")["ConfigurationRecordersStatus"], "recorder")
    return s["recording"] is True and str(s.get("lastStatus")).lower() == "success", "recording %s, last delivery %s" % (s["recording"], s.get("lastStatus"))


@control("A12", "account", "Security Hub finds nothing critical or high", "SOC 2 CC7.1")
def hub(a):
    subs = a.ask("securityhub", "get_enabled_standards", none={"StandardsSubscriptions": []})["StandardsSubscriptions"]
    if not subs:
        raise Absent("no standard is on")
    names = [s["StandardsArn"].split("/", 1)[-1].split("/")[0] + " " + s["StandardsStatus"] for s in subs]
    eq = lambda v: [{"Value": x, "Comparison": "EQUALS"} for x in v]
    rows = a.ask("securityhub", "get_findings", Filters={"RecordState": eq(["ACTIVE"]), "WorkflowStatus": eq(["NEW", "NOTIFIED"]), "ComplianceStatus": eq(["FAILED"]), "SeverityLabel": eq(["CRITICAL", "HIGH"])})["Findings"]
    rows = [r for r in rows if r.get("Compliance", {}).get("Status") != "PASSED"]
    waiting = [n for n in names if not n.endswith("READY")]
    done = sum(r.get("Compliance", {}).get("Status") == "PASSED" for r in a.ask("securityhub", "get_findings", Filters={"RecordState": eq(["ACTIVE"]), "ComplianceStatus": eq(["PASSED"])})["Findings"])
    return not rows and not waiting and done > 0, "%s; checks passed: %s; critical or high failures: %d %s" % (", ".join(names), done or "none yet", len(rows), sorted({r.get("Compliance", {}).get("SecurityControlId") or r["Title"] for r in rows}))


@control("A13", "account", "Inspector finds no critical or high weakness in the server's software", "SOC 2 CC7.1")
def inspector(a):
    s = a.one(a.ask("inspector2", "batch_get_account_status")["accounts"], "Inspector account")
    on = s["resourceState"]["ec2"]["status"]
    i = a.instance()["InstanceId"]
    seen = a.ask("inspector2", "list_coverage", filterCriteria={"resourceId": [{"comparison": "EQUALS", "value": i}]})["coveredResources"]
    scan = seen[0].get("scanStatus", {}).get("statusCode") if seen else "never scanned"
    eq = lambda v: [{"comparison": "EQUALS", "value": x} for x in v]
    rows = a.ask("inspector2", "list_findings", filterCriteria={"findingStatus": eq(["ACTIVE"]), "severity": eq(["CRITICAL", "HIGH"]), "resourceId": eq([i])})["findings"]
    fix = sum(1 for r in rows if r.get("fixAvailable") == "YES")
    return on == "ENABLED" and scan == "ACTIVE" and not rows, "scanning %s, this server %s, critical or high: %d (%d have a fix)" % (on, scan, len(rows), fix)


@control("A14", "account", "Nothing here is shared with another account", "SOC 2 CC6.3")
def analyzer(a):
    z = a.one([x for x in a.ask("accessanalyzer", "list_analyzers")["analyzers"] if x["status"] == "ACTIVE"], "active analyzer")
    rows = a.ask("accessanalyzer", "list_findings_v2", analyzerArn=z["arn"], filter={"status": {"eq": ["ACTIVE"]}})["findings"]
    # A role for a person who signs in elsewhere is one of these too. A18 holds each of them to the people the values name.
    ours = {r.get("resource") for r in rows if r.get("resource", "").split(":role/")[-1] in outside(a)[0]}
    odd = sorted({r.get("resource", "?") for r in rows} - ours)
    return not odd, "shared: %s; roles for people the values name: %d" % (odd or "nothing", len(ours))


def outside(a):
    """(roles somebody outside this account may take, and the values name them; the ones they do not name)."""
    named, odd = {}, []
    for r in a.ask("iam", "list_roles")["Roles"]:
        if r.get("Path", "/").startswith("/aws-service-role/"):
            continue
        d = r.get("AssumeRolePolicyDocument") or a.ask("iam", "get_role", RoleName=r["RoleName"])["Role"]["AssumeRolePolicyDocument"]
        d = json.loads(urllib.parse.unquote(d)) if isinstance(d, str) else d
        for s in d["Statement"]:
            p = s.get("Principal", "?")
            for kind, who in (p.items() if isinstance(p, dict) else [("?", p)]):
                for w in listed(who):
                    if s["Effect"] == "Deny" or kind == "Service" and str(w).endswith(".amazonaws.com") or kind == "AWS" and re.match(r"arn:aws:(iam|sts)::%s:" % a.id, w):
                        continue
                    if kind == "AWS" and (w in a.people or a.organization and r["RoleName"] == "OrganizationAccountAccessRole" and w == "arn:aws:iam::%s:root" % a.organization):
                        named[r["RoleName"]] = w
                    else:
                        odd.append("%s: %s %s" % (r["RoleName"], kind, w))
    return named, odd


@control("A18", "account", "Only people and services we name can take a role here", "SOC 2 CC6.3")
def trust(a):
    named, odd = outside(a)
    providers = [x["Arn"] for x in a.ask("iam", "list_open_id_connect_providers")["OpenIDConnectProviderList"] + a.ask("iam", "list_saml_providers")["SAMLProviderList"]]
    return not odd and not providers, "from outside this account, named in the values: %s; not named: %s; outside sign-in providers: %s" % (
        ["%s by %s" % x for x in sorted(named.items())] or "nobody", odd or "nobody", providers or "none")


@control("A15", "account", "Somebody receives the alarms", "SOC 2 CC7.3")
def alerts(a):
    arn = "arn:aws:sns:%s:%s:%s-alerts" % (a.read.region, a.id, a.name)
    subs = (a.ask("sns", "list_subscriptions_by_topic", TopicArn=arn) or {}).get("Subscriptions", [])
    yes = [s for s in subs if s["SubscriptionArn"].startswith("arn:")]
    return bool(yes) and len(yes) == len(subs), "%d confirmed, %d still to confirm" % (len(yes), len(subs) - len(yes))


@control("A16", "account", "Every bucket is in the one region", "Order Form, where data is stored")
def places(a):
    # AWS answers None for us-east-1.
    where = {b["Name"]: a.ask("s3", "get_bucket_location", Bucket=b["Name"]).get("LocationConstraint") or "us-east-1" for b in a.ask("s3", "list_buckets")["Buckets"]}
    out = {k: v for k, v in where.items() if v != a.read.region}
    return not out, "%d buckets, elsewhere: %s" % (len(where), out or "none")


# ── the server ──────────────────────────────────────────────────────────────

@control("S1", "server", "The server has no public address", "DPA Annex II, isolation")
def private(a):
    i = a.instance()
    tables = a.ask("ec2", "describe_route_tables", Filters=[{"Name": "association.subnet-id", "Values": [i["SubnetId"]]}])["RouteTables"]
    gates = [r["GatewayId"] for t in tables for r in t["Routes"] if r.get("GatewayId", "").startswith("igw-")]
    return i["State"]["Name"] == "running" and not i.get("PublicIpAddress") and bool(tables) and not gates, "%s, public address %s, internet gateway on its network %s" % (i["State"]["Name"], i.get("PublicIpAddress", "none"), gates or "none")


@control("S2", "server", "The server answers metadata requests by token only, one hop", "SOC 2 CC6.1")
def metadata(a):
    m = a.instance()["MetadataOptions"]
    return m["HttpTokens"] == "required" and m["HttpPutResponseHopLimit"] == 1, "tokens %s, hops %d" % (m["HttpTokens"], m["HttpPutResponseHopLimit"])


@control("S3", "server", "The disk is encrypted with this server's own key, which AWS renews every year", "DPA Annex II, encryption at rest")
def disk(a):
    vols = a.ask("ec2", "describe_volumes", Filters=[{"Name": "attachment.instance-id", "Values": [a.instance()["InstanceId"]]}])["Volumes"]
    a.one(vols, "disk on the server")
    out = []
    for v in vols:
        k = a.ask("kms", "describe_key", KeyId=v["KmsKeyId"])["KeyMetadata"] if v.get("Encrypted") else {}
        turn = a.ask("kms", "get_key_rotation_status", KeyId=v["KmsKeyId"])["KeyRotationEnabled"] if k.get("KeyManager") == "CUSTOMER" else False
        safe = k.get("KeyManager") == "CUSTOMER" and only_deploy(a, json.loads(a.ask("kms", "get_key_policy", KeyId=v["KmsKeyId"], PolicyName="default")["Policy"])["Statement"], {"kms:ScheduleKeyDeletion", "kms:DisableKey"})
        out.append((v["VolumeId"], bool(v.get("Encrypted")), k.get("KeyManager", "none"), turn, safe))
    return all(e and m == "CUSTOMER" and r and s for _, e, m, r, s in out), "; ".join("%s encrypted %s, key %s, renewed %s, only the deploy role may end it %s" % o for o in out)


@control("S4", "server", "Only the load balancer can reach the server, and only HTTPS leaves it", "DPA Annex II, isolation")
def firewall(a):
    door = set(a.balancer()["SecurityGroups"])
    mine = {g["GroupId"] for g in a.instance()["SecurityGroups"]}
    groups = [g for g in a.groups() if g["GroupId"] in mine]
    a.one(groups, "security group on the server")
    odd = []
    for g in groups:
        for p in g["IpPermissions"]:
            who = {x["GroupId"] for x in p.get("UserIdGroupPairs", [])}
            if p.get("IpRanges") or p.get("Ipv6Ranges") or p.get("PrefixListIds") or not who <= door or (p.get("FromPort"), p.get("ToPort")) not in ((443, 443), (8443, 8443)):
                odd.append("in %s-%s" % (p.get("FromPort", "any"), p.get("ToPort", "any")))
        for p in g["IpPermissionsEgress"]:
            if (p.get("IpProtocol"), p.get("FromPort"), p.get("ToPort")) != ("tcp", 443, 443):
                odd.append("out %s-%s" % (p.get("FromPort", "any"), p.get("ToPort", "any")))
    return not odd, "rules that should not be there: %s" % (odd or "none")


@control("S5", "server", "Visitors connect over TLS 1.2 or 1.3, and a request over plain HTTP is sent on", "Order Form, encrypted in transit")
def tls(a):
    rows, ok, facts = a.listeners(), True, []
    for x in sorted(rows, key=lambda x: x["Port"]):
        if x["Protocol"] == "HTTPS":
            p = a.ask("elbv2", "describe_ssl_policies", Names=[x["SslPolicy"]])["SslPolicies"][0]["SslProtocols"]
            ok = ok and set(p) <= {"TLSv1.2", "TLSv1.3"}
            facts.append("%d %s" % (x["Port"], "+".join(sorted(p))))
        else:
            r = x["DefaultActions"][0]
            ok = ok and r["Type"] == "redirect" and r["RedirectConfig"].get("Protocol") == "HTTPS"
            facts.append("%d %s" % (x["Port"], r["Type"]))
    return ok and {443, 8443} <= {x["Port"] for x in rows}, ", ".join(facts)


@control("S6", "server", "Every page needs a sign-in except public links and document signing", "Order Form, access; SOC 2 CC6.1")
def sign_in_everywhere(a):
    open_, https = [], [x for x in a.listeners() if x["Protocol"] == "HTTPS"]
    a.one(https, "HTTPS listener")
    for x in https:
        for r in a.ask("elbv2", "describe_rules", ListenerArn=x["ListenerArn"])["Rules"]:
            if not any(z["Type"] == "authenticate-cognito" and z["AuthenticateCognitoConfig"].get("OnUnauthenticatedRequest", "authenticate") in ("authenticate", "deny") for z in r["Actions"]):
                c = r["Conditions"]
                path = c[0].get("PathPatternConfig", {}) if len(c) == 1 else {}
                open_.append((x["Port"], json.dumps(path.get("RegexValues") or path.get("Values") or [k.get("Field") for k in c])))
    return open_ == [(443, json.dumps([PUBLIC_PATHS]))], "open without a sign-in: %s" % (open_ or "nothing")


@control("S7", "server", "The certificate is valid for a month or more", "Order Form, encrypted in transit")
def certificate(a):
    arn = a.one([c["CertificateArn"] for x in a.listeners() if x["Port"] == 443 for c in x.get("Certificates", [])], "certificate")
    c = a.ask("acm", "describe_certificate", CertificateArn=arn)["Certificate"]
    left = (when(c["NotAfter"]) - a.now).days if c.get("NotAfter") else None
    return c["Status"] == "ISSUED" and left is not None and left >= 30, "%s, %s days left" % (c["Status"], left)


@control("S23", "server", "The domain's DNS answers are signed (DNSSEC)", "SOC 2 CC6.6")
def dnssec(a):
    z = [z for z in a.ask("route53", "list_hosted_zones")["HostedZones"] if z["Name"].rstrip(".") == a.domain()]
    st = a.ask("route53", "get_dnssec", HostedZoneId=a.one(z, "DNS zone for the domain")["Id"].split("/")[-1])["Status"]["ServeSignature"]
    if st == "SIGNING":
        return True, "signed"
    say = "not signed. It needs a DS record at the parent domain, which is the owner's step before going live"
    if a.live:
        return False, say
    raise Open(say)


@control("S8", "server", "The web firewall is in front, blocks a forged identity, and is logged", "SOC 2 CC6.6")
def waf(a):
    w = (a.ask("wafv2", "get_web_acl_for_resource", ResourceArn=a.balancer()["LoadBalancerArn"]) or {}).get("WebACL")
    if not w:
        raise Absent("no web firewall is on the load balancer")
    rules = {r["Name"]: r for r in w["Rules"]}
    forged = "Block" in rules.get("forged-identity", {}).get("Action", {})
    counted = [n for n, r in rules.items() if "Count" in r.get("OverrideAction", {}) or "Count" in r.get("Action", {})]
    # Rules inside AWS's sets that record and do not block. Six are ours on purpose (waf_count_only in server/variables.tf).
    quiet = {o["Name"] for r in rules.values() for o in r.get("Statement", {}).get("ManagedRuleGroupStatement", {}).get("RuleActionOverrides", []) if "Block" not in o.get("ActionToUse", {})}
    counted += sorted(quiet - COUNTED_ON_PURPOSE)
    log = a.ask("wafv2", "get_logging_configuration", ResourceArn=w["ARN"])
    rates = {n: r["Statement"]["RateBasedStatement"]["Limit"] for n, r in rules.items() if "RateBasedStatement" in r.get("Statement", {}) and "Block" in r.get("Action", {})}
    sets = [n for n in rules if n.startswith("AWSManagedRules")]
    ok = forged and bool(log) and len(sets) >= 4 and not counted and {"rate-all", "rate-public", "rate-sign"} <= set(rates)
    return ok, "%d rule sets from AWS, forged identity %s, limits in five minutes %s, only counting, on purpose: %s, and not on purpose: %s, logged %s" % (len(sets), "blocked" if forged else "NOT blocked", rates, sorted(quiet & COUNTED_ON_PURPOSE) or "none", counted or "none", "yes" if log else "NO")


@control("S9", "server", "Everyone signs in with a password and an authenticator app, and only we can make an account", "SOC 2 CC6.1")
def two_factor(a):
    p = a.pool()
    m = a.ask("cognito-idp", "get_user_pool_mfa_config", UserPoolId=p["Id"])
    sms, mail = m.get("SmsMfaConfiguration"), m.get("EmailMfaConfiguration")
    length = p["Policies"]["PasswordPolicy"]["MinimumLength"]
    closed = p["AdminCreateUserConfig"]["AllowAdminCreateUserOnly"]
    known = p.get("UserPoolAddOns", {}).get("AdvancedSecurityMode")
    ok = m.get("MfaConfiguration") == "ON" and m.get("SoftwareTokenMfaConfiguration", {}).get("Enabled") and not sms and not mail and length >= 14 and closed and known == "ENFORCED"
    return bool(ok), "second factor %s, app %s, text message %s, email %s, passwords %d+, accounts made by us only %s, leaked passwords refused %s" % (
        m.get("MfaConfiguration"), m.get("SoftwareTokenMfaConfiguration", {}).get("Enabled", False), "yes" if sms else "no", "yes" if mail else "no", length, closed, known == "ENFORCED")


@control("S10", "server", "The server's traffic and name lookups are recorded, and only names on our list resolve", "SOC 2 CC7.2")
def network_watched(a):
    vpc = a.instance()["VpcId"]
    flow = [f for f in a.ask("ec2", "describe_flow_logs", Filters=[{"Name": "resource-id", "Values": [vpc]}])["FlowLogs"] if f["FlowLogStatus"] == "ACTIVE" and f["TrafficType"] == "ALL"]
    dns = [q for q in a.ask("route53resolver", "list_resolver_query_log_config_associations")["ResolverQueryLogConfigAssociations"] if q["ResourceId"] == vpc and q["Status"] == "ACTIVE"]
    fw = [f for f in a.ask("route53resolver", "list_firewall_rule_group_associations", VpcId=vpc)["FirewallRuleGroupAssociations"] if f["Status"] == "COMPLETE"]
    rules = sorted((r for f in fw for r in a.ask("route53resolver", "list_firewall_rules", FirewallRuleGroupId=f["FirewallRuleGroupId"])["FirewallRules"]), key=lambda r: r["Priority"])
    n = sum(1 for r in rules[:-1] if r["Action"] == "BLOCK")
    last = rules[-1] if rules else {}
    rest = last.get("Action") == "BLOCK" and a.ask("route53resolver", "list_firewall_domains", FirewallDomainListId=last["FirewallDomainListId"])["Domains"] in (["*"], ["*."])
    names = [x for r in rules if r["Action"] == "ALLOW" for x in a.ask("route53resolver", "list_firewall_domains", FirewallDomainListId=r["FirewallDomainListId"])["Domains"]]
    shut = a.ask("route53resolver", "get_firewall_config", ResourceId=vpc)["FirewallConfig"]["FirewallFailOpen"] == "DISABLED"
    wide = [x for x in names if x.count(".") < 1 or x in ("*", "*.", "*.com", "*.com.")]
    return bool(flow and dns and n and shut and rest and names and not wide), "traffic log %d, lookup log %d, lists of bad names %d, names allowed %d, too wide: %s, everything else blocked %s, closed when unsure %s" % (
        len(flow), len(dns), n, len(names), wide or "none", "yes" if rest else "NO", shut)


@control("S11", "server", "The whole server was copied in the last 26 hours, and copies are kept 7 days", "Order Form, daily copy")
def daily(a):
    i = a.instance()
    plans = [p for p in a.ask("backup", "list_backup_plans")["BackupPlansList"] if p["BackupPlanName"] == a.server]
    rules = a.ask("backup", "get_backup_plan", BackupPlanId=a.one(plans, "backup plan")["BackupPlanId"])["BackupPlan"]["Rules"]
    days = [r.get("Lifecycle", {}).get("DeleteAfterDays") for r in rules]
    arn = "arn:aws:ec2:%s:%s:instance/%s" % (a.read.region, a.id, i["InstanceId"])
    done = [when(j["CompletionDate"]) for j in a.ask("backup", "list_backup_jobs", ByResourceArn=arn, ByState="COMPLETED")["BackupJobs"] if j.get("CompletionDate")]
    age = (a.now - max(done)).total_seconds() / 3600 if done else None
    return days == [7] and age is not None and age <= 26, "kept %s days, newest %s" % (days, "never" if age is None else "%.1f hours ago" % age)


@control("S12", "server", "Database copies are kept 30 days where the server can't delete them", "Order Form, continuous copy")
def copies_kept(a):
    b = a.bucket("backups")
    ok, facts = bucket_kept(a, b, ("db/", 31))
    hold = only_deploy(a, a.policy(b), KEEPING)
    mode, days = lock_on(a, b)
    return ok and hold and mode in (("COMPLIANCE",) if a.live else ("GOVERNANCE", "COMPLIANCE")) and days >= (30 if a.live else 1), facts + ", locked %s %d days, only the deploy role may delete %s" % (mode or "NO", days, "yes" if hold else "NO")


@control("S20", "server", "Nobody at all can delete a ledger checkpoint before its time", "SOC 2 CC7.2")
def ledger(a):
    b = a.bucket("ledger")
    ok, facts = bucket_kept(a, b)
    mode, days = lock_on(a, b)
    return ok and mode == "COMPLIANCE" and days >= (400 if a.live else 1), facts + ", locked %s %d days" % (mode or "NO", days)


@control("S21", "server", "Nobody at all can delete a copy of the server before its 7 days", "Order Form, daily copy")
def copies_locked(a):
    v = a.one([v for v in a.ask("backup", "list_backup_vaults")["BackupVaultList"] if v["BackupVaultName"].startswith(a.server + "-")], "backup vault")
    v = a.ask("backup", "describe_backup_vault", BackupVaultName=v["BackupVaultName"])
    p = a.ask("backup", "get_backup_vault_access_policy", BackupVaultName=v["BackupVaultName"])
    hold = bool(p) and only_deploy(a, json.loads(p["Policy"])["Statement"], {"backup:DeleteRecoveryPoint", "backup:UpdateRecoveryPointLifecycle", "backup:DeleteBackupVaultLockConfiguration"})
    end = v.get("LockDate")   # only a compliance lock has one
    final = "no: this lock can always be removed" if not end else "since %s" % end if when(end) <= a.now else "from %s" % end
    return v.get("Locked") is True and v.get("MinRetentionDays", 0) >= 7 and bool(end) and hold, "locked %s, at least %s days, final %s, only the deploy role until then %s" % (v.get("Locked"), v.get("MinRetentionDays"), final, "yes" if hold else "NO")


@control("S13", "server", "The newest database copy is minutes old", "Order Form, continuous copy")
def copies_fresh(a):
    rows = a.ask("s3", "list_objects_v2", Bucket=a.bucket("backups"), Prefix="db/%s/" % a.instance()["InstanceId"]).get("Contents", [])
    age = (a.now - max(when(o["LastModified"]) for o in rows)).total_seconds() / 60 if rows else None
    return age is not None and age <= 15, "%d files, newest %s" % (len(rows), "never" if age is None else "%.0f minutes ago" % age)


@control("S14", "server", "The server's own AWS role can't delete anything or reach anything else", "SOC 2 CC6.3")
def least(a):
    held = a.one([a.instance().get("IamInstanceProfile")], "role on the server")["Arn"].rsplit("/", 1)[1]
    role = a.one(a.ask("iam", "get_instance_profile", InstanceProfileName=held)["InstanceProfile"]["Roles"], "role in the server's profile")["RoleName"]
    more = a.ask("iam", "list_attached_role_policies", RoleName=role)["AttachedPolicies"]
    acts, off = set(), set()
    for n in a.ask("iam", "list_role_policies", RoleName=role)["PolicyNames"]:
        d = a.ask("iam", "get_role_policy", RoleName=role, PolicyName=n)["PolicyDocument"]
        d = json.loads(urllib.parse.unquote(d)) if isinstance(d, str) else d
        for s in listed(d["Statement"]):
            if s["Effect"] == "Allow":
                # The one change to IAM it may make: AWS's "deny everything", put on or taken off the support roles (support.tf).
                only_off = s.get("Condition") == {"ArnEquals": {"iam:PolicyARN": "arn:aws:iam::aws:policy/AWSDenyAll"}} and all("-support-" in r.rsplit("/", 1)[-1] and "*" not in r for r in listed(s["Resource"]))
                (off if only_off and set(listed(s["Action"])) == {"iam:AttachRolePolicy", "iam:DetachRolePolicy"} else acts).update(listed(s.get("Action", "*")))
    # ec2messages:DeleteMessage is Session Manager taking a finished message off its own queue.
    odd = sorted(x for x in acts if "*" in x or (":Delete" in x and x != "ec2messages:DeleteMessage") or x.split(":")[0] in ("iam", "sts"))
    return bool(acts) and not odd and not more, "%d actions, too strong: %s, added policies: %s, can turn support access off: %s" % (len(acts), odd or "none", [p["PolicyName"] for p in more] or "none", "yes" if off else "no such access")


@control("S15", "server", "The server's secrets are in place and encrypted with its own key", "SOC 2 CC6.1")
def secrets(a):
    rows = [s for s in a.ask("secretsmanager", "list_secrets")["SecretList"] if s["Name"].startswith(a.server + "-")]
    a.one(rows, "secret")
    empty = [s["Name"] for s in rows if not s.get("SecretVersionsToStages")]
    plain = [s["Name"] for s in rows if not s.get("KmsKeyId")]
    return not empty and not plain, "%d secrets, with no value yet: %s, on AWS's shared key: %s" % (len(rows), empty or "none", plain or "none")


@control("S16", "server", "Staff sessions on the server are recorded, and there is no other way in", "Order Form, staff access")
def sessions(a):
    d = a.ask("ssm", "get_document", Name="SSM-SessionManagerRunShell")
    if not d:
        raise Absent("sessions are not recorded: no session document")
    i = json.loads(d["Content"])["inputs"]
    ssh = [g["GroupId"] for g in a.groups() for p in g["IpPermissions"] if p.get("IpProtocol") == "-1" or p.get("FromPort", 1) <= 22 <= p.get("ToPort", 0)]
    ok = i.get("cloudWatchStreamingEnabled") is True and i.get("cloudWatchLogGroupName") and i.get("cloudWatchEncryptionEnabled") is True and i.get("s3BucketName") and i.get("s3EncryptionEnabled") is True and i.get("kmsKeyId")
    own = i.get("runAsEnabled") is True and not i.get("runAsDefaultUser")
    return bool(ok) and own and not ssh, "recorded to %s and %s, encrypted %s, each person as their own Linux user %s, groups that allow SSH: %s" % (
        i.get("cloudWatchLogGroupName") or "nowhere", i.get("s3BucketName") or "nowhere", bool(i.get("kmsKeyId")), "yes" if own else "NO", ssh or "none")


@control("S22", "server", "Each member of staff has a role of their own, with a second factor, for this server's recorded sessions only", "Order Form, staff access")
def staff(a):
    roles = [r["RoleName"] for r in a.ask("iam", "list_roles")["Roles"] if r["RoleName"].startswith(a.svc + "staff-")]
    odd = []
    for n in roles:
        r = a.ask("iam", "get_role", RoleName=n)["Role"]
        d = r["AssumeRolePolicyDocument"]
        d = json.loads(urllib.parse.unquote(d)) if isinstance(d, str) else d
        if {t["Key"]: t["Value"] for t in r.get("Tags", [])}.get("SSMSessionRunAs") != n[len(a.svc + "staff-"):]:
            odd.append(n + ": no Linux user of its own")
        if any(s.get("Condition", {}).get("Bool", {}).get("aws:MultiFactorAuthPresent") != "true" or len(listed(s["Principal"].get("AWS", []))) != 1 for s in d["Statement"]):
            odd.append(n + ": not one person with a second factor")
        p = a.ask("iam", "get_role_policy", RoleName=n, PolicyName="sessions")["PolicyDocument"]
        p = json.loads(urllib.parse.unquote(p)) if isinstance(p, str) else p
        if not any(s["Effect"] == "Deny" and listed(s["Action"]) == ["ssm:StartSession"] and any(x.endswith(":document/SSM-SessionManagerRunShell") for x in listed(s.get("NotResource", []))) for s in p["Statement"]):
            odd.append(n + ": may open a tunnel or another document")
        if a.ask("iam", "list_attached_role_policies", RoleName=n)["AttachedPolicies"]:
            odd.append(n + ": has added rights")
    return not odd, "%d people, wrong: %s" % (len(roles), odd or "none")


@control("S17", "server", "The alarms are set and none is ringing", "SOC 2 CC7.3")
def alarms(a):
    rows = a.ask("cloudwatch", "describe_alarms")["MetricAlarms"]
    need = {"%s-%s" % (a.server, x) for x in ("server-down", "not-answering", "disk-filling", "no-database-copy", "no-daily-copy", "refused-sign-ins")} \
        | {"%s-%s" % (a.name, x) for x in ("root-sign-in", "trail-changed", "key-changed", "backup-rules-changed")}
    miss = sorted(need - {r["AlarmName"] for r in rows if r.get("AlarmActions") and r.get("ActionsEnabled")})
    ring = sorted(r["AlarmName"] for r in rows if r["StateValue"] == "ALARM")
    return not miss and not ring, "%d set, missing: %s, ringing: %s" % (len(rows), miss or "none", ring or "none")


@control("S18", "server", "Logs are encrypted and kept for a set time", "SOC 2 CC7.2")
def logs(a):
    rows = [g for g in a.ask("logs", "describe_log_groups")["logGroups"] if g["logGroupName"].startswith(("/%s-" % a.server, "aws-waf-logs-%s-" % a.server))]
    a.one(rows, "log group")
    bad = [g["logGroupName"] for g in rows if not g.get("kmsKeyId") or not g.get("retentionInDays")]
    return not bad and len(rows) >= 6, "%d logs, without a key or an end date: %s" % (len(rows), bad or "none")


@control("S19", "server", "The live server can't be deleted by accident", "SOC 2 A1.2")
def protected(a):
    if not a.live:
        return None, "this is a rehearsal, which is meant to be deleted"
    attrs = {x["Key"]: x["Value"] for x in a.ask("elbv2", "describe_load_balancer_attributes", LoadBalancerArn=a.balancer()["LoadBalancerArn"])["Attributes"]}
    facts = {"server": a.ask("ec2", "describe_instance_attribute", InstanceId=a.instance()["InstanceId"], Attribute="disableApiTermination")["DisableApiTermination"].get("Value") is True,
             "load balancer": attrs.get("deletion_protection.enabled") == "true", "accounts": a.pool().get("DeletionProtection") == "ACTIVE"}
    return all(facts.values()), facts


# ── what is there against what was planned ──────────────────────────────────

@control("I1", "inventory", "What was planned is what was made, and it is still there", "SOC 2 CC8.1")
def as_planned(a):
    if set(a.built) != {"account", "server"}:
        raise Absent("no record of what was built for: %s. stack.py writes it" % ", ".join(sorted({"account", "server"} - set(a.built))))
    odd = [x for b in a.built.values() for x in sorted(set(b["planned"]) ^ set(b["made"]))]
    seen = {r["ResourceARN"] for r in a.ask("resourcegroupstaggingapi", "get_resources", TagFilters=[{"Key": "amux:stack"}])["ResourceTagMappingList"]}
    want = {x for b in a.built.values() for x in b["tagged"]}

    def kind(arn):   # ec2:vpc, sns, s3: the service, and the sort of thing when the ARN says it
        p = arn.split(":", 5)
        rest = re.split(r"[:/]", p[5], maxsplit=1)
        return p[2] + (":" + rest[0] if len(rest) > 1 else "")
    # AWS's list of tagged things leaves some kinds out, roles for one. What it does not show is looked for in the services' own
    # lists; what neither shows is gone. A service with no list here is named, never counted as there.
    import stack
    lists = {x[0] for x in stack.REGIONAL + stack.GLOBAL}
    there = {re.split(r"[:/]", str(x["id"]))[-1] for x in a.everything()["found"]}
    lost = {x for x in want - seen if re.split(r"[:/]", x)[-1] not in there}
    gone = sorted(x for x in lost if x.split(":")[2] in lists)
    silent = sorted({kind(x) for x in lost} - {kind(x) for x in gone})
    return not odd and not gone, "%d planned, planned and made differ on: %s, gone: %s, and no list to look in for: %s" % (sum(len(b["planned"]) for b in a.built.values()), odd or "nothing", gone or "none", silent or "none")


@control("I2", "inventory", "Nothing is in the account that we did not plan, in any region", "SOC 2 CC8.1")
def nothing_else(a):
    import stack
    if not a.built:
        raise Absent("no record of what was built. stack.py writes it")
    r = a.everything()
    if r["unread"]:
        u = r["unread"][0]
        raise Unread(u["service"], "%d lists" % len(r["unread"]), u["region"], u["code"])
    first = a.ask("cloudformation", "list_stack_resources", StackName=a.name + "-bootstrap")["StackResourceSummaries"]
    known = {a.id, a.name + "-bootstrap"} | a.people | {x["PhysicalResourceId"] for x in first if x.get("PhysicalResourceId")} | {x for b in a.built.values() for x in b["ids"]}
    known |= {re.split(r"[:/]", x)[-1] for x in known}
    odd = [x for x in r["found"] if x["kind"] == "left" and x["id"] not in known and re.split(r"[:/]", str(x["id"]))[-1] not in known and x.get("of") != "AWS" and x.get("of") not in known]
    return not odd, "%d lists in %d regions, not ours: %s" % (r["asked"], len(r["regions"]), ["%s %s %s" % (x["service"], x["region"], x["id"]) for x in odd] or "nothing")


# ── run them ────────────────────────────────────────────────────────────────

def when(x):
    if isinstance(x, dt.datetime):
        return x
    return dt.datetime.fromisoformat(x.replace("Z", "+00:00"))


def measure(a, parts=("account", "server", "inventory")):
    out = []
    for c in CONTROLS:
        if c["part"] not in parts:
            continue
        row = {k: c[k] for k in ("id", "title", "term")}
        try:
            ok, facts = c["run"](a)
            row.update(result="does not apply" if ok is None else "pass" if ok else "FAIL", measured=str(facts))
        except Absent as e:
            row.update(result="FAIL", measured=str(e))
        except Open as e:
            row.update(result="open", measured=str(e))
        except Unread as e:
            row.update(result="not measured", measured="AWS did not answer %s.%s: %s" % (e.service, e.op, e.code))
        except Exception as e:   # an answer this does not understand proves nothing either way
            row.update(result="not measured", measured="could not read AWS's answer: %s: %s" % (type(e).__name__, e))
        out.append(row)
    return out


def summary(rows):
    n = {k: sum(r["result"] == k for r in rows) for k in ("pass", "FAIL", "open", "not measured", "does not apply")}
    return "%d controls: %d passed, %d failed, %d open, %d not measured, %d do not apply" % (len(rows), n["pass"], n["FAIL"], n["open"], n["not measured"], n["does not apply"])


def markdown(rows, head):
    cell = lambda s: str(s).replace("|", "\\|").replace("\n", " ")
    lines = ["# %s" % head["title"], "", "Read from AWS account %s, %s, at %s. %s." % (head["account"], head["region"], head["at"], summary(rows)), "",
             "| | Control | Answer | What AWS said | Meets |", "|---|---|---|---|---|"]
    lines += ["| %s |" % " | ".join(cell(r[k]) for k in ("id", "title", "result", "measured", "term")) for r in rows]
    return "\n".join(lines) + "\n"


def status(rows):
    if any(r["result"] == "FAIL" for r in rows):
        return 1
    return 2 if not rows or any(r["result"] in ("not measured", "open") for r in rows) else 0


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("values")
    p.add_argument("--profile")
    p.add_argument("--json")
    p.add_argument("--md")
    p.add_argument("--account-only", action="store_true", help="before the server exists")
    args = p.parse_args(argv)
    import boto3
    import stack
    try:
        values = stack.load_values(args.values)
        session = boto3.Session(profile_name=args.profile, region_name=values["region"])
        stack.check_identity(values, session.client("sts").get_caller_identity())
        name = None if args.account_only else stack.tfvar(values["folder"], "server", "name")
    except stack.Stop as e:
        print(e, file=sys.stderr)
        return 2
    built = {}
    for s in ("account", "server"):
        try:
            with open(os.path.join(values["folder"], s + ".built.json")) as f:
                built[s] = json.load(f)
        except FileNotFoundError:
            pass
    people = [x for x in values["deploy_principals"] + [values["audit_principal"]] + stack.staff_principals(values["folder"]) if x]
    a = Account(Reader(session, values["region"]), values["account_id"], values["name"], name or "", values["environment"] == "live", built=built, people=people, organization=values["organization_account"])
    rows = measure(a, ("account",) if args.account_only else ("account", "server", "inventory"))
    head = {"title": "Controls measured in AWS", "account": values["account_id"], "region": values["region"], "at": a.now.strftime("%Y-%m-%d %H:%M UTC")}
    if args.json:
        with open(args.json, "w") as f:
            json.dump(dict(head, summary=summary(rows), controls=rows), f, indent=1)
    if args.md:
        with open(args.md, "w") as f:
            f.write(markdown(rows, head))
    for r in rows:
        print("%-4s %-14s %s\n     %s" % (r["id"], r["result"], r["title"], r["measured"]))
    print("\n" + summary(rows))
    return status(rows)


if __name__ == "__main__":
    sys.exit(main())
