"""Reading an AWS account, for stack.py leftovers and verify.py. Nothing here can change anything: only calls whose names begin
with a reading verb are let through.

A call that fails is never an empty answer. Reader.call raises Unread with AWS's own error code, and both commands report what
they could not read beside what they found.
"""
import json
import threading

READING = ("describe_", "list_", "get_", "batch_get_")
# get_ calls that return a secret's or a backup's contents. Not needed, so not possible.
NEVER = {"get_secret_value", "get_object", "get_parameter", "get_parameters", "get_parameters_by_path", "get_session_token",
         "get_federation_token", "get_random_password", "get_signing_certificate"}


class Unread(Exception):
    """An answer AWS did not give. `code` is its error code, such as AccessDenied."""

    def __init__(self, service, op, region, code, message=""):
        super().__init__("%s.%s in %s: %s" % (service, op, region, code))
        self.service, self.op, self.region, self.code, self.message = service, op, region, code, message


class Reader:
    def __init__(self, session, region):
        self.session, self.region = session, region
        self._clients, self._lock = {}, threading.Lock()

    def client(self, service, region):
        with self._lock:   # making clients is not safe from several threads at once
            key = (service, region)
            if key not in self._clients:
                from botocore.config import Config
                self._clients[key] = self.session.client(service, region_name=region, config=Config(
                    retries={"max_attempts": 6, "mode": "adaptive"}, connect_timeout=10, read_timeout=30))
            return self._clients[key]

    def offered(self, service, region):
        """Is the service sold in this region? One that isn't can hold nothing there."""
        regions = self.session.get_available_regions(service)
        return not regions or region in regions

    def call(self, service, op, region=None, **kw):
        if not op.startswith(READING) or op in NEVER:
            raise ValueError("awsread only reads: " + op)
        region = region or self.region
        import botocore.exceptions as bx
        try:
            c = self.client(service, region)
            if c.can_paginate(op):
                return c.get_paginator(op).paginate(**kw).build_full_result()
            out = getattr(c, op)(**kw)
            out.pop("ResponseMetadata", None)
            return out
        except bx.ClientError as e:
            err = e.response.get("Error", {})
            raise Unread(service, op, region, err.get("Code", "ClientError"), err.get("Message", "")) from e
        except bx.BotoCoreError as e:
            raise Unread(service, op, region, type(e).__name__, str(e)) from e


class Recorded:
    """The same thing from a file of recorded answers, for tests. A key is "service.op", with "@region" or "#<first argument>"
    after it when the answer differs. {"error": "Code"} is an answer AWS refused."""

    def __init__(self, answers, region="us-east-2"):
        self.answers, self.region = answers, region
        self.asked = []

    @classmethod
    def load(cls, path, **changes):
        with open(path) as f:
            answers = json.load(f)
        answers.update({k.replace("__", "."): v for k, v in changes.items()})
        return cls(answers)

    def offered(self, service, region):
        return True

    def call(self, service, op, region=None, **kw):
        if not op.startswith(READING) or op in NEVER:
            raise ValueError("awsread only reads: " + op)
        region = region or self.region
        self.asked.append((service, op, region))
        base = "%s.%s" % (service, op)
        first = next((v for v in kw.values() if isinstance(v, str)), None)
        for key in ("%s#%s" % (base, first), "%s@%s" % (base, region), base):
            if key in self.answers:
                a = self.answers[key]
                if isinstance(a, dict) and set(a) == {"error"}:
                    raise Unread(service, op, region, a["error"])
                return json.loads(json.dumps(a))
        raise Unread(service, op, region, "NotRecorded")
