#!/usr/bin/env python3
"""Can a team keep working exactly as it does today, with amux on? See README.md.

    python3 evals/power-user/run.py --server <amux-server> [--only invisible,flow] [--json out.json]

Everything is private: its own HOME, amux home, tmux server, port and git remote.
Claude Code and GitHub are stand-ins (bin/), so a run costs nothing and sends nothing.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
CASES = []


def case(group, says):
    def add(fn):
        CASES.append((group, fn.__name__, says, fn))
        return fn
    return add


class Lab:
    def __init__(self, server, cli):
        self.root = Path(tempfile.mkdtemp(prefix='pu', dir='/tmp')).resolve()
        self.home, self.log = self.root / 'home', self.root / 'log'
        self.amux, self.ws = self.home / '.amux', self.home / 'workspace'
        self.main, self.server, self.proc, self.tasks = self.ws / 'shop', server, None, {}
        # Every path a case writes is under this home. Never the person's own.
        assert self.root in self.home.parents and self.home != Path.home(), self.home
        for d in (self.home / '.claude', self.log, self.ws, self.root / 'bin', self.root / 'tmux'):
            d.mkdir(parents=True)
        (self.root / 'bin/amux').symlink_to(cli)
        with socket.socket() as s:
            s.bind(('127.0.0.1', 0))
            self.port = s.getsockname()[1]
        tmux = next(p for p in ('/opt/homebrew/bin/tmux', '/usr/local/bin/tmux', '/usr/bin/tmux') if os.path.exists(p))
        (self.root / 'bin/tmux').symlink_to(tmux)
        keep = {k: os.environ[k] for k in ('LANG', 'USER', 'LOGNAME') if k in os.environ}
        path = [HERE / 'bin', self.root / 'bin', '/usr/local/bin', '/opt/homebrew/bin', '/usr/bin', '/bin', '/usr/sbin', '/sbin']
        self.env = dict(keep, HOME=str(self.home), SHELL='/bin/zsh', TERM='xterm-256color', EVAL_LOG=str(self.log),
                        TMUX_TMPDIR=str(self.root / 'tmux'), GIT_CONFIG_NOSYSTEM='1', PATH=':'.join(map(str, path)))
        self.server_env = dict(self.env, AMUX_HOME=str(self.amux), AMUX_RS_PORT=str(self.port), AMUX_RS_BIND='127.0.0.1',
                               AMUX_NO_SELF_ADOPT='1', AMUX_ISOLATED='1', AMUX_ALLOW_TMUX_SPAWN_FROM_TEST_HOME='1',
                               AMUX_START_MEM_GATE='0', AMUX_VAULT_KEYSTORE='file', AMUX_OLLAMA_URL='http://127.0.0.1:9',
                               AMUX_GEMINI_BASE='http://127.0.0.1:9')

    def run(self, cmd, cwd=None, ok=False, timeout=60):
        r = subprocess.run(cmd, cwd=cwd or self.home, env=self.env, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)
        if ok and r.returncode:
            raise AssertionError(f'{cmd}: exit {r.returncode}\n{r.stdout[-600:]}{r.stderr[-600:]}')
        return r

    def git(self, *a, cwd=None):
        return self.run(['git', *a], cwd=cwd or self.main, ok=True).stdout.strip()

    def api(self, path, body=None, method=None):
        req = urllib.request.Request(f'https://localhost:{self.port}{path}', method=method or ('POST' if body is not None else 'GET'),
                                     data=None if body is None else json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
        try:
            with urllib.request.urlopen(req, timeout=20, context=ssl._create_unverified_context()) as r:
                return r.status, json.loads(r.read() or b'null')
        except urllib.error.HTTPError as e:
            text = e.read()
            try:
                return e.code, json.loads(text)
            except ValueError:
                return e.code, text.decode(errors='replace')

    def build(self):
        """A person's machine and their team's repo, as they are before amux."""
        (self.home / '.gitconfig').write_text('[user]\n name = Sam\n email = sam@example.com\n[init]\n defaultBranch = staging\n')
        (self.home / '.zshrc').write_text(f'export EDITOR=vim\nsource {HERE}/new-task.zsh\n')
        own_hook = {'Stop': [{'hooks': [{'type': 'command', 'command': 'say done'}]}]}
        (self.home / '.claude/settings.json').write_text(json.dumps(
            {'model': 'opus', 'hooks': own_hook, 'permissions': {'allow': ['Bash(git status)']}}, indent=4) + '\n')
        seed, origin = self.root / 'seed', self.root / 'origin.git'
        self.run(['git', 'init', '-q', str(seed)], ok=True)
        repo_hook = {'SessionStart': [{'hooks': [{'type': 'command', 'command': 'true'}]}]}
        for path, text in {
            'AGENTS.md': '# Rules\nUse pnpm.\n', '.gitignore': '.secrets.json\nnode_modules/\n', 'web/index.ts': 'export {}\n',
            'api/main.py': 'pass\n', '.claude/settings.json': json.dumps({'hooks': repo_hook}) + '\n',
            '.claude/skills/ship/SKILL.md': '---\nname: ship\ndescription: Open a PR\n---\n', '.github/pull_request_template.md': '## Why\n',
        }.items():
            (seed / path).parent.mkdir(parents=True, exist_ok=True)
            (seed / path).write_text(text)
        self.git('add', '-A', cwd=seed)
        self.git('commit', '-qm', 'start', cwd=seed)
        self.run(['git', 'clone', '-q', '--bare', str(seed), str(origin)], ok=True)
        self.run(['git', 'clone', '-q', str(origin), str(self.main)], ok=True)
        self.before = self.snapshot()

    def snapshot(self):
        """What the person owns and amux has no business changing."""
        def digest(p):
            return hashlib.sha256(p.read_bytes()).hexdigest()[:12] if p.is_file() else None
        own = [self.home / f for f in ('.zshrc', '.zprofile', '.bashrc', '.profile', '.gitconfig', '.claude/settings.json', '.claude/CLAUDE.md')]
        out = {str(p.relative_to(self.home)): digest(p) for p in [*own, self.main / 'AGENTS.md']}
        # git writes worktree and branch entries here for the person's own script.
        out['git config'] = [l for l in self.git('config', '--local', '--list').splitlines() if not l.startswith('branch.')]
        out['git hooks'] = sorted(p.name for p in (self.main / '.git/hooks').glob('*') if not p.name.endswith('.sample'))
        out['main checkout'] = [self.git('rev-parse', 'HEAD'), self.git('branch', '--show-current'), self.git('status', '--porcelain')]
        out['files in .claude'] = sorted(str(p.relative_to(self.home / '.claude')) for p in (self.home / '.claude').rglob('*') if 'projects' not in p.parts)
        return out

    def start(self):
        out = open(self.log / 'server.log', 'w')
        self.proc = subprocess.Popen([self.server], env=self.server_env, stdout=out, stderr=subprocess.STDOUT, start_new_session=True, cwd=self.home)
        end = time.time() + 60
        while time.time() < end and self.proc.poll() is None:
            try:
                if self.api('/health')[0] == 200:
                    return
            except OSError:
                time.sleep(.3)
        raise SystemExit('the private amux server did not start:\n' + (self.log / 'server.log').read_text()[-1500:])

    def close(self, keep):
        subprocess.run([str(self.root / 'bin/tmux'), 'kill-server'], env=self.env, capture_output=True)
        if self.proc and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGTERM)
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
        if keep:
            print('kept', self.root)
        else:
            shutil.rmtree(self.root, ignore_errors=True)

    # ---- what the cases use
    def newtask(self, *args):
        return self.run(['/bin/zsh', '-ic', 'newtask ' + ' '.join(args) + ' && pwd'], timeout=90)

    def launch(self, cwd, secs=30):
        """How the agent in this folder was started."""
        end = time.time() + secs
        while time.time() < end:
            for f in sorted(self.log.glob('claude-*.json'), reverse=True):
                r = json.loads(f.read_text())
                if os.path.realpath(r['cwd']) == os.path.realpath(cwd):
                    return r
            time.sleep(.3)
        panes = self.run(['tmux', 'list-panes', '-a', '-F', '#{session_name}:#{pane_current_command}']).stdout.split()
        raise AssertionError(f'no agent started in {cwd}; terminals: {panes or "none"}')

    def task(self, name):
        """A started task, made once and shared by the cases that only look at it."""
        if name not in self.tasks:
            r = self.newtask(name)
            assert r.returncode == 0, 'the script failed: ' + r.stdout[-500:] + r.stderr[-700:]
            self.tasks[name] = (self.ws / f'shop--{name}', r)
        return self.tasks[name]


# ---------------------------------------------------------------- the team's flow
@case('flow', "the team's own script starts a worker, unchanged")
def script_runs_unchanged(lab):
    wt, r = lab.task('fix-cart')
    assert 'Worker:    fix-cart (running)' in r.stdout, r.stdout + r.stderr
    assert lab.git('branch', '--show-current', cwd=wt) == 'sam/fix-cart'
    assert lab.git('rev-parse', 'HEAD', cwd=wt) == lab.git('rev-parse', 'origin/staging')
    assert json.loads((wt / 'web/.secrets.json').read_text())['workspaceId'] == 'ws-web'


@case('flow', 'the agent runs in that worktree')
def agent_in_worktree(lab):
    wt, _ = lab.task('fix-cart')
    assert os.path.realpath(lab.launch(wt)['cwd']) == str(wt)


@case('flow', "the script's own agent flags arrive, once each")
def flags_pass_through(lab):
    argv = lab.launch(lab.task('fix-cart')[0])['argv']
    for flag, value in (('--model', 'claude-opus-5-6'), ('--permission-mode', 'auto')):
        assert argv.count(flag) == 1 and argv[argv.index(flag) + 1] == value, argv
    assert '--dangerously-skip-permissions' not in argv, argv


@case('flow', 'flags given for one task replace the defaults')
def flags_override(lab):
    r = lab.newtask('try-sonnet', '--model', 'sonnet')
    assert r.returncode == 0, r.stdout + r.stderr
    argv = lab.launch(lab.ws / 'shop--try-sonnet')['argv']
    assert argv.count('--model') == 1 and argv[argv.index('--model') + 1] == 'sonnet', argv


@case('flow', 'a taken name is refused before anything is made')
def clash_leaves_nothing(lab):
    lab.task('fix-cart')
    r = lab.newtask('Fix-Cart')
    assert r.returncode != 0 and 'already exists' in r.stdout, r.stdout + r.stderr
    assert len(lab.git('worktree', 'list').splitlines()) == len(list(lab.ws.glob('shop*'))), lab.git('worktree', 'list')


# ---------------------------------------------------------------- invisible
@case('invisible', 'nothing the person owns is changed: Claude settings, shell files, git config and hooks, main checkout')
def owns_nothing_of_yours(lab):
    lab.launch(lab.task('fix-cart')[0])
    now = lab.snapshot()
    assert now == lab.before, 'changed: ' + '; '.join(f'{k}: {lab.before[k]} -> {now[k]}'[:300] for k in now if now[k] != lab.before[k])


@case('invisible', "the worktree holds only the team's files")
def worktree_untouched(lab):
    wt, _ = lab.task('fix-cart')
    lab.launch(wt)
    left = [l for l in lab.git('status', '--porcelain', '--ignored', cwd=wt).splitlines() if '.secrets.json' not in l]
    assert not left, left


@case('invisible', 'the agent is given no instructions the repo did not give it')
def no_injected_rules(lab):
    r = lab.launch(lab.task('fix-cart')[0])
    argv = r['argv']
    bad = [i for i, a in enumerate(argv) if a.startswith(('--append-system-prompt', '--system-prompt', '--mcp-config', '--disallowed', '--add-dir'))]
    size = sum(len(argv[i + 1]) for i in bad if i + 1 < len(argv)) + sum(len(v) for k, v in r['files'].items() if 'prompt' in k)
    assert not bad, f'{[argv[i] for i in bad]}, about {size // 4} tokens'


@case('invisible', 'every flag amux adds is on the documented list')
def added_flags_documented(lab):
    argv = lab.launch(lab.task('fix-cart')[0])['argv']
    allowed = {'--model', '--permission-mode', '--session-id', '--name', '--resume', '--settings'}
    extra = [a for a in argv if a.startswith('--') and a.split('=')[0] not in allowed]
    assert not extra, extra


@case('invisible', 'every variable amux adds is on the documented list')
def added_env_documented(lab):
    env = lab.launch(lab.task('fix-cart')[0])['env']
    allowed = (r'^(AMUX_(SESSION|URL|WORKER|HOME|STATUS_[A-Z]+|WORKER_TOKEN|ISOLATED_WORKER)|TMUX(_PANE|_TMPDIR)?|TERM(_PROGRAM(_VERSION)?)?'
               r'|COLORTERM|TRACEPARENT|EDITOR|PWD|OLDPWD|SHLVL|_|LINES|COLUMNS|__CF.*|LC_.*|XPC.*)$')
    extra = sorted(k for k in env if k not in lab.server_env and not re.match(allowed, k))
    assert not extra, f'{len(extra)}: ' + ' '.join(extra)


@case('invisible', "git, gh and node are the person's own, not a wrapper")
def tools_not_shimmed(lab):
    path = lab.launch(lab.task('fix-cart')[0])['env']['PATH'].split(':')
    ours = [p for p in path if str(lab.amux) in p]
    assert not ours, ours


# ---------------------------------------------------------------- any repo
def tasks(lab):
    return {t['folder']: t for t in json.loads(lab.run(['amux', 'tasks', '--json'], cwd=lab.main, ok=True).stdout)}


def new(lab, *args, ok=True):
    r = lab.run(['amux', 'new', *args], cwd=lab.main, timeout=90)
    assert (r.returncode == 0) == ok, f'exit {r.returncode}: {(r.stdout + r.stderr)[-500:]}'
    return r.stdout + r.stderr


def commit(lab, wt, name, text):
    (wt / name).write_text(text)
    lab.git('add', '-A', cwd=wt)
    lab.git('commit', '-qm', 'edit ' + name, cwd=wt)


def conf(lab, **keys):
    """The team commits its steps, and the main checkout is up to date."""
    f = lab.main / '.amux/repo.conf'
    f.parent.mkdir(exist_ok=True)
    f.write_text('[repo]\n' + ''.join(f'\t{k} = {v}\n' for k, v in keys.items()))
    lab.git('add', '-A')
    lab.git('commit', '-qm', 'amux steps')
    lab.git('push', '-q', 'origin', 'staging')
    lab.before = None  # the person changed their own checkout


@case('repo', "the person's own worktree is known, on the repo's own base branch")
def knows_your_worktrees(lab):
    lab.task('fix-cart')
    t = tasks(lab).get('shop--fix-cart')
    assert t and t['base'] == 'staging' and t['branch'] == 'sam/fix-cart' and t['worker'] == 'fix-cart' and t['state'] == 'no commits', t


@case('repo', "`amux new` does the script's job in one line")
def amux_new(lab):
    lab.git('config', '--global', 'amux.branchPrefix', 'sam')
    new(lab, 'One-Line', '--permission-mode', 'auto')
    wt = lab.ws / 'shop--one-line'
    assert lab.git('branch', '--show-current', cwd=wt) == 'sam/one-line'
    assert lab.git('rev-parse', 'HEAD', cwd=wt) == lab.git('rev-parse', 'origin/staging')
    assert lab.git('for-each-ref', '--format=%(upstream)', 'refs/heads/sam/one-line') == '', 'a first push would aim at staging'
    argv = lab.launch(wt)['argv']
    assert argv[argv.index('--permission-mode') + 1] == 'auto', argv
    assert not lab.git('status', '--porcelain', '--ignored', cwd=wt), 'something was written into the worktree'


@case('repo', 'a clash is refused with nothing left behind')
def new_clash(lab):
    new(lab, 'twice', '--no-worker')
    before = lab.git('worktree', 'list'), lab.git('branch', '--list')
    assert 'already exists' in new(lab, 'twice', '--no-worker', ok=False)
    assert (lab.git('worktree', 'list'), lab.git('branch', '--list')) == before


@case('repo', 'setup runs in the new worktree; a failing one is said out loud and starts no worker')
def setup_hook(lab):
    conf(lab, setup='echo $AMUX_TASK on $AMUX_TASK_BASE > .secrets.json && test ! -e web/broken')
    new(lab, 'with-setup', '--no-worker')
    assert (lab.ws / 'shop--with-setup/.secrets.json').read_text() == 'with-setup on staging\n'
    conf(lab, setup='"echo no registry >&2; exit 3"')
    said = new(lab, 'bad-setup', ok=False)
    assert 'setup failed' in said and 'no registry' in said and not (lab.amux / 'sessions/bad-setup.env').exists(), said


@case('repo', 'a step git-config would cut short is refused, not half run')
def cut_short_step(lab):
    conf(lab, setup='touch .secrets.json; exit 3')
    assert 'double quotes' in new(lab, 'half-run', ok=False) and not (lab.ws / 'shop--half-run').exists()
    conf(lab, setup='true')


@case('repo', 'refresh moves a task onto the new base and runs its step; a conflict changes nothing')
def refresh(lab):
    conf(lab, setup='true', refresh='echo again > .secrets.json')
    new(lab, 'behind', '--no-worker')
    wt = lab.ws / 'shop--behind'
    commit(lab, wt, 'web/mine.ts', 'mine\n')
    commit(lab, lab.main, 'web/theirs.ts', 'theirs\n')
    lab.git('push', '-q', 'origin', 'staging')
    lab.run(['amux', 'refresh', 'behind'], cwd=lab.main, ok=True)
    assert (wt / 'web/theirs.ts').exists() and (wt / 'web/mine.ts').exists() and (wt / '.secrets.json').read_text() == 'again\n'
    commit(lab, wt, 'web/index.ts', 'one\n')
    commit(lab, lab.main, 'web/index.ts', 'two\n')
    lab.git('push', '-q', 'origin', 'staging')
    head = lab.git('rev-parse', 'HEAD', cwd=wt)
    r = lab.run(['amux', 'refresh', 'behind'], cwd=lab.main)
    assert r.returncode and 'conflicts' in r.stderr and lab.git('rev-parse', 'HEAD', cwd=wt) == head and not lab.git('status', '--porcelain', cwd=wt), r.stderr


@case('repo', 'done never loses work: uncommitted files and unmerged commits are refused')
def done_refuses(lab):
    new(lab, 'unsaved', '--no-worker')
    wt = lab.ws / 'shop--unsaved'
    (wt / 'notes.md').write_text('x')
    r = lab.run(['amux', 'done', 'unsaved'], cwd=lab.main)
    assert r.returncode and 'notes.md' in r.stderr and wt.exists(), r.stderr
    commit(lab, wt, 'notes.md', 'y')
    r = lab.run(['amux', 'done', 'unsaved'], cwd=lab.main)
    assert r.returncode and '1 commit' in r.stderr and wt.exists(), r.stderr
    lab.run(['amux', 'done', 'unsaved', '--park'], cwd=lab.main, ok=True)
    assert not wt.exists() and lab.git('show', 'sam/unsaved:notes.md') == 'y', 'the parked branch is gone'


@case('repo', 'done after a squash merge: teardown runs, what was left running stops, worktree, branch and worker go')
def done_after_squash(lab):
    conf(lab, setup='true', teardown='echo $AMUX_TASK >> "$EVAL_LOG/teardown"')
    new(lab, 'shipped')
    wt = lab.ws / 'shop--shipped'
    lab.launch(wt)
    server = subprocess.Popen(['sleep', '300'], cwd=wt)
    for n in (1, 2):
        commit(lab, wt, f'web/part{n}.ts', f'{n}\n')
    # What a merge queue does: one new commit on the base, none of the branch's own.
    lab.git('merge', '-q', '--squash', 'sam/shipped')
    lab.git('commit', '-qm', 'Ship it (#7)')
    commit(lab, lab.main, 'api/later.py', 'later\n')
    lab.git('push', '-q', 'origin', 'staging')
    try:
        assert tasks(lab)['shop--shipped']['state'] == 'landed', tasks(lab)['shop--shipped']
        r = lab.run(['amux', 'done', 'shipped'], cwd=lab.main)
        assert r.returncode == 0, r.stdout + r.stderr
        assert not wt.exists() and not lab.git('branch', '--list', 'sam/shipped') and not (lab.amux / 'sessions/shipped.env').exists()
        assert (lab.log / 'teardown').read_text() == 'shipped\n'
        assert server.wait(5) is not None
    finally:
        server.kill()


@case('repo', 'done finds the worker by its folder: named by folder or branch, and never a namesake elsewhere')
def done_by_folder(lab):
    sessions = lab.amux / 'sessions'
    for task in ('by-folder', 'by-branch'):
        new(lab, task)
        said = f'shop--{task}' if task == 'by-folder' else lab.git('branch', '--show-current', cwd=lab.ws / f'shop--{task}')
        lab.launch(lab.ws / f'shop--{task}')
        # Stopping waits up to 30 s for the agent, then every process's folder is read.
        r = lab.run(['amux', 'done', said], cwd=lab.main, timeout=150)
        assert r.returncode == 0, r.stdout + r.stderr
        assert not (lab.ws / f'shop--{task}').exists() and not (sessions / f'{task}.env').exists(), f'{said} left its worker'
    # The same name in another repository's worktree.
    new(lab, 'twin', '--no-worker')
    other = lab.ws / 'other'
    lab.git('init', '-q', str(other), cwd=lab.ws)
    commit(lab, other, 'a.txt', 'a\n')
    far = lab.ws / 'other--twin'
    lab.git('worktree', 'add', '-q', '-b', 'twin', str(far), cwd=other)
    lab.run(['amux', 'register', 'twin', '--dir', str(far)], cwd=far, ok=True)
    r = lab.run(['amux', 'done', 'twin'], cwd=lab.main)
    assert r.returncode == 0, r.stdout + r.stderr
    assert not (lab.ws / 'shop--twin').exists() and far.exists() and (sessions / 'twin.env').exists(), 'the namesake was touched'
    # Two workers in one worktree: neither is guessed at.
    new(lab, 'pair')
    lab.run(['amux', 'register', 'pair-two', '--dir', str(lab.ws / 'shop--pair')], cwd=lab.main, ok=True)
    r = lab.run(['amux', 'done', 'pair'], cwd=lab.main)
    assert r.returncode and 'pair-two' in r.stderr and (lab.ws / 'shop--pair').exists() and (sessions / 'pair.env').exists(), r.stderr


# ---------------------------------------------------------------- pull requests
@case('pr', "a worker's pull request shows on the worker")
def pr_seen(lab):
    wt, _ = lab.task('fix-cart')
    lab.run(['gh', 'pr', 'create', '--title', 'Fix cart', '--base', 'staging'], cwd=wt, ok=True)
    end, row = time.time() + 15, {}
    while time.time() < end and not row.get('pr'):
        code, rows = lab.api('/api/sessions')
        row = next((x for x in rows if x.get('name') == 'fix-cart'), {}) if code == 200 else {}
        time.sleep(1)
    assert (row.get('pr') or {}).get('number') == 100, 'no pull request on the worker'


# ---------------------------------------------------------------- leaving
@case('leave', 'uninstall puts the machine back exactly')
def uninstall(lab):
    r = lab.run(['amux', 'uninstall', '--dry-run'])
    assert r.returncode == 0, (r.stdout + r.stderr)[-200:]


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--server', required=True)
    p.add_argument('--cli', default=str(REPO / 'amux'))
    p.add_argument('--only', default='', help='groups or case names, comma separated')
    p.add_argument('--json')
    p.add_argument('--keep', action='store_true', help='leave the private machine on disk')
    a = p.parse_args()
    # Stopped from outside, it still ends its own server and terminals.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    lab, only, rows, began = Lab(a.server, a.cli), set(filter(None, a.only.split(','))), [], time.time()
    try:
        lab.build()
        lab.start()
        for group, name, says, fn in CASES:
            if only and not only & {group, name}:
                continue
            t, why = time.time(), ''
            try:
                fn(lab)
            except AssertionError as e:
                why = str(e) or 'assertion failed'
            except Exception as e:  # a broken case is a failure with its reason, not the end of the run
                why = f'{type(e).__name__}: {e}'
            rows.append({'group': group, 'case': name, 'says': says, 'pass': not why, 'why': why.strip(), 'secs': round(time.time() - t, 1)})
            print(f'{"FAIL" if why else "PASS"}  {group:<10}{says}' + (f'\n        {why.strip()[:700]}' if why else ''), flush=True)
    finally:
        lab.close(a.keep)
    good = sum(r['pass'] for r in rows)
    print(f'\n{good} of {len(rows)} passed in {time.time() - began:.0f} s')
    if a.json:
        Path(a.json).write_text(json.dumps(rows, indent=1) + '\n')
    sys.exit(good != len(rows))


if __name__ == '__main__':
    main()
