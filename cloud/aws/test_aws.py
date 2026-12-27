"""cloud/aws without an AWS account: what verify.py, stack.py and awsread.py say about recorded answers, good and bad, and what
the permission boundary refuses. No credentials, no network, no third-party package needed (botocore and PyYAML add two checks).

  python3 -m unittest cloud/aws/test_aws.py
"""
import contextlib
import datetime as dt
import io
import json
import os
import re
import sys
import types
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import awsread  # noqa: E402
import stack  # noqa: E402
import verify  # noqa: E402

GOOD = os.path.join(HERE, "testdata", "good.json")
NOW = dt.datetime(2027, 1, 10, 12, 0, tzinfo=dt.timezone.utc)
ID = "111122223333"


# What stack.py writes down after a build (write_built), for the account in good.json.
BUILT = {"account": {"planned": ["aws_sns_topic.alerts"], "made": ["aws_sns_topic.alerts"], "ids": ["arn:aws:sns:us-east-2:%s:acct-alerts" % ID, "d1"], "tagged": ["arn:aws:sns:us-east-2:%s:acct-alerts" % ID]},
         "server": {"planned": ["aws_s3_bucket.backups"], "made": ["aws_s3_bucket.backups"], "ids": ["team-a1b2c3-backups", "team-a1b2c3-door-logs", "i-0abc"], "tagged": ["arn:aws:s3:::team-a1b2c3-backups"]}}


def rows(live=True, parts=("account", "server"), built=BUILT, **changes):
    read = awsread.Recorded.load(GOOD, **changes)
    return {r["id"]: r for r in verify.measure(verify.Account(read, ID, "acct", "team", live, NOW, built=built, people=["arn:aws:iam::%s:user/admin" % ID]), parts)}


def good(key):
    with open(GOOD) as f:
        return json.load(f)[key]


