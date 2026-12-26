"""Scratch: the Rust tests today's selector picks for the files 496178527 changed, on this tree."""
import os
import subprocess
import sys
sys.path.insert(0, os.path.join(os.getcwd(), 'scripts'))
import land_gate as g
g.LOG = os.path.join(os.environ['RUNNER_TEMP'], 'gate.log')
F = '''README.md assets/tables/self-hosted-and-cloud.csv assets/tables/self-hosted-and-cloud.xlsx scripts/site-tables.mjs
site/cloud/index.html site/index.html site/start/index.html site/tables.css tests/site-header.test.mjs tests/site-tables.test.mjs'''.split()
gone = [f for f in F if not os.path.exists(f)]
expr = g.rust_filter(F, g.crate_pkgs('.'), '.')[0]
print('files no longer there:', gone, flush=True)
print('FILTER', expr, flush=True)
sys.exit(subprocess.run(['cargo', 'nextest', 'run', '--locked', '--no-fail-fast', '-p', 'amux-core', '-p', 'amux-server', '--' + os.environ['KIND'], '-E', expr]).returncode)
