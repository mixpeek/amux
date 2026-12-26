import { test, expect } from './fixtures';

// MSG-167579: a Home Work item opened right after it started showed "(unknown)"
// in the peek folder bar. openPeek read the folder only from the page's sessions
// list, once, and that list did not have the worker yet. The bar now reads a
// loading label, fills from GET /api/sessions/<name>, and also from the next
// sessions refresh.
const BASE = [{ name: 'already-here', running: true, status: 'idle', dir: '/tmp' }];
const DIR = '/Users/test/.amux/work/just-made';
const LATE = { name: 'just-made', running: true, status: 'idle', dir: DIR };

async function boot(page: any, list: () => any[]) {
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: list() }));
  await page.goto('/#view=sessions');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any).fetchSessions === 'function');
  await expect(page.locator('.card[data-session="already-here"]')).toBeVisible({ timeout: 15_000 });
}

test('a peek opened before the worker reaches the list fills its folder from the worker', async ({ page }) => {
  await boot(page, () => BASE);
  let release = () => {};
  const held = new Promise<void>(r => { release = r; });
  await page.context().route(/\/api\/sessions\/just-made(?:\?.*)?$/, async (r: any) => { await held; await r.fulfill({ json: LATE }); });
  await page.evaluate(() => (window as any).openPeek('just-made'));
  const bar = page.locator('#peek-dir-text');
  await expect(bar).toHaveText('Finding folder\u2026');
  await expect(bar).not.toHaveText('(unknown)');
  release();
  await expect(bar).toHaveText(DIR, { timeout: 5_000 });
  await expect(bar).toHaveAttribute('data-state', 'known');
});

test('a peek whose worker read failed takes its folder from the next sessions refresh', async ({ page }) => {
  let list: any[] = BASE;
  await boot(page, () => list);
  await page.context().route(/\/api\/sessions\/just-made(?:\?.*)?$/, (r: any) => r.fulfill({ status: 503, body: 'down' }));
  await page.evaluate(() => (window as any).openPeek('just-made'));
  const bar = page.locator('#peek-dir-text');
  await expect(bar).toHaveText('Folder not read yet', { timeout: 5_000 });
  list = [...BASE, LATE];
  await page.evaluate(() => (window as any).fetchSessions());
  await expect(bar).toHaveText(DIR, { timeout: 5_000 });
});

test('a late folder answer does not land in a different open worker', async ({ page }) => {
  await boot(page, () => BASE);
  let release = () => {};
  const held = new Promise<void>(r => { release = r; });
  await page.context().route(/\/api\/sessions\/just-made(?:\?.*)?$/, async (r: any) => { await held; await r.fulfill({ json: LATE }); });
  await page.evaluate(() => (window as any).openPeek('just-made'));
  await expect(page.locator('#peek-dir-text')).toHaveText('Finding folder\u2026');
  await page.evaluate(() => (window as any).openPeek('already-here'));
  await expect(page.locator('#peek-dir-text')).toHaveText('/tmp');
  release();
  await page.waitForTimeout(500);
  await expect(page.locator('#peek-dir-text')).toHaveText('/tmp');
});