class Verify(unittest.TestCase):
    def test_a_good_account_passes_every_control(self):
        got = rows()
        self.assertEqual({k: r["measured"] for k, r in got.items() if r["result"] != "pass"}, {})
        self.assertEqual(len(got), sum(c["part"] != "inventory" for c in verify.CONTROLS))
        self.assertEqual(verify.status(list(got.values())), 0)

    def bad(self, control, say, **changes):
        r = rows(**changes)[control]
        self.assertEqual(r["result"], "FAIL", r)
        self.assertIn(say, r["measured"])

    def test_each_control_fails_on_a_bad_account(self):
        def edit(key, change):
            x = good(key)
            change(x)
            return {key.replace(".", "__"): x}
        cases = {
            "A1": ("'recording now': False", edit("cloudtrail.get_trail_status", lambda x: x.update(IsLogging=False))),
            "A2": ("refused for everyone NO", {"s3__get_bucket_policy#acct-bootstrap-record-abc": good("s3.get_bucket_policy#team-a1b2c3-backups")}),
            "A3": ("not set", {"s3control__get_public_access_block": {"error": "NoSuchPublicAccessBlockConfiguration"}}),
            "A4": ("by default False", {"ec2__get_ebs_encryption_by_default": {"EbsEncryptionByDefault": False}}),
            "A5": ("optional", edit("ec2.get_instance_metadata_defaults", lambda x: x["AccountLevel"].update(HttpTokens="optional"))),
            "A6": ("access keys 1", edit("iam.get_account_summary", lambda x: x["SummaryMap"].update(AccountAccessKeysPresent=1))),
            "A7": ("without a second factor: ['admin']", {"iam__list_mfa_devices": {"MFADevices": []}}),
            "A8": ("not set", {"iam__get_account_password_policy": {"error": "NoSuchEntity"}}),
            "A9": ("without the boundary: ['acct-svc-team-server']", {"iam__get_role#acct-svc-team-server": {"Role": {"RoleName": "acct-svc-team-server"}}}),
            "A18": ("GitHub: Federated arn:aws:iam::111122223333:oidc-provider/x", edit("iam.list_roles", lambda x: x["Roles"].append({"RoleName": "GitHub", "Path": "/", "AssumeRolePolicyDocument": {"Statement": [{"Effect": "Allow", "Principal": {"Federated": "arn:aws:iam::111122223333:oidc-provider/x"}, "Action": "sts:AssumeRoleWithWebIdentity"}]}}))),
            "A17": ("111122223333:root", edit("iam.get_role#acct-audit", lambda x: x["Role"].update(AssumeRolePolicyDocument=x["Role"]["AssumeRolePolicyDocument"].replace("user/lee", "root")))),
            "A10": ("no detector", {"guardduty__list_detectors": {"DetectorIds": []}}),
            "A11": ("recording False", edit("config.describe_configuration_recorder_status", lambda x: x["ConfigurationRecordersStatus"][0].update(recording=False))),
            "A12": ("failures: 1 ['EC2.8']", {"securityhub__get_findings": {"Findings": [{"Title": "t", "Compliance": {"SecurityControlId": "EC2.8"}}]}}),
            "A13": ("critical or high: 1 (1 have a fix)", {"inspector2__list_findings": {"findings": [{"fixAvailable": "YES"}]}}),
            "A14": ("some-bucket", {"accessanalyzer__list_findings_v2": {"findings": [{"resource": "arn:aws:s3:::some-bucket"}]}}),
            "A15": ("0 confirmed, 1 still", {"sns__list_subscriptions_by_topic": {"Subscriptions": [{"SubscriptionArn": "PendingConfirmation"}]}}),
            "A16": ("us-east-1", {"s3__get_bucket_location": {"LocationConstraint": None}}),
            "S1": ("igw-1", edit("ec2.describe_route_tables", lambda x: x["RouteTables"][0]["Routes"].append({"GatewayId": "igw-1"}))),
            "S2": ("tokens optional", edit("ec2.describe_instances", lambda x: x["Reservations"][0]["Instances"][0]["MetadataOptions"].update(HttpTokens="optional"))),
            "S3": ("key AWS", edit("kms.describe_key", lambda x: x["KeyMetadata"].update(KeyManager="AWS"))),
            "S4": ("in 22-22", edit("ec2.describe_security_groups", lambda x: x["SecurityGroups"][0]["IpPermissions"].append({"IpProtocol": "tcp", "FromPort": 22, "ToPort": 22, "IpRanges": [{"CidrIp": "0.0.0.0/0"}]}))),
            "S5": ("TLSv1", edit("elbv2.describe_ssl_policies", lambda x: x["SslPolicies"][0]["SslProtocols"].append("TLSv1"))),
            "S6": ("/pub/*", edit("elbv2.describe_rules#l443", lambda x: x["Rules"][0]["Conditions"][0].update(PathPatternConfig={"Values": ["/pub/*"]}))),
            "S7": ("4 days left", edit("acm.describe_certificate", lambda x: x["Certificate"].update(NotAfter="2027-01-15T00:00:00+00:00"))),
            "S8": ("no web firewall", {"wafv2__get_web_acl_for_resource": {}}),
            "S9": ("text message yes", edit("cognito-idp.get_user_pool_mfa_config", lambda x: x.update(SmsMfaConfiguration={"SmsConfiguration": {}}))),
            "S10": ("everything else blocked NO", edit("route53resolver.list_firewall_rules", lambda x: x["FirewallRules"].pop())),
            "S11": ("newest never", {"backup__list_backup_jobs": {"BackupJobs": []}}),
            "S12": ("only the deploy role may delete NO", {"s3__get_bucket_policy#team-a1b2c3-backups": good("s3.get_bucket_policy#acct-bootstrap-record-abc")}),
            "S20": ("locked GOVERNANCE", {"s3__get_object_lock_configuration#team-a1b2c3-ledger": {"ObjectLockConfiguration": {"ObjectLockEnabled": "Enabled", "Rule": {"DefaultRetention": {"Mode": "GOVERNANCE", "Days": 400}}}}}),
            "S21": ("final no", edit("backup.describe_backup_vault", lambda x: x.pop("LockDate"))),
            "S23": ("not signed", {"route53__get_dnssec": {"Status": {"ServeSignature": "NOT_SIGNING"}}}),
            "S22": ("no Linux user of its own", edit("iam.get_role#acct-svc-team-staff-dana", lambda x: x["Role"].pop("Tags"))),
            "S13": ("newest never", {"s3__list_objects_v2": {}}),
            "S14": ("s3:DeleteObject", edit("iam.get_role_policy", lambda x: x.update(PolicyDocument=x["PolicyDocument"].replace("s3:PutObject", "s3:DeleteObject")))),
            "S15": ("no value yet: ['team-a1b2c3/ai-key']", edit("secretsmanager.list_secrets", lambda x: x["SecretList"][0].pop("SecretVersionsToStages"))),
            "S16": ("not recorded", {"ssm__get_document": {"error": "InvalidDocument"}}),
            "S17": ("ringing: ['team-server-down']", edit("cloudwatch.describe_alarms", lambda x: x["MetricAlarms"][0].update(StateValue="ALARM"))),
            "S18": ("/team-a1b2c3/network", edit("logs.describe_log_groups", lambda x: x["logGroups"][0].pop("retentionInDays"))),
            "S19": ("'load balancer': False", {"elbv2__describe_load_balancer_attributes": {"Attributes": []}}),
        }
        self.assertEqual(set(cases), {c["id"] for c in verify.CONTROLS if c["part"] != "inventory"}, "every control needs an account it fails on")
        for control, (say, changes) in cases.items():
            with self.subTest(control):
                self.bad(control, say, **changes)

    def test_more_ways_in_that_must_fail(self):
        def rule(action):
            return {"elbv2__describe_rules#l8443": {"Rules": [{"Conditions": [], "Actions": action}]}}
        self.bad("S6", "8443", **rule([{"Type": "forward"}]))
        self.bad("S6", "8443", **rule([{"Type": "authenticate-cognito", "AuthenticateCognitoConfig": {"OnUnauthenticatedRequest": "allow"}}, {"Type": "forward"}]))
        sg = good("ec2.describe_security_groups")
        sg["SecurityGroups"][0]["IpPermissionsEgress"] = [{"IpProtocol": "-1", "IpRanges": [{"CidrIp": "0.0.0.0/0"}]}]
        self.bad("S4", "out any-any", ec2__describe_security_groups=sg)
        waf = good("wafv2.get_web_acl_for_resource")
        next(x for x in waf["WebACL"]["Rules"] if x["Name"] == "AWSManagedRulesCommonRuleSet")["OverrideAction"] = {"Count": {}}
        self.bad("S8", "not on purpose: ['AWSManagedRulesCommonRuleSet']", wafv2__get_web_acl_for_resource=waf)

    def test_more_ways_to_lose_a_record_or_a_way_in_for_staff(self):
        def edit(key, change):
            x = good(key)
            change(x)
            return {key.replace(".", "__", 1): x}
        # one action dropped from a refusal is enough
        self.bad("S12", "only the deploy role may delete NO", **edit("s3.get_bucket_policy#team-a1b2c3-backups", lambda x: x.update(Policy=x["Policy"].replace('"s3:BypassGovernanceRetention",', ""))))
        self.bad("S12", "locked NO 0 days", **{"s3__get_object_lock_configuration#team-a1b2c3-backups": {"error": "ObjectLockConfigurationNotFoundError"}})
        self.bad("S12", "locked COMPLIANCE 1 days", **edit("s3.get_object_lock_configuration#team-a1b2c3-backups", lambda x: x["ObjectLockConfiguration"]["Rule"]["DefaultRetention"].update(Days=1)))
        self.bad("S21", "until then NO", backup__get_backup_vault_access_policy={"error": "ResourceNotFoundException"})
        self.bad("S3", "only the deploy role may end it False", **edit("kms.get_key_policy", lambda x: x.update(Policy=x["Policy"].replace('"kms:DisableKey"', '"kms:Decrypt"'))))
        self.bad("A9", "no longer refuses: ['cloudtrail:StopLogging']", **edit("iam.get_policy_version", lambda x: x["PolicyVersion"].update(Document=x["PolicyVersion"]["Document"].replace("cloudtrail:Stop*", "x:y"))))
        self.bad("A9", "other regions refused NO", **edit("iam.get_policy_version", lambda x: x["PolicyVersion"].update(Document=x["PolicyVersion"]["Document"].replace("StringNotEquals", "StringEquals"))))
        for old, new in (('"runAsEnabled": true', '"runAsEnabled": false'), ('"runAsDefaultUser": ""', '"runAsDefaultUser": "ubuntu"')):
            self.bad("S16", "own Linux user NO", **edit("ssm.get_document", lambda x: x.update(Content=x["Content"].replace(old, new))))
        self.bad("S16", "and nowhere", **edit("ssm.get_document", lambda x: x.update(Content=x["Content"].replace("team-a1b2c3-backups", ""))))
        self.bad("S22", "may open a tunnel", **edit("iam.get_role_policy#acct-svc-team-staff-dana", lambda x: x.update(PolicyDocument=x["PolicyDocument"].replace("NotResource", "Resource"))))
        self.bad("S22", "second factor", **edit("iam.get_role#acct-svc-team-staff-dana", lambda x: x["Role"].update(AssumeRolePolicyDocument=x["Role"]["AssumeRolePolicyDocument"].replace('"true"', '"false"'))))
        self.bad("S8", "'rate-all': 10000", **edit("wafv2.get_web_acl_for_resource", lambda x: x["WebACL"].update(Rules=[y for y in x["WebACL"]["Rules"] if y["Name"] != "rate-sign"])))
        self.bad("S10", "too wide: ['*.com.']", **{"route53resolver__list_firewall_domains#ok": {"Domains": ["*.com."]}})
        self.bad("S10", "everything else blocked NO", **{"route53resolver__list_firewall_domains#all": {"Domains": ["bad.example."]}})
        self.assertEqual(rows(**{"iam__get_role#acct-audit": {"error": "NoSuchEntity"}})["A17"]["result"], "does not apply")
        # The server may turn support access off and on, by one policy on those roles, and that alone is no finding.
        def may(policy="AWSDenyAll", role="acct-svc-team-support-look", more=()):
            stmt = {"Effect": "Allow", "Action": ["iam:AttachRolePolicy", "iam:DetachRolePolicy", *more], "Resource": ["arn:aws:iam::%s:role/%s" % (ID, role)], "Condition": {"ArnEquals": {"iam:PolicyARN": "arn:aws:iam::aws:policy/" + policy}}}
            def add(x):
                d = json.loads(x["PolicyDocument"]); d["Statement"].append(stmt); x["PolicyDocument"] = json.dumps(d)
            return edit("iam.get_role_policy", add)
        self.assertEqual(rows(**may())["S14"]["result"], "pass")
        for wrong in (may(policy="AdministratorAccess"), may(role="acct-svc-team-server"), may(role="*-support-*"), may(more=["iam:PutRolePolicy"])):
            self.bad("S14", "iam:AttachRolePolicy", **wrong)

    def test_what_aws_did_not_answer_is_never_a_pass(self):
        with open(GOOD) as f:
            answers = json.load(f)
        blind = awsread.Recorded({k: {"error": "AccessDenied"} for k in answers})
        got = verify.measure(verify.Account(blind, ID, "acct", "team", True, NOW, built=BUILT))
        self.assertEqual({r["result"] for r in got}, {"not measured"})
        self.assertEqual(verify.status(got), 2)
        # One call at a time: whatever goes dark, the controls that needed it stop passing and none of them reads as a pass.
        for key in answers:
            r = rows(**{key.replace(".", "__", 1): {"error": "AccessDenied"}})
            if key not in ("resourcegroupstaggingapi.get_resources", "cloudformation.list_stack_resources"):   # Inventory, below
                self.assertTrue([x for x in r.values() if x["result"] == "not measured" and "AccessDenied" in x["measured"]], key)

    def test_an_answer_in_a_new_shape_is_not_measured(self):
        r = rows(guardduty__get_detector={})["A10"]
        self.assertEqual(r["result"], "not measured")

    def test_a_missing_server_fails_and_an_empty_run_does_not_pass(self):
        self.assertEqual(rows(ec2__describe_instances={"Reservations": []})["S1"]["result"], "FAIL")
        self.assertEqual(verify.status([]), 2)

    def test_a_rehearsal_is_not_failed_for_being_deletable(self):
        self.assertEqual(rows(live=False)["S19"]["result"], "does not apply")

    def test_a_live_server_with_a_rehearsals_locks_fails(self):
        def lock(bucket, mode, days):
            return {"s3__get_object_lock_configuration#team-a1b2c3-" + bucket: {"ObjectLockConfiguration": {"ObjectLockEnabled": "Enabled", "Rule": {"DefaultRetention": {"Mode": mode, "Days": days}}}}}
        self.bad("S12", "locked GOVERNANCE 1 days", **lock("backups", "GOVERNANCE", 1))
        self.bad("S12", "locked GOVERNANCE 30 days", **lock("backups", "GOVERNANCE", 30))
        self.bad("S20", "locked COMPLIANCE 1 days", **lock("ledger", "COMPLIANCE", 1))
        self.bad("S20", "locked COMPLIANCE 399 days", **lock("ledger", "COMPLIANCE", 399))
        x = good("backup.describe_backup_vault"); x["MinRetentionDays"] = 1
        self.bad("S21", "at least 1 days", backup__describe_backup_vault=x)
        got = rows(live=False, **dict(lock("backups", "GOVERNANCE", 1), **lock("ledger", "COMPLIANCE", 1)))   # and the same is right for a rehearsal
        self.assertEqual((got["S12"]["result"], got["S20"]["result"]), ("pass", "pass"))

    def test_who_may_take_a_role(self):
        def add(name, principal, effect="Allow"):
            x = good("iam.list_roles"); x["Roles"].append({"RoleName": name, "Path": "/", "AssumeRolePolicyDocument": {"Statement": [{"Effect": effect, "Principal": principal, "Action": "sts:AssumeRole"}]}})
            return {"iam__list_roles": x}
        self.bad("A18", "x: AWS arn:aws:iam::999999999999:root", **add("x", {"AWS": "arn:aws:iam::999999999999:root"}))
        self.bad("A18", "x: AWS *", **add("x", {"AWS": "*"}))
        self.bad("A18", "x: ? *", **add("x", "*"))
        self.bad("A18", "x: Service evil.example.com", **add("x", {"Service": ["ec2.amazonaws.com", "evil.example.com"]}))
        self.bad("A18", "outside sign-in providers: ['arn:p']", iam__list_saml_providers={"SAMLProviderList": [{"Arn": "arn:p"}]})
        org = add("OrganizationAccountAccessRole", {"AWS": "arn:aws:iam::999999999999:root"})
        self.bad("A18", "OrganizationAccountAccessRole", **org)
        read = awsread.Recorded.load(GOOD, **org)
        a = verify.Account(read, ID, "acct", "team", True, NOW, built=BUILT, people=["arn:aws:iam::%s:user/admin" % ID], organization="9" * 12)
        r = {x["id"]: x for x in verify.measure(a, ("account",))}["A18"]
        self.assertEqual(r["result"], "pass", r)
        self.assertIn("OrganizationAccountAccessRole by arn", r["measured"])   # said, never hidden
        self.bad("A14", "role/acct-audit2", accessanalyzer__list_findings_v2={"findings": [{"resource": "arn:aws:iam::%s:role/acct-audit2" % ID}]})

    def test_a_control_does_not_pass_on_an_answer_that_proves_nothing(self):
        for st in ("Failure", "Pending", "NotApplicable", None):   # AWS's own words, in its own letters
            x = good("config.describe_configuration_recorder_status"); x["ConfigurationRecordersStatus"][0]["lastStatus"] = st
            self.bad("A11", "last delivery %s" % st, config__describe_configuration_recorder_status=x)
        self.bad("A12", "checks passed: none yet", securityhub__get_findings={"Findings": []})
        x = good("wafv2.get_web_acl_for_resource")
        rule = next(r for r in x["WebACL"]["Rules"] if r["Name"] == "AWSManagedRulesCommonRuleSet")
        rule["Statement"] = {"ManagedRuleGroupStatement": {"Name": "AWSManagedRulesCommonRuleSet", "RuleActionOverrides": [{"Name": "SizeRestrictions_BODY", "ActionToUse": {"Count": {}}}]}}
        self.assertEqual(rows(wafv2__get_web_acl_for_resource=x)["S8"]["result"], "pass")
        rule["Statement"]["ManagedRuleGroupStatement"]["RuleActionOverrides"].append({"Name": "GenericLFI_URIPATH", "ActionToUse": {"Count": {}}})
        self.bad("S8", "not on purpose: ['GenericLFI_URIPATH']", wafv2__get_web_acl_for_resource=x)

    def test_an_unsigned_domain_is_reported_open(self):
        r = rows(live=False, route53__get_dnssec={"Status": {"ServeSignature": "NOT_SIGNING"}})["S23"]
        self.assertEqual(r["result"], "open", r)
        self.assertEqual(verify.status([r]), 2)   # never a pass
        self.assertIn("1 open", verify.summary([r]))


