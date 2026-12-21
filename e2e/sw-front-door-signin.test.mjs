// Runs the real sw.js fetch handler for `/`. Behind a sign-in proxy
// (Cloudflare Access) an expired sign-in answers `/` with a redirect to the
// proxy's login site. Followed inside the worker's fetch it failed as a
// cross-origin error, so the installed Android app kept opening its saved copy
// with nothing behind it and never showed a login (2026-12-15). The worker now
// fetches with redirect:'manual' and tells the open windows to sign in.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const src = fs.readFileSync(new URL('../crates/amux-dashboard/static/sw.js', import.meta.url), 'utf8');
const SAVED = { saved: true };
const REDIRECT = { type: 'opaqueredirect', ok: false, status: 0 };
// Unstamped source: this worker's version is the placeholder itself.
const shell = ver => '<html><script src="/app.js?v=' + ver + '"></script></html>';
const answer = html => ({ type: 'basic', ok: true, status: 200, clone() { return this; }, text: async () => html });
const FRESH = answer(shell('__AMUX_ASSET_VER__'));

// Node's Request needs an absolute URL; the worker builds `new Request('/')`.
class ShellRequest { constructor(url, init = {}) { this.url = url; Object.assign(this, init); } }

function worker({ cached, net }) {
  const on = {}, posted = [], asked = [], put = [], updates = [];
  const store = { match: async () => cached, put: (k, v) => { put.push(v); } };
  // Finding the windows takes a real turn of the event loop in a browser.
  const clients = { matchAll: () => new Promise(res => setTimeout(() => res([{ postMessage: m => posted.push(m) }]), 5)) };
  const fetch = async (req, opts) => { asked.push({ url: typeof req === 'string' ? req : req.url, opts }); return net(req, opts); };
  vm.runInNewContext(src, {
    self: { addEventListener: (t, f) => { on[t] = f; }, location: { origin: 'https://x' },
      registration: { update: async () => { updates.push(1); } } },
    caches: { open: async () => store }, clients, fetch, URL, Request: ShellRequest, Response, console, setTimeout, AbortSignal,
  });
  return {
    posted, asked, put, updates,
    async message(data) {
      const waits = [];
      on.message({ data, waitUntil: p => waits.push(p) });
      await Promise.all(waits);
    },
    async load(mode = 'navigate', url = 'https://x/') {
      let answer; const waits = [];
      on.fetch({
        request: { method: 'GET', url, mode },
        respondWith: p => { answer = p; }, waitUntil: p => waits.push(p), resultingClientId: 'new-window',
      });
      const r = await answer;
      // Only what the worker hands to waitUntil may be awaited: a browser can
      // stop the worker once those settle, so a message posted later is lost.
      await Promise.all(waits);
      return r;
    },
  };
}

test('a redirect of `/` asks the open windows to sign in and keeps the saved shell', async () => {
  const w = worker({ cached: SAVED, net: async () => REDIRECT });
  assert.equal(await w.load(), SAVED, 'the saved copy still opens at once');
  assert.equal(w.asked[0].opts.redirect, 'manual', 'the redirect reaches the worker instead of failing cross-origin');
  assert.deepEqual(w.posted.map(m => m.type), ['amux-signin-required']);
  assert.deepEqual(w.put, [], 'the redirect is never saved as the shell');
});

test('a normal answer refreshes the saved shell and asks for nothing', async () => {
  const w = worker({ cached: SAVED, net: async () => FRESH });
  assert.equal(await w.load(), SAVED);
  assert.equal(w.put.length, 1);
  assert.equal(await w.put[0].text(), shell('__AMUX_ASSET_VER__'));
  assert.deepEqual(w.posted, []);
  assert.deepEqual(w.updates, []);
});

// MSG-159203: during a deploy the old worker fetched the NEW shell and kept it
// in the OLD cache, pairing a page with a worker from another version.
test('a shell from another version is not saved; the worker asks for its update', async () => {
  const w = worker({ cached: SAVED, net: async req => (typeof req === 'string' ? { ok: true } : answer(shell('newer123'))) });
  assert.equal(await w.load(), SAVED);
  assert.deepEqual(w.put, [], 'the other version is not stored under this cache');
  assert.equal(w.updates.length, 1, 'registration.update() was called');
  const beacon = w.asked.find(a => a.url === '/api/client-debug');
  assert.ok(beacon, 'the mismatch is beaconed');
  assert.match(beacon.opts.body, /sw_shell_version_mismatch/);
});

test('a page-posted shell (CACHE_HTML) is kept only when its version matches', async () => {
  const w = worker({ cached: SAVED, net: async () => ({ ok: true }) });
  await w.message({ type: 'CACHE_HTML', html: shell('newer123') });
  assert.deepEqual(w.put, []);
  assert.equal(w.updates.length, 1);
  await w.message({ type: 'CACHE_HTML', html: shell('__AMUX_ASSET_VER__') });
  assert.equal(w.put.length, 1);
});

test('with nothing saved, the app goes to the login page instead of "Offline"', async () => {
  const LOGIN = { login: true };
  const w = worker({ cached: undefined, net: async (req, opts) => (opts && opts.redirect === 'manual' ? REDIRECT : LOGIN) });
  assert.equal(await w.load('navigate'), LOGIN, 'the navigation takes the redirect itself');
  assert.equal(w.asked.length, 2);
});

test('a sign-in load is the browser\'s own: the worker does not answer it', async () => {
  const w = worker({ cached: SAVED, net: async () => REDIRECT });
  for (const q of ['_fresh=signin', '_fresh=proxy', '_token=x']) assert.equal(await w.load('navigate', 'https://x/?' + q), undefined, q);
  assert.deepEqual(w.asked, [], 'nothing was fetched from the worker');
});
