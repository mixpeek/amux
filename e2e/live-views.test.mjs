// Screens that keep themselves current (docs/design/live-views.md).
import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {createReadCache} from '../crates/amux-dashboard/static/state/readcache.mjs';

const app = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const live = readFileSync(new URL('../crates/amux-server/src/api/live.rs', import.meta.url), 'utf8');

function memory() {
  const body = new Map(), meta = new Map();
  return {body: async k => body.get(k), meta: async () => [...meta.values()], put: async (k, b, m) => { body.set(k, b); meta.set(k, m); },
    touch: async () => {}, drop: async ks => { for (const k of ks) { body.delete(k); meta.delete(k); } }, clear: async () => { body.clear(); meta.clear(); }, bodies: body};
}
function server() {
  const s = {value: 1, asked: [], sent: 0, tags: true};
  s.ask = async more => {
    const tag = 'W/"' + s.value + '"', had = more?.['If-None-Match'] || null; s.asked.push(had);
    if (s.tags && had === tag) return new Response(null, {status: 304, headers: {ETag: tag}});
    s.sent++;
    return new Response(JSON.stringify({v: s.value}), {headers: {'Content-Type': 'application/json', ...(s.tags ? {ETag: tag} : {})}});
  };
  return s;
}
const settle = () => new Promise(r => setTimeout(r, 5));
const make = (store, o = {}) => createReadCache({store, origin: 'https://a', ...o});

test('what is on this device is asked about by its tag, and "same" is answered from here', async () => {
  const s = server(), c = make(memory());
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 1}); await settle();
  const again = await c.read('https://a/api/x', {}, s.ask);
  assert.equal(again.status, 200, 'the screen never sees a 304');
  assert.deepEqual(await again.json(), {v: 1});
  assert.equal(s.sent, 1); assert.deepEqual(s.asked, [null, 'W/"1"']); assert.equal(c.stats.same, 1);
  s.value = 2;
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 2});
});

test('a tag whose copy is gone is asked for again in full', async () => {
  const s = server(), store = memory(), c = make(store);
  await c.read('https://a/api/x', {}, s.ask); await settle(); store.bodies.clear();
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 1});
  assert.deepEqual(s.asked, [null, 'W/"1"', null]);
});

test('a refresh that found news is not downloaded a second time by the screen', async () => {
  const s = server(), c = make(memory());
  await c.read('https://a/api/x', {}, s.ask); await settle(); s.value = 2;
  const p = await c.probe('https://a/api/x', {}, s.ask);
  assert.equal(p.ok, true); assert.notEqual(p.tag, 'W/"1"'); assert.equal(c.shown('https://a/api/x'), 'W/"1"', 'the screen still shows the old one');
  const n = s.asked.length;
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 2});
  assert.equal(s.asked.length, n, 'answered by what the refresh read'); assert.equal(c.shown('https://a/api/x'), 'W/"2"');
  await c.read('https://a/api/x', {}, s.ask);
  assert.equal(s.asked.length, n + 1, 'and only once');
});

test('what was read before a change is never shown after it', async () => {
  const s = server(); let t = 1000; const c = make(memory(), {now: () => t});
  await c.read('https://a/api/x', {}, s.ask); await settle(); s.value = 2; t += 10;
  await c.probe('https://a/api/x', {}, s.ask); t += 10;
  s.value = 3; c.wrote(); t += 10;
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 3}, 'a refresh that finished before the change');
  s.value = 4; let answer; const slow = c.probe('https://a/api/x', {}, async m => { const r = await s.ask(m); await new Promise(ok => { answer = ok; }); return r; });
  await settle(); t += 10; s.value = 5; c.wrote(); t += 10; answer(); await slow;
  assert.deepEqual(await (await c.read('https://a/api/x', {}, s.ask)).json(), {v: 5}, 'a refresh the change overtook');
});

test('an unchanged refresh costs no body, and a server without tags still tells change', async () => {
  const s = server(), c = make(memory());
  const a = await c.probe('https://a/api/x', {}, s.ask), b = await c.probe('https://a/api/x', {}, s.ask);
  assert.equal(a.tag, b.tag); assert.equal(b.bytes, 200); assert.equal(s.sent, 1);
  const old = server(); old.tags = false; const d = make(memory());
  await d.read('https://a/api/y', {}, old.ask); await settle();
  const seen = d.shown('https://a/api/y'); assert.ok(seen, 'what the screen was handed has a name');
  const one = await d.probe('https://a/api/y', {}, old.ask), two = await d.probe('https://a/api/y', {}, old.ask);
  assert.equal(one.tag, two.tag); assert.equal(one.tag, seen); old.value = 2;
  assert.notEqual((await d.probe('https://a/api/y', {}, old.ask)).tag, one.tag);
});

test('a secret is never kept, however it is asked for', async () => {
  const s = server(), store = memory(), c = make(store);
  await c.read('https://a/api/settings/env', {}, s.ask); await c.read('https://a/api/settings/env', {}, s.ask); await settle();
  assert.deepEqual(s.asked, [null, null]); assert.equal(store.bodies.size, 0);
});

const views = [...app.matchAll(/^_liveView\('([\w-]+)',([\s\S]*?)\}\);$/gm)].map(m => ({name: m[1], spec: m[2]}));

test('every screen says how it stays current', () => {
  const block = app.slice(app.indexOf('const _LIVE_ELSEWHERE = {'), app.indexOf('};', app.indexOf('const _LIVE_ELSEWHERE = {')));
  const elsewhere = new Set([...block.matchAll(/(\w+): '/g)].map(m => m[1]));
  const sw = app.slice(app.search(/^(async )?function switchView\(/m)); const body = sw.slice(0, sw.indexOf('\n}\n'));
  const opened = new Set([...body.matchAll(/\bview === '([\w-]+)'/g)].map(m => m[1]));
  assert.ok(opened.size > 25, 'the list of screens was read: ' + opened.size);
  const known = new Set(views.map(v => v.name));
  // Names that switchView sends to another screen before it opens anything.
  const moved = new Set([...body.matchAll(/if \(view === '(\w+)'\) view = '/g)].map(m => m[1]));
  const silent = [...opened].filter(v => !moved.has(v) && !known.has(v) && !elsewhere.has(v));
  assert.deepEqual(silent, [], 'give each a _liveView, or say in _LIVE_ELSEWHERE what keeps it current');
  assert.deepEqual([...elsewhere].filter(v => known.has(v)), [], 'a screen is in one list');
});

test('a key a screen listens for is one the server says, and a timed screen names its reads', () => {
  const keys = new Set([...live.slice(live.indexOf('pub const KEYS'), live.indexOf('];', live.indexOf('pub const KEYS'))).matchAll(/"([\w-]+)"/g)].map(m => m[1]));
  assert.ok(keys.size > 10 && views.length > 20, `${keys.size} keys, ${views.length} views`);
  for (const v of views) {
    for (const k of (/keys: \[([^\]]*)\]/.exec(v.spec)?.[1] || '').matchAll(/'([\w-]+)'/g)) assert.ok(keys.has(k[1]), v.name + ' listens for ' + k[1]);
    if (/every:/.test(v.spec)) assert.match(v.spec, /reads: \(\) =>/, v.name);
    assert.ok(/keys:|every:|entities:/.test(v.spec), v.name + ' has something that refreshes it');
  }
});
