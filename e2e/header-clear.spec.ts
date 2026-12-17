// The owner, MSG-155286: "I need to be able to clean up the header.
// Notifications, alerts, etc. so it's not always there. It gives users
// anxiety." Every alert has one clear control. Cleared means hidden until an
// item it was not about arrives: not on a count change, a redraw or a reload,
// and the same on every device. Nothing is answered by clearing.
import { test, expect, Page } from './fixtures';

const now = () => Math.floor(Date.now() / 1000);
type World = { sessions: any[]; needs: any[]; host: any; digest: any[]; pref: string; writes: any[]; other: string[] };
const limited = (name: string, reset: number) => ({ name, dir: '/tmp', running: true, status: 'rate_limited', rate_limited_until: reset, rate_limit_banner: true });
const ask = (id: string, since: number) => ({ key: 'card:' + id, kind: 'card', card: id, worker: 'hc-ask', status: 'needsyou', title: id,
  question: 'May I spend $5 on ' + id + '?', category: 'money', rank: 0, since, chips: [], ask_type: 'spend' });
function world(): World {
  return {
    sessions: [limited('hc-a', now() + 3600), limited('hc-b', now() + 3600),
      { name: 'hc-ask', dir: '/tmp', running: true, status: 'idle' },
      { name: 'hc-blind', dir: '/tmp', running: true, status: 'idle', telemetry: { health: 'missing', reason: 'no report' } }],
    needs: [ask('HC-1', now() - 600), ask('HC-2', now() - 500)],
    host: { measured: true, level: 'strained', reasons: ['load'], readings: {} },
    digest: [['HC-1', now() - 600], ['HC-2', now() - 500], ['HC-9', now() - 9000]],
    pref: '', writes: [], other: [],
  };
}
async function serve(page: Page, w: World) {
  await page.addInitScript(() => {
    (window as any).__badge = [];
    (navigator as any).setAppBadge = (n: number) => { (window as any).__badge.push(n); return Promise.resolve(); };
    (navigator as any).clearAppBadge = () => { (window as any).__badge.push(0); return Promise.resolve(); };
  });
  await page.route(/\/api\/sessions(\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: w.sessions }) : r.fallback());
  await page.route('**/api/needs-input', r => r.fulfill({ json: { measured: true, items: w.needs, snoozed: [] } }));
  await page.route('**/api/metrics/host/pressure', r => r.fulfill({ json: w.host }));
  await page.route('**/api/debug/needsyou-digest', r => r.fulfill({ json: { measured: true, n_considered: w.digest.length, asks: w.digest, by_lane: [] } }));
  await page.route(/\/api\/prefs(\?key=header_cleared.*)?$/, async r => {
    const q = r.request();
    if (q.method() === 'POST') {
      const b = q.postDataJSON();
      if (b.key !== 'header_cleared') return r.fallback();
      w.pref = b.value; w.writes.push(JSON.parse(b.value));
      return r.fulfill({ json: { ok: true } });
    }
    return q.url().includes('key=header_cleared') ? r.fulfill({ json: { key: 'header_cleared', value: w.pref || null } }) : r.fallback();
  });
  // Every write the page makes, other than diagnostics and prefs: none may
  // come from clearing.
  page.on('request', q => {
    const p = new URL(q.url()).pathname;
    if (q.method() !== 'GET' && p.startsWith('/api/') && !/^\/api\/(client-debug|prefs|events|track|metrics|product|presence)/.test(p)) w.other.push(q.method() + ' ' + p);
  });
}
async function boot(page: Page, w: World) {
  await page.goto('/');
  await page.waitForFunction(n => typeof (window as any)._hdrClear === 'function' && (0, eval)('sessions').length === n
    && (0, eval)('_niQueue') && (0, eval)('_needsYouData'), w.sessions.length);
  await page.evaluate(() => (window as any).refreshHostPressure());
}
const redraw = (page: Page) => page.evaluate(async () => {
  const x = window as any;
  await x.fetchSessions(); await x._niFetch(); await x._needsYouFetch(); await x.refreshHostPressure();
  x.render(); x.updateRateLimitPill(); x.updateNeedsInputPill(); x.updateTelemetryPill();
});
const PILL: Record<string, string> = { limit: '#rate-limit-pill', need: '#needs-input-pill', status: '#telemetry-pill', host: '#host-pressure-pill' };
const up = (page: Page) => page.evaluate(p => Object.entries(p).filter(([, s]) => (document.querySelector(s) as HTMLElement).getClientRects().length).map(([k]) => k), PILL);
const count = (page: Page, id: string) => page.evaluate(s => document.querySelector(s)!.textContent, id);
const bell = (page: Page) => page.evaluate(() => { const b = document.getElementById('notif-badge')!; return b.style.display === 'none' ? 0 : Number(b.textContent); });
const appBadge = (page: Page) => page.evaluate(() => (window as any).__badge.at(-1));

