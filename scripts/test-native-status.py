#!/usr/bin/env python3
"""Hermetic hook producer, privacy, ordering and install regressions."""
import concurrent.futures
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent

def module(name, filename):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'hooks' / filename)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result

observer = module('observer', 'native-status.py')
installer = module('installer', 'install-native-status-hooks.py')

class NativeStatus(unittest.TestCase):
    def test_compaction_rechecks_owner_direction_once_without_an_extra_turn(self):
        import contextlib, io, os, sys
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as home, patch.dict(os.environ, {
                'AMUX_STATUS_WORKER':'worker', 'AMUX_SESSION':'worker', 'AMUX_STATUS_HOME':home,
                'AMUX_STATUS_RUN_ID':'abc', 'AMUX_ISOLATED_WORKER':'', 'CC_ISOLATED':''}, clear=True), \
             patch.object(observer, 'deliverer_running', return_value=True), \
             patch.object(observer, 'direction_request', return_value={'measured':True, 'context':'goal cleared'}) as fetch, \
             patch.object(sys, 'argv', ['native-status.py','claude']):
            def event(name, **fields):
                out = io.StringIO()
                with contextlib.redirect_stdout(out), patch.object(sys, 'stdin', io.StringIO(json.dumps(
                        dict(hook_event_name=name, **fields)))):
                    observer.main()
                return out.getvalue()
            self.assertEqual(event('PreCompact'), '')
            self.assertEqual(event('PostCompact'), '')
            self.assertEqual(event('SessionStart', source='clear'), '')
            self.assertEqual(event('SessionStart', source='compact', agent_id='sub'), '')
            self.assertEqual(event('PreToolUse', tool_name='Bash', tool_input={'command':'git diff'}), '')
            fetch.assert_not_called()
            out = event('SessionStart', source='compact')
            self.assertIn('goal cleared', out)
            self.assertEqual(json.loads(out)['hookSpecificOutput']['hookEventName'], 'SessionStart')
            fetch.assert_called_once()
            self.assertEqual(event('PreToolUse', tool_name='Bash', tool_input={'command':'amux land secret'}), '')
            self.assertEqual(fetch.call_count, 2)
            self.assertNotIn('secret', str(fetch.call_args))
            os.environ['AMUX_ISOLATED_WORKER'] = 'worker'
            self.assertEqual(event('SessionStart', source='compact'), '')
            self.assertEqual(fetch.call_count, 2)

    def test_wrong_session_timeout_and_unmeasured_context_are_silent(self):
        import contextlib, io, os
        from unittest.mock import patch
        event = dict(hook_event_name='SessionStart', source='resume')
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as home, patch.dict(os.environ, {'AMUX_SESSION':'other'}, clear=True), \
             patch.object(observer, 'direction_request', return_value={'measured':False, 'context':'stale'}) as fetch, \
             contextlib.redirect_stdout(out):
            observer.managed_direction(event, Path(home), 'worker', 'abc')
            fetch.assert_not_called()
            os.environ['AMUX_SESSION'] = 'worker'
            observer.managed_direction(event, Path(home), 'worker', 'abc')
            fetch.side_effect = TimeoutError('private content')
            observer.managed_direction(event, Path(home), 'worker', 'abc')
            self.assertEqual(fetch.call_count, 2)
            self.assertEqual(out.getvalue(), '')
            log = (Path(home) / 'status-observer-errors.jsonl').read_text()
            self.assertIn('direction_unmeasured', log)
            self.assertNotIn('private content', log)

    def test_action_review_is_narrow_and_carries_no_shell_text(self):
        fn = observer.direction_event
        self.assertEqual(fn(dict(hook_event_name='PreToolUse', tool_name='CronCreate')), 'schedule')
        self.assertEqual(fn(dict(hook_event_name='BeforeTool', tool_name='run_shell_command',
                                 tool_input={'command':'git push'})), 'land')
        for command, expected in [('amux land', 'land'), ('git -C /repo push origin main', 'land'),
                ('git commit -m msg', 'commit'), ('python3 submit_batch.py --key hidden', 'batch'),
                ('date -u; JOB=x timeout 120 python3 -I /tmp/client.py submit --size 8 | head', 'batch'),
                ('timeout 30 python3 /tmp/client.py status', None), ('amux schedule run task', 'schedule'),
                ('curl -X POST https://example.invalid/batches', 'batch'), ('git log --oneline', None),
                ('curl -D headers https://example.invalid/batches', None),
                ('curl -d \'{"msg":"batch"}\' https://example.invalid/send', None),
                ('amux land --status', None), ('amux land --help', None), ('amux land stats', None),
                ('amux land --cancel', None), ('git push --dry-run', None),
                ('cat <<EOF\ngit commit -m example\nEOF\namux land --status', None),
                ("cat <<'EOF'\nwe're waiting for the build\nEOF\ngit -c color.ui=false commit -F file", 'commit'),
                ('echo "git commit"', None), ('cat batch.log', None)]:
            with self.subTest(command=command):
                self.assertEqual(fn(dict(hook_event_name='PreToolUse',tool_name='Bash',
                                         tool_input={'command':command})), expected)

    def test_provider_edges(self):
        expected = {'SessionStart':'idle', 'UserPromptSubmit':'active',
            'PreToolUse':'active', 'PermissionRequest':'blocked',
            'PostToolUse':'active', 'PostToolUseFailure':'active', 'Stop':'idle',
            'Interrupt':'idle', 'SessionEnd':'idle', 'StopFailure':'error',
            'PreCompact':'active', 'PostCompact':'active'}
        for event, state in expected.items():
            self.assertEqual(observer.state_for({'hook_event_name':event}), state)
        self.assertEqual(observer.state_for({'hook_event_name':'PreToolUse', 'tool_name':'AskUserQuestion'}),'waiting')
        self.assertEqual(observer.state_for({'hook_event_name':'PreToolUse', 'tool_name':'functions.request_user_input'}),'waiting')
        self.assertIsNone(observer.state_for({'hook_event_name':'Notification','notification_type':'idle_prompt'}))
        self.assertEqual(observer.state_for({'hook_event_name':'Notification','notification_type':'permission_prompt'}),'blocked')
        self.assertIsNone(observer.state_for({'hook_event_name':'SubagentStop'}))

    def test_spool_retains_every_edge_without_server_and_never_prompt_content(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            data={'hook_event_name':'PreToolUse','session_id':'thread','turn_id':'turn',
                  'prompt':'private prompt','tool_input':{'secret':'never retained'}}
            # This cell asserts that no edge is lost, not that the lock is fast: on a
            # loaded runner 32 writers can exceed the 1 s production lock budget
            # (AF-1287). The budget's own behaviour is covered by the cells below.
            saved = observer.LOCK_BUDGET_S
            observer.LOCK_BUDGET_S = 60.0
            try:
                with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                    self.assertTrue(all(pool.map(lambda _: observer.observe(data,root,'worker','abc','codex',100.0),range(32))))
            finally:
                observer.LOCK_BUDGET_S = saved
            folder=root/'status-events/worker/abc'
            files=sorted(p for p in folder.glob('*.json') if p.name!='counter.json')
            self.assertEqual(len(files),32)
            values=[json.loads(p.read_text()) for p in files]
            self.assertEqual([v['sequence'] for v in values],list(range(1,33)))
            self.assertNotIn('private prompt',json.dumps(values))
            self.assertNotIn('secret',json.dumps(values))
            self.assertTrue(all(v['event_ts']==100 for v in values))
            self.assertFalse(observer.observe(dict(data,agent_id='child'),root,'worker','abc','codex',101))

    def test_only_user_prompt_submit_carries_the_prompt_bounded(self):
        # F8(c): the server records a prompt typed into the pane, so the submit
        # edge carries its text. No other edge does.
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            observer.observe({'hook_event_name':'UserPromptSubmit','prompt':'x'*25000},root,'worker','abc','claude',1.0)
            observer.observe({'hook_event_name':'PostToolUse','prompt':'private prompt'},root,'worker','abc','claude',2.0)
            values=[json.loads(p.read_text()) for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
            self.assertEqual(len(values[0]['prompt']),20000)
            self.assertNotIn('prompt',values[1])

    def test_question_notification_preserves_waiting_but_real_permission_blocks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for i, data in enumerate([
                {'hook_event_name':'PreToolUse','tool_name':'AskUserQuestion'},
                {'hook_event_name':'PermissionRequest','tool_name':'AskUserQuestion'},
                {'hook_event_name':'Notification','notification_type':'permission_prompt'},
                {'hook_event_name':'PostToolUse'},
                {'hook_event_name':'PermissionRequest','tool_name':'Bash'},
            ], 1):
                observer.observe(data, root, 'worker', 'abc', 'claude', float(i))
            values=[json.loads(p.read_text())['state'] for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
            self.assertEqual(values, ['waiting','waiting','waiting','active','blocked'])

    def test_a_compaction_keeps_the_lanes_state(self):
        # AF-1046, mixpeek-general 2026-10-30: compacting an idle lane read as
        # mid-turn for an hour because every compaction edge mapped to active.
        def states(events):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                for i, data in enumerate(events, 1):
                    observer.observe(data, root, 'worker', 'abc', 'claude', float(i))
                return [json.loads(p.read_text())['state'] for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
        compaction = [{'hook_event_name':'PreCompact'},
                      {'hook_event_name':'SessionStart','source':'compact'},
                      {'hook_event_name':'PostCompact'}]
        # At idle, the live sequence: the lane stays idle through all three.
        self.assertEqual(states([{'hook_event_name':'PreToolUse'}, {'hook_event_name':'Stop'}] + compaction),
                         ['active', 'idle', 'idle', 'idle', 'idle'])
        # Inside a turn: still active, and the turn's own Stop ends it.
        self.assertEqual(states([{'hook_event_name':'PreToolUse'}] + compaction + [{'hook_event_name':'Stop'}]),
                         ['active', 'active', 'active', 'active', 'idle'])
        # CONTROL: an ordinary SessionStart is not a compaction and still says idle.
        self.assertEqual(states([{'hook_event_name':'PreToolUse'}, {'hook_event_name':'SessionStart','source':'startup'}]),
                         ['active', 'idle'])

    def test_subagent_prompt_blocks_the_lane_and_only_its_own_edge_clears_it(self):
        # tailspin-parity 2026-09-30: a subagent's permission prompt read as
        # WORKING because every subagent edge was dropped.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            seen = [observer.observe(data, root, 'worker', 'abc', 'claude', float(i)) for i, data in enumerate([
                {'hook_event_name':'PreToolUse'},
                {'hook_event_name':'PreToolUse','agent_id':'a1'},
                {'hook_event_name':'PermissionRequest','tool_name':'Bash','agent_id':'a1'},
                {'hook_event_name':'PreToolUse','agent_id':'a2'},
                {'hook_event_name':'PostToolUse','agent_id':'a1'},
                {'hook_event_name':'Stop','agent_id':'a1'},
            ], 1)]
            self.assertEqual(seen, [True, False, True, False, True, False])
            values=[json.loads(p.read_text()) for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
            self.assertEqual([v['state'] for v in values], ['active','blocked','active'])
            self.assertEqual([v.get('subagent', False) for v in values], [False, True, True])

    def test_stop_failure_carries_its_reason_or_says_it_had_none(self):
        # gs12 review: 37 StopFailure edges carried no reason field.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            observer.observe({'hook_event_name':'StopFailure','error':'rate_limit','x'*3:1}, root, 'worker', 'abc', 'claude', 1.0)
            observer.observe({'hook_event_name':'StopFailure','session_id':'s','other':'never copied'}, root, 'worker', 'abc', 'claude', 2.0)
            observer.observe({'hook_event_name':'StopFailure','error':{'type':'server_error'}}, root, 'worker', 'abc', 'claude', 3.0)
            values=[json.loads(p.read_text()) for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
            self.assertEqual((values[0]['failure_field'], values[0]['failure_reason']), ('error','rate_limit'))
            self.assertTrue(values[1]['failure_reason_missing'])
            self.assertIsNone(values[1]['failure_reason'])
            self.assertEqual(values[1]['failure_payload_keys'], ['hook_event_name','other','session_id'])
            self.assertNotIn('never copied', json.dumps(values[1]))
            self.assertEqual(values[2]['failure_reason'], 'server_error')

    def test_lock_wait_is_bounded_and_every_overrun_is_counted(self):
        import fcntl
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root/'status-events/worker/abc'
            folder.mkdir(parents=True)
            saved = observer.LOCK_BUDGET_S
            observer.LOCK_BUDGET_S = 0.05
            try:
                with (folder/'write.lock').open('a') as held:
                    fcntl.flock(held, fcntl.LOCK_EX)
                    self.assertFalse(observer.observe({'hook_event_name':'PreToolUse'}, root, 'worker', 'abc', 'claude', 1.0))
            finally:
                observer.LOCK_BUDGET_S = saved
            errors=[json.loads(l) for l in (root/'status-observer-errors.jsonl').read_text().splitlines()]
            self.assertEqual([e['error_type'] for e in errors], ['lock_budget_exceeded'])
            self.assertEqual(errors[0]['event'], 'PreToolUse')
            self.assertTrue(observer.observe({'hook_event_name':'PreToolUse'}, root, 'worker', 'abc', 'claude', 2.0))

    def test_a_subagent_active_edge_with_nothing_to_clear_never_takes_the_lock(self):
        import fcntl
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            observer.observe({'hook_event_name':'PreToolUse'}, root, 'worker', 'abc', 'claude', 1.0)
            folder = root/'status-events/worker/abc'
            saved = observer.LOCK_BUDGET_S
            observer.LOCK_BUDGET_S = 0.05
            try:
                with (folder/'write.lock').open('a') as held:
                    fcntl.flock(held, fcntl.LOCK_EX)
                    self.assertFalse(observer.observe({'hook_event_name':'PreToolUse','agent_id':'a1'}, root, 'worker', 'abc', 'claude', 2.0))
            finally:
                observer.LOCK_BUDGET_S = saved
            self.assertFalse((root/'status-observer-errors.jsonl').exists(), 'the fast path must not wait for the lock')

    def test_a_held_deliver_lock_is_seen_so_no_second_deliverer_spawns(self):
        import fcntl
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            self.assertFalse(observer.deliverer_running(folder))
            with (folder/'deliver.lock').open('a') as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                self.assertTrue(observer.deliverer_running(folder))
            self.assertFalse(observer.deliverer_running(folder))

    def test_installer_preserves_other_hooks_idempotently_without_trust_changes(self):
        for provider in ('claude','codex','gemini'):
            other={'type':'command','command':'echo other'}
            data={'unrelated':42,'hooks':{'Stop':[{'hooks':[other]}]}}
            first=installer.merge(data,provider,Path('/tmp/a path/native-status.py'))
            saved=json.dumps(first,sort_keys=True)
            second=installer.merge(first,provider,Path('/tmp/a path/native-status.py'))
            self.assertEqual(saved,json.dumps(second,sort_keys=True))
            self.assertEqual(second['unrelated'],42)
            self.assertEqual(second['hooks']['Stop'][0]['hooks'],[other])
            self.assertNotIn('bypass',json.dumps(second))
            self.assertIn('BeforeTool' if provider=='gemini' else 'PermissionRequest',second['hooks'])
            self.assertNotIn('SubagentStop',second['hooks'])

    def test_a_run_killed_at_the_timeout_is_counted_by_the_next_run(self):
        # AF-1054: the provider kills a hook at its timeout and a killed run
        # writes nothing, so its lost Stop was invisible. A marker left by a
        # process that is gone is reported as hook_killed; a live one is not.
        import os, subprocess
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root/'status-events/worker/abc'
            folder.mkdir(parents=True)
            gone = subprocess.Popen(['true']); gone.wait()
            (folder/('.hook.%d' % gone.pid)).write_text(json.dumps({'event':'Stop','at':1.0}))
            (folder/('.hook.%d' % os.getpid())).write_text(json.dumps({'event':'PreToolUse','at':1.0}))
            mine = observer.mark_running(root, 'worker', 'abc', 'PostToolUse')
            errors=[json.loads(l) for l in (root/'status-observer-errors.jsonl').read_text().splitlines()]
            self.assertEqual([(e['error_type'], e['event']) for e in errors], [('hook_killed','Stop')])
            self.assertFalse((folder/('.hook.%d' % gone.pid)).exists(), 'a dead run is reported once')
            self.assertTrue((folder/('.hook.%d' % os.getpid())).exists(), 'a live run is left alone')
            self.assertEqual(mine, folder/('.hook.%d' % os.getpid()))
            self.assertEqual(json.loads(mine.read_text())['event'], 'PostToolUse')

    def test_installer_gives_the_hook_room_past_a_loaded_host(self):
        # AF-1054: at 3 s an overloaded host's runs were killed mid-write.
        data=installer.merge({}, 'claude', Path('/tmp/native-status.py'))
        timeouts={h['timeout'] for gs in data['hooks'].values() for g in gs for h in g['hooks']}
        self.assertEqual(timeouts, {installer.HOOK_TIMEOUT_S})
        self.assertGreaterEqual(installer.HOOK_TIMEOUT_S, 10)

    def test_cloud_install_wires_the_boundary_guard_once_with_the_canonical_matcher(self):
        # 2026-11-06: cloud servers get hooks from this installer, not install.sh, so the
        # boundary guard (and its scheduling boundary) never ran on them.
        old={'hooks':{'PreToolUse':[{'matcher':'^Bash$','hooks':[{'type':'command','command':'python3 /old/boundary-guard.py'}]},
                                    {'matcher':'.*','hooks':[{'type':'command','command':'python3 /x/mine.py'}]}]}}
        data=installer.merge(old, 'claude', Path('/h/.amux/native-status.py'))
        data=installer.wire_boundary_guard(data, Path('/h/.amux/hooks/boundary-guard.py'))
        data=installer.wire_boundary_guard(data, Path('/h/.amux/hooks/boundary-guard.py'))
        pre=data['hooks']['PreToolUse']
        guards=[g for g in pre if any('boundary-guard.py' in h['command'] for h in g['hooks'])]
        self.assertEqual(len(guards), 1, 'replaced, not stacked, on every run')
        self.assertIn('/h/.amux/hooks/boundary-guard.py', guards[0]['hooks'][0]['command'])
        for tool in ('ScheduleWakeup', 'CronCreate', 'Bash', 'AskUserQuestion'):
            self.assertRegex(tool, guards[0]['matcher'])
        self.assertNotRegex('Monitor', guards[0]['matcher'])
        self.assertTrue(any('/x/mine.py' in h['command'] for g in pre for h in g['hooks']), 'other hooks kept')

    def test_a_file_tool_write_carries_only_its_absolute_paths(self):
        # Universal versioning: Codex apply_patch, Gemini write_file/replace and
        # Claude Write/Edit reach the version store through tool.paths.
        cases=[
            ({'tool_name':'apply_patch','cwd':'/repo','tool_input':{'command':'*** Begin Patch\n*** Update File: src/a.rs\n@@\n-secret line\n+x\n*** Add File: /abs/new.md\n+body\n*** End Patch\n'}},
             ['/repo/src/a.rs','/abs/new.md']),
            ({'tool_name':'Bash','cwd':'/repo','tool_input':{'command':"apply_patch <<'EOF'\n*** Begin Patch\n*** Delete File: old.txt\n*** End Patch\nEOF"}},
             ['/repo/old.txt']),
            ({'tool_name':'write_file','tool_input':{'file_path':'/w/out.html','content':'secret body'}},['/w/out.html']),
            ({'tool_name':'replace','tool_input':{'file_path':'/w/out.html','old_string':'a','new_string':'b'}},['/w/out.html']),
            ({'tool_name':'Edit','tool_input':{'file_path':'/w/e.py'}},['/w/e.py']),
            ({'tool_name':'Bash','cwd':'/repo','tool_input':{'command':'ls -la'}},[]),
            ({'tool_name':'apply_patch','tool_input':{'command':'*** Begin Patch\n*** Update File: rel.rs\n*** End Patch'}},[]),
        ]
        for data,want in cases:
            self.assertEqual(observer.written_paths(dict(data,hook_event_name='PostToolUse')),want,data['tool_name'])
            self.assertEqual(observer.written_paths(dict(data,hook_event_name='PreToolUse')),[])
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            data=dict(cases[0][0],hook_event_name='PostToolUse',session_id='s')
            self.assertTrue(observer.observe(data,root,'worker','abc','codex',100.0))
            edge=json.loads(sorted((root/'status-events/worker/abc').glob('0*.json'))[0].read_text())
            self.assertEqual(edge['tool'],{'name':'apply_patch','paths':['/repo/src/a.rs','/abs/new.md']})
            self.assertNotIn('secret line',json.dumps(edge))

    def test_gemini_edges_map_onto_the_shared_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            for event,state in (('BeforeAgent','active'),('AfterTool','active'),('AfterAgent','idle')):
                data={'hook_event_name':event,'session_id':'g','tool_name':'write_file','tool_input':{'file_path':'/w/g.md'}}
                self.assertTrue(observer.observe(data,root,'worker','abc','gemini',100.0),event)
            edges=[json.loads(p.read_text()) for p in sorted((root/'status-events/worker/abc').glob('0*.json'))]
            self.assertEqual([e['event'] for e in edges],['UserPromptSubmit','PostToolUse','Stop'])
            self.assertEqual([e['state'] for e in edges],['active','active','idle'])
            self.assertEqual(edges[1]['tool']['paths'],['/w/g.md'])
            self.assertNotIn('tool',edges[0])
        installed=installer.merge({},'gemini',Path('/x/native-status.py'))
        self.assertEqual(sorted(installed['hooks']),sorted(installer.GEMINI))
        hook=installed['hooks']['AfterTool'][0]
        self.assertEqual(hook['matcher'],'.*')
        self.assertEqual(hook['hooks'][0]['timeout'],installer.HOOK_TIMEOUT_S*1000)
        self.assertTrue(hook['hooks'][0]['command'].endswith(' gemini'))

    def test_a_file_tool_keeps_the_bytes_before_its_edit_and_never_a_credential(self):
        import gzip, hashlib, os
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)/'home'; work=Path(tmp)/'work'; work.mkdir(); root.mkdir()
            doc=work/'plan.md'; doc.write_text('before the edit\n')
            # Without the never-store list nothing is kept, the log says so, and the edge still lands.
            blind={'hook_event_name':'PreToolUse','session_id':'s','tool_name':'Edit','tool_input':{'file_path':str(doc)}}
            self.assertTrue(observer.observe(blind,root,'worker','abc','claude',99.0))
            self.assertFalse((root/'objects').exists())
            errors=[json.loads(l) for l in (root/'status-observer-errors.jsonl').read_text().splitlines()]
            self.assertEqual([(e['error_type'],e['stored']) for e in errors],[('pre_image_rules_unreadable',0)])
            (root/'version-never-store.toml').write_bytes((ROOT/'hooks/version-never-store.toml').read_bytes())
            secret=work/'prod.env'; secret.write_text('TOKEN=x\n')
            data={'hook_event_name':'PreToolUse','session_id':'s','tool_name':'Edit','tool_input':{'file_path':str(doc)}}
            self.assertTrue(observer.observe(data,root,'worker','abc','claude',100.0))
            edge=json.loads(sorted((root/'status-events/worker/abc').glob('0*.json'))[-1].read_text())
            sha=hashlib.sha256(b'before the edit\n').hexdigest()
            self.assertEqual(edge['pre_image'],[{'path':str(doc),'sha256':sha,'size':16}])
            blob=root/'objects'/sha[:2]/(sha+'.gz')
            self.assertEqual(gzip.decompress(blob.read_bytes()),b'before the edit\n')
            self.assertNotIn('before the edit',json.dumps(edge))
            # Codex apply_patch names its targets in the patch; a new file has no pre-image.
            patch={'hook_event_name':'PreToolUse','tool_name':'apply_patch','cwd':str(work),
                   'tool_input':{'command':'*** Begin Patch\n*** Update File: plan.md\n*** Add File: new.md\n*** Update File: prod.env\n*** End Patch'}}
            self.assertTrue(observer.observe(patch,root,'worker','abc','codex',101.0))
            edge=json.loads(sorted((root/'status-events/worker/abc').glob('0*.json'))[-1].read_text())
            self.assertEqual([p['path'] for p in edge['pre_image']],[str(doc)])
            self.assertFalse(any('prod.env' in str(p) for p in (root/'objects').rglob('*')), 'no credential bytes kept')
            # A subagent's edit keeps its pre-image too, on an edge with no state: the lane's status does not move.
            folder=root/'status-events/worker/abc'; before=(folder/'counter.json').read_text()
            doc.write_text('before the subagent\n')
            self.assertTrue(observer.observe(dict(data,agent_id='a1'),root,'worker','abc','claude',101.5))
            files=[json.loads(p.read_text()) for p in folder.glob('files-*.json')]
            self.assertEqual([(e['files_only'],[p['path'] for p in e['pre_image']]) for e in files],[(True,[str(doc)])])
            self.assertNotIn('state',files[0]); self.assertNotIn('sequence',files[0])
            self.assertEqual((folder/'counter.json').read_text(),before)
            self.assertIn(next(folder.glob('files-*.json')),observer.pending(folder))
            # A subagent call that names no file still sends nothing.
            self.assertFalse(observer.observe({'hook_event_name':'PreToolUse','tool_name':'Bash','agent_id':'a1','tool_input':{'command':'ls'}},root,'worker','abc','claude',101.6))
            # After the tool ran there is nothing to keep; an isolated worker keeps nothing.
            post=dict(data,hook_event_name='PostToolUse')
            self.assertTrue(observer.observe(post,root,'worker','abc','claude',102.0))
            edge=json.loads(sorted((root/'status-events/worker/abc').glob('0*.json'))[-1].read_text())
            self.assertNotIn('pre_image',edge)
            os.environ['CC_ISOLATED']='1'
            try:
                doc.write_text('changed\n')
                self.assertTrue(observer.observe(data,root,'worker','abc','claude',103.0))
                edge=json.loads(sorted((root/'status-events/worker/abc').glob('0*.json'))[-1].read_text())
                self.assertNotIn('pre_image',edge)
            finally:
                del os.environ['CC_ISOLATED']

if __name__=='__main__': unittest.main()
