// Client robustness when the server or the page itself fails (MSG-159203:
// "make sure offline sync / local cache everything is robust client").
//
// One test per gap:
//   1. a queued send larger than 16KB is written to localStorage at once,
//      not deferred up to 5 min by the write throttle
//   2. at startup, a queued item that only IndexedDB holds is merged into a
//      localStorage queue that already holds other items; a settled id is not
//      brought back
//   3. a sessions read that never gets an answer is abandoned, so a later
//      refresh makes a new request instead of joining the hung one
//   4. in polling mode, a server that stops answering reads Offline
import { test, expect, allowUnusedRoute } from './fixtures';

const item = (id: string, worker: string, text: string, ts: number) => ({
  id, url: `/api/sessions/${worker}/send`, timestamp: ts, state: 'pending',
  options: { method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ text, msg_id: `msg-${id}` }) },
});

test('a large queued send is written to localStorage at once', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._lsWrites === 'object');
  const res = await page.evaluate(() => {
    const big = (n: number) => JSON.stringify([{ id: 'big-' + n, url: '/api/sessions/none/send', timestamp: Date.now(),
      state: 'blocked', options: { method: 'POST', body: 'x'.repeat(20000) } }]);
    // Two writes inside the throttle window: the second used to be held in
    // memory and only reach storage on pagehide.
    localStorage.setItem('amux_offline_queue', big(1));
    localStorage.setItem('amux_offline_queue', big(2));
    // Named property access reads the stored bytes, bypassing the patched getItem.
    const stored = (localStorage as any)['amux_offline_queue'] as string;
    localStorage.setItem('amux_offline_queue', '[]');
    return stored.includes('big-2');
  });
  expect(res, 'the second >16KB queue write is in storage, not deferred').toBe(true);
});

test('startup merges a queue item only IndexedDB holds into a non-empty localStorage queue', async ({ page }, info) => {
  const worker = `idb-merge-${info.project.name}`;
  const sendRe = new RegExp(`/api/sessions/${worker}/send`);
  // Hold delivery so the merged queue stays readable.
  await page.route(sendRe, () => new Promise(() => {}));
  // The startup replay waits 4s, so the assertions usually finish first.
  allowUnusedRoute(page, sendRe);
  const warns: string[] = [];
  page.on('console', m => { if (m.text().includes('[outbox] recovered')) warns.push(m.text()); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (0, eval)('_idb') === 'object');
  const now = Date.now();
  const a = item('e2e-ls-and-idb', worker, 'in both stores', now - 3000);
  const b = item('e2e-idb-only', worker, 'only IndexedDB kept this', now - 2000);
  const c = item('e2e-idb-settled', worker, 'already delivered', now - 1000);
  await page.evaluate(async ({ a, b, c }) => {
    const idb = (0, eval)('_idb');
    await idb.set('offline_queue', [a, b, c]);
    localStorage.setItem('amux_offline_queue', JSON.stringify([a]));
    localStorage.setItem('amux_outbox_settled', JSON.stringify([c.id]));
  }, { a, b, c });
  await page.reload();
  await page.waitForFunction(id => JSON.parse(localStorage.getItem('amux_offline_queue') || '[]')
    .some((e: any) => e.id === id), b.id, { timeout: 15_000 });
  const ids = await page.evaluate(() => JSON.parse(localStorage.getItem('amux_offline_queue') || '[]').map((e: any) => e.id));
  expect(ids, 'the localStorage item is kept').toContain(a.id);
  expect(ids, 'the IndexedDB-only item is restored').toContain(b.id);
  expect(ids, 'a settled id is not resurrected').not.toContain(c.id);
  expect(ids.filter((id: string) => id === a.id).length, 'no duplicate').toBe(1);
  expect(warns.length, 'the recovery is logged').toBeGreaterThan(0);
  await page.evaluate(() => { localStorage.setItem('amux_offline_queue', '[]'); return (0, eval)('_idb').set('offline_queue', []); });
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});

test('a hung sessions read is abandoned and a later refresh makes a new request', async ({ page }) => {
  test.setTimeout(60_000);
  await page.addInitScript(() => localStorage.setItem('amux_read_timeout_ms', '3000'));
  await page.goto('/');
  await page.waitForFunction(() => (0, eval)('typeof fetchSessions === "function" && sessions.length >= 0'));
  await page.waitForLoadState('networkidle');
  let hung = 0, served = 0;
  await page.route(/\/api\/sessions(\?|$)/, async route => {
    if (route.request().method() !== 'GET') return route.continue();
    if (!hung) { hung++; return new Promise(() => {}); }
    served++;
    return route.continue();
  });
  await page.evaluate(() => { (0, eval)('fetchSessions()'); });
  await expect.poll(() => hung, { timeout: 10_000 }).toBe(1);
  // Keep asking. Each call joins the in-flight read; once the hung one is
  // abandoned, the next call starts a fresh request that the server answers.
  await expect.poll(async () => {
    await page.evaluate(() => { (0, eval)('fetchSessions()'); });
    return served;
  }, { timeout: 20_000, intervals: [1000] }).toBeGreaterThan(0);
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});

test('polling mode with a server that stops answering reads Offline', async ({ page }) => {
  test.setTimeout(120_000);
  // Reads never time out here, so only the no-contact watchdog can say Offline.
  await page.addInitScript(() => localStorage.setItem('amux_read_timeout_ms', '600000'));
  await page.goto('/');
  const indicator = page.locator('#conn-status').first();
  await expect(indicator).toHaveText(/Live|Polling/, { timeout: 20_000 });
  await page.evaluate(() => (0, eval)('_liveSSE = false; enablePollingFallback(); _sseRetryFromPollAt = Date.now() + 3600000;'));
  await page.waitForLoadState('networkidle');
  let released = false;
  await page.route('**/api/**', async () => {
    await new Promise<void>(resolve => {
      const tick = setInterval(() => { if (released) { clearInterval(tick); resolve(); } }, 250);
    });
  });
  expect(await page.evaluate(() => (0, eval)('_sseFallback && _pollTimer != null'))).toBe(true);
  await expect(indicator, 'a silent server reads Offline in polling mode').toHaveText(/Offline|pending/, { timeout: 60_000 });
  expect(await page.evaluate(() => (0, eval)('_sseFallback')), 'still polling, so the watchdog ran in polling mode').toBe(true);
  released = true;
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});
