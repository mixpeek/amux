// A message sent while the SERVER is unreachable goes out on its own once the
// server answers again (Ethan, 2026-11-28 12:42: "make sure messages and
// anything that weren't sent, upon connection to server are automatically
// resent; go thru different invariants to confirm this").
//
// The browser stays online throughout: navigator.onLine is true and no
// `online` event fires. That is a server restart, a deploy, or a dropped
// tunnel, which lifecycle/offline-roundtrip.spec.ts (the browser's network
// switch) does not cover. The offline transport proxy drops every connection
// to the real private server while disconnected.
//
// Invariants, one per test:
//   1. delivered with no user action, promptly after the server is back
//   2. several queued messages each arrive once, in the order sent
//   3. a reload during the outage keeps them, and they go once the server is back
//   4. a message queued while the tab is hidden goes when the server is back,
//      without waiting for the tab to be shown
//   5. after a long outage (backoff near its cap) it goes when the server is back
import { test, expect } from './lifecycle/offline-fixtures';
import type { Page, APIRequestContext } from '@playwright/test';
import { boot, auth } from './lifecycle/evidence';

test.use({ serviceWorkers: 'allow' });

const PROMPT_MS = 15_000;

async function worker(page: Page, request: APIRequestContext, tag: string) {
  const headers = await auth(page);
  const name = `obx-${tag}-${Date.now()}`;
  expect((await request.post('/api/sessions', { headers, data: { name, dir: '/tmp' } })).status()).toBe(201);
  return { name, headers };
}

async function openComposer(page: Page, name: string) {
  // The page learns of the new worker from its sessions list; open it once it is there.
  await page.waitForFunction(n => {
    const list = (0, eval)('typeof sessions !== "undefined" ? sessions : []');
    if (list.some((s: any) => s.name === n)) return true;
    (0, eval)('typeof fetchSessions === "function" && fetchSessions()');
    return false;
  }, name, { timeout: 45_000, polling: 1000 });
  await page.evaluate(n => (window as any).openPeek(n), name);
  await expect(page.locator('#peek-cmd-input')).toBeVisible({ timeout: 15_000 });
}

async function sendText(page: Page, text: string) {
  await page.locator('#peek-cmd-input').fill(text);
  await page.locator('#peek-overlay .send-split-main').click();
  await expect(page.locator('#peek-cmd-input')).toHaveValue('');
}

const queued = (page: Page) => page.evaluate(() => JSON.parse(localStorage.getItem('amux_offline_queue') || '[]').length);

// The server keeps a send in two stores: its delivered history, and the
// steering queue (pending and delivered, by queue id). One message can sit in
// both, so each store is counted on its own and the larger count is the
// number of copies the server holds. 2 means a duplicate.
async function received(request: APIRequestContext, headers: Record<string, string>, name: string, texts: string[]) {
  const hist: string[] = [];
  const h = await request.get(`/api/history?session=${encodeURIComponent(name)}&limit=250`, { headers });
  if (h.ok()) for (const m of await h.json()) hist.push(String(m.text || ''));
  const steer = new Map<string, string>();
  for (const q of ['', '?history=1']) {
    const s = await request.get(`/api/sessions/${encodeURIComponent(name)}/steer${q}`, { headers });
    if (!s.ok()) continue;
    const body = await s.json();
    for (const m of (Array.isArray(body) ? body : body.queue || body.items || [])) {
      steer.set(String(m.id || m.queue_id || m.msg_id || JSON.stringify(m)), String(m.text || ''));
    }
  }
  const steerTexts = [...steer.values()];
  return texts.map(t => Math.max(hist.filter(x => x.includes(t)).length, steerTexts.filter(x => x.includes(t)).length));
}

async function serverUp(page: Page) {
  await expect.poll(() => page.evaluate(() => fetch('/health').then(r => r.ok, () => false)), { timeout: 15_000 }).toBe(true);
}

test('a message sent while the server is down goes out by itself, promptly, once it is back', async ({ page, request, offlineTransport }) => {
  test.setTimeout(120_000);
  await boot(page);
  const { name, headers } = await worker(page, request, 'auto');
  await openComposer(page, name);
  const text = `resend-auto ${name}`;
  offlineTransport.setConnected(false);
  try {
    await sendText(page, text);
    await expect.poll(() => queued(page), { timeout: 20_000 }).toBeGreaterThan(0);
    expect(await page.evaluate(() => navigator.onLine)).toBe(true);
  } finally { offlineTransport.setConnected(true); }
  const back = Date.now();
  await expect.poll(async () => (await received(request, headers, name, [text]))[0], { timeout: 90_000, intervals: [500, 1000] }).toBe(1);
  const took = Date.now() - back;
  expect(took, `resent ${took} ms after the server came back`).toBeLessThan(PROMPT_MS);
  await expect.poll(() => queued(page), { timeout: 10_000 }).toBe(0);
});

