import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createOps, opView } from '../crates/amux-dashboard/static/state/ops.mjs';
import { hereRow, offlineRow, worthShowing } from '../crates/amux-dashboard/static/state/here.mjs';
import { createRetry } from '../crates/amux-dashboard/static/state/retry.mjs';
import { createInteractions, commandFor } from '../crates/amux-dashboard/static/state/interactions.mjs';

const op = (o = {}) => ({id:'a', kind:'model.pull', key:'m', title:'Download m', phase:'running', note:'', attempt:1, max_attempts:5,
  created_at:1, updated_at:1, finished_at:null, ...o});
const ended = (o = {}) => op({phase:'applied', updated_at:9, finished_at:9, ...o});

test('a late older row never replaces a newer one', () => {
  const ops = createOps();
  ops.put(ended());
  ops.put(op({updated_at:3}));
  assert.equal(ops.get('a').phase, 'applied');
  assert.equal(ops.running(), 0);
});
test('an end is told once, whether or not this page saw it running, and history is not news', () => {
  const told = [];
  const ops = createOps({onEnd:o => told.push(o.id)});
  ops.load([ended({id:'old'})]);
  ops.put(op()); ops.put(ended()); ops.put(ended());
  ops.put(ended({id:'quick'}));
  assert.deepEqual(told, ['a', 'quick']);
});
test('wait resolves on the end, at once when it is over, and when the row is gone', async () => {
  const ops = createOps();
  ops.put(op()); ops.put(op({id:'b'}));
  const a = ops.wait('a'), b = ops.wait('b');
  ops.put(ended());
  assert.equal((await a).phase, 'applied');
  assert.equal((await ops.wait('a')).phase, 'applied');
  ops.load([ended()]);
  assert.equal((await b).phase, 'cancelled');
});
test('a failure counts on the bell until the panel is opened', () => {
  let at = 5;
  const data = new Map(), storage = {getItem:k => data.get(k), setItem:(k, v) => data.set(k, v)};
  const ops = createOps({storage, now:() => at});
  ops.put(ended({phase:'failed'}));
  assert.equal(ops.unseen(), 1);
  at = 20; ops.seen();
  assert.equal(ops.unseen(), 0);
  const reloaded = createOps({storage});
  reloaded.load([ended({phase:'failed'})]);
  assert.equal(reloaded.unseen(), 0);
});
test('every phase says what is happening, and a failure says why and what to check', () => {
  assert.equal(opView(op({done:50, total:200, note:'pulling'})).text, '25% · pulling');
  assert.equal(opView(op({attempt:2})).text, 'Running · try 2 of 5');
  assert.equal(opView(op({phase:'waiting', next_attempt_at:21000, error:'Ollama is not reachable'}), 1000).text, 'Trying again in 20 s · Ollama is not reachable');
  assert.equal(opView(ended({phase:'failed', error:'exit 1', caution:'Check the list.'})).text, 'Failed: exit 1 Check the list.');
});

