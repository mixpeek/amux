import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { cacheKey, createReadCache } from '../crates/amux-dashboard/static/state/readcache.mjs';
import * as o from '../crates/amux-dashboard/static/state/overlay.mjs';

const O = 'https://amux.test';
const memory = () => { const b = new Map(), m = new Map(); return {b, body:async k => b.get(k), meta:async () => [...m.values()], put:async (k, x, y) => { b.set(k, x); m.set(k, y); },
  touch:async () => {}, drop:async ks => { for (const k of ks) { b.delete(k); m.delete(k); } }, clear:async () => { b.clear(); m.clear(); }}; };
const json = (d, status = 200, h = {}) => new Response(JSON.stringify(d), {status, headers:{'content-type':'application/json', ...h}});
const tick = () => new Promise(r => setTimeout(r, 5));

test('secrets, sign-in, streams and the reads that prove amux is there are never kept', () => {
  for (const p of ['/api/vault', '/api/vault/secrets', '/api/settings/env', '/api/connection/sessions', '/api/connectors/gmail/auth', '/api/logs/analyze', '/api/events', '/api/ops', '/api/sessions', '/api/board', '/api/terminal/x/output', '/health'])
    assert.equal(cacheKey(p, O), null, p);
  for (const p of ['/api/journal', '/api/ls?path=a', '/api/sessions/w/chat', '/api/board/AMUX-1', '/api/connectors', '/api/conversations', '/api/logbook'])
    assert.ok(cacheKey(p, O), p);
  assert.equal(cacheKey('/api/x?b=2&a=1&_=99&_token=s', O), '/api/x?a=1&b=2', 'no token in a key, and one key per question');
  const day = 86400000, asked = n => cacheKey('/api/q?since=' + Math.floor(n / 1000 - 14 * 86400), O, 'GET', n);
  assert.equal(asked(17e11 + 9 * day), asked(17e11 + 9 * day + 90000), 'a rolling window is one question');
  assert.equal(cacheKey('https://elsewhere.test/api/x', O), null);
  assert.equal(cacheKey('/api/x', O, 'POST'), null);
});
test('the network answers when it can; the saved copy when it cannot; a refusal is never hidden', async () => {
  let device = true; const store = memory();
  const c = createReadCache({store, origin:O, device:() => device});
  assert.deepEqual(await (await c.read('/api/x', {}, async () => json([1]))).json(), [1]);
  await tick();
  const back = await c.read('/api/x', {}, async () => { throw new TypeError('down'); });
  assert.deepEqual([await back.json(), back.headers.get('X-Amux-Cache')], [[1], 'device']);
  device = false; let asked = 0;
  assert.equal((await c.read('/api/x', {}, async () => { asked++; throw new TypeError(); })).status, 200);
  assert.equal(asked, 0, 'offline does not wait for a request to fail');
  device = true;
  assert.equal((await c.read('/api/x', {}, async () => json({error:'no'}, 403))).status, 403);
  assert.equal((await c.read('/api/x', {}, async () => json({error:'busy'}, 503))).status, 503);
  assert.equal((await c.read('/api/x', {}, async () => new Response('Bad gateway', {status:502, headers:{'content-type':'text/html'}}))).status, 200);
  await assert.rejects(c.read('/api/never', {}, async () => { throw new TypeError('down'); }), /down/);
});
test('a caller that stopped its read gets that; a time limit gets the copy', async () => {
  const c = createReadCache({store:memory(), origin:O});
  await c.read('/api/x', {}, async () => json(1)); await tick();
  const stop = new AbortController(); stop.abort();
  await assert.rejects(c.read('/api/x', {signal:stop.signal}, async () => { throw new DOMException('x', 'AbortError'); }));
  const late = new AbortController(); late.abort(new DOMException('late', 'TimeoutError'));
  assert.equal((await c.read('/api/x', {signal:late.signal}, async () => { throw new DOMException('late', 'TimeoutError'); })).status, 200);
});
test('the least recently used go first when it is full', async () => {
  let at = 0; const store = memory(), c = createReadCache({store, origin:O, now:() => ++at, maxEntries:10});
  for (let i = 0; i < 11; i++) { await c.read('/api/n' + i, {}, async () => json(i)); await tick(); }
  assert.ok(!store.b.has('/api/n0') && store.b.has('/api/n10') && store.b.size <= 10, [...store.b.keys()].join());
});

