import { test, expect } from './fixtures';
import * as http from 'http';

// Apps "Open ↗" in the Mac app (owner, 2026-12-15: "Open for apps doesnt work"). The app hands
// every new window to macOS unless it is an amux link, and a blank window opened first reached
// macOS as about:blank ("The application can't be opened. -50"). In the app the handoff link is
// fetched first and opened itself, so what opens is the app's own amux_t link, never a blank page.
test('Open on an app inside amux opens its own link in the Mac app, never a blank window', async ({ page }, info) => {
  // The Mac app is a desktop window; a phone-sized page takes the browser path (_boxUiMacApp).
  test.skip(info.project.name !== 'desktop', 'the Mac app is desktop only');
  const srv = http.createServer((_q, r) => { r.setHeader('Content-Type', 'text/html'); r.end('<h1>mac open</h1>'); });
  await new Promise<void>(res => srv.listen(0, '127.0.0.1', () => res()));
  const port = (srv.address() as any).port;
  // The Mac app: its window bridge exists, and every window.open is recorded instead of opened.
  await page.addInitScript(() => {
    (window as any).webkit = { messageHandlers: { amuxWindowLabel: { postMessage() {} } } };
    (window as any).__opened = [];
    window.open = ((u?: string) => { (window as any).__opened.push(String(u ?? '')); return null; }) as any;
  });
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  // Opening an app takes the owner's session cookie: sign this browser in.
  await page.goto('/?_token=' + encodeURIComponent(token));
  await page.waitForURL(/_fresh=1/, { timeout: 20000 });
  const tag = 'macopen-' + Date.now();
  const r = await page.request.post('/api/page-links', { headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
    data: { kind: 'internal', port, title: tag } });
  expect(r.status()).toBe(201);
  await page.goto('/#view=apps');
  await page.reload();
  const card = page.locator('#pub-internal .pub-card', { hasText: tag });
  // Added by the signed-in owner it is approved at once; approve it if it is waiting.
  const approve = card.getByRole('button', { name: 'Approve' });
  if (await approve.isVisible().catch(() => false)) await approve.click();
  await expect(page.locator('#pub-internal .pub-card:not(.pub-pending)', { hasText: tag })).toBeVisible({ timeout: 15000 });
  await page.locator('#pub-internal .pub-card:not(.pub-pending)', { hasText: tag }).click();
  await expect(page.locator('#pages-open')).toBeVisible();
  await page.locator('#pages-standalone').click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened.length), { timeout: 15000 }).toBeGreaterThan(0);
  const opened: string[] = await page.evaluate(() => (window as any).__opened);
  expect(opened.filter(u => u === '' || u.startsWith('about:')), 'no blank window').toEqual([]);
  expect(opened[0]).toMatch(/^https:\/\/[^/]+\/.*amux_t=/);
  srv.close();
});
