import { test, expect } from './fixtures';
import { cleanup } from './teardown';

// A public link to an HTML app (POST /api/page-links {kind:"page"}, public_links.rs) shows in Apps
// waiting on you, with Approve and Decline (black-spruce, 2026-12-23: a worker's link to
// bsp-tenant-desk came back pending and never appeared, "All 12" beside 15 links, so it could not
// be approved). The Apps grid listed internal, app, endpoint and file links only.
test('a pending link to an HTML app is a card in Apps that can be approved', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `plink-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase().replace(/[^a-z0-9-]/g, '-');
  const created = await request.post('/api/pages', { headers: auth, data: { name, html: '<h1>tenant desk</h1>', worker: 'pages-e2e-none' } });
  expect(created.status(), await created.text()).toBe(201);
  await cleanup('trash fixture page', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  const r = await request.post('/api/page-links', { headers: auth, data: { kind: 'page', path: name, title: `Desk ${name}` } });
  expect(r.status(), await r.text()).toBe(201);
  const link = await r.json();
  const id = link.id;
  await cleanup('remove fixture link', () => request.delete(`/api/page-links/${id}`, { headers: auth }));

  await page.goto('/#view=apps');
  const card = page.locator(`#apps-grid .pub-card[data-pub="${id}"]`);
  await expect(card).toBeVisible({ timeout: 15_000 });
  const listed = (await (await request.get('/api/page-links', { headers: auth })).json()).links;
  const isPending = listed.find((l: any) => l.id === id).pending;
  if (isPending) {
    await expect(card).toHaveAttribute('data-state', 'wait');
    await expect(card.getByRole('button', { name: 'Approve' })).toBeVisible();
    await expect(card).toContainText('HTML app ' + name);
    // The All chip counts it: one card per app link the grid draws.
    const n = await page.locator('#apps-chips [data-show="all"] .apps-chip-n').textContent();
    expect(Number(n)).toBe(await page.locator('#apps-grid [data-state]').count());
    // The approve link a worker hands over opens on this card.
    await page.goto('/#view=apps&open=' + id);
    await expect(card).toBeVisible();
    await card.getByRole('button', { name: 'Approve' }).click();
    const ok = page.locator('.modal-overlay .btn.primary').last();
    if (await ok.isVisible().catch(() => false)) await ok.click();
    await expect(page.locator(`#apps-grid .pub-card[data-pub="${id}"]:not(.pub-pending)`)).toBeVisible({ timeout: 15_000 });
  }
  await expect(card).toContainText(name);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways page').toBe(true);
});
