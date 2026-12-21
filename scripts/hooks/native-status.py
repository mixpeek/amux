#!/usr/bin/env python3
"""Passive provider lifecycle observer and a separate managed-worker context read.

Persist before delivery; the server replays pending events after an outage. The
launch identity is inherited, never looked up afresh by an old hook process.
"""
import fcntl
import gzip
import hashlib
import json
import os
import stat
from pathlib import Path
import re
import sys
import time

# The provider waits on this process (installed with a 3 s timeout). On a host
# at load 30+ with dozens of subagents firing PreToolUse at once, a blocking
# write lock, two fsyncs and a deliverer spawned per edge made about 690 hook
# calls in one lane exceed that timeout (gs12 review, finding 11). The observer
# now waits at most this long for the spool lock and records every overrun in
# status-observer-errors.jsonl, which the server counts
# (native_status::observer_error_census).
LOCK_BUDGET_S = float(os.environ.get('AMUX_STATUS_HOOK_LOCK_BUDGET_S', '') or 1.0)
SLOW_HOOK_S = 1.5
# StopFailure fields worth carrying. The first non-empty one rides the report.
FAILURE_FIELDS = ('error', 'error_type', 'error_message', 'error_details', 'reason', 'stop_reason', 'message')


class LockBudgetExceeded(Exception):
    pass


def record_error(root, error_type, **extra):
    try:
        with (Path(root) / 'status-observer-errors.jsonl').open('a') as out:
            out.write(json.dumps(dict({'at': time.time(), 'worker': os.environ.get('AMUX_STATUS_WORKER', ''),
                                       'error_type': error_type}, **extra)) + '\n')
    except Exception:
        pass


def acquire(lock, budget):
    """Take an exclusive flock, waiting at most `budget` seconds."""
    deadline = time.monotonic() + budget
    delay = 0.005
    while True:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return
        except BlockingIOError:
            if time.monotonic() >= deadline:
                raise LockBudgetExceeded()
            time.sleep(delay)
            delay = min(delay * 2, 0.05)


def read_counter(counter):
    try:
        return json.loads(counter.read_text())
    except (FileNotFoundError, ValueError):
        return {}


def failure_reason(data):
    """(field, reason) a StopFailure carries, or None. Bounded."""
    for key in FAILURE_FIELDS:
        value = data.get(key)
        if isinstance(value, dict):
            value = value.get('type') or value.get('message')
        if isinstance(value, str) and value.strip():
            return key, value.strip()[:500]
    return None


# Gemini CLI names its lifecycle edges differently; the rest of this file and
# the server speak the Claude/Codex names.
GEMINI_EVENTS = {'BeforeTool': 'PreToolUse', 'AfterTool': 'PostToolUse', 'BeforeAgent': 'UserPromptSubmit',
                 'AfterAgent': 'Stop', 'PreCompress': 'PreCompact'}
# File tools whose write is kept as a version (docs/design/universal-versioning.md):
# Claude's Write/Edit/MultiEdit/NotebookEdit and Gemini's write_file/replace name
# the path; Codex's apply_patch carries it inside the patch headers.
FILE_TOOLS = ('Write', 'Edit', 'MultiEdit', 'NotebookEdit', 'write_file', 'replace', 'edit')
PATCH_HEADER = re.compile(r'^\*\*\* (?:Add File|Update File|Delete File|Move to): (.+?)\s*$', re.M)
MAX_WRITTEN = 64


def written_paths(data):
    """Absolute paths a finished file tool wrote. Only paths leave the hook:
    never the tool's input or output."""
    if data.get('hook_event_name') != 'PostToolUse':
        return []
    return tool_paths(data)


def tool_paths(data):
    """Absolute paths a file tool names, before or after it runs."""
    name = str(data.get('tool_name') or '').split('.')[-1]
    ti = data.get('tool_input')
    cwd = data.get('cwd') or ''
    found = []
    if name in FILE_TOOLS and isinstance(ti, dict):
        for key in ('file_path', 'notebook_path', 'path', 'absolute_path'):
            if isinstance(ti.get(key), str) and ti[key].strip():
                found.append(ti[key].strip())
                break
    else:
        # apply_patch, whether its own tool or a shell heredoc.
        if isinstance(ti, str):
            texts = [ti]
        elif isinstance(ti, dict):
            texts = [v for v in ti.values() if isinstance(v, str)]
        else:
            texts = []
        for text in texts:
            if '*** Begin Patch' in text:
                found.extend(PATCH_HEADER.findall(text))
    out = []
    for p in found:
        if not os.path.isabs(p):
            if not os.path.isabs(cwd):
                continue
            p = os.path.join(cwd, p)
        p = os.path.normpath(p)
        if p not in out:
            out.append(p)
    return out[:MAX_WRITTEN]


