import { test, expect } from './fixtures';
import * as http from 'http';

// The Apps tab is one list (docs/design/apps-redesign/1-apps-list.png; owner, 2026-12-15: "do the
// apps ux I still dont see it"): one empty state, apps waiting on you first, filter chips over one
// grid, and on a phone one row of actions that is never cut off.
test('Apps is one list: one empty state, waiting first, chips filter, one row on a phone', async ({ page }) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  // Whatever earlier specs left: the list must still be one grid.
  await page.goto('/#view=apps');
  await expect(page.getByRole('heading', { name: 'Apps', exact: true })).toBeVisible();
  await expect(page.locator('#apps-chips')).not.toBeEmpty();
  // At most one empty state for apps, whatever earlier specs left (files keep their own).
  expect(await page.locator('#apps-grid .pages-empty-box').count(), 'no empty box per kind of app').toBe(0);

  const srv = http.createServer((_q, r) => { r.setHeader('Content-Type', 'text/html'); r.end('<h1>one list</h1>'); });
  await new Promise<void>(res => srv.listen(0, '127.0.0.1', () => res()));
  const port = (srv.address() as any).port;
  const tag = 'onelist-' + Date.now();
  for (const kind of ['internal', 'app']) {
    const r = await page.request.post('/api/page-links', { headers: auth, data: { kind, port, title: `${kind} ${tag}` } });
    expect(r.status()).toBe(201);
  }
  await page.reload();   // the same #view=apps address would not reload the list
  const waiting = page.locator('#apps-grid .pub-pending', { hasText: tag });
  await expect(waiting).toHaveCount(2, { timeout: 15_000 });
  // Waiting on you comes first: its band is above every other card in the grid.
  const firstCard = await page.locator('#apps-grid [data-state]:not(.apps-hidden)').evaluateAll(els =>
    els.map(e => ({ y: e.getBoundingClientRect().top, wait: e.dataset.state === 'wait' })).sort((a, b) => a.y - b.y)[0]);
  expect(firstCard.wait, 'a card waiting on you is first').toBe(true);
  // The chips filter the one grid.
  await page.locator('#apps-chips [data-show="wait"]').click();
  await expect(page.locator('#apps-grid [data-state]:not(.apps-hidden)')).toHaveCount(await page.locator('#apps-grid [data-state="wait"]').count());
  // A chosen chip whose apps all go falls back to All rather than hiding everything (review F1).
  await page.evaluate(() => { (window as any).eval('_appsShow = "stopped"'); (window as any).eval('_appsChips()'); });
  if (await page.locator('#apps-grid [data-state="stopped"]').count() === 0) {
    await expect(page.locator('#apps-chips [data-show="all"]')).toHaveClass(/active/);
    await expect(page.locator('#apps-grid [data-state]:not(.apps-hidden)')).toHaveCount(await page.locator('#apps-grid [data-state]').count());
  }
  await page.locator('#apps-chips [data-show="all"]').click();
  // No red button on a card that is not waiting on you; Remove is in the ⋮ menu.
  await expect(page.locator('#apps-grid .pub-card:not(.pub-pending) .btn.danger')).toHaveCount(0);

  // A phone: the actions are one row, nothing cut off, nothing wider than the screen.
  await page.setViewportSize({ width: 375, height: 812 });
  await page.reload();
  await expect(page.locator('#apps-grid .pub-pending', { hasText: tag }).first()).toBeVisible();
  const row = await page.locator('.apps-actions').boundingBox();
  expect(row!.height, 'one row of actions').toBeLessThanOrEqual(56);
  for (const b of await page.locator('.apps-actions .btn').all()) {
    const clipped = await b.evaluate(e => e.scrollWidth > e.clientWidth + 1);
    expect(clipped, 'a label is not cut off').toBe(false);
    expect((await b.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(44);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways page').toBe(true);
  srv.close();
});