const op = (method, url, body, id = Math.random().toString(16).slice(2), at = 1000) => ({id, url, timestamp:at * 1000, options:{method, body:JSON.stringify(body), headers:{'x-amux-interaction-id':'int_' + id}}});
test('an entry made offline is in the list with an id, can be changed and removed, and keeps its place when amux names it', () => {
  const make = op('POST', '/api/journal', {text:'on a plane', date:'2026-12-25'}, 'aa');
  const mine = o.queuedReply(make);
  assert.deepEqual([mine.id, mine.text, mine.media], ['local-aa', 'on a plane', []]);
  const q = [make, op('PATCH', '/api/journal/local-aa', {text:'landed'})];
  const list = o.overlay('/api/journal', [{id:'old', text:'x'}], q);
  assert.deepEqual(list.map(e => [e.id, e.text]), [['local-aa', 'landed'], ['old', 'x']]);
  assert.deepEqual(o.overlay('/api/journal', null, q).length, 1, 'also with nothing saved');
  assert.equal(o.overlay('/api/journal?q=zzz', [{id:'old'}], q).length, 1, 'a search does not gain rows it did not match');
  assert.deepEqual(o.overlay('/api/journal', [{id:'old'}], [op('DELETE', '/api/journal/old')]), []);
  const rest = q.slice(1); o.renameIn(rest, 'local-aa', 'J-77');
  assert.equal(rest[0].url, '/api/journal/J-77');
});
test('a list whose ids are numbers gets a number, the same one each time', () => {
  const make = op('POST', '/api/saved-messages', {text:'hi', session:'w'}, 'bb'), id = o.queuedReply(make).id;
  assert.ok(Number.isInteger(id) && id < 0);
  assert.equal(o.overlay('/api/saved-messages?session=w', [], [make])[0].id, id);
  assert.equal(o.overlay('/api/saved-messages?session=other', [], [make]).length, 0);
  const del = [op('DELETE', '/api/saved-messages/' + id)]; o.renameIn(del, id, 41);
  assert.equal(del[0].url, '/api/saved-messages/41');
});
test('a note written, renamed and edited offline lists and opens under its new name', () => {
  const q = [op('PUT', '/api/file', {path:'/s/a.md', content:'one', create_only:true}), op('POST', '/api/fs/rename', {path:'/s/a.md', new_name:'trip.md'}), op('PUT', '/api/file', {path:'/s/trip.md', content:'two'})];
  const ls = o.overlay('/api/ls?path=/s&hidden=0', {path:'/s', parent:'/', entries:[{name:'old.md', type:'file'}]}, q);
  assert.deepEqual(ls.entries.map(e => e.name), ['old.md', 'trip.md']);
  assert.equal(o.overlay('/api/file?path=/s/trip.md', null, q).content, 'two');
  assert.equal(o.overlay('/api/file?path=/s/other.md', null, q), null);
  assert.deepEqual(o.overlay('/api/ls?path=/s', {path:'/s', entries:[{name:'old.md'}]}, [op('DELETE', '/api/fs/delete', {path:'/s/old.md'})]).entries, []);
});
test('saves of one file join while it waits, and never jump over a rename or a send in progress', () => {
  const first = op('PUT', '/api/file', {path:'/s/a.md', content:'one', expected_etag:'v1'}), q = [first];
  assert.ok(o.joinSave(q, op('PUT', '/api/file', {path:'/s/a.md', content:'two'})));
  assert.deepEqual(JSON.parse(q[0].options.body), {path:'/s/a.md', content:'two', expected_etag:'v1'}, 'the version it was edited from stays');
  assert.ok(!o.joinSave(q, op('PUT', '/api/file', {path:'/s/a.md', content:'3'}), () => true));
  q.push(op('POST', '/api/fs/rename', {path:'/s/a.md', new_name:'b.md'}));
  assert.ok(!o.joinSave(q, op('PUT', '/api/file', {path:'/s/a.md', content:'3'})));
});
test('a taken name steps, a changed file is kept beside, and what waited behind follows', () => {
  assert.equal(o.freeName('/s/a.b.md', 2), '/s/a.b-2.md');
  assert.equal(o.freeName('/s/a.md', 2, '2026-12-25 15.30'), '/s/a (offline copy 2026-12-25 15.30).md');
  assert.equal(o.freeName('/s/a.md', 3, '2026-12-25 15.30'), '/s/a (offline copy 2026-12-25 15.30 2).md');
  const q = [op('POST', '/api/fs/rename', {path:'/s/a.md', new_name:'b.md'})]; o.renameIn(q, '/s/a.md', '/s/a-2.md');
  assert.equal(JSON.parse(q[0].options.body).path, '/s/a-2.md');
  assert.deepEqual(o.names(q[0]), ['file:/s/a-2.md', 'file:/s/b.md']);
});
test('no secret, keystroke or payment can enter the queue, and what a person writes can', () => {
  const src = readFileSync('crates/amux-dashboard/static/app.js', 'utf8');
  // A list is a literal or is built from the routes the outbox lists share (a3885fdc5).
  const routes = (0, eval)(/^const _OUTBOX_ANSWER_NOW_ROUTES = (.*);$/m.exec(src)[1]);
  const re = n => Function('_OUTBOX_ANSWER_NOW_ROUTES', 'return ' + new RegExp('^const ' + n + ' = (.*);$', 'm').exec(src)[1])(routes);
  const now = re('_OUTBOX_NOW'), skip = re('_OUTBOX_SKIP'), direct = u => now.test(u) || skip.test(u);
  for (const u of ['/api/vault', '/api/vault/secrets/x/reveal', '/api/settings/env', '/api/connectors', '/api/connectors/slack/credentials', '/api/dictation/config', '/api/gmail/connect', '/api/sessions/w/keys', '/api/sessions/w/git-push', '/api/stripe/checkout', '/api/boxes', '/api/reclaim/quarantine', '/api/pull', '/api/calls/1/dial'])
    assert.ok(direct(u), u);
  for (const u of ['/api/file', '/api/fs/rename', '/api/journal', '/api/journal/local-a', '/api/journal/1/media', '/api/cal-events', '/api/board', '/api/board/A-1', '/api/conversations/x/posts', '/api/sessions/w/send', '/api/sessions/w/steer', '/api/saved-messages', '/api/schedules', '/api/prefs', '/api/recordings/r/notes', '/api/crm/contacts', '/api/dictation/dict', '/api/map/pins/1'])
    assert.ok(!direct(u), u);
});