class GuardDutyLeaves(unittest.TestCase):
    def test_an_update_leaves_the_routes_it_added(self):
        text = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "server", "network.tf")).read()
        tables = [b.split("\n}\n")[0] for b in text.split('resource "aws_route_table" ')[1:]]
        self.assertEqual([("ignore_changes = [route]" in b) for b in tables], [True, True])

    def test_its_endpoint_and_group_go_before_the_network(self):
        did = []
        class Ec2:
            state = ["available", "deleting", "deleting", None]
            def describe_vpc_endpoints(self, Filters):
                assert Filters[0]["Values"] == ["vpc-1"]
                s = self.state.pop(0); return {"VpcEndpoints": [{"VpcEndpointId": "vpce-1", "State": s}] if s else []}
            def delete_vpc_endpoints(self, VpcEndpointIds): did.append(VpcEndpointIds)
            def describe_security_groups(self, Filters): return {"SecurityGroups": [{"GroupId": "sg-g"}]}
            def delete_security_group(self, GroupId): did.append(GroupId)
        stack.guardduty_leaves(Ec2(), "vpc-1", sleep=lambda s: None)
        self.assertEqual(did, [["vpce-1"], "sg-g"])   # asked for once, waited for, then the group
        stack.guardduty_leaves(None, None)
        class Stuck(Ec2):
            def describe_vpc_endpoints(self, Filters): return {"VpcEndpoints": [{"VpcEndpointId": "vpce-1", "State": "deleting"}]}
        with self.assertRaises(stack.Stop): stack.guardduty_leaves(Stuck(), "vpc-1", tries=3, sleep=lambda s: None)


class Sessions(unittest.TestCase):
    def test_a_session_with_no_record(self):
        sys.path.insert(0, os.path.join(HERE, "server"))
        import datetime as dt, session_check
        now = dt.datetime(2027, 1, 1, 12, tzinfo=dt.timezone.utc)
        ago = lambda **k: now - dt.timedelta(**k)
        rows = [{"SessionId": "kept", "Target": "i-1", "EndDate": ago(minutes=20)}, {"SessionId": "lost", "Target": "i-1", "EndDate": ago(minutes=20)}, {"SessionId": "just-ended", "Target": "i-1", "EndDate": ago(minutes=9)},
                {"SessionId": "still-on", "Target": "i-1"}, {"SessionId": "other-server", "Target": "i-2", "EndDate": ago(minutes=20)}, {"SessionId": "old", "Target": "i-1", "EndDate": ago(days=2)}]
        self.assertEqual(session_check.missing(rows, lambda i: i == "kept", "i-1", now), ["lost"])

    def test_the_report_carries_every_answer(self):
        r = list(rows(guardduty__list_detectors={"error": "AccessDenied"}).values())
        text = verify.markdown(r, {"title": "T", "account": ID, "region": "us-east-2", "at": "now"})
        self.assertEqual(text.count("\n| A") + text.count("\n| S"), len(r))
        self.assertIn("1 not measured", text)

    def test_the_public_path_is_the_one_the_load_balancer_and_the_server_use(self):
        with open(os.path.join(HERE, "server", "edge.tf")) as f:
            self.assertIn('regex_values = ["%s"]' % verify.PUBLIC_PATHS, f.read())
        with open(os.path.join(HERE, "..", "desktop", "caddy-public-links.caddy")) as f:
            text = f.read()
        caddy = "|".join("(?:%s)" % re.search(r"path_regexp %s (\S+)" % n, text).group(1) for n in ("pub_link", "a_link"))
        for path, public in {"/pub/" + "a" * 32: 1, "/pub/" + "a" * 32 + "/x": 1, "/pub/sign": 1, "/pub/sign/": 1, "/pub/signature": 0, "/pub/": 0, "/PUB/sign/": 0,
                             "/pub/" + "A" * 32: 0, "/pub/" + "a" * 31: 0, "/pub/" + "a" * 33: 0, "/x/pub/sign": 0, "/a/" + "a" * 32: 1, "/a/" + "a" * 32 + "/x": 1, "/a/demo": 0, "/a/": 0, "/a/" + "a" * 33: 0, "/x/a/" + "a" * 32: 0, "/api/sessions": 0}.items():
            self.assertEqual(bool(re.search(verify.PUBLIC_PATHS, path)), bool(public), path)
            self.assertEqual(bool(re.search(caddy, path)), bool(public), path)
        self.assertLessEqual(len(verify.PUBLIC_PATHS), 128)   # the longest a load balancer takes


