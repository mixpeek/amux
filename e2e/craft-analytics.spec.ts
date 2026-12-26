// The Analytics tab end to end (docs/design/analytics.md): a real page with the snippet
// sends events, and the owner sees them, builds a funnel, saves it to a dashboard and
// turns on a flag that the page then reads.
import http from 'node:http';
import { test, expect } from './fixtures';

async function open(page: any, section = '') {
  await page.goto('/');
  await page.evaluate((s: string) => { (window as any).switchView('analytics'); return (window as any)._analyticsEnter(s); }, section);
  // The tab names the page; its own content is a first project to make, or the sections.
  await expect(page.locator('#analytics-view .ck').getByRole('button', { name: /^(New project|Web)$/ })).toBeVisible();
}

test('a site sends events and the owner reads them, saves a funnel and flips a flag', async ({ page, browser }, info) => {
  test.setTimeout(120_000);
  await open(page);
  const p = await page.evaluate(async (n: string) => {
    const { project } = await (window as any).AmuxKit.call('/api/analytics', 'POST', { name: n, tz: 'UTC' });
    localStorage.setItem('amux_analytics_project', project.id);
    return project;
  }, 'Site ' + info.project.name + Date.now().toString(36));

  // A website on another origin, carrying the snippet. It is a real server on localhost:
  // Chromium refuses a call from a public page to a loopback address, so a routed
  // https://shop.example could never reach the server under test.
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, userAgent: 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' });
  const site = await ctx.newPage(), amux = new URL(page.url()).origin;
  const shop = http.createServer((_q, r) => { r.setHeader('content-type', 'text/html'); r.end(`<!doctype html><title>Shop</title><button id="buy" onclick="amux.capture('signed_up',{plan:'pro'})">Sign up</button><a href="/pricing">Pricing</a><script src="${amux}/pub/t/a.js" data-key="${p.key}"></script>`); });
  await new Promise<void>(r => shop.listen(0, '127.0.0.1', () => r()));
  const home = `http://localhost:${(shop.address() as any).port}`;
  const sent = () => site.waitForResponse(r => r.url().includes('/pub/t/batch/') && r.status() === 200);
  let got = sent(); await site.goto(home + '/?utm_campaign=launch'); await got;
  got = sent(); await site.click('#buy'); await got;
  got = sent(); await site.goto(home + '/pricing'); await got;

  await open(page);
  await expect(page.locator('.ck-stat', { hasText: 'Page views' }).locator('b')).toHaveText('2');
  await expect(page.locator('.ck-stat', { hasText: 'Visitors' }).locator('b')).toHaveText('1');
  await expect(page.locator('.ck-card', { hasText: 'Pages' }).last()).toContainText('/pricing');
  await expect(page.locator('.ck-chart')).toHaveCount(1);
  expect(await page.locator('.ck-chart').evaluate(c => { const r = c.getBoundingClientRect(); return [...c.querySelectorAll('.ck-tick')].filter(t => t.getBoundingClientRect().right > r.right + 1).map(t => t.textContent); }), 'no label is cut at the edge').toEqual([]);
  await page.screenshot({ path: info.outputPath('web.png'), fullPage: true });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);

  await open(page, 'insights');
  await page.getByRole('button', { name: 'New funnel' }).click();
  await page.getByLabel('Event 2').fill('signed_up');
  await page.getByLabel('Event 2').blur();
  await expect(page.locator('[data-answer]')).toContainText('2. signed_up');
  await expect(page.locator('[data-answer]')).toContainText('100.0% of the step before');
  await page.screenshot({ path: info.outputPath('funnel.png'), fullPage: true });
  await page.locator('#analytics-view .ck').getByLabel('Name', { exact: true }).fill('Sign-up funnel');
  await page.locator('#analytics-view .ck').getByRole('button', { name: 'Save' }).click();
  await expect(page.locator('#analytics-view')).toBeVisible();
  await expect.poll(() => page.evaluate(async (id: string) => (await (window as any).AmuxKit.call('/api/analytics/' + id + '/saved?kind=insight')).saved.length, p.id)).toBe(1);

  for (const kind of ['Trends', 'Retention', 'Paths', 'Stickiness', 'Lifecycle']) {
    await page.locator('.ck-tabs button', { hasText: kind }).click();
    await expect(page.locator('[data-answer]')).not.toHaveAttribute('aria-busy', 'true');
    await expect(page.locator('[data-answer] table, [data-answer] svg').first(), kind).toBeAttached();
  }

  await open(page, 'dashboards');
  await page.getByRole('button', { name: 'New dashboard' }).click();
  await page.locator('#modal-backdrop input').fill('Overview');
  await page.keyboard.press('Enter');
  await page.getByLabel('Add an insight').selectOption({ label: 'Sign-up funnel' });
  await expect(page.locator('[data-tile]')).toContainText('signed_up');

  await open(page, 'flags');
  await page.getByRole('button', { name: 'New flag' }).click();
  await page.locator('.ck-dialog [name=key]').fill('new-checkout');
  await page.locator('.ck-dialog').getByRole('button', { name: 'Save' }).click();
  const flag = page.locator('[data-flag="new-checkout"]');
  await expect(flag).toContainText('Off');
  expect(await site.evaluate(() => (window as any).amux.flag('new-checkout'))).toBe(false);
  await flag.locator('[role=switch]').click();
  await expect(flag).toContainText('100% of everyone');
  await site.reload();
  expect(await site.evaluate(() => (window as any).amux.flag('new-checkout'))).toBe(true);

  await open(page, 'activity');
  await page.locator('.ck-link', { hasText: 'signed_up' }).first().click();
  await expect(page.locator('.ck-dialog')).toContainText('pro');
  await page.keyboard.press('Escape');
  await open(page, 'sql');
  await expect(page.locator('.ck-table')).toContainText('signed_up');
  await ctx.close();
  shop.close();
});

test('a website is connected by its address, and is not confirmed until it carries the snippet', async ({ page }, info) => {
  await open(page, 'setup');
  // example.invalid is reserved: it never has an address, so nothing outside is asked.
  const site = `s${Date.now().toString(36)}-${info.project.name.toLowerCase().replace(/[^a-z0-9]/g, '')}.example.invalid`;
  const made = await page.evaluate(async (s: string) => (await (window as any).AmuxKit.call('/api/analytics/sites', 'POST', { site: 'https://' + s + '/shop', repo: 'acme/shop' })).project, site);
  expect([made.site, made.repo]).toEqual([site, 'acme/shop']);
  await page.evaluate((id: string) => { localStorage.setItem('amux_analytics_project', id); (window as any).AmuxAnalytics.pick(id); }, made.id);
  await open(page, 'setup');
  await expect(page.locator('#analytics-view .ck h2', { hasText: site })).toBeVisible();
  await page.getByRole('button', { name: 'Check my site' }).click();
  await expect(page.getByText('could not be checked')).toBeVisible();
  await expect(page.getByText('Not confirmed yet')).toBeVisible();
});
