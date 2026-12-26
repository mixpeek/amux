"""Scratch: what `git reset --hard` writes when a gate reuses its lane's tree: the files main changed since that lane's last gate."""
import bisect, collections, subprocess, sys
R = sys.argv[1]
g = lambda *a: subprocess.run(['git', '-C', R, *a], capture_output=True, text=True, errors='replace').stdout
cs = [l.split() for l in g('log', '--first-parent', '--since=2026-12-10', '--format=%ct %H', 'origin/main').splitlines()][::-1]
ts = [int(t) for t, _ in cs]
size = {}
for l in g('ls-tree', '-r', '-l', 'origin/main').splitlines():
    a, p = l.split('\t'); size[p] = int(a.split()[3]) if a.split()[3].isdigit() else 0
print('whole checkout', len(size), 'files', round(sum(size.values()) / 1e6), 'MB')
last, days = {}, collections.defaultdict(list)
import time
memo = {}
for l in open('scripts/gates.list'):
    t, lane = map(int, l.split()); i = bisect.bisect_right(ts, t) - 1
    d = time.strftime('%m-%d', time.gmtime(t - 5 * 3600))
    if i < 0: continue
    j = last.get(lane); last[lane] = i
    if j is None: days[d].append((None, 0)); continue
    if (j, i) not in memo:
        f = [x for x in g('diff', '--name-only', '--no-renames', cs[j][1], cs[i][1]).splitlines() if x]
        memo[(j, i)] = (len(f), sum(size.get(x, 0) for x in f))
    days[d].append(memo[(j, i)])
for d, v in sorted(days.items()):
    k = sorted(x for x in v if x[0] is not None); n = len(k)
    if not n: continue
    b = sorted(x[1] for x in k)
    print(d, 'gates', len(v), 'first of a lane', len(v) - n, 'files rewritten: median', k[n // 2][0], 'p90', k[int(n * .9)][0], 'mean', round(sum(x[0] for x in k) / n), '| MB median', round(b[n // 2] / 1e6, 1), 'mean', round(sum(b) / n / 1e6, 1))