class Inventory(unittest.TestCase):
    """I1 and I2: the account against what stack.py wrote down when it built it."""

    def look(self, built=BUILT, **changes):
        a = Leftovers.answers()
        with open(GOOD) as f:
            g = json.load(f)
        a.update({k: g[k] for k in ("resourcegroupstaggingapi.get_resources", "cloudformation.list_stack_resources", "iam.list_roles", "ec2.describe_instances", "guardduty.list_detectors", "s3.list_buckets")})
        a["s3.list_buckets"] = {"Buckets": [b for b in g["s3.list_buckets"]["Buckets"] if not b["Name"].endswith("-ledger")]}
        a["iam.list_roles"] = {"Roles": [r for r in g["iam.list_roles"]["Roles"] if not r["RoleName"].startswith("acct-svc-")]}
        a["iam.list_users"] = {"Users": [{"UserName": "admin"}]}
        a["ec2.describe_regions"] = {"Regions": [{"RegionName": "us-east-2"}]}
        a.update({k.replace("__", ".", 1): v for k, v in changes.items()})
        acc = verify.Account(awsread.Recorded(a), ID, "acct", "team", True, NOW, built=built, people=["arn:aws:iam::%s:user/admin" % ID])
        return {r["id"]: r for r in verify.measure(acc, ("inventory",))}

    def test_an_account_that_holds_what_was_planned_passes(self):
        got = self.look()
        self.assertEqual([(r["result"], r["measured"]) for r in got.values() if r["result"] != "pass"], [])

    def test_something_nobody_planned_is_named(self):
        r = self.look(ec2__describe_volumes={"Volumes": [{"VolumeId": "vol-stray"}]})["I2"]
        self.assertEqual(r["result"], "FAIL")
        self.assertIn("ec2 us-east-2 vol-stray", r["measured"])
        self.assertIn("iam us-east-2 mallory", self.look(iam__list_users={"Users": [{"UserName": "admin"}, {"UserName": "mallory"}]})["I2"]["measured"])

    def test_the_servers_own_disk_and_awss_own_parts_are_not_strays(self):
        r = self.look(ec2__describe_volumes={"Volumes": [{"VolumeId": "vol-1", "Attachments": [{"InstanceId": "i-0abc"}]}]},
                      ec2__describe_network_interfaces={"NetworkInterfaces": [{"NetworkInterfaceId": "eni-1", "RequesterManaged": True}]},
                      ec2__describe_images={"Images": [{"ImageId": "ami-1", "Tags": [{"Key": "aws:backup:source-resource", "Value": "x"}]}]})["I2"]
        self.assertEqual(r["result"], "pass", r)
        zone = json.loads(json.dumps(BUILT)); zone["server"]["ids"].append("Z1")
        self.assertEqual(self.look(zone, route53__list_hosted_zones={"HostedZones": [{"Id": "/hostedzone/Z1", "Name": "team.example.com."}]})["I2"]["result"], "pass")

    def test_a_plan_that_was_not_carried_out_and_a_thing_that_is_gone(self):
        half = json.loads(json.dumps(BUILT))
        half["server"]["planned"].append("aws_wafv2_web_acl.door")
        self.assertIn("aws_wafv2_web_acl.door", self.look(half)["I1"]["measured"])
        self.assertEqual(self.look(half)["I1"]["result"], "FAIL")
        # A kind AWS's tag list never shows, and the only one of its kind: the services' own lists decide.
        one = json.loads(json.dumps(BUILT))
        one["server"]["tagged"] += ["arn:aws:ec2:us-east-2:%s:natgateway/nat-1" % ID, "arn:aws:budgets::%s:budget/acct" % ID]
        self.assertIn("gone: ['arn:aws:ec2:us-east-2:%s:natgateway/nat-1'], and no list to look in for: ['budgets:budget']" % ID, self.look(one)["I1"]["measured"])
        self.assertEqual(self.look(one, ec2__describe_nat_gateways={"NatGateways": [{"NatGatewayId": "nat-1", "State": "available"}]})["I1"]["result"], "pass")
        self.assertEqual(self.look(one)["I1"]["result"], "FAIL")
        gone = json.loads(json.dumps(BUILT))
        gone["account"]["tagged"].append("arn:aws:sns:us-east-2:%s:lost" % ID)
        self.assertIn("gone: ['arn:aws:sns:us-east-2:%s:lost']" % ID, self.look(gone)["I1"]["measured"])

    def test_no_record_of_the_build_fails_and_an_unread_region_is_not_measured(self):
        self.assertEqual({r["result"] for r in self.look({}).values()}, {"FAIL"})
        self.assertEqual(self.look(rds__describe_db_instances={"error": "AccessDenied"})["I2"]["result"], "not measured")

    def test_what_stack_writes_down(self):
        import tempfile
        res = lambda *a: {"root_module": {"resources": list(a), "child_modules": [{"resources": [{"mode": "managed", "address": "m.x", "values": {"id": "x1"}}]}]}}
        one = {"mode": "managed", "address": "a.b", "values": {"id": "i", "arn": "arn:aws:s3:::b", "tags_all": {"amux:stack": "server"}, "secret": "never"}}
        with tempfile.TemporaryDirectory() as t, contextlib.redirect_stdout(io.StringIO()):
            stack.write_built(t, "server", {"planned_values": res(one)}, {"values": res(one, {"mode": "data", "address": "data.z", "values": {}})})
            with open(os.path.join(t, "server.built.json")) as f:
                text = f.read()
        b = json.loads(text)
        self.assertEqual((b["planned"], b["made"], b["tagged"], b["ids"]), (["a.b", "m.x"], ["a.b", "m.x"], ["arn:aws:s3:::b"], ["arn:aws:s3:::b", "i", "x1"]))
        self.assertNotIn("never", text)


class Reading(unittest.TestCase):
    def test_it_can_only_read(self):
        r = awsread.Reader(None, "us-east-2")
        for op in ("delete_bucket", "put_object", "run_instances", "get_secret_value", "get_object", "get_parameter"):
            with self.assertRaises(ValueError):
                r.call("s3", op)
        for name in ("verify.py",):
            with open(os.path.join(HERE, name)) as f:
                self.assertNotRegex(f.read(), r"\.client\((?!\"sts\")")

    def test_the_recorded_answers_have_awss_own_shape(self):
        try:
            import botocore.session
        except ImportError:
            self.skipTest("botocore is not installed")
        s = botocore.session.get_session()
        import botocore

        def check(shape, value, where):
            if shape.type_name == "structure" and not getattr(shape, "is_document_type", False):
                for k, v in value.items():
                    self.assertIn(k, shape.members, where)
                    check(shape.members[k], v, where + "." + k)
            elif shape.type_name == "list" and isinstance(value, list):
                for v in value:
                    check(shape.member, v, where + "[]")
        with open(GOOD) as f:
            for key, value in json.load(f).items():
                service, op = key.split("#")[0].split(".")
                model = s.get_service_model(service)
                names = {botocore.xform_name(n): n for n in model.operation_names}
                check(model.operation_model(names[op]).output_shape, value, key)


def values(**kw):
    v = {"account_id": ID, "region": "us-east-2", "name": "acct", "environment": "rehearsal", "deploy_principals": ["arn:aws:iam::%s:user/admin" % ID],
         "deploy_session_names": ["dana"], "deploy_requires_mfa": True, "audit_principal": "", "keep_record_days": 400, "folder": "/x"}
    return dict(v, **kw)


class Quota(unittest.TestCase):
    def ask(self, limit, server=None, running=None, **more):
        q = {"error": limit} if isinstance(limit, str) else {"Quota": {"Value": limit}}
        a = {"ec2.describe_instance_types": {"InstanceTypes": [{"VCpuInfo": {"DefaultVCpus": 4}}]}, "service-quotas.get_service_quota": q,
             "ec2.describe_instances": running or {"Reservations": []}}
        return stack.quota(awsread.Recorded(dict(a, **more)), "t3.xlarge", server)

    def test_a_new_accounts_limit_of_one_is_too_small(self):
        ok, text = self.ask(1.0)
        self.assertFalse(ok)
        self.assertIn("needs 4 vCPUs. 1 of 1 are free", text)
        self.assertIn("request-service-quota-increase", text)

    def test_five_is_enough_for_one_and_says_a_second_does_not_fit(self):
        ok, text = self.ask(5.0)
        self.assertTrue(ok)
        self.assertIn("a restore stops the old server first", text)

    def test_what_is_already_running_counts_except_this_server(self):
        running = good("ec2.describe_instances")
        self.assertFalse(self.ask(5.0, running=running)[0])
        self.assertTrue(self.ask(5.0, server="team", running=running)[0])

    def test_awss_default_is_named_as_a_guess_and_no_answer_is_no_yes(self):
        ok, text = self.ask("NoSuchResourceException", **{"service-quotas.get_aws_default_service_quota": {"Quota": {"Value": 5.0}}})
        self.assertTrue(ok)
        self.assertIn("which a new account can be below", text)
        with self.assertRaises(awsread.Unread):
            self.ask("AccessDeniedException")


class Bootstrap(unittest.TestCase):
    """deploy_stack against a small CloudFormation that remembers."""

    def setUp(self):
        try:
            import botocore.exceptions as bx
        except ImportError:
            self.skipTest("botocore is not installed")
        self.log, me = [], self

        class Cfn:
            status, body = None, None

            def _no(self, op, text):
                raise bx.ClientError({"Error": {"Code": "ValidationError", "Message": text}}, op)

            def describe_stacks(self, StackName):
                if not self.status:
                    self._no("DescribeStacks", "Stack with id %s does not exist" % StackName)
                return {"Stacks": [{"StackStatus": self.status}]}

            def create_stack(self, **kw):
                me.log.append(("create", kw["EnableTerminationProtection"]))
                self.status, self.body = "CREATE_COMPLETE", (kw["TemplateBody"], str(kw["Parameters"]))

            def update_stack(self, **kw):
                if self.body == (kw["TemplateBody"], str(kw["Parameters"])):
                    self._no("UpdateStack", "No updates are to be performed.")
                me.log.append(("update",))
                self.body = (kw["TemplateBody"], str(kw["Parameters"]))

            def delete_stack(self, StackName):
                me.log.append(("delete",))
                self.status = None

            def get_waiter(self, name):
                return types.SimpleNamespace(wait=lambda **k: None)
        self.cfn = Cfn()

    def run_(self, v, body="t"):
        with contextlib.redirect_stdout(io.StringIO()):
            return stack.deploy_stack(self.cfn, v, body)

    def test_running_it_twice_changes_nothing_the_second_time(self):
        self.assertEqual(self.run_(values()), "created")
        self.assertEqual(self.run_(values()), "already up to date")
        self.assertEqual(self.run_(values(), "t2"), "updated")
        self.assertEqual(self.log, [("create", False), ("update",)])

    def test_a_failed_first_run_is_cleared_and_made_again(self):
        self.cfn.status = "ROLLBACK_COMPLETE"
        self.assertEqual(self.run_(values(environment="live")), "created")
        self.assertEqual(self.log, [("delete",), ("create", True)])

    def test_a_busy_stack_is_left_alone(self):
        self.cfn.status = "UPDATE_IN_PROGRESS"
        with self.assertRaises(stack.Stop):
            self.run_(values())
        self.assertEqual(self.log, [])


