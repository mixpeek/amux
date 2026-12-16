// A message the server acknowledged is never put back in the outbox. The owner,
// 2026-12-12 1:15 PM: two copies of one message to random kept reading
// "waiting to sync" after the server accepted it; the window that queued it
// restored it each time another window's settled record was late, the copy
// came back deduped, was removed and was restored again.
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { test } from 'node:test';
const app = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const fn = name => {
  const i = app.indexOf('function ' + name + '('); let d = 0;
  for (let k = app.indexOf('{', i); k < app.length; k++) { if (app[k] === '{') d++; else if (app[k] === '}' && --d === 0) return app.slice(i, k + 1); }
};
const make = () => {
  const beacons = [];
  const env = new Function('beacons',
    'const _outboxOwned = new Map(); const _outboxAckedMsgIds = new Set();\n'
    + 'const _outboxSettledRead = () => []; const _outboxDiagnostic = (v, f) => beacons.push(v);\n'
    + 'let offlineQueue = [];\n'
    + fn('_outboxMessageId') + '\n' + fn('_outboxIsMessage') + '\n' + fn('_outboxRestoreOwned') + '\n' + fn('_outboxOwnedMissing') + '\n'
    + 'return { _outboxOwned, _outboxAckedMsgIds, _outboxRestoreOwned, _outboxOwnedMissing };')(beacons);
  return { ...env, beacons };
};
const entry = (id, msg) => ({ id, timestamp: 1, url: '/api/sessions/random/send',
  options: { method: 'POST', body: JSON.stringify({ text: 'Look at the text message', msg_id: msg }) } });

test('an owned message whose msg_id was acknowledged is not restored', () => {
  const o = make();
  o._outboxOwned.set('e1', entry('e1', 'm-79816a1a'));
  o._outboxAckedMsgIds.add('m-79816a1a');
  const q = [];
  assert.equal(o._outboxRestoreOwned(q), 0);
  assert.equal(q.length, 0);
  assert.equal(o._outboxOwned.size, 0, 'and it is no longer owned');
  assert.deepEqual(o.beacons, ['outbox_restore_skipped_acknowledged']);
});
test('an owned message not yet acknowledged is still restored, and counts as missing', () => {
  const o = make();
  o._outboxOwned.set('e2', entry('e2', 'm-new'));
  assert.equal(o._outboxOwnedMissing(), 1);
  const q = [];
  assert.equal(o._outboxRestoreOwned(q), 1);
  assert.equal(q[0].id, 'e2');
});
