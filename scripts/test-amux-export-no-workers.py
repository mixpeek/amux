#!/usr/bin/env python3
"""`amux export --no-workers` and `--settings-only`: the CLI's own filter (the python block in
cmd_export), run against a bundle. --no-workers drops worker declarations and their work;
--settings-only also drops every data table (CRM, calendar, journal), leaving skins, columns and
skills. Called by scripts/test-amux-box.sh with the path of the amux CLI."""
import json
import os
import re
import subprocess
import sys
import tempfile

# The amux CLI to read: the path test-amux-box.sh passes, else this checkout's own (checks.yml).
src = open(sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "amux")).read()
body = re.search(r'python3 - "\$tmp" "\$no_workers" "\$settings_only" <<\'PY\'.*?\n(.*?)\nPY\n', src, re.S)[1]


def bundle():
    return {"format": "amuxmove", "counts": {"issues": 2, "schedules": 1, "crm_contacts": 1},
            "config": {"workers": [{"name": "w"}], "columns": [1], "skins": {"global": {}}},
            "tables": {"issues": [{"id": "A"}, {"id": "B"}], "schedules": [{"id": "S"}],
                       "crm_contacts": [{"id": 1}], "crm_interactions": [{"id": 2}], "cal_events": [{"id": 3}],
                       "journal_entries": [{"id": 4}], "skills": [{"name": "k"}]}}


def run(no_workers, settings_only):
    fd, path = tempfile.mkstemp()
    with os.fdopen(fd, "w") as f:
        json.dump(bundle(), f)
    try:
        r = subprocess.run([sys.executable, "-", path, no_workers, settings_only], input=body, capture_output=True, text=True)
        assert r.returncode == 0, r.stderr
        return json.load(open(path)), r.stdout, os.stat(path).st_mode & 0o777
    finally:
        os.unlink(path)


out, said, mode = run("1", "0")
assert out["config"]["workers"] == [] and out["tables"]["issues"] == [] and out["tables"]["schedules"] == []
assert out["tables"]["crm_contacts"] == [{"id": 1}] and out["tables"]["skills"] and out["config"]["columns"] == [1]
assert out["without"] == "workers" and "left out (--no-workers): issues 2, issue_tags 0" in said and mode == 0o600

out, said, mode = run("1", "1")
assert out["config"]["workers"] == [] and out["config"]["columns"] == [1] and out["config"]["skins"] == {"global": {}}
for t in ("issues", "schedules", "crm_contacts", "crm_interactions", "cal_events", "journal_entries"):
    assert out["tables"][t] == [], t
assert out["tables"]["skills"] == [{"name": "k"}] and out["without"] == "workers,data"
assert "left out (--settings-only):" in said and "crm_contacts 1" in said and "journal_entries 1" in said

out, _, _ = run("0", "0")
assert out["config"]["workers"] == [{"name": "w"}] and out["tables"]["crm_contacts"] == [{"id": 1}]
print("export filter: ok")