test('only an item of a list has a made-up id, and only its own part of the path changes', () => {
  assert.equal(o.madeId('/api/journal/local-ab-1/media'), 'local-ab-1');
  assert.equal(o.madeId('/api/saved-messages/-1'), '-1');
  // A worker by that name is not waiting for one, or its changes would never be sent.
  for (const p of ['/api/sessions/local-dev/config', '/api/sessions/my-local-dev', '/api/workers/worker-1/notes/-1', '/api/journal/7', '/api/journal'])
    assert.equal(o.madeId(p), null, p);
  assert.deepEqual(o.names({url:'/api/sessions/my-local-dev/config', options:{method:'PATCH'}}), ['/api/sessions/my-local-dev/config']);
  const ids = {'-1':42, 'local-a':'$&/x'};
  assert.equal(o.withGivenId('/api/saved-messages/-1', ids), '/api/saved-messages/42');
  assert.equal(o.withGivenId('/api/journal/local-a/media/local-a', ids), '/api/journal/%24%26%2Fx/media/local-a');
  assert.equal(o.withGivenId('/api/sessions/worker-1/x/-1', ids), '/api/sessions/worker-1/x/-1');
  assert.equal(o.withGivenId('/api/saved-messages/-2', ids), '/api/saved-messages/-2');
});