class Deleting(unittest.TestCase):
    def test_a_lock_that_can_no_longer_be_taken_off_stops_everything(self):
        now = NOW
        v = lambda when, points=3, locked=True: {"Locked": locked, "LockDate": when, "NumberOfRecoveryPoints": points}
        self.assertTrue(stack.lock_is_final(v(now - dt.timedelta(minutes=1)), now))
        self.assertFalse(stack.lock_is_final(v(now + dt.timedelta(minutes=1)), now))
        self.assertFalse(stack.lock_is_final(v(now - dt.timedelta(days=9), points=0), now), "an empty vault can go, locked or not")
        self.assertFalse(stack.lock_is_final({"Locked": False, "NumberOfRecoveryPoints": 3}, now))
        text = stack.LOCKED.format(when=now, n=3, region="us-east-2")
        self.assertIn("LOCKED FOR GOOD. Nothing was deleted", text)

    def test_the_check_comes_before_anything_is_touched(self):
        """delete server on a vault whose lock is final: no terraform destroy, no state rm, no bucket policy."""
        ran = []

        class Tf:
            vars = []

            def __init__(self, *a, **k): pass

            def init(self): pass

            def output(self, name): return "team-v"

            def state(self): return set(stack.LEDGER_PARTS)

            def __call__(self, *a, **k): ran.append(a)
        keep = stack.Terraform, stack.outputs, stack.deploy_session, stack.Reader, stack.server_vars
        stack.Terraform, stack.outputs, stack.deploy_session, stack.server_vars = Tf, lambda *a: {}, lambda *a: None, lambda *a: {}
        stack.Reader = lambda *a: awsread.Recorded({"backup.describe_backup_vault": {"Locked": True, "NumberOfRecoveryPoints": 2}})
        final = {"Locked": True, "NumberOfRecoveryPoints": 2, "LockDate": dt.datetime(2020, 1, 1, tzinfo=dt.timezone.utc)}
        stack.Reader = lambda *a: types.SimpleNamespace(call=lambda *a, **k: final)
        try:
            with self.assertRaises(stack.Stop) as e:
                stack.delete(types.SimpleNamespace(client=lambda n: None), values(), types.SimpleNamespace(stage="server", finish=False, yes=True))
        finally:
            stack.Terraform, stack.outputs, stack.deploy_session, stack.Reader, stack.server_vars = keep
        self.assertIn("2 server copies", str(e.exception))
        self.assertEqual(ran, [])

    def test_a_plan_the_aws_plugin_cannot_finish_is_planned_again_once_and_no_other_failure_is(self):
        def tf(*says):
            t, says, ran = stack.Terraform.__new__(stack.Terraform), list(says), []
            def run(cmd, **k):
                ran.append(cmd[1])
                said = says.pop(0) if cmd[1] == "apply" else ""
                return types.SimpleNamespace(returncode=1 if said else 0, stdout="{}", stderr=said)
            t.dir, t.env, t.vars, t.stage, t.values, t.run_ = ".", {}, [], "server", {"folder": "."}, run
            keep, stack.write_built = stack.write_built, lambda *a: None
            try:
                t.apply(True)
                return ran.count("apply")
            except stack.Stop:
                return "stopped after %d" % ran.count("apply")
            finally:
                stack.write_built = keep
        odd = "Error: Provider produced inconsistent final plan"
        with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual((tf(""), tf(odd, ""), tf(odd, odd), tf("Error: AccessDenied")), (1, 2, "stopped after 2", "stopped after 1"))

    def test_the_ledger_goes_a_day_later_and_not_before(self):
        written = dt.datetime.now(dt.timezone.utc) - dt.timedelta(hours=5)
        calls = []

        class S3:
            days = 1

            def list_buckets(self): return {"Buckets": [{"Name": n} for n in ("team-a1b2c3-ledger", "team-a1b2c3-backups", "teams-a1b2c3-ledger", "x")]}

            def get_object_lock_configuration(self, Bucket): return {"ObjectLockConfiguration": {"Rule": {"DefaultRetention": {"Mode": "COMPLIANCE", "Days": self.days}}}}

            def get_paginator(self, op): return types.SimpleNamespace(paginate=lambda Bucket: [{"Versions": [{"Key": "k", "VersionId": "1", "LastModified": written}]}])

            def delete_bucket_policy(self, **k): calls.append("policy")

            def delete_objects(self, **k): calls.append("objects"); return {}

            def delete_bucket(self, Bucket): calls.append(Bucket)
        keep, stack.tfvar = stack.tfvar, lambda *a: "team"
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                self.assertEqual(stack.finish(S3(), values()), 3)
                self.assertEqual(calls, [])
                S3.days = 0
                self.assertEqual(stack.finish(S3(), values()), 0)
        finally:
            stack.tfvar = keep
        self.assertEqual(calls, ["policy", "objects", "team-a1b2c3-ledger"])
        self.assertIn("locked until", out.getvalue())

    def test_a_stored_access_key_is_refused(self):
        cred = lambda token: types.SimpleNamespace(get_frozen_credentials=lambda: types.SimpleNamespace(token=token))
        for c in (None, cred(None)):
            with self.assertRaises(stack.Stop):
                stack.check_short(c)
        stack.check_short(cred("t"))

    def test_a_live_account_is_refused_before_anything_is_asked_of_aws(self):
        with self.assertRaises(stack.Stop) as e:
            stack.delete(None, values(environment="live"), types.SimpleNamespace(stage="server"))
        self.assertIn("live account", str(e.exception))

    def test_the_wrong_account_and_the_root_user_are_refused(self):
        for me in ({"Account": "999999999999", "Arn": "arn:aws:iam::999999999999:user/admin"}, {"Account": ID, "Arn": "arn:aws:iam::%s:root" % ID}):
            with self.assertRaises(stack.Stop):
                stack.check_identity(values(), me)
        stack.check_identity(values(), {"Account": ID, "Arn": "arn:aws:iam::%s:user/admin" % ID})

    def test_a_log_group_a_late_delivery_brings_back_is_deleted_again(self):
        here, gone = {"/t/network": 2}, []

        class Logs:
            def describe_log_groups(self, logGroupNamePrefix):
                n = here.get(logGroupNamePrefix, 0)
                return {"logGroups": [{"logGroupName": logGroupNamePrefix}] if n else []}

            def delete_log_group(self, logGroupName):
                here[logGroupName] -= 1
                gone.append(logGroupName)
        with contextlib.redirect_stdout(io.StringIO()):
            stack.sweep_logs(Logs(), ["/t/network", "/t/dns"], sleep=lambda s: None)
        self.assertEqual(gone, ["/t/network"] * 2)

    def test_the_state_bucket_stays_while_terraform_still_looks_after_something(self):
        states = {"account/acct.tfstate": {"resources": []}, "server/team.tfstate": {"resources": [{"mode": "managed"}, {"mode": "data"}]}}

        class S3:
            def get_paginator(self, op):
                return types.SimpleNamespace(paginate=lambda Bucket: [{"Contents": [{"Key": k} for k in states]}])

            def get_object(self, Bucket, Key):
                return {"Body": io.BytesIO(json.dumps(states[Key]).encode())}
        self.assertEqual(stack.states_in_use(S3(), "b"), ["server/team.tfstate (1 resources)"])


class Leftovers(unittest.TestCase):
    EMPTY = {"ec2.describe_regions": {"Regions": [{"RegionName": "us-east-2"}, {"RegionName": "eu-west-1"}]}, "kms.list_keys": {"Keys": []}, "backup.list_backup_vaults": {"BackupVaultList": []},
             "securityhub.describe_hub": {"error": "InvalidAccessException"}, "inspector2.batch_get_account_status": {"accounts": [{"accountId": ID, "state": {"status": "DISABLED"}}]},
             "budgets.describe_budgets": {}, "s3.list_buckets": {"Buckets": []}}

    @classmethod
    def answers(cls):
        a = dict(cls.EMPTY)
        for service, op, *_ in stack.REGIONAL + stack.GLOBAL:
            a.setdefault("%s.%s" % (service, op), {"Reservations": []} if op == "describe_instances" else {})
        return a

    def look(self, **changes):
        a = self.answers()
        a.update({k.replace("__", "."): v for k, v in changes.items()})
        return stack.leftovers(awsread.Recorded(a), ID, workers=2)

    def test_an_empty_account_has_nothing_left_and_nothing_unread(self):
        r = self.look()
        self.assertEqual((r["found"], r["unread"]), ([], []))
        self.assertGreater(r["asked"], 90)

    def test_something_in_another_region_is_found(self):
        r = self.look(**{"ec2.describe_volumes@eu-west-1": {"Volumes": [{"VolumeId": "vol-9"}]}})
        self.assertEqual([(x["kind"], x["region"], x["id"]) for x in r["found"]], [("left", "eu-west-1", "vol-9")])

    def test_what_could_not_be_read_is_named_and_not_called_empty(self):
        r = self.look(rds__describe_db_instances={"error": "AccessDenied"}, sns__list_topics=[])
        self.assertEqual({(u["service"], u["code"]) for u in r["unread"] if u["code"] == "AccessDenied"}, {("rds", "AccessDenied")})
        self.assertEqual(len([u for u in r["unread"] if u["service"] == "sns"]), 2, "an answer in a new shape")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            stack.print_leftovers(r)
        self.assertIn("Could not read: 4", out.getvalue())
        self.assertEqual(stack.leftovers(awsread.Recorded({"ec2.describe_regions": {"error": "AccessDenied"}}), ID)["unread"][0]["region"], "every region")

    def test_keys_and_secrets_waiting_to_go_are_not_called_left(self):
        r = self.look(kms__list_keys={"Keys": [{"KeyId": "k1"}, {"KeyId": "k2"}, {"KeyId": "k3"}]},
                      **{"kms.describe_key#k1": {"KeyMetadata": {"KeyId": "k1", "KeyManager": "CUSTOMER", "KeyState": "PendingDeletion"}},
                         "kms.describe_key#k2": {"KeyMetadata": {"KeyId": "k2", "KeyManager": "AWS", "KeyState": "Enabled"}},
                         "kms.describe_key#k3": {"KeyMetadata": {"KeyId": "k3", "KeyManager": "CUSTOMER", "KeyState": "Enabled"}}},
                      secretsmanager__list_secrets={"SecretList": [{"Name": "s", "DeletedDate": "2027-01-01"}]})
        got = {(x["id"], x["kind"]) for x in r["found"]}
        self.assertEqual(got, {("k1", "waiting"), ("k3", "left"), ("s", "waiting")})

    def test_a_locked_ledger_bucket_is_pending_and_the_next_step_is_named(self):
        r = self.look(s3__list_buckets={"Buckets": [{"Name": "team-a1b2c3-ledger"}, {"Name": "other"}]},
                      s3__get_object_lock_configuration={"ObjectLockConfiguration": {"Rule": {"DefaultRetention": {"Mode": "COMPLIANCE", "Days": 1}}}})
        self.assertEqual({(x["id"], x["kind"]) for x in r["found"]}, {("team-a1b2c3-ledger", "pending"), ("other", "left")})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            stack.print_leftovers(r)
        self.assertIn("Pending: one more step, once its lock has run out: 1", out.getvalue())
        self.assertIn("--finish", out.getvalue())

    def test_a_terminated_server_is_gone_and_the_default_network_came_with_the_account(self):
        r = self.look(ec2__describe_instances={"Reservations": [{"Instances": [{"InstanceId": "i-1", "State": {"Name": "terminated"}}, {"InstanceId": "i-2", "State": {"Name": "stopped"}}]}]},
                      ec2__describe_vpcs={"Vpcs": [{"VpcId": "vpc-d", "IsDefault": True}]})
        self.assertEqual({(x["id"], x["kind"]) for x in r["found"]}, {("i-2", "left"), ("vpc-d", "setting")})