# The bytes a file held before a worker's first edit are kept as a version
# (`pre_image`): PostToolUse runs after the write, so only this edge can see
# them. What is never kept comes from version-never-store.toml, the same file
# api/versions.rs compiles in; the server installs it beside this script.
PRE_IMAGE_MAX = 20 * 1024 * 1024
NEVER_STORE_KEYS = {'home_dirs', 'names', 'suffixes', 'prefixes', 'skip_dirs'}


def never_store_rules(root):
    """The never-store lists, or None (after logging why) when they cannot be
    read whole. Python 3.9 has no TOML parser: each value is a one-line array."""
    try:
        rules = {}
        for line in (Path(root) / 'version-never-store.toml').read_text(encoding='utf-8').splitlines():
            if line.strip() and not line.lstrip().startswith('#'):
                key, value = line.split('=', 1)
                rules[key.strip()] = json.loads(value)
        if set(rules) != NEVER_STORE_KEYS or not all(
                isinstance(v, list) and v and all(isinstance(x, str) and x for x in v) for v in rules.values()):
            raise ValueError('incomplete list')
        return rules
    except (OSError, ValueError) as error:
        record_error(root, 'pre_image_rules_unreadable', reason=type(error).__name__, stored=0)
        return None


def never_store(root, path, rules):
    if rules is None:
        return True
    name = os.path.basename(path).lower()
    return (any(path.startswith(str(Path(root) / d) + '/') for d in rules['home_dirs'])
            or name in rules['names'] or name.endswith(tuple(rules['suffixes']))
            or name.startswith(tuple(rules['prefixes'])) or any(d in path for d in rules['skip_dirs']))


def pre_images(root, paths):
    if not paths:
        return []
    rules = never_store_rules(root)
    if rules is None:
        return []
    return [p for p in (keep_pre_image(root, path, rules) for path in paths) if p]


def keep_pre_image(root, path, rules):
    """Store `path`'s current bytes as a blob in the version store before the
    tool changes them. The server adds the version row when this edge arrives;
    a blob whose row never comes is removed by the store's orphan sweep."""
    try:
        st = os.stat(path)
        if not stat.S_ISREG(st.st_mode) or st.st_size > PRE_IMAGE_MAX or never_store(root, path, rules):
            return None
        with open(path, 'rb') as f:
            data = f.read(PRE_IMAGE_MAX + 1)
        if len(data) > PRE_IMAGE_MAX:
            return None
        sha = hashlib.sha256(data).hexdigest()
        dest = Path(root) / 'objects' / sha[:2] / (sha + '.gz')
        if dest.exists():
            os.utime(dest)
        else:
            dest.parent.mkdir(parents=True, exist_ok=True)
            tmp = dest.with_name('%s.tmp-%d-pre' % (sha, os.getpid()))
            with open(tmp, 'wb') as raw:
                with gzip.GzipFile(fileobj=raw, mode='wb', compresslevel=6, mtime=0) as gz:
                    gz.write(data)
                raw.flush()
                os.fsync(raw.fileno())
            os.replace(tmp, dest)
        return {'path': path, 'sha256': sha, 'size': len(data)}
    except OSError:
        record_error(root, 'pre_image_failed', path_len=len(path))
        return None


def isolated():
    return os.environ.get('CC_ISOLATED', '').strip().lower() in ('1', 'true', 'yes', 'on')


def state_for(data):
    event = data.get('hook_event_name')
    if event == 'Notification':
        return {'permission_prompt': 'blocked', 'elicitation_dialog': 'waiting',
                'agent_needs_input': 'waiting'}.get(data.get('notification_type'))
    if event == 'SessionStart':
        return 'active' if data.get('source') == 'compact' else 'idle'
    if event in ('PreToolUse', 'PermissionRequest') and data.get('tool_name', '').split('.')[-1] in ('AskUserQuestion', 'request_user_input'):
        return 'waiting'
    return {'UserPromptSubmit': 'active', 'PreToolUse': 'active',
            'PermissionRequest': 'blocked', 'PostToolUse': 'active',
            'PostToolUseFailure': 'active', 'PreCompact': 'active',
            'PostCompact': 'active', 'Stop': 'idle', 'Interrupt': 'idle',
            'SessionEnd': 'idle', 'StopFailure': 'error'}.get(event)