test('several messages queued in an outage each arrive once, in the order sent', async ({ page, request, offlineTransport }) => {
  test.setTimeout(150_000);
  await boot(page);
  const { name, headers } = await worker(page, request, 'order');
  await openComposer(page, name);
  const texts = [1, 2, 3].map(i => `resend-order-${i} ${name}`);
  offlineTransport.setConnected(false);
  try {
    for (const t of texts) await sendText(page, t);
    await expect.poll(() => queued(page), { timeout: 20_000 }).toBeGreaterThanOrEqual(3);
  } finally { offlineTransport.setConnected(true); }
  await expect.poll(async () => (await received(request, headers, name, texts)).every(n => n >= 1), { timeout: 90_000 }).toBe(true);
  // A few more seconds for a duplicate to show up, if one is coming.
  await page.waitForTimeout(5_000);
  expect(await received(request, headers, name, texts), 'each message exactly once').toEqual([1, 1, 1]);
  // Order by the store the sends went to: each store's own sequence, never a
  // mix of their clocks.
  const steerRows: any[] = [];
  for (const q of ['', '?history=1']) {
    const b = await (await request.get(`/api/sessions/${encodeURIComponent(name)}/steer${q}`, { headers })).json();
    for (const m of (Array.isArray(b) ? b : b.queue || b.items || [])) if (texts.some(t => String(m.text).includes(t))) steerRows.push(m);
  }
  const hist = (await (await request.get(`/api/history?session=${encodeURIComponent(name)}&limit=250`, { headers })).json())
    .filter((m: any) => texts.some(t => String(m.text).includes(t)));
  const rows = steerRows.length >= hist.length ? steerRows : hist;
  const key = (m: any) => Number(m.queued_at ?? m.ts ?? m.created_at ?? m.id ?? 0);
  const order = [...rows].sort((a, b) => key(a) - key(b)).map((m: any) => texts.findIndex(t => String(m.text).includes(t)));
  const detail = JSON.stringify(rows.map((m: any) => ({ t: String(m.text).slice(0, 16), id: m.id, k: key(m) })));
  expect([...new Set(order)], 'arrival order ' + detail).toEqual([0, 1, 2]);
});

test('a reload during the outage keeps the message, and it goes once the server is back', async ({ page, request, offlineTransport }) => {
  test.setTimeout(150_000);
  await boot(page);
  await expect.poll(() => page.evaluate(() => Boolean(navigator.serviceWorker.controller)), { timeout: 20_000 }).toBe(true);
  const { name, headers } = await worker(page, request, 'reload');
  await openComposer(page, name);
  const text = `resend-reload ${name}`;
  offlineTransport.setConnected(false);
  try {
    await sendText(page, text);
    await expect.poll(() => queued(page), { timeout: 20_000 }).toBeGreaterThan(0);
    await page.reload();
    await page.waitForFunction(() => typeof (window as any).apiCall === 'function', null, { timeout: 30_000 });
    expect(await queued(page), 'the outbox survives the reload').toBeGreaterThan(0);
  } finally { offlineTransport.setConnected(true); }
  await serverUp(page);
  const back = Date.now();
  await expect.poll(async () => (await received(request, headers, name, [text]))[0], { timeout: 90_000, intervals: [500, 1000] }).toBe(1);
  expect(Date.now() - back, 'resent promptly after a reload').toBeLessThan(PROMPT_MS);
});

test('a message queued while the tab is hidden goes when the server is back, without the tab being shown', async ({ page, request, offlineTransport }) => {
  test.setTimeout(120_000);
  await boot(page);
  const { name, headers } = await worker(page, request, 'hidden');
  await openComposer(page, name);
  const text = `resend-hidden ${name}`;
  offlineTransport.setConnected(false);
  try {
    await sendText(page, text);
    await expect.poll(() => queued(page), { timeout: 20_000 }).toBeGreaterThan(0);
    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
      document.dispatchEvent(new Event('visibilitychange'));
    });
  } finally { offlineTransport.setConnected(true); }
  const back = Date.now();
  await expect.poll(async () => (await received(request, headers, name, [text]))[0], { timeout: 90_000, intervals: [500, 1000] }).toBe(1);
  expect(Date.now() - back, 'resent while hidden').toBeLessThan(PROMPT_MS);
});

// A long outage lets the retry backoff grow toward its 60 s cap. The resend
// must follow the server coming back, not the next backoff tick.
test('after a long outage the message goes when the server is back, not at the next backoff tick', async ({ page, request, offlineTransport }) => {
  test.setTimeout(240_000);
  await boot(page);
  const { name, headers } = await worker(page, request, 'long');
  await openComposer(page, name);
  const text = `resend-long ${name}`;
  offlineTransport.setConnected(false);
  try {
    await sendText(page, text);
    await expect.poll(() => queued(page), { timeout: 20_000 }).toBeGreaterThan(0);
    await page.waitForTimeout(70_000);
  } finally { offlineTransport.setConnected(true); }
  const back = Date.now();
  await expect.poll(async () => (await received(request, headers, name, [text]))[0], { timeout: 120_000, intervals: [500, 1000] }).toBe(1);
  const took = Date.now() - back;
  expect(took, `resent ${took} ms after a 70 s outage ended`).toBeLessThan(PROMPT_MS);
});