class OnTheServer(unittest.TestCase):
    """The scripts that run on the server, as far as they go without one."""

    def test_root_work_is_written_down_first_and_does_not_run_when_it_cannot_be(self):
        import base64
        import tempfile
        sys.path.insert(0, os.path.join(HERE, "server"))
        import root_command
        with tempfile.TemporaryDirectory() as t:
            mark = os.path.join(t, "ran")
            script = base64.b64encode(("touch %s; echo hello; exit 4" % mark).encode()).decode()
            for name, text in (("region", "us-east-2"), ("audit-log", "/t/staff-sessions")):
                with open(os.path.join(t, name), "w") as f:
                    f.write(text + "\n")
            seen = []

            class Logs:
                broken = True

                def create_log_stream(self, **k): seen.append(k["logStreamName"])

                def put_log_events(self, logEvents, **k):
                    if self.broken:
                        raise RuntimeError("AccessDenied")
                    seen.append((os.path.exists(mark), logEvents[0]["message"]))
                    return {}
            where = "/var/lib/amazon/ssm/i-1/document/orchestration/0a1b2c3d-1111-2222-3333-aabbccddeeff/root/_script.sh"
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(root_command.main(where, "a good reason", script, Logs(), t + "/"), 1)
            self.assertIn("verdict=root_command_not_run", err.getvalue())
            self.assertFalse(os.path.exists(mark))
            Logs.broken = False
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(root_command.main(where, "a good reason", script, Logs(), t + "/"), 4)
            before, after = seen[-2:]
            self.assertFalse(before[0], "the record is there before the script runs")
            self.assertIn("reason: a good reason", before[1])
            self.assertIn("echo hello", before[1])
            self.assertIn("exit status: 4\noutput:\nhello", after[1])
            self.assertIn("0a1b2c3d-1111-2222-3333-aabbccddeeff", seen[-3])

    def test_nothing_in_the_root_document_can_end_the_quotes(self):
        with open(os.path.join(HERE, "server", "server.tf")) as f:
            doc = f.read().split('resource "aws_ssm_document" "root"')[1].split("\n}\n")[0]
        for pattern in re.findall(r'allowedPattern = "([^"]+)"', doc):
            self.assertIsNone(re.search(pattern, "x'; rm -rf / #" + "a" * 10))
        self.assertEqual(doc.count("allowedPattern"), 2)

    def test_the_server_may_reach_every_host_its_setup_downloads_from(self):
        with open(os.path.join(HERE, "server", "variables.tf")) as f:
            block = f.read().split('variable "egress_domains"')[1].split("\n}\n")[0]
        allowed = re.findall(r'"([a-z0-9*.-]+\.[a-z]+)"', block)
        ok = lambda h: any(h == a or a.startswith("*.") and h.endswith(a[1:]) for a in allowed)
        # Not reached on this server: sign-ins and installs that its settings leave out.
        never = {"localhost", "tailscale.com", "x.ai", "sh.rustup.rs", "token.actions.githubusercontent.com", "bedrock", "cloud.amux.io"}
        hosts = set()
        for path in ("server/setup.sh", "server/first-boot.sh.tftpl", "../desktop/bootstrap.sh", "../desktop/edge-harden.sh", "../desktop/image-verify.sh", "../desktop/update-pinned.sh"):
            path = os.path.join(HERE, path)
            if os.path.exists(path):
                with open(path) as f:
                    hosts |= set(re.findall(r"https://([a-z0-9-]+(?:\.[a-z0-9-]+)+)", f.read()))
        hosts = {h for h in hosts if not re.fullmatch(r"[\d.]+", h) and h not in never}
        self.assertGreater(len(hosts), 5)
        self.assertEqual(sorted(h for h in hosts if not ok(h)), [])

    def test_the_server_role_can_delete_nothing_in_s3(self):
        for name in os.listdir(os.path.join(HERE, "server")):
            if name.endswith(".tf"):
                with open(os.path.join(HERE, "server", name)) as f:
                    for block in re.findall(r'data "aws_iam_policy_document" "server" \{(.*?)\n\}', f.read(), re.S):
                        self.assertNotRegex(block, r"s3:Delete|s3:\*|Bypass")


class SignInLook(unittest.TestCase):
    def test_the_sign_in_page_has_the_dashboards_colors_of_today(self):
        """A color changed in app.css and not here fails: run server/signin-look/make.py and commit what it writes."""
        import importlib.util
        here = os.path.join(os.path.dirname(os.path.abspath(__file__)), "server", "signin-look")
        spec = importlib.util.spec_from_file_location("signin_look", os.path.join(here, "make.py"))
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        for name, text in m.files().items():
            with open(os.path.join(here, name)) as f:
                self.assertEqual(f.read(), text, name)
            self.assertLess(len(text), 2_000_000)
        self.assertEqual(m.S["components"]["primaryButton"]["lightMode"]["defaults"]["backgroundColor"], "1d4ed8ff")


class Packages(unittest.TestCase):
    def test_no_setup_step_installs_with_the_tool_that_gives_up_on_a_lock(self):
        """2026-12-26: a new server's first start stopped because Inspector was installing itself at the same minute."""
        here = os.path.dirname(os.path.abspath(__file__)); n = 0
        for d in (os.path.join(here, "server"), os.path.join(here, "..", "desktop"), os.path.join(here, "..", "connectors")):
            for f in sorted(os.listdir(d)):
                if f.endswith((".sh", ".tftpl")) and not f.startswith("test_"):
                    n += 1
                    with open(os.path.join(d, f)) as h:
                        for line in h:
                            self.assertNotRegex(line.split("#")[0], r"\bdpkg (-i|--install)\b", f)
        self.assertGreater(n, 8)


class AlreadyOn(unittest.TestCase):
    OFF = {"guardduty.list_detectors": {"DetectorIds": []}, "config.describe_configuration_recorders": {"ConfigurationRecorders": []}, "config.describe_delivery_channels": {"DeliveryChannels": []},
           "iam.get_role": {"error": "NoSuchEntity"}, "securityhub.describe_hub": {"error": "InvalidAccessException"}, "accessanalyzer.list_analyzers": {"analyzers": []}, "ec2.describe_vpcs": {"Vpcs": []}}

    def test_a_bare_account_has_nothing_to_take_over(self):
        self.assertEqual(stack.already_on(awsread.Recorded(self.OFF), values()), ({}, {"config_names": {"recorder": "default", "channel": "default"}, "manage_default_vpc": False}))

    def test_what_is_on_is_taken_over_under_its_own_name(self):
        std = "arn:aws:securityhub:us-east-2::standards/cis-aws-foundations-benchmark/v/5.0.0"
        a = dict(self.OFF, **{"guardduty.list_detectors": {"DetectorIds": ["d9"]}, "config.describe_configuration_recorders": {"ConfigurationRecorders": [{"name": "aws-x", "servicePrincipal": "x"}, {"name": "old"}]},
                              "config.describe_delivery_channels": {"DeliveryChannels": [{"name": "oldch"}]}, "securityhub.describe_hub": {"HubArn": "h"},
                              "securityhub.get_enabled_standards": {"StandardsSubscriptions": [{"StandardsArn": std, "StandardsSubscriptionArn": "sub"}]}, "ec2.describe_vpcs": {"Vpcs": [{}]}})
        found, extra = stack.already_on(awsread.Recorded(a), values())
        self.assertEqual(found["aws_guardduty_detector.account"], "d9")
        self.assertEqual(found["aws_config_configuration_recorder.account"], "old")
        self.assertEqual(found['aws_securityhub_standards_subscription.account["cis-aws-foundations-benchmark/v/5.0.0"]'], "sub")
        self.assertEqual(extra, {"config_names": {"recorder": "old", "channel": "oldch"}, "manage_default_vpc": True})

    def test_not_being_allowed_to_look_is_not_off(self):
        with self.assertRaises(awsread.Unread):
            stack.already_on(awsread.Recorded(dict(self.OFF, **{"guardduty.list_detectors": {"error": "AccessDeniedException"}})), values())


