#!/usr/bin/env python3
"""Where a box runs (scripts/amux-box.py, Places) and AWS as a cloud for it (scripts/amux-box-aws.py), against a
fake `aws`, `ssh`, `gcloud` and `amux` that record every call. Run: python3 scripts/test-amux-box-places.py"""
import json, os, shutil, stat, subprocess, sys, tempfile, unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
BOX = HERE / "amux-box.py"
OURS, THEIRS = "111111111111", "222222222222"
AWS = r'''#!/usr/bin/env python3
import json, os, sys, time
a = sys.argv[1:]; T = os.environ["FAKE"]; S = T + "/state.json"
s = json.load(open(S)) if os.path.exists(S) else {}
open(T + "/calls", "a").write(json.dumps({"argv": a, "key": os.environ.get("AWS_ACCESS_KEY_ID", ""), "profile": os.environ.get("AWS_PROFILE", ""), "region": os.environ.get("AWS_REGION", "")}) + "\n")
v = " ".join(a[:2]); arg = lambda n: a[a.index(n) + 1]
def out(d): print(json.dumps(d)); json.dump(s, open(S, "w")); sys.exit(0)
def no(m): json.dump(s, open(S, "w")); print("An error occurred (" + m + ")", file=sys.stderr); sys.exit(254)
if v == "sts assume-role": out({"Credentials": {"AccessKeyId": "ASIAROLE", "SecretAccessKey": "x", "SessionToken": "y"}})
if v == "sts get-caller-identity": out({"Account": os.environ.get("FAKE_ACCOUNT", "222222222222"), "Arn": "arn:aws:sts::222222222222:assumed-role/boxes/me"})
if v == "ssm get-parameter": out({"Parameter": {"Value": "ami-ubuntu"}})
if v == "pricing get-products":
    st = any("Storage" in x for x in a)
    out({"PriceList": [json.dumps({"product": {"attributes": {"vcpu": "8", "memory": "32 GiB"}}, "terms": {"OnDemand": {"x": {"priceDimensions": {"y": {"pricePerUnit": {"USD": "0.08" if st else "0.40"}}}}}}})]})
if v == "ec2 describe-spot-price-history": out({"SpotPriceHistory": [{"SpotPrice": "0.16"}]})
if v == "ec2 run-instances":
    if "--dry-run" in a: no("DryRunOperation")
    r = json.load(open(arg("--cli-input-json")[7:])); s["req"] = r; s["ud"] = open(arg("--user-data")[7:]).read()
    s["i"] = {"InstanceId": "i-1", "State": {"Name": "running"}, "LaunchTime": "2026-12-25T00:00:00+00:00", "MetadataOptions": {"HttpTokens": "required"},
        "NetworkInterfaces": [{"Groups": [{"GroupId": g} for g in r["NetworkInterfaces"][0]["Groups"]]}], "Tags": r["TagSpecifications"][0]["Tags"],
        "BlockDeviceMappings": [{"Ebs": {"VolumeId": "vol-1", "DeleteOnTermination": True}}]}
    out({"Instances": [s["i"]]})
if v == "ec2 describe-instances":
    if os.environ.get("FAKE_DENIED"): no("UnauthorizedOperation")
    out({"Reservations": [{"Instances": [s["i"]]}] if s.get("i") else []})
if v == "ec2 terminate-instances": s["i"]["State"]["Name"] = "terminated"; out({})
if v == "ec2 describe-security-group-rules":
    r = [{"IsEgress": False, "IpProtocol": "tcp", "FromPort": 22, "ToPort": 22, "ReferencedGroupInfo": {"GroupId": "sg-ep"}}, {"IsEgress": True, "IpProtocol": "-1"}]
    if os.environ.get("FAKE_OPEN"): r.append({"IsEgress": False, "IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "CidrIpv4": "0.0.0.0/0"})
    out({"SecurityGroupRules": r})
if v == "ec2 describe-instance-connect-endpoints": out({"InstanceConnectEndpoints": [{"SecurityGroupIds": ["sg-ep"]}]})
if v == "ec2 describe-instance-attribute": out({"InstanceInitiatedShutdownBehavior": {"Value": "terminate"}})
if v == "ec2 describe-volumes": out({"Volumes": [{"Encrypted": True}]})
if v == "events describe-rule": out({"State": "DISABLED" if os.environ.get("FAKE_NO_SWEEPER") else "ENABLED"})
no("unknown call " + v)
'''


