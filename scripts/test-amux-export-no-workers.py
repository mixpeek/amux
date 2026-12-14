#!/usr/bin/env python3
"""`amux export --no-workers`: the CLI's own filter (the python block in cmd_export), run against a
bundle, must drop worker declarations and their work and keep everything else. Called by
scripts/test-amux-box.sh with the path of the amux CLI."""
import json
import os
import re
import subprocess
import sys
import tempfile

src = open(sys.argv[1]).read()
body = re.search(r'python3 - "\$tmp" "\$no_workers" <<\'PY\'.*?\n(.*?)\nPY\n', src, re.S)[1]
bundle = {"format": "amuxmove", "counts": {"issues": 2, "schedules": 1, "crm_contacts": 1},
          "config": {"workers": [{"name": "w"}], "columns": [1]},
          "tables": {"issues": [{"id": "A"}, {"id": "B"}], "schedules": [{"id": "S"}],
                     "crm_contacts": [{"id": 1}], "skills": [{"name": "k"}]}}
fd, path = tempfile.mkstemp()
with os.fdopen(fd, "w") as f:
    json.dump(bundle, f)
try:
    r = subprocess.run([sys.executable, "-", path, "1"], input=body, capture_output=True, text=True)
    assert r.returncode == 0, r.stderr
    out = json.load(open(path))
    assert out["config"]["workers"] == [], out["config"]
    assert out["tables"]["issues"] == [] and out["tables"]["schedules"] == [], out["tables"]
    assert out["tables"]["crm_contacts"] == [{"id": 1}] and out["tables"]["skills"], out["tables"]
    assert out["config"]["columns"] == [1] and out["without"] == "workers"
    assert "left out (--no-workers): issues 2, issue_tags 0" in r.stdout, r.stdout
    assert os.stat(path).st_mode & 0o777 == 0o600
    # Without the flag the bundle is untouched.
    json.dump(bundle, open(path, "w"))
    r = subprocess.run([sys.executable, "-", path, "0"], input=body, capture_output=True, text=True)
    assert r.returncode == 0 and json.load(open(path))["config"]["workers"] == [{"name": "w"}]
finally:
    os.unlink(path)
