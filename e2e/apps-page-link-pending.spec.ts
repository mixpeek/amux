import { test, expect } from './fixtures';
import { cleanup } from './teardown';

// A public link to an HTML app (POST /api/page-links {kind:"page"}, public_links.rs) shows in Apps
// waiting on you, with Approve and Decline (an isolated worker, 2026-12-23: a worker's link to
// bsp-tenant-desk came back pending and never appeared, "All 12" beside 15 links, so it could not
// be approved). The Apps grid listed internal, app, endpoint and file links only.
test('a pending link to an HTML app is a card in Apps that can be approved', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `plink-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase().replace(/[^a-z0-9-]/g, '-');
  const created = await request.post('/api/pages', { headers: auth, data: { name, html: '<h1>tenant desk</h1>', worker: 'pages-e2e-none' } });
  expect(created.status(), await created.text()).toBe(201);
  let id = '';
  try {
    const r = await request.post('/api/page-links', { headers: auth, data: { kind: 'page', path: name, title: `Desk ${name}` } });
    expect(r.status(), await r.text()).toBe(201);
    id = (await r.json()).id;

    await page.goto('/#view=apps');
    const card = page.locator(`#apps-grid .pub-card[data-pub="${id}"]`);
    await expect(card).toBeVisible({ timeout: 15_000 });
    const listed = (await (await request.get('/api/page-links', { headers: auth })).json()).links;
    // A bearer-token request is a worker's, never a person's, so the link waits on the owner.
    expect(listed.find((l: any) => l.id === id).pending, 'a link a worker asked for is pending').toBe(true);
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
    // The confirm names what goes public.
    await expect(page.locator('#modal-btns')).toBeVisible();
    await expect(page.locator('body')).toContainText('Make the HTML app ' + name + ' public?');
    await page.locator('#modal-btns').getByRole('button', { name: 'Approve' }).click();
    // Public now, it is one card: the app's own, which says who can open it.
    const own = page.locator(`#apps-grid .pages-card[data-page="${name}"]`);
    await expect(own).toContainText('Anyone with the link', { timeout: 15_000 });
    await expect(own).toBeVisible();
    await expect(card).toHaveCount(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways page').toBe(true);
  } finally {
    // cleanup() runs its callback at once, so it belongs here, after the test body.
    if (id) await cleanup('remove fixture link', () => request.delete(`/api/page-links/${id}`, { headers: auth }), testInfo);
    await cleanup('trash fixture page', () => request.delete(`/api/pages/${name}`, { headers: auth }), testInfo);
  }
});
