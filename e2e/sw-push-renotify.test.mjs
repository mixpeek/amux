// Runs the real sw.js push handler. A push may replace a notification quietly
// only when it repeats the same met goal; tags like "urgent" and "goal-stall"
// are shared by separate events and each must alert (land gate F1, 2026-11-28).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const src = fs.readFileSync(new URL('../crates/amux-dashboard/static/sw.js', import.meta.url), 'utf8');

function worker(fetchImpl = async () => {}) {
  const on = {}, shown = [], calls = [];
  const self = {
    addEventListener: (t, f) => { on[t] = f; }, location: { origin: 'https://x' },
    registration: {
      getNotifications: async ({ tag }) => shown.filter(n => n.tag === tag),
      showNotification: async (title, o) => { calls.push(o); shown.push({ tag: o.tag, body: o.body }); },
    },
  };
  vm.runInNewContext(src, { self, caches: {}, clients: {}, fetch: fetchImpl, URL, console, setTimeout, AbortSignal });
  return { calls, shown, push: async d => { let p; on.push({ data: { json: () => d }, waitUntil: x => { p = x; } }); await p; return calls.at(-1).renotify; } };
}

test('separate events sharing a tag each alert', async () => {
  for (const tag of ['urgent', 'goal-stall', 'needs-input-auto', undefined]) {
    const w = worker();
    assert.equal(await w.push({ tag, body: 'same' }), true);
    assert.equal(await w.push({ tag, body: 'same' }), true, String(tag));
  }
});

test('the same met goal is replaced quietly and still shown; the next goal alerts', async () => {
  const w = worker();
  const long = 'g'.repeat(300);   // the page shows it whole, the server sends 180 chars
  assert.equal(await w.push({ tag: 'goal-met:w1', body: long }), true);
  assert.equal(await w.push({ tag: 'goal-met:w1', body: long.slice(0, 180) }), false);
  assert.equal(w.calls.length, 2);
  assert.equal(await w.push({ tag: 'goal-met:w1', body: 'another goal' }), true);
  assert.equal(await w.push({ tag: 'goal-met:w2', body: long }), true);
});

// A push carries only a token; the text comes over TLS (push/mod.rs), because
// the push's own P-256 encryption could be read by a quantum computer later.
test('a token push shows the notification fetched with that token, once', async () => {
  const asked = [];
  const w = worker(async url => { asked.push(url); return { ok: true, json: async () => ({ title: 'w1 finished its goal', body: 'all checks pass', tag: 'goal-met:w1', url: '/#peek=w1' }) }; });
  await w.push({ v: 2, id: 'abc123' });
  assert.deepEqual(asked, ['/api/share/push/abc123']);
  assert.equal(w.shown.at(-1).body, 'all checks pass');
  assert.equal(w.shown.at(-1).tag, 'goal-met:w1');
});

test('when the token fetch fails, a generic notification still shows', async () => {
  for (const f of [async () => ({ ok: false, status: 404 }), async () => { throw new Error('offline'); }]) {
    const w = worker(f);
    await w.push({ v: 2, id: 'gone' });
    assert.equal(w.calls.length, 1, 'an alert is never lost');
    assert.match(w.shown.at(-1).body, /Open amux/);
  }
});

test('a push the server could not mint a token for shows the generic notification without a fetch', async () => {
  const asked = [];
  const w = worker(async url => { asked.push(url); return { ok: false, status: 404 }; });
  await w.push({ v: 2, id: '' });
  assert.deepEqual(asked, []);
  assert.equal(w.calls.length, 1);
  assert.match(w.shown.at(-1).body, /Open amux/);
});