# ── the boundary, read the way IAM reads it ─────────────────────────────────

def template():
    import yaml

    class Loader(yaml.SafeLoader):
        pass

    def tag(loader, suffix, node):
        v = loader.construct_scalar(node) if isinstance(node, yaml.ScalarNode) else loader.construct_sequence(node, deep=True) if isinstance(node, yaml.SequenceNode) else loader.construct_mapping(node, deep=True)
        return {suffix: v}
    Loader.add_multi_constructor("!", tag)
    with open(os.path.join(HERE, "bootstrap.yaml")) as f:
        return yaml.load(f, Loader)


NAMES = {"Name": "acct", "AWS::Region": "us-east-2", "AWS::AccountId": ID, "TrailLog": "traillog", "TrailLog.Arn": "arn:aws:logs:us-east-2:%s:log-group:traillog:*" % ID,
         "Record.Arn": "arn:aws:s3:::record", "State.Arn": "arn:aws:s3:::state", "Key.Arn": "arn:aws:kms:us-east-2:%s:key/rec" % ID, "TrailLogRole.Arn": "arn:aws:iam::%s:role/acct-bootstrap-TrailLogRole" % ID}


def fill(x):
    if isinstance(x, dict):
        if len(x) == 1:
            (k, v), = x.items()
            if k in ("Ref", "GetAtt") and v in NAMES:
                return NAMES[v]
            if k == "Sub":
                return re.sub(r"\$\{([^}]+)\}", lambda m: NAMES[m.group(1)], v)
        return {k: fill(v) for k, v in x.items()}
    return [fill(v) for v in x] if isinstance(x, list) else x


def refused(policy, action, resource="*", **context):
    """The Deny that stops it, or None. Enough of IAM for these policies: globs in Action, NotAction, Resource and NotResource,
    and the Not conditions, which also hold when the request carries no such value."""
    def hit(patterns, value):
        return any(re.fullmatch(re.escape(p).replace(r"\*", ".*").replace(r"\?", "."), value, re.I) for p in verify.listed(patterns))
    for s in policy["Statement"]:
        if s["Effect"] != "Deny":
            continue
        if not (hit(s["Action"], action) if "Action" in s else not hit(s["NotAction"], action)) or not (hit(s["Resource"], resource) if "Resource" in s else not hit(s["NotResource"], resource)):
            continue
        for op, tests in s.get("Condition", {}).items():
            assert op in ("StringNotEquals", "ArnNotEquals", "ArnNotLike"), op
            if any(hit(v, context.get(k, "")) if op == "ArnNotLike" else context.get(k) in verify.listed(v) for k, v in tests.items()):
                break
        else:
            return s["Sid"]
    return None