const answer = (status, headers = {}) => ({status, headers:new Headers(headers)});
const rig = (answers, o = {}) => {
  const calls = [], said = [];
  const retry = createRetry({sleep:async () => {}, diagnostic:d => said.push(d.verdict), status:async () => 404, ...o,
    fetch:async input => { calls.push(input); const a = answers.shift(); if (a instanceof Error) throw a; return a; }});
  return {retry, calls, said};
};
test('a read is tried again on a dropped connection or a passing 503, and not on a refusal', async () => {
  const r = rig([new TypeError('dropped'), answer(503), answer(200)]);
  assert.equal((await r.retry.read('/api/x')).status, 200);
  assert.deepEqual([r.calls.length, r.said], [3, ['read_retry_recovered']]);
  const refused = rig([answer(403)]);
  assert.equal((await refused.retry.read('/api/x')).status, 403);
  assert.equal(refused.calls.length, 1);
  const down = rig([answer(503), answer(503), answer(503)]);
  assert.equal((await down.retry.read('/api/x')).status, 503);
  assert.deepEqual(down.said, ['read_retry_gave_up']);
});
test('retries stop at the budget, offline, and when the caller gave up', async () => {
  const spent = rig([answer(503), answer(503), answer(503)], {budget:1});
  await spent.retry.read('/api/x');
  assert.equal(spent.calls.length, 2);
  const offline = rig([answer(503)], {online:() => false});
  await offline.retry.read('/api/x');
  assert.equal(offline.calls.length, 1);
  const aborted = rig([new TypeError('x')]);
  await assert.rejects(aborted.retry.read('/api/x', {signal:AbortSignal.abort()}));
  assert.equal(aborted.calls.length, 1);
});
test('a write is sent again only when the server proves it never got it', async () => {
  const lost = rig([new TypeError('dropped'), answer(200)]);
  assert.equal((await lost.retry.write('int_1', '/api/x')).status, 200);
  assert.equal(lost.calls.length, 2);
  for (const status of [async () => 200, async () => 500, async () => { throw new Error('down'); }]) {
    const maybe = rig([new TypeError('dropped'), answer(200)], {status});
    await assert.rejects(maybe.retry.write('int_1', '/api/x'), /dropped/);
    assert.equal(maybe.calls.length, 1);
  }
  const failed = rig([answer(500)]);
  assert.equal((await failed.retry.write('int_1', '/api/x')).status, 500);
  assert.equal(failed.calls.length, 1);
});
test('a press handed to a background operation never expires into "Outcome unknown"', async () => {
  let at = 0;
  const data = new Map(), storage = {getItem:k => data.get(k), setItem:(k, v) => data.set(k, v)};
  const ledger = createInteractions({storage, now:() => at});
  const send = async body => {
    const r = ledger.accept({command:commandFor('POST', '/api/tools/x/install')});
    await ledger.acknowledge(r.id, new Response(JSON.stringify(body), {status:202, headers:{'content-type':'application/json'}}));
    return r.id;
  };
  const handed = await send({ok:true, phase:'running', op:{id:'op1'}}), bare = await send({ok:true});
  at = 600000; ledger.expire();
  assert.equal(ledger.get(handed).phase, 'running');
  assert.equal(ledger.get(bare).phase, 'unknown');
  assert.equal(createInteractions({storage}).get(handed).phase, 'running');
});

test('what waits on the device says so offline, sending, retrying and failed, with the right buttons', () => {
  const q = o => hereRow({id:'1', kind:'change', title:'Send to a', at:1, ...o}, 10000);
  const off = q({online:false});
  assert.match(opView(off).text, /Saved on this device/);
  assert.deepEqual([off.idle, off.can_retry, off.can_clear], [true, false, true]);
  assert.equal(opView(q({sending:true})).text, 'Sending');
  assert.equal(opView(q({error:'HTTP 503'})).text, 'Will be tried again · HTTP 503');
  assert.equal(opView(q({checking:true})).text, 'Checking whether it arrived');
  const bad = q({failed:true, error:'the card is archived'});
  assert.equal(opView(bad).text, 'Failed: the card is archived');
  assert.deepEqual([bad.phase, bad.can_retry, bad.can_clear], ['failed', true, true]);
});
test('an ordinary quick send is not shown; a failure and anything kept offline are at once', () => {
  const at = 10000, q = o => hereRow({id:'1', kind:'change', title:'x', at, ...o}, at);
  assert.equal(worthShowing([q({})], at + 1000).length, 0);
  assert.equal(worthShowing([q({})], at + 4000).length, 1);
  assert.equal(worthShowing([null, q({failed:true}), q({online:false})], at).length, 2);
});
test('device rows live beside server rows: a list read keeps them and a sent one goes away', () => {
  const ops = createOps();
  const lost = offlineRow({offline:true, device:true, waiting:1, since:5});
  ops.put(op()); ops.mirror([lost, hereRow({id:'1', kind:'change', title:'x', at:1, online:false})]);
  assert.deepEqual([ops.running(), ops.waiting()], [1, 1]);
  ops.load([op()]);
  assert.equal(ops.list().length, 3);
  let drawn = 0; ops.subscribe(() => drawn++);
  ops.mirror([lost, hereRow({id:'1', kind:'change', title:'x', at:1, online:false})]);
  assert.equal(drawn, 0, 'nothing changed, nothing drawn');
  ops.mirror([]);
  assert.deepEqual(ops.list().map(o => o.id), ['a']);
  assert.equal(offlineRow({offline:false}), null);
});