def is_compaction(data):
    event = data.get('hook_event_name')
    return event in ('PreCompact', 'PostCompact') or (event == 'SessionStart' and data.get('source') == 'compact')


def pending(folder):
    return sorted(p for p in folder.glob('*.json') if p.name != 'counter.json')


def deliverer_running(folder):
    """True when another process holds deliver.lock; it rescans on release."""
    try:
        with (folder / 'deliver.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return False
    except BlockingIOError:
        return True
    except OSError:
        return False


def deliver(root, worker, run):
    # Imported here, in the detached deliverer, so the hook process the
    # provider waits on never pays for ssl and urllib (about 60 ms cold).
    import ssl
    import urllib.request
    folder = root / 'status-events' / worker / run
    # One deliverer per run: a hook that finds deliver.lock held does not
    # spawn another. This loop rescans after releasing the lock, so an edge
    # spooled while it was held is still sent.
    for _ in range(5):
        if not deliver_once(root, worker, folder, ssl, urllib.request) or not pending(folder):
            return


def report_client(root, worker, ssl, urllib_request):
    # The context read and status delivery use the same authenticated channel.
    token = (root / 'auth_token').read_text().strip()
    context = ssl.create_default_context(cafile=str(root / 'tls' / 'cert.pem'))
    url = os.environ['AMUX_STATUS_URL'] + '/api/sessions/' + worker + '/report'
    headers = {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json',
               'X-Amux-Session': worker}
    if os.environ.get('AMUX_WORKER_TOKEN'):
        headers['X-Amux-Worker-Token'] = os.environ['AMUX_WORKER_TOKEN']

    def request(payload, timeout):
        req = urllib_request.Request(url, data=json.dumps(payload).encode(), headers=headers)
        with urllib_request.urlopen(req, context=context, timeout=timeout) as response:
            return json.load(response)
    return request


def deliver_once(root, worker, folder, ssl, urllib_request):
    """Send every spooled edge. False when another deliverer holds the lock."""
    with (folder / 'deliver.lock').open('a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        request = report_client(root, worker, ssl, urllib_request)
        for path in pending(folder):
            payload = json.loads(path.read_text())
            ack = request(payload, 2)
            if ack.get('ok'):
                path.unlink(missing_ok=True)
            else:
                break
    return True


def spool_files(folder, data, run, provider, occurred_at, pre, written):
    """Send only the files of a subagent's tool call. Its lifecycle is not the
    lane's, so this edge carries no state and no sequence: the server hands it
    to the version store and leaves the lane's status alone. No lock is taken;
    the name is unique. The blob without its row is swept, so this must land."""
    folder.mkdir(parents=True, exist_ok=True, mode=0o700)
    payload = {'native_status': True, 'files_only': True, 'provider': provider, 'run_id': run,
               'event_ts': occurred_at, 'event': data['hook_event_name'], 'subagent': True}
    if pre:
        payload['pre_image'] = pre
    if written:
        payload['tool'] = {'name': str(data.get('tool_name') or '')[:80], 'paths': written}
    target = folder / ('files-%020d-%d.json' % (int(occurred_at * 1e6), os.getpid()))
    temp = target.with_suffix('.tmp')
    temp.write_text(json.dumps(payload))
    temp.replace(target)
    return True


def observe(data, root, worker, run, provider, occurred_at):
    if data.get('hook_event_name') in GEMINI_EVENTS:
        data = dict(data, hook_event_name=GEMINI_EVENTS[data['hook_event_name']])
    state = state_for(data)
    if state is None:
        return False
    pre = []
    if data.get('hook_event_name') == 'PreToolUse' and not isolated():
        pre = pre_images(root, tool_paths(data))
    # A subagent's lifecycle is not the lane's: its Stop must not mark a
    # working lane idle. But a subagent's permission prompt or question
    # blocks the whole lane on the human, so those edges ARE the lane's
    # (tailspin-parity, 2026-09-30: WORKING over a subagent's "Do you want
    # to proceed?"). The same subagent's next active edge clears its own block.
    agent = data.get('agent_id') or data.get('subagent_id') or ''
    folder = root / 'status-events' / worker / run
    files_sent = False
    if agent and not isolated():
        # Claude's own report hook already names what a subagent wrote.
        written = [] if provider == 'claude' else written_paths(data)
        if pre or written:
            files_sent = spool_files(folder, data, run, provider, occurred_at, pre, written)
            pre = []
    if agent and state not in ('blocked', 'waiting', 'active'):
        return files_sent
    counter = folder / 'counter.json'
    # Most subagent edges are `active` with no block of their own to clear,
    # and are dropped. counter.json is replaced atomically, so it reads
    # consistently without the lock; only a subagent that may own the current
    # block queues for the lock (and re-checks under it).
    if agent and state == 'active':
        seen = read_counter(counter)
        if not (seen.get('state') in ('blocked', 'waiting') and seen.get('agent') == agent):
            return files_sent
    folder.mkdir(parents=True, exist_ok=True, mode=0o700)
    with (folder / 'write.lock').open('a') as lock:
        try:
            acquire(lock, LOCK_BUDGET_S)
        except LockBudgetExceeded:
            record_error(root, 'lock_budget_exceeded', event=data.get('hook_event_name', ''),
                         budget_s=LOCK_BUDGET_S, subagent=bool(agent))
            return files_sent
        previous = read_counter(counter)
        if agent and state == 'active' and not (
                previous.get('state') in ('blocked', 'waiting') and previous.get('agent') == agent):
            return files_sent
        # Claude also calls an AskUserQuestion notification 'permission_prompt'.
        # Preserve the explicit tool's waiting state until a real next edge.
        if data.get('hook_event_name') == 'Notification' and previous.get('state') == 'waiting':
            state = 'waiting'
        # A compaction is not a turn edge: it keeps whatever state the lane was
        # in (AF-1046). Compacting an IDLE lane mapped to 'active' and nothing
        # followed it, so the lane read mid-turn until its next prompt
        # (mixpeek-general 2026-10-30: Stop idle at 07:02:56, then PreCompact,
        # SessionStart(compact), PostCompact all 'active' at 07:57) and
        # session.self_reports_landing called its hooks broken. A compaction
        # inside a turn still reads 'active', from the edge before it.
        if is_compaction(data) and previous.get('state'):
            state = previous['state']
        seq = previous.get('sequence', 0) + 1
        payload = {'native_status': True, 'provider': provider, 'run_id': run,
                   'sequence': seq, 'event_ts': occurred_at, 'state': state,
                   'event': data['hook_event_name'], 'source': provider + '-hook',
                   'session_id': data.get('session_id', ''),
                   'turn_id': data.get('turn_id', ''), 'model': data.get('model', '')}
        # The submitted text, so amux can record a prompt a person typed into
        # the pane (it never passed through amux's send path). Bounded; the
        # server strips it before storing the status report (F8(c)).
        if data.get('hook_event_name') == 'UserPromptSubmit' and isinstance(data.get('prompt'), str):
            payload['prompt'] = data['prompt'][:20000]
        # startup / resume / clear / compact: the server drops queued
        # auto-approvals on an owner /clear.
        if data.get('hook_event_name') == 'SessionStart' and isinstance(data.get('source'), str):
            payload['start_source'] = data['source']
        # 37 StopFailure edges in one lane said nothing about why (gs12
        # review). Carry the provider's reason; when it sent none, say so and
        # list the key NAMES it did send (never their values).
        if data.get('hook_event_name') == 'StopFailure':
            found = failure_reason(data)
            if found:
                payload['failure_field'], payload['failure_reason'] = found
            else:
                payload['failure_reason'] = None
                payload['failure_reason_missing'] = True
                payload['failure_payload_keys'] = sorted(k for k in data if isinstance(k, str))[:40]
        written = written_paths(data)
        if written:
            payload['tool'] = {'name': str(data.get('tool_name') or '')[:80], 'paths': written}
        if pre:
            payload['pre_image'] = pre
        target = folder / ('%020d.json' % seq)
        if agent:
            payload['subagent'] = True
        # The edge is fsynced before it is named; the counter is only renamed.
        # A counter lost to power failure re-issues a sequence the server
        # refuses as a replay, which costs one edge at most.
        for path, value, durable in ((target, payload, True),
                                     (counter, {'sequence': seq, 'state': state, 'agent': agent}, False)):
            temp = path.with_suffix('.tmp')
            with temp.open('w') as out:
                json.dump(value, out)
                if durable:
                    out.flush()
                    os.fsync(out.fileno())
            temp.replace(path)
    return True


def mark_running(root, worker, run, event):
    """Leave a marker for the length of this run, and report earlier runs that
    left one behind (AF-1054). The provider kills a hook at its timeout, and a
    killed run writes nothing: on 2026-10-31 a Stop was lost that way and the
    lane read mid-turn for hours (session.self_reports_landing). slow_hook is
    only recorded by a run that finishes, so its maximum sat at 2,955 ms, just
    under the 3 s timeout, and the killed runs past it were invisible. A marker
    whose process is gone is a run that never finished."""
    folder = root / 'status-events' / worker / run
    try:
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        for old in folder.glob('.hook.*'):
            try:
                pid = int(old.name.rsplit('.', 1)[1])
                os.kill(pid, 0)
                continue
            except ProcessLookupError:
                pass
            except (ValueError, PermissionError):
                continue
            try:
                left = json.loads(old.read_text() or '{}')
            except (OSError, ValueError):
                left = {}
            record_error(root, 'hook_killed', event=left.get('event', ''),
                         age_s=int(time.time() - left.get('at', time.time())))
            old.unlink(missing_ok=True)
        marker = folder / ('.hook.%d' % os.getpid())
        marker.write_text(json.dumps({'event': event, 'at': time.time()}))
        return marker
    except OSError:
        return None


def command_action(args):
    """Classify one invocation, excluding read-only options."""
    while args and (re.match(r'^[A-Za-z_]\w*=', args[0]) or args[0] in (
            'env', 'command', 'if', 'then', 'else', 'do', '!', 'time', '{', 'nohup')):
        args = args[1:]
    if not args:
        return None
    exe, words = os.path.basename(args[0]), args[1:]
    if exe in ('timeout', 'gtimeout') and words and re.fullmatch(r'\d+(?:\.\d+)?[smhd]?', words[0]):
        return command_action(words[1:])
    if '--help' in words or '--dry-run' in words or '-h' in words:
        return None
    if exe == 'git':
        while words and words[0] in ('-C', '-c', '--git-dir', '--work-tree'):
            words = words[2:]
        if words[:1] == ['push'] and '-n' not in words:
            return 'land'
        if words[:1] == ['commit']:
            return 'commit'
    if exe == 'amux' and words:
        if words[0] == 'land' and not set(words[1:]).intersection({
                'stats', 'status', '--status', '--check', '--list', '--queue', '--lease-check',
                '--cancel', '--cancel-for', '--promote', '--demote', '--adopt', '--to-head'}):
            return 'land'
        if words[0] == 'schedule' and len(words) > 1 and words[1] in ('run', 'add', 'run-now'):
            return 'schedule'
    if exe == 'curl' and any(a in ('POST', '-XPOST', '--data', '-d', '--json', '--data-raw') for a in words):
        # A message body can discuss a batch. Only check a batch URL.
        if any(re.fullmatch(r'(?:https?://|\$|/)\S*/batch(?:es)?(?:[/#?]\S*)?', a, re.I) for a in words):
            return 'batch'
    if exe in ('python', 'python3', 'bash', 'sh', 'node', 'uv'):
        if 'submit' in words or any(re.search(r'submit[-_]batch|batch[-_]submit', w, re.I) for w in words[:2]):
            return 'batch'
    if exe == 'submit' or re.search(r'submit[-_]batch|batch[-_]submit', exe, re.I):
        return 'batch'
    return None


def without_documents(command):
    # A shell often writes a file or a commit message before the actual
    # command. Don't mistake a command quoted in the document for an action.
    end = None
    for line in command.splitlines():
        if end is not None:
            if line.strip() == end:
                end = None
            continue
        if line.lstrip().startswith('#'):
            continue
        match = re.search(r"(?<!<)<<-?\s*['\"]?([A-Za-z_]\w*)['\"]?", line)
        if match:
            end = match.group(1)
        yield line


def direction_event(data):
    """Classify common action shapes for shadow measurement. Never infer permission."""
    edge = data.get('hook_event_name')
    if edge == 'SessionStart' and data.get('source') in ('compact', 'resume'):
        return data['source']
    if edge not in ('PreToolUse', 'BeforeTool'):
        return None
    name = str(data.get('tool_name', '')).split('.')[-1]
    if name in ('ScheduleWakeup', 'CronCreate'):
        return 'schedule'
    if name not in ('Bash', 'exec_command', 'run_shell_command', 'shell_command', 'shell'):
        return None
    ti = data.get('tool_input') or {}
    if not isinstance(ti, dict):
        return None
    command = ti.get('command') or ti.get('cmd')
    if not isinstance(command, str) or not re.search(r'land|push|commit|submit|batch|schedule', command, re.I):
        return None
    import shlex
    source = '\n'.join(without_documents(command[:32768].replace('\\\n', '')))
    lexer = shlex.shlex(source, posix=True, punctuation_chars=';&|()\n')
    lexer.whitespace = ' \t\r'
    lexer.whitespace_split = True
    lexer.commenters = ''
    args = []
    try:
        for word in lexer:
            if word and not word.strip(';&|()\n'):
                action = command_action(args)
                if action:
                    return action
                args = []
            else:
                args.append(word)
    except ValueError:
        # A truncated final argument cannot establish permission.
        pass
    return command_action(args)



def direction_request(root, worker, run, event):
    import ssl
    import urllib.request
    request = report_client(root, worker, ssl, urllib.request)
    return request({'run_id': run, 'direction_check': event}, 0.8)


def managed_direction(data, root, worker, run):
    # Observation remains passive for isolated launches. A stale environment
    # cannot grant access either: the server checks current isolation and run.
    if (isolated() or os.environ.get('AMUX_ISOLATED_WORKER') or os.environ.get('AMUX_SESSION') != worker
            or data.get('agent_id') or data.get('subagent_id')):
        return
    event = direction_event(data)
    if event is None:
        return
    try:
        result = direction_request(root, worker, run, event)
        if event in ('compact', 'resume') and result.get('measured') is True and result.get('context'):
            print(json.dumps({'hookSpecificOutput': {'hookEventName': 'SessionStart',
                                                     'additionalContext': result['context']}}))
    except Exception as error:
        # Never turn a slow/offline diagnostic into a tool denial. Unlike
        # lifecycle edges, a stale answer must never be replayed on recovery.
        record_error(root, 'direction_unmeasured', event=event, reason=type(error).__name__)


def main():
    occurred_at = time.time()
    started = time.monotonic()
    worker = os.environ.get('AMUX_STATUS_WORKER', '')
    run = os.environ.get('AMUX_STATUS_RUN_ID', '')
    root = os.environ.get('AMUX_STATUS_HOME', '')
    if not root or not re.fullmatch(r'[A-Za-z0-9_-]+', worker) or not re.fullmatch(r'[a-f0-9-]+', run):
        return
    root = Path(root)
    if len(sys.argv) > 1 and sys.argv[1] == '--deliver':
        deliver(root, worker, run)
        return
    provider = sys.argv[1] if len(sys.argv) > 1 else ''
    if provider not in ('codex', 'claude', 'gemini'):
        return
    data = json.load(sys.stdin)
    marker = mark_running(root, worker, run, data.get('hook_event_name', ''))
    try:
        if observe(data, root, worker, run, provider, occurred_at) and \
                not deliverer_running(root / 'status-events' / worker / run):
            import subprocess
            subprocess.Popen([sys.executable, str(Path(__file__).resolve()), '--deliver'],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True, close_fds=True)
        managed_direction(data, root, worker, run)
    finally:
        if marker:
            marker.unlink(missing_ok=True)
    elapsed = time.monotonic() - started
    if elapsed > SLOW_HOOK_S:
        record_error(root, 'slow_hook', event=data.get('hook_event_name', ''), elapsed_ms=int(elapsed * 1000))


if __name__ == '__main__':
    # Observation must never block or alter the provider's turn. Pending files
    # remain available to the server even if immediate network delivery fails.
    try:
        main()
    except Exception as error:
        if os.environ.get('AMUX_STATUS_HOME'):
            record_error(os.environ['AMUX_STATUS_HOME'], type(error).__name__)
