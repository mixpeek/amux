"""Run one script as root, after writing what it is and why where this server can't delete it. The <name>-root document
(server.tf) runs this; setup.sh installs it.

The record goes to the staff-session log in CloudWatch: the script and the reason before it starts, then what it printed and how
it ended. If the first write fails the script does not run. The path AWS runs the document from holds the command's id, and
CloudTrail has the person who sent that id.

  root_command.py DOCUMENT_PATH REASON SCRIPT_IN_BASE64
"""
import base64
import re
import subprocess
import sys
import time

STATE = "/var/lib/amux-aws/"
CHUNK = 200_000   # CloudWatch takes 256 KB an event


def one_line(path):
    with open(path) as f:
        return f.read().strip()


class Log:
    def __init__(self, client, group, stream):
        self.client, self.group, self.stream = client, group, stream
        client.create_log_stream(logGroupName=group, logStreamName=stream)

    def write(self, text):
        for i in range(0, max(len(text), 1), CHUNK):
            r = self.client.put_log_events(logGroupName=self.group, logStreamName=self.stream,
                                           logEvents=[{"timestamp": int(time.time() * 1000), "message": text[i:i + CHUNK] or "(nothing)"}])
            if r.get("rejectedLogEventsInfo"):
                raise RuntimeError("CloudWatch refused the record: %s" % r["rejectedLogEventsInfo"])


def main(where, reason, script, client=None, state=STATE):
    ident = re.search(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", where)
    ident = ident.group(0) if ident else "unknown-command"
    try:
        text = base64.b64decode(script, validate=True).decode()
        if client is None:
            import boto3
            client = boto3.client("logs", region_name=one_line(state + "region"))
        log = Log(client, one_line(state + "audit-log"), "root/%s/%s" % (time.strftime("%Y/%m/%d/%H%M%S", time.gmtime()), ident))
        log.write("command: %s\nreason: %s\nscript:\n%s" % (ident, reason, text))
    except Exception as e:
        print("verdict=root_command_not_run: it could not be recorded first: %s" % e, file=sys.stderr)
        return 1
    r = subprocess.run(["/bin/bash", "-s"], input=text, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
    print(r.stdout, end="")
    try:
        log.write("exit status: %d\noutput:\n%s" % (r.returncode, r.stdout))
    except Exception as e:
        print("verdict=root_command_output_not_recorded: %s" % e, file=sys.stderr)
        return r.returncode or 1
    return r.returncode


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:4]))
