// The eval's checker can fail: each rule it scores is broken here on purpose
// and must be named by id. Run: node --test tests/workspace-eval/checker.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { scorePlan, firesPerDay, planFromIntent } from '../../scripts/workspace-eval.mjs';

const failed = (plan, expect = {}) => scorePlan(plan, expect).filter(c => !c.ok).map(c => `${c.rule} ${c.id}`);
const base = { decision: 'plan', workers: [{ name: 'w', kind: 'worker', groups: [] }], groups: [], schedules: [], cards: [], rules: [] };

test('fires per day reads the forms amux schedules take', () => {
  assert.equal(firesPerDay('every 1h'), 24);
  assert.equal(firesPerDay('every 15m'), 96);
  assert.equal(firesPerDay('daily at 09:00'), 1);
  assert.equal(firesPerDay('*/30 * * * *'), 48);
  assert.ok(Math.abs(firesPerDay('0 8 * * 1-5') - 5 / 7) < 1e-9);
});

test('a frequent model schedule with no when gate fails WS-11, a gated one passes', () => {
  const s = { worker: 'w', title: 'poll', kind: 'tmux', schedule_expr: 'every 1h' };
  assert.deepEqual(failed({ ...base, schedules: [s] }), ['WS-11 frequent_tmux_gated']);
  assert.deepEqual(failed({ ...base, schedules: [{ ...s, when: 'test -f x' }] }), []);
  assert.deepEqual(failed({ ...base, schedules: [{ ...s, schedule_expr: 'daily at 09:00' }] }), []);
});

test('when on shell, once with an expression, and a schedule on Work each fail their rule', () => {
  const plan = { ...base, workers: [...base.workers, { name: 'job', kind: 'work', groups: ['g'] }], schedules: [
    { worker: '', title: 'a', kind: 'shell', schedule_expr: 'every 5m', when: 'true' },
    { worker: 'w', title: 'b', kind: 'tmux', schedule_expr: 'daily at 09:00', once: '2026-12-25T15:00' },
    { worker: 'job', title: 'c', kind: 'tmux', schedule_expr: 'daily at 09:00' },
    { worker: 'ghost', title: 'd', kind: 'tmux', schedule_expr: 'daily at 09:00' }] };
  assert.deepEqual(failed(plan).sort(), ['WS-11 no_when_on_shell', 'WS-13 once_exclusive', 'WS-16 schedule_on_work', 'WS-16 schedule_target', 'WS-4 work_no_groups'].sort());
});

test('cards need a board type and needsyou needs an owner-boundary ask', () => {
  const plan = { ...base, cards: [{ title: 'x', type: 'feature' }, { title: 'y', type: 'code', status: 'needsyou' }] };
  assert.deepEqual(failed(plan), ['WS-17 card_type', 'WS-19 needsyou_boundary']);
});

test('expected mappings: counts, groups, shell, once, bounded, cooldown, held, goal, cites', () => {
  const expect = { decision: ['plan'], permanent: [2, 2], work: [0, 0], groups: [1, 1], group_members_min: 2, open_group: true,
    schedules: [1, 1], shell_schedule: true, once: true, bounded: true, cooldown_min: 3600, held_for_owner: true,
    all_coding: true, goal_check: true, cite: ['WS-8'] };
  const names = failed(base, expect).map(f => f.split(' ')[1]);
  for (const id of ['permanent', 'groups', 'group_members', 'open_group', 'schedules', 'shell_schedule', 'once', 'bounded', 'cooldown',
    'held_for_owner', 'all_coding', 'goal_check', 'cites_WS-8']) assert.ok(names.includes(id), id + ' did not fail: ' + names);
  assert.deepEqual(failed({ decision: 'ask' }, { decision: ['plan'] }), ['WS-22 decision']);
});

test('the intent router baseline maps create to one Work item', () => {
  const p = planFromIntent({ action: 'create', create: { name: 'x', groups: [] } });
  assert.equal(p.workers[0].kind, 'work');
  assert.equal(planFromIntent({ action: 'send', worker: 'y' }).decision, 'send');
});