test('each alert clears on its own, and comes back only for something new', async ({ page }, info) => {
  const w = world();
  await serve(page, w); await boot(page, w);
  await expect.poll(() => up(page)).toEqual(['limit', 'need', 'status', 'host']);
  expect(await appBadge(page)).toBe(2);
  const size = page.viewportSize()!;
  await page.screenshot({ path: info.outputPath('header-alerts.png'), clip: { x: 0, y: 0, width: size.width, height: 200 } });
  const height = await page.locator('.header-row').evaluate(e => e.getBoundingClientRect().height);
  w.other = [];

  for (const [i, kind] of ['limit', 'need', 'status', 'host'].entries()) {
    const x = page.locator(`.hdr-alert[data-alert="${kind}"] .hdr-clear`);
    await x.scrollIntoViewIfNeeded();
    const b = (await x.boundingBox())!;
    expect(b.height).toBeGreaterThanOrEqual(44);
    if (info.project.name === 'ios-safari' || size.width <= 600) expect(b.width).toBeGreaterThanOrEqual(44);
    // Mouse or finger for two, the keyboard for two.
    if (i % 2) { await x.focus(); await page.keyboard.press('Enter'); } else await x.click();
    await expect.poll(() => up(page)).toEqual(['limit', 'need', 'status', 'host'].slice(i + 1));
    if (i % 2) expect(await page.evaluate(() => document.activeElement?.id), 'focus stays in the header').toBe('notif-btn');
  }
  expect(await page.evaluate(() => !!document.querySelector('#modal-backdrop.open, .modal-overlay.active')), 'clearing opens nothing').toBe(false);
  expect(w.other, 'clearing writes nothing but the cleared list').toEqual([]);
  expect(await appBadge(page), 'the app icon agrees').toBe(0);
  await expect.poll(() => JSON.stringify(w.writes.at(-1))).toContain('host:strained');

  // A redraw, a smaller count and a reload are nothing new.
  await redraw(page);
  expect(await up(page)).toEqual([]);
  w.sessions = w.sessions.filter(s => s.name !== 'hc-b'); w.needs = w.needs.slice(0, 1);
  await redraw(page);
  expect(await up(page)).toEqual([]);
  await page.evaluate(() => localStorage.removeItem('amux_header_cleared'));   // only the server's copy
  await page.reload(); await boot(page, w);
  await redraw(page);
  await expect.poll(() => up(page)).toEqual([]);
  expect(await appBadge(page)).toBe(0);

  // New: another limited worker, another ask, a worse host, another blind worker. Each counts only itself.
  w.sessions.push(limited('hc-new', now() + 3600), { name: 'hc-blind2', dir: '/tmp', running: true, status: 'idle', telemetry: { health: 'degraded', reason: 'x' } });
  w.needs.push(ask('HC-3', now() + 1)); w.host = { ...w.host, level: 'critical' };
  await redraw(page);
  await expect.poll(() => up(page)).toEqual(['limit', 'need', 'status', 'host']);
  expect(await count(page, '#rate-limit-pill-count')).toBe('1');
  expect(await count(page, '#needs-input-pill-count')).toBe('1');
  expect(await count(page, '#telemetry-pill-count')).toBe('1');
  expect(await appBadge(page)).toBe(1);
  // The same worker limited again later, and the same card asked again, are new too.
  await page.evaluate(() => (window as any)._hdrClear(['limit', 'need', 'status', 'host']));
  await expect.poll(() => up(page)).toEqual([]);
  w.sessions = w.sessions.map(s => s.name === 'hc-a' ? limited('hc-a', now() + 6 * 3600) : s);
  w.needs = w.needs.map(n => n.card === 'HC-1' ? ask('HC-1', now() + 60) : n);
  await redraw(page);
  await expect.poll(() => up(page)).toEqual(['limit', 'need']);

  expect(await page.locator('.header-row').evaluate(e => e.getBoundingClientRect().height)).toBeLessThanOrEqual(height);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
});