class Places(unittest.TestCase):
    def setUp(self):
        self.t = Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.t, True)
        for d in ("bin", "boxes", "home/sessions", "home/env"): (self.t / d).mkdir(parents=True)
        for n, body in {"aws": AWS, "ssh": "#!/bin/sh\necho \"ssh $*\" >> $FAKE/ssh\nexit ${FAKE_SSH:-1}\n", "amux": "#!/bin/sh\nexit 0\n",
                        "gcloud": "#!/bin/sh\necho \"gcloud $*\" >> $FAKE/gcloud\nexit 1\n", "curl": "#!/bin/sh\nexit 1\n"}.items():
            f = self.t / "bin" / n; f.write_text(body); f.chmod(0o755)
        self.place("acme", {"provider": "aws", "title": "Acme (their AWS)", "settings": {"AMUX_BOX_AWS_" + k: v for k, v in {
            "ACCOUNT": THEIRS, "REGION": "us-east-2", "SUBNET": "subnet-1", "SECURITY_GROUP": "sg-box", "ENDPOINT": "eice-1",
            "END_RULE": "amux-boxes-end", "ROLE": "arn:aws:iam::222222222222:role/launch", "EXTERNAL_ID": "word", "PROFILE": "amux"}.items()}})
        self.place("acme-gcp", {"provider": "gcp", "settings": {"AMUX_BOX_PROJECT": "acme-project", "AMUX_BOX_IMPERSONATE": "boxes@acme-project"}})
        # Ours, set for everyone: nothing of it may reach a customer's place.
        (self.t / "home/amux.env").write_text("AMUX_BOX_PROJECT=our-project\nAMUX_BOX_ACCOUNT=ours@example.com\nAMUX_BOX_SUBNET=our-subnet\n")
        (self.t / "home/sessions/lane.env").write_text("CC_TAGS=acme\n")

    def place(self, name, p):
        f = self.t / "boxes/places.json"; d = json.loads(f.read_text()) if f.exists() else {}; d[name] = p; f.write_text(json.dumps(d))

    def box(self, *a, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("AMUX_", "AWS_", "MODAL_", "FAKE"))}
        e.update(PATH=f"{self.t}/bin:{e['PATH']}", FAKE=str(self.t), AMUX_HOME=str(self.t / "home"), AMUX_BOX_DIR=str(self.t / "boxes"),
                 AMUX_URL="http://127.0.0.1:9", AMUX_BOX_SSH_WAIT_S="0", **{"AMUX_SESSION": "lane", **env})
        r = subprocess.run([sys.executable, str(BOX), *a], capture_output=True, text=True, env=e, timeout=120)
        self.out = r.stdout + r.stderr
        return r.returncode

    def calls(self, verb=""):
        f = self.t / "calls"
        c = [json.loads(x) for x in f.read_text().splitlines()] if f.exists() else []
        return [x for x in c if " ".join(x["argv"][:2]).startswith(verb)]

    def up(self, *a, **env):
        self.box("up", "--goal", "g", "--place", "acme", "--no-worker", *a, **env)
        recs = [p for p in (self.t / "boxes").glob("box-*.json") if not p.name.endswith("request.json")]
        return json.loads(recs[0].read_text()) if recs else None

    def test_a_box_starts_in_the_named_account_private_encrypted_and_ended_by_aws(self):
        st = self.up("--ttl", "2h", "--size", "s", "--standard")
        self.assertIn("verdict=box_up", self.out)
        self.assertEqual((st["place"]["name"], st["account"], st["machine"]), ("acme", THEIRS, "t3.xlarge"))
        s = json.loads((self.t / "state.json").read_text()); r = s["req"]
        self.assertEqual(r["NetworkInterfaces"][0]["Groups"], ["sg-box"])
        self.assertFalse(r["NetworkInterfaces"][0]["AssociatePublicIpAddress"])
        self.assertTrue(r["BlockDeviceMappings"][0]["Ebs"]["Encrypted"])
        self.assertEqual((r["MetadataOptions"]["HttpTokens"], r["InstanceInitiatedShutdownBehavior"]), ("required", "terminate"))
        self.assertNotIn("IamInstanceProfile", r); self.assertNotIn("InstanceMarketOptions", r)
        for t in r["TagSpecifications"]: self.assertIn({"Key": "end", "Value": st["labels"]["end"]}, t["Tags"])
        self.assertIn(str(st["expires"]), s["ud"]); self.assertIn("ssh-ed25519", s["ud"])
        for secret in ("PRIVATE KEY", "AMUX_WEB_USERS", "ASIAROLE"): self.assertNotIn(secret, s["ud"])
        self.assertTrue(all(c["key"] == "ASIAROLE" and c["region"] == "us-east-2" for c in self.calls("ec2")), self.calls("ec2"))
        self.assertEqual(stat.S_IMODE((self.t / "boxes" / (st["id"] + ".key")).stat().st_mode), 0o600)
        self.assertFalse((self.t / "gcloud").exists(), "no call to our own cloud")

    def test_a_place_that_leaves_something_out_never_borrows_ours(self):
        self.place("half", {"provider": "gcp", "settings": {"AMUX_BOX_ZONE": "us-east1-b"}})
        self.assertNotEqual(self.box("up", "--goal", "g", "--place", "half", "--dry-run"), 0)
        self.assertIn("missing AMUX_BOX_PROJECT", self.out)
        self.box("up", "--goal", "g", "--place", "acme-gcp", "--dry-run", "--no-accounts")
        calls = (self.t / "gcloud").read_text() + self.out
        self.assertIn("--project=acme-project", calls); self.assertIn("--impersonate-service-account=boxes@acme-project", calls)
        for ours in ("our-project", "ours@example.com", "our-subnet"): self.assertNotIn(ours, calls)

    def test_a_group_with_a_place_sends_every_box_there(self):
        (self.t / "home/env/acme.env").write_text("AMUX_BOX_PLACE=acme\n")
        for a in (["--place", "acme-gcp"], ["--provider", "gcp"], ["--provider=modal"]):
            self.assertNotEqual(self.box("up", "--goal", "g", "--dry-run", *a), 0, a)
        self.assertEqual(self.box("up", "--goal", "g", "--dry-run", "--no-worker"), 0, self.out)
        self.assertIn(THEIRS, self.out)
        # Someone else starting one for that worker is held to it too.
        self.assertNotEqual(self.box("up", "--goal", "g", "--dry-run", "--owner", "lane", "--place", "acme-gcp", AMUX_SESSION="amux"), 0)
        self.assertIn("run in acme", self.out)

    def test_a_place_for_everyone_is_only_the_default(self):
        with open(self.t / "home/amux.env", "a") as f: f.write("AMUX_BOX_PLACE=acme\n")
        self.assertEqual(self.box("up", "--goal", "g", "--dry-run", "--no-worker"), 0, self.out)
        self.assertIn("run-instances", self.out)
        self.box("up", "--goal", "g", "--place", "acme-gcp", "--dry-run", "--no-accounts")
        self.assertIn("acme-project", self.out + (self.t / "gcloud").read_text())

    def test_a_time_the_account_would_not_allow_is_refused_and_not_cut_short(self):
        self.up("--ttl", "30h")
        self.assertIn("ends every box after 24 h", self.out); self.assertEqual(self.calls("ec2 run"), [])

    def test_a_box_in_somebody_elses_cloud_gets_only_the_keys_named_for_it(self):
        import importlib.util
        (self.t / "home2/.amux").mkdir(parents=True); (self.t / "home2/.claude").mkdir()
        (self.t / "home2/.amux/server.env").write_text("ANTHROPIC_API_KEY=ours\nACME_KEY=theirs\nOPENAI_API_KEY=ours-too\n")
        (self.t / "home2/.claude/CLAUDE.md").write_text("our private instructions")
        spec = importlib.util.spec_from_file_location("box_mod", BOX); B = importlib.util.module_from_spec(spec); spec.loader.exec_module(B)
        B.local_home = lambda: self.t / "home2"; B.amux_api = lambda *a, **k: (200, "{}")
        B._PLACE.update(name="acme", provider="aws", settings={}, title="Acme", ours=False, keys={"ANTHROPIC_API_KEY": "ACME_KEY"})
        c = B.collect_config(set())
        self.assertEqual((c["server_env"], c["files"]), ({"ANTHROPIC_API_KEY": "theirs"}, 0))
        B._PLACE["ours"] = True
        c = B.collect_config(set())
        self.assertEqual(c["server_env"].get("ANTHROPIC_API_KEY"), "ours"); self.assertGreater(c["files"], 0)

    def test_the_wrong_account_stops_everything(self):
        self.up(FAKE_ACCOUNT=OURS)
        self.assertIn("verdict=box_wrong_account", self.out); self.assertEqual(self.calls("ec2 run"), [])

    def test_no_box_starts_where_nothing_would_end_it(self):
        self.up(FAKE_NO_SWEEPER="1")
        self.assertIn("verdict=box_refused_no_sweeper", self.out); self.assertEqual(self.calls("ec2 run"), [])

    def test_the_sweeper_ends_what_is_due_and_leaves_the_rest(self):
        import datetime as dt, types
        y = (HERE.parent / "cloud/aws/boxes.yaml").read_text()
        code = y[y.index("ZipFile: |\n") + 11:y.index("  Every5Minutes:")]
        sys.modules["boto3"] = types.SimpleNamespace(); self.addCleanup(sys.modules.pop, "boto3")
        m = {}; os.environ["MAX_HOURS"] = "168"; exec("\n".join(x[10:] for x in code.splitlines()), m)
        now = dt.datetime(2027, 1, 1, tzinfo=dt.timezone.utc)
        i = lambda end, hours=1: {"LaunchTime": now - dt.timedelta(hours=hours), "Tags": [{"Key": "end", "Value": end}] if end else []}
        self.assertEqual(m["due"](i("2027-01-01T00:30:00Z"), now), "")
        for x in (i("2027-01-01T00:00:00Z"), i("whenever"), i(""), i("2030-01-01T00:00:00Z", 200)): self.assertTrue(m["due"](x, now), x)

    def test_down_removes_the_machine_and_the_key_after_the_place_is_gone(self):
        st = self.up(); (self.t / "boxes/places.json").write_text("{}")
        self.assertEqual(self.box("down", st["id"]), 0, self.out)
        s = json.loads((self.t / "state.json").read_text())
        self.assertEqual(s["i"]["State"]["Name"], "terminated")
        self.assertFalse((self.t / "boxes" / (st["id"] + ".key")).exists())

    def test_an_answer_that_never_came_is_not_a_box_that_ended(self):
        st = self.up()
        self.assertNotEqual(self.box("reap", st["id"], FAKE_DENIED="1"), 0)
        self.assertNotIn("receipt", json.loads((self.t / "boxes" / (st["id"] + ".json")).read_text()))

    def test_verify_reads_each_promise_and_sees_an_open_port(self):
        st = self.up()
        for env, want in (({}, True), ({"FAKE_OPEN": "1"}, False)):
            self.box("verify", st["id"], "--json", "--no-ssh", **env)
            c = {x["name"]: x["ok"] for x in json.loads(next(l for l in self.out.splitlines() if l.startswith("{")))["checks"]}
            self.assertEqual(c["nothing connects in but AWS's signed-in tunnel, on tcp:22"], want, c)
            self.assertTrue(c["AWS ends it at its time, with no part of amux running"] and c["no AWS permissions"])

    def test_places_are_listed_checked_and_priced(self):
        self.assertEqual(self.box("places", "acme", "--check", "--json"), 0, self.out)
        p = json.loads(self.out)["places"][0]
        self.assertTrue(p["ok"]); self.assertEqual((p["title"], p["where"]), ("Acme (their AWS)", f"{THEIRS} us-east-2"))
        self.box("quote", "--place", "acme", "--size", "m", "--ttl", "10h")
        q = json.loads(self.out)
        self.assertTrue(q["measured"]); self.assertEqual((q["machine"], q["usd_for_ttl"]), ("m7i.2xlarge", 1.66))

    def test_ssh_goes_through_the_endpoint_with_this_boxs_key(self):
        st = self.up(); self.box("ssh", st["id"], "--", "true")
        last = (self.t / "ssh").read_text().splitlines()[-1]
        for x in ("open-tunnel", "--instance-connect-endpoint-id eice-1", f"{st['id']}.key", f"ubuntu@{st['id']}"): self.assertIn(x, last)


if __name__ == "__main__":
    unittest.main()