class Boundary(unittest.TestCase):
    def setUp(self):
        try:
            self.t = template()
        except ImportError:
            self.skipTest("PyYAML is not installed")
        self.p = fill(self.t["Resources"]["Boundary"]["Properties"]["PolicyDocument"])
        self.here = {"aws:RequestedRegion": "us-east-2", "aws:PrincipalArn": "arn:aws:iam::%s:role/acct-deploy" % ID}

    def test_what_it_refuses(self):
        own = "arn:aws:iam::%s:policy/acct-boundary" % ID
        for want, action, resource, more in (
            ("TheTrail", "cloudtrail:StopLogging", "*", {}), ("TheTrail", "cloudtrail:DeleteTrail", "*", {}), ("TheTrail", "cloudtrail:UpdateTrail", "*", {}), ("TheTrail", "cloudtrail:PutEventSelectors", "*", {}),
            ("TheRecord", "s3:DeleteBucketPolicy", "arn:aws:s3:::record", {}), ("TheRecord", "s3:DeleteObject", "arn:aws:s3:::record/AWSLogs/1", {}), ("TheRecord", "s3:PutBucketPolicy", "arn:aws:s3:::record", {}),
            ("TheRecordsLog", "logs:DeleteLogGroup", "arn:aws:logs:us-east-2:%s:log-group:traillog" % ID, {}),
            ("TheStatesHistory", "s3:DeleteObjectVersion", "arn:aws:s3:::state/server/team.tfstate", {}),
            ("TheRecordsKey", "kms:ScheduleKeyDeletion", NAMES["Key.Arn"], {}), ("TheRecordsKey", "kms:PutKeyPolicy", NAMES["Key.Arn"], {}),
            ("OtherRegions", "ec2:RunInstances", "*", {"aws:RequestedRegion": "us-east-1"}), ("OtherRegions", "s3:CreateBucket", "*", {"aws:RequestedRegion": "eu-west-1"}), ("OtherRegions", "ec2:CopySnapshot", "*", {"aws:RequestedRegion": "us-west-2"}),
            ("AccountDefaults", "s3:PutAccountPublicAccessBlock", "*", {}), ("AccountDefaults", "ec2:DisableEbsEncryptionByDefault", "*", {}), ("AccountDefaults", "ec2:DisableSnapshotBlockPublicAccess", "*", {}),
            ("AccountDefaults", "ec2:ModifyInstanceMetadataDefaults", "*", {}), ("AccountDefaults", "iam:DeleteAccountPasswordPolicy", "*", {}),
            ("Detectors", "guardduty:DeleteDetector", "*", {}), ("Detectors", "securityhub:DisableSecurityHub", "*", {}), ("Detectors", "config:StopConfigurationRecorder", "*", {}),
            ("LongLivedKeys", "iam:CreateUser", "*", {}), ("LongLivedKeys", "iam:CreateAccessKey", "*", {}), ("TheAccount", "account:CloseAccount", "*", {}),
            ("RolesCarryIt", "iam:CreateRole", "arn:aws:iam::%s:role/stronger" % ID, {}), ("RolesCarryIt", "iam:CreateRole", "*", {"iam:PermissionsBoundary": "arn:aws:iam::aws:policy/AdministratorAccess"}),
            ("AndKeepIt", "iam:DeleteRolePermissionsBoundary", "arn:aws:iam::%s:role/acct-svc-team-server" % ID, {}),
            ("ThisFile", "iam:CreatePolicyVersion", own, {}), ("ThisFile", "iam:SetDefaultPolicyVersion", own, {}), ("OnlyItsOwnRoles", "iam:UpdateAssumeRolePolicy", "arn:aws:iam::%s:role/acct-deploy" % ID, {}),
            ("ThisFile", "iam:PutRolePolicy", "arn:aws:iam::%s:role/acct-audit" % ID, {"iam:PermissionsBoundary": "arn:aws:iam::%s:policy/acct-boundary" % ID}),
        ):
            self.assertEqual(refused(self.p, action, resource, **dict(self.here, **more)), want, (action, resource, more))

    def test_it_cannot_take_over_a_role_that_was_there_before(self):
        """An organization's own admin role has every right and no boundary. Neither it nor any other such role may be given
        rights, opened to somebody, handed to a server, taken or deleted."""
        bound = {"iam:PermissionsBoundary": "arn:aws:iam::%s:policy/acct-boundary" % ID}
        for role in ("OrganizationAccountAccessRole", "Admin", "team-server", "acct-svc", "x/acct-svc-team-server", "acct-audit", "acct-deploy"):
            arn = "arn:aws:iam::%s:role/%s" % (ID, role)
            for action in ("iam:UpdateAssumeRolePolicy", "iam:PassRole", "iam:DeleteRole", "iam:UpdateRole", "sts:AssumeRole"):
                self.assertEqual(refused(self.p, action, arn, **self.here), "OnlyItsOwnRoles", (action, role))
            for action in ("iam:AttachRolePolicy", "iam:PutRolePolicy", "iam:DetachRolePolicy", "iam:DeleteRolePolicy"):   # these roles carry no boundary, or another
                for other in ({}, {"iam:PermissionsBoundary": "arn:aws:iam::aws:policy/AdministratorAccess"}):
                    self.assertEqual(refused(self.p, action, arn, **dict(self.here, **other)), "OnlyBoundRoles", (action, role))
            self.assertEqual(refused(self.p, "iam:PutRolePermissionsBoundary", arn, **dict(self.here, **bound)), "AndKeepIt", role)
        own = "arn:aws:iam::%s:role/acct-svc-team-server" % ID
        for action in ("iam:UpdateAssumeRolePolicy", "iam:PassRole", "iam:DeleteRole", "iam:AttachRolePolicy", "iam:PutRolePolicy", "iam:DeleteRolePolicy"):
            self.assertIsNone(refused(self.p, action, own, **dict(self.here, **bound)), action)
        self.assertIsNone(refused(self.p, "iam:PassRole", "arn:aws:iam::%s:role/aws-service-role/config.amazonaws.com/AWSServiceRoleForConfig" % ID, **self.here))

    def test_no_command_by_a_document_that_does_not_record_it(self):
        for doc in ("arn:aws:ssm:us-east-2::document/AWS-RunShellScript", "arn:aws:ssm:us-east-2::document/AWS-RunRemoteScript", "arn:aws:ssm:us-east-2:%s:document/AWS-RunShellScript" % ID):
            self.assertEqual(refused(self.p, "ssm:SendCommand", doc, **self.here), "OnlyNamedCommands", doc)
        for r in ("arn:aws:ssm:us-east-2:%s:document/team-root" % ID, "arn:aws:ec2:us-east-2:%s:instance/i-1" % ID):
            self.assertIsNone(refused(self.p, "ssm:SendCommand", r, **self.here), r)

    def test_no_sign_in_provider_from_outside(self):
        for action in ("iam:CreateOpenIDConnectProvider", "iam:UpdateOpenIDConnectProviderThumbprint", "iam:AddClientIDToOpenIDConnectProvider", "iam:CreateSAMLProvider", "iam:UpdateSAMLProvider"):
            self.assertEqual(refused(self.p, action, **self.here), "OutsideSignIns", action)

    def test_what_only_the_deploy_role_may_do(self):
        server = dict(self.here, **{"aws:PrincipalArn": "arn:aws:iam::%s:role/acct-svc-team-server" % ID})
        for action in ("kms:ScheduleKeyDeletion", "kms:DisableKey", "backup:DeleteRecoveryPoint", "backup:UpdateRecoveryPointLifecycle", "backup:DeleteBackupVaultLockConfiguration", "backup:PutBackupVaultLockConfiguration",
                       "s3:PutBucketObjectLockConfiguration", "s3:PutObjectRetention", "s3:BypassGovernanceRetention", "s3:DeleteObject", "s3:DeleteObjectVersion", "s3:PutLifecycleConfiguration"):
            self.assertEqual(refused(self.p, action, "arn:aws:x:::y", **server), "OnlyDeployEndsKeysAndBackups", action)
            self.assertIsNone(refused(self.p, action, "arn:aws:x:::y", **self.here), action)

    def test_no_session_but_the_recorded_one(self):
        doc = "arn:aws:ssm:us-east-2:%s:document/" % ID
        for r in (doc + "SSM-SessionManagerRunShell", "arn:aws:ec2:us-east-2:%s:instance/i-0abc" % ID):
            self.assertIsNone(refused(self.p, "ssm:StartSession", r, **self.here))
        for r in ("arn:aws:ssm:us-east-2::document/AWS-StartPortForwardingSession", "arn:aws:ssm:us-east-2::document/AWS-StartPortForwardingSessionToRemoteHost", "arn:aws:ssm:us-east-2::document/AWS-StartSSHSession",
                  "arn:aws:ssm:us-east-2::document/AWS-StartInteractiveCommand", doc + "mine"):
            self.assertEqual(refused(self.p, "ssm:StartSession", r, **self.here), "OnlyRecordedSessions", r)

    def test_an_organizations_policies_refuse_the_same(self):
        both = {"Statement": []}
        for name in sorted(os.listdir(os.path.join(HERE, "scp"))):
            with open(os.path.join(HERE, "scp", name)) as f:
                text = f.read()
            self.assertLessEqual(len(re.sub(r"\s", "", text)), 5120, name)   # AWS's limit for one
            both["Statement"] += json.loads(text)["Statement"]
        admin = {"aws:RequestedRegion": "us-east-2", "aws:PrincipalArn": "arn:aws:iam::%s:user/admin" % ID}
        # Everything the boundary refuses to every role, less what is about this one account's own names.
        own = ("OnlyNamedCommands", "RolesCarryIt", "AndKeepIt", "OnlyBoundRoles", "OnlyItsOwnRoles", "ThisFile", "TheRecord", "TheRecordsLog", "TheStatesHistory", "TheRecordsKey", "TheAccount", "OtherRegions")
        n = 0
        for s in self.p["Statement"]:
            if s["Effect"] != "Deny" or s["Sid"] in own:
                continue
            for action in verify.listed(s["Action"]):
                if action.endswith("*"):
                    continue
                n += 1
                self.assertIsNotNone(refused(both, action, "arn:aws:x:::y", **admin) or (action == "s3:DeleteObject*" or None), action)
        self.assertGreater(n, 25)
        for action in ("cloudtrail:StopLogging", "cloudtrail:DeleteTrail", "cloudtrail:UpdateTrail", "backup:DeleteRecoveryPoint", "backup:DeleteBackupVaultLockConfiguration", "organizations:LeaveOrganization"):
            self.assertIsNotNone(refused(both, action, **admin), action)
        self.assertEqual(refused(both, "ec2:RunInstances", **dict(admin, **{"aws:RequestedRegion": "us-west-2"})), "OtherRegions")
        for action in ("kms:ScheduleKeyDeletion", "backup:DeleteBackupVault", "s3:DeleteObjectVersion"):   # or the deploy role could delete nothing
            self.assertIsNone(refused(both, action, **self.here), action)
        for action in ("cloudtrail:CreateTrail", "cloudtrail:StartLogging", "guardduty:CreateDetector", "s3:CreateBucket", "iam:CreateRole", "sts:AssumeRole"):   # or it could build nothing
            self.assertIsNone(refused(both, action, **admin), action)

    def test_what_the_build_needs_still_works(self):
        for action, resource, more in (
            ("ec2:RunInstances", "*", {}), ("s3:CreateBucket", "arn:aws:s3:::team-backups", {}), ("s3:PutBucketPolicy", "arn:aws:s3:::team-backups", {}), ("s3:DeleteObjectVersion", "arn:aws:s3:::team-backups/x", {}),
            ("s3:PutObject", "arn:aws:s3:::state/server/team.tfstate", {}), ("s3:GetObject", "arn:aws:s3:::state/server/team.tfstate", {}), ("logs:PutMetricFilter", NAMES["TrailLog.Arn"], {}),
            ("logs:DeleteLogGroup", "arn:aws:logs:us-east-2:%s:log-group:/team/network" % ID, {}), ("kms:ScheduleKeyDeletion", "arn:aws:kms:us-east-2:%s:key/server" % ID, {}), ("kms:Decrypt", NAMES["Key.Arn"], {}),
            ("iam:CreateRole", "*", {"iam:PermissionsBoundary": "arn:aws:iam::%s:policy/acct-boundary" % ID, "aws:RequestedRegion": "us-east-1"}), ("iam:DeleteRole", "arn:aws:iam::%s:role/acct-svc-team-server" % ID, {"aws:RequestedRegion": "us-east-1"}),
            ("iam:CreateServiceLinkedRole", "*", {"aws:RequestedRegion": "us-east-1"}), ("budgets:ModifyBudget", "*", {"aws:RequestedRegion": "us-east-1"}), ("sts:GetCallerIdentity", "*", {"aws:RequestedRegion": "us-east-1"}),
            ("guardduty:CreateDetector", "*", {}), ("guardduty:UpdateDetector", "*", {}), ("securityhub:EnableSecurityHub", "*", {}), ("config:PutConfigurationRecorder", "*", {}), ("config:StartConfigurationRecorder", "*", {}),
        ):
            self.assertIsNone(refused(self.p, action, resource, **dict(self.here, **more)), (action, resource, more))

    def test_it_fits(self):
        n = len(re.sub(r"\s", "", json.dumps(self.p)))
        self.assertLessEqual(n, 6144 - 300, "IAM's limit is 6144, and real names are longer than these")

    def test_every_role_the_server_makes_carries_it(self):
        for name in os.listdir(os.path.join(HERE, "server")):
            if name.endswith(".tf"):
                with open(os.path.join(HERE, "server", name)) as f:
                    for block in re.findall(r'resource "aws_iam_role" "\w+" \{\n(.*?)\n\}', f.read(), re.S):
                        self.assertRegex(block, r"permissions_boundary\s*=\s*local\.bounds")

    # Canonical, whose Ubuntu images a box starts from: a public number, printed in Ubuntu's own
    # guide (documentation.ubuntu.com/aws, "Find Ubuntu images"). The only account named here.
    CANONICAL = "099720109477"

    def test_the_file_names_nobody(self):
        for root, _, files in os.walk(HERE):
            if ".terraform" in root or "__pycache__" in root:
                continue
            for name in files:
                if name == ".terraform.lock.hcl":   # hashes
                    continue
                with open(os.path.join(root, name), errors="replace") as f:
                    text = f.read()
                if name == "boxes.yaml":   # Canonical's own account, as Ubuntu publishes it: who a box's image has to come from
                    text = text.replace("0997" + "20109477", "", 1)   # in two, because this file is read as well
                self.assertNotRegex(text.replace(ID, "").replace("9" * 12, "").replace(self.CANONICAL, ""), r"(?<![\d.])\d{12}(?!\d)", name)
                self.assertNotRegex(text, r"\bo-[a-z0-9]{10}\b", name)


if __name__ == "__main__":
    unittest.main()