test('Clear all empties the header on every device, and everything stays reachable', async ({ page, context }, info) => {
  const w = world();
  await serve(page, w); await boot(page, w);
  await page.evaluate(() => (window as any)._notifPush('x', 'hc finished', 'done', 'hc-a', '', 'finished'));
  await expect.poll(() => bell(page)).toBe(4);   // three asks and one notice
  const phone = await context.newPage();
  await serve(phone, w); await boot(phone, w);
  await expect.poll(() => up(phone)).toEqual(['limit', 'need', 'status', 'host']);

  await page.bringToFront();
  await page.locator('#notif-btn').click();
  const all = page.locator('#notif-panel').getByRole('button', { name: 'Clear all' });
  await expect(all).toBeVisible();
  if (page.viewportSize()!.width <= 600) expect((await all.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await page.screenshot({ path: info.outputPath('panel-before.png') });
  w.other = [];
  await all.click();
  await expect.poll(() => up(page)).toEqual([]);
  expect(await bell(page)).toBe(0);
  expect(await appBadge(page)).toBe(0);
  expect(w.other).toEqual([]);
  await expect(page.locator('#notif-panel-list')).toContainText('No notifications yet');
  await page.screenshot({ path: info.outputPath('panel-after.png') });
  // Still listed, and each row opens its own view with every item in it.
  await expect(page.locator('#header-alert-list [data-alert-row]')).toHaveCount(4);
  await expect(page.locator('[data-alert-row="need"]')).toContainText('2 items need your input');
  await page.locator('[data-alert-row="need"]').click();
  await expect(page.locator('#ni-overlay')).toBeVisible();
  await expect(page.locator('#ni-counter')).toContainText('2');
  await page.evaluate(() => (window as any).closeNeedsInput());

  // The other device catches up from the server.
  await phone.evaluate(() => (0, eval)("_liveViews['header-cleared']").load());
  await expect.poll(() => up(phone)).toEqual([]);
  expect(await bell(phone)).toBe(0);
  // One new ask: the bell says one, on both.
  w.digest.push(['HC-10', now() + 1]);
  for (const p of [page, phone]) { await p.evaluate(() => (window as any)._needsYouFetch()); expect(await bell(p)).toBe(1); }
  await phone.close();
});

test('a condition with no start time is new again only after it stayed away', async ({ page }) => {
  const w = world();
  await serve(page, w); await boot(page, w);
  await expect.poll(() => up(page)).toContain('host');
  await page.evaluate(() => (window as any)._hdrClear(['host']));
  // Real minutes are ten too many: move the page's clock between reads.
  await page.evaluate(() => { const real = Date.now.bind(Date); (window as any).__skew = 0; Date.now = () => real() + (window as any).__skew; });
  const at = async (level: string, minutes: number) => {
    for (let i = 0; i < minutes; i++) {
      w.host = { ...w.host, level };
      await page.evaluate(async () => { (window as any).__skew += 60_000; await (window as any).refreshHostPressure(); });
    }
  };
  await at('ok', 3); await at('strained', 1);
  expect(await up(page), 'a host hovering at the line stays cleared').not.toContain('host');
  await at('ok', 12); await at('strained', 1);
  expect(await up(page), 'back after ten quiet minutes').toContain('host');
});

test('a clear the server refuses still holds here, says so in the logs, and is sent again', async ({ page }) => {
  const w = world();
  await serve(page, w); await boot(page, w);
  let down = true;
  await page.route(/\/api\/prefs$/, r => down && r.request().method() === 'POST' && r.request().postDataJSON().key === 'header_cleared'
    ? r.fulfill({ status: 503, json: { error: 'busy' } }) : r.fallback());
  const beacon = page.waitForRequest(r => r.url().endsWith('/api/client-debug') && r.postDataJSON()?.verdict === 'header_cleared_unsaved');
  await page.evaluate(() => { (window as any)._hdrClear(['limit']); });
  expect((await beacon).postDataJSON().n_considered).toBe(2);
  await redraw(page);
  expect(await up(page)).not.toContain('limit');
  expect(w.writes).toEqual([]);
  down = false;
  await page.evaluate(() => { (window as any)._hdrClear(['need']); });
  await expect.poll(() => Object.keys(w.writes.at(-1) || {}).sort()).toEqual(['limit:hc-a', 'limit:hc-b', 'need:card:HC-1', 'need:card:HC-2']);
});
