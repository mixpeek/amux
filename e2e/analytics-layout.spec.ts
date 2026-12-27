// The Analytics tab laid out like PostHog (the owner, 2026-12-26): a side menu, a title row on
// every section, headline numbers against the period before, and tables you can search and open.
import { test, expect as base } from './fixtures';

const expect = base.configure({ timeout: 15_000 });

test('analytics reads like PostHog: menu, comparison, tiles, tables and the insight editor', async ({ page }, info) => {
  test.setTimeout(180_000);
  const phone = page.viewportSize()!.width < 600, shot = (n: string) => page.screenshot({ path: info.outputPath(n + '.png') });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._analyticsEnter === 'function');
  await page.evaluate(() => { (window as any).switchView('analytics'); return (window as any)._analyticsEnter(''); });
  await expect(page.locator('#analytics-view .ck h1')).toHaveText('Analytics');
  // Two weeks of visits, twice as many in the second week.
  const made = await page.evaluate(async (name: string) => {
    const { project: p } = await (window as any).AmuxKit.call('/api/analytics', 'POST', { name, tz: 'UTC' });
    const batch: any[] = [], pages = ['/', '/pricing', '/docs', '/blog/launch'], from = ['google.com', '$direct', 'news.ycombinator.com'], now = Date.now();
    for (let d = 13; d >= 0; d--) for (let i = 0; i < (d < 7 ? 12 : 6); i++) {
      const who = 'v' + d + '-' + i, props = { $session_id: 's' + who, $pathname: pages[i % 4], $current_url: 'https://shop.example' + pages[i % 4], $referring_domain: from[i % 3], $device_type: i % 3 ? 'Desktop' : 'Mobile', $browser: i % 2 ? 'Chrome' : 'Safari', $lib: 'web' };
      const at = now - d * 864e5 - i * 6e4 - 5000;
      batch.push({ event: '$pageview', distinct_id: who, timestamp: new Date(at).toISOString(), properties: props });
      if (i % 4 === 1) batch.push({ event: 'signed_up', distinct_id: who, timestamp: new Date(at + 4000).toISOString(), properties: { ...props, plan: 'pro' } });
    }
    batch.push({ event: 'odd', distinct_id: 'v0-0', timestamp: new Date(now - 1000).toISOString(), properties: { $current_url: 'javascript:alert(1)' } });
    return { id: p.id, body: { api_key: p.key, batch, sent_at: new Date(now).toISOString() } };
  }, 'Layout ' + info.project.name + Date.now().toString(36));
  const id = made.id;
  // Sent as a visitor's browser would: events from a headless one are dropped as a robot's.
  const got = await page.request.post('/pub/t/batch/', { data: made.body, headers: { 'User-Agent': 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' } });
  expect(got.status(), await got.text()).toBe(200);
  await expect.poll(() => page.evaluate(async (p: string) => (await (window as any).AmuxKit.call('/api/analytics/' + p + '/events')).events.length, id), { message: 'the visits are stored' }).toBeGreaterThan(50);
  await page.evaluate((p: string) => localStorage.setItem('amux_analytics_project', p), id);
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._analyticsEnter === 'function');
  await page.evaluate(() => { (window as any).switchView('analytics'); return (window as any)._analyticsEnter(''); });
  const view = page.locator('#analytics-view'), go = (s: string) => phone ? view.getByLabel('Analytics section').locator('visible=true').selectOption(s) : view.locator(`[data-section="${s}"]`).click(), title = view.locator('.an-head h2');
  const fits = async (what: string) => expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), what + ' fits the screen').toBe(true);

  // Web: the numbers against the week before, a chart of the one you pick, and tiles that filter.
  await expect(title).toHaveText('Web analytics');
  const views = view.locator('.ck-stat', { hasText: 'Page views' });
  await expect(views.locator('.an-tag')).toHaveText(/^\d+%$/);
  await expect(views.locator('.an-tag')).toHaveAttribute('title', /^Up \d+%, better than before$/);
  await expect(views).toContainText('vs.');
  await expect(view.locator('.an-tile', { hasText: 'Pages' })).toContainText('/pricing');
  await expect(view.locator('.ck-chart')).toHaveAttribute('aria-label', /Unique visitors, The 7 days before/);
  expect(await view.locator('.ck-stat').evaluateAll(cards => cards.filter(c => c.scrollWidth > c.clientWidth + 1).length), 'nothing sticks out of a number card').toBe(0);
  await shot('web'); await fits('web');
  await view.getByLabel('Chart', { exact: true }).selectOption('total');
  await expect(view.locator('.ck-chart')).toHaveAttribute('aria-label', /^Page views: Page views/);
  await view.getByLabel('Compare').selectOption('');
  await expect(views.locator('.an-tag')).toHaveCount(0);
  await expect(view.locator('.ck-chart')).toHaveAttribute('aria-label', 'Page views: Page views');
  await view.locator('.an-tile', { hasText: 'Pages' }).getByRole('button', { name: '/pricing' }).click();
  await expect(view.locator('.an-tile', { hasText: 'Pages' }).locator('tbody tr')).toHaveCount(1);
  await view.getByRole('button', { name: 'Remove filter' }).click();
  await expect(view.locator('.an-tile', { hasText: 'Pages' }).locator('tbody tr')).toHaveCount(4);
  await view.getByRole('button', { name: 'Filters' }).click();
  await expect(view.getByRole('button', { name: 'Filter', exact: true })).toBeVisible();

  // Activity: a line opens in place, and an address that is no web address is never a link.
  await go('activity');
  await expect(title).toHaveText('Activity');
  await view.locator('[data-event="signed_up"] .an-name').first().click();
  await expect(view.locator('.an-more:visible')).toContainText('pro');
  await expect(view.locator('[data-event="signed_up"] .an-flip').first()).toHaveAttribute('aria-expanded', 'true');
  await expect(view.locator('[data-event="signed_up"] .an-flip .ic').first()).toHaveCSS('transform', 'matrix(0, 1, -1, 0, 0, 0)');
  await expect(view.locator('a[href^="javascript"]')).toHaveCount(0);
  if (!phone) await expect(view.locator('[data-event="odd"]')).toContainText('javascript:alert(1)');
  expect(await view.locator('.an-table').evaluate(t => t.scrollWidth <= t.clientWidth + 1), 'the time is not cut off').toBe(true);
  await shot('activity'); await fits('activity');

  // People: a person, then what they did and what is known about them.
  await go('people');
  await view.getByLabel('Find by id, name or email').fill('v3-1');
  await expect(view.locator('.an-who')).toHaveCount(3);
  await view.locator('.an-who .ck-link', { hasText: /^v3-1$/ }).click();
  await expect(title).toHaveText('v3-1');
  await expect(view.locator('[data-event="signed_up"]')).toHaveCount(1);
  await view.getByRole('button', { name: 'Properties' }).click();
  await expect(view.locator('.ck-table')).toContainText('id');
  await shot('person'); await fits('person');

  // The editor: name and description on top, steps on the left, the answer on the right.
  await go('insights');
  await view.getByRole('button', { name: 'New insight' }).click();
  await view.getByLabel('Name', { exact: true }).fill('Views by day');
  await view.getByLabel('Description').fill('Checked every Monday');
  await expect(view.locator('[data-answer] .ck-chart')).toBeVisible();
  await expect(view.locator('.an-done')).toContainText('Worked out at');
  expect((await view.getByLabel('Name', { exact: true }).boundingBox())!.width, 'the name has room').toBeGreaterThan(200);
  await shot('editor'); await fits('editor');
  await view.getByRole('button', { name: 'Save' }).click();
  await expect.poll(() => page.evaluate(async (p: string) => (await (window as any).AmuxKit.call('/api/analytics/' + p + '/saved?kind=insight')).saved.length, id)).toBe(1);
  await go('insights');
  await expect(view.locator('.an-table')).toContainText('Checked every Monday');
  await shot('insights');
  await view.getByLabel('Search insights').fill('nothing like it');
  await expect(view).toContainText('No insights match');
  await view.getByLabel('Search insights').fill('monday');
  await view.getByRole('button', { name: 'Views by day', exact: true }).click();
  await expect(view.getByLabel('Description')).toHaveValue('Checked every Monday');

  for (const [s, t] of [['groups', 'Groups'], ['channels', 'Channels'], ['reach', 'Outreach and posts'], ['links', 'Links'], ['goals', 'Goals'], ['recordings', 'Recordings'], ['errors', 'Errors'], ['speed', 'Speed'], ['surveys', 'Surveys'], ['dashboards', 'Dashboards'], ['heatmaps', 'Heatmaps'], ['flags', 'Feature flags'], ['tests', 'A/B tests'], ['sql', 'SQL editor'], ['setup', 'Setup']]) {
    await go(s);
    await expect(title).toHaveText(t);
    if (!phone) await expect(view.locator('[aria-current="page"]')).toHaveText(t);
    await expect(view, t).not.toContainText('That did not load');
    await fits(t);
    if (['channels', 'speed', 'goals'].includes(s)) await shot(s);
  }
});
