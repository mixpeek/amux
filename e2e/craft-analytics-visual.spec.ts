// Analytics > Heatmaps and A/B tests (api/analytics/visual.rs): a real page with the snippet,
// real clicks on it, and what the owner then sees.
import http from 'node:http';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('clicks become a heatmap, and an A/B test says who reached the goal', async ({ page, browser }, info) => {
  test.setTimeout(120_000);
  const at = async (section: string) => {
    await page.goto('/');
    await page.evaluate((s: string) => { (window as any).switchView('analytics'); return (window as any)._analyticsEnter(s); }, section);
    await expect(page.locator('#analytics-view .ck h1')).toHaveText('Analytics');
  };
  await at('');
  const p = await page.evaluate(async (n: string) => {
    const { project } = await (window as any).AmuxKit.call('/api/analytics', 'POST', { name: n, tz: 'UTC' });
    localStorage.setItem('amux_analytics_project', project.id);
    return project;
  }, 'Heat ' + info.project.name + Date.now().toString(36));
  const amux = new URL(page.url()).origin, phone = page.viewportSize()!.width < 600;
  // `/slow` sends its head first, as a real page does, so the snippet runs before there is a page.
  const shop = http.createServer((q, r) => { r.setHeader('content-type', 'text/html');
    if (q.url === '/slow') { r.write(`<!doctype html><html><head><title>Slow</title><script src="${amux}/pub/t/a.js" data-key="${p.key}"></script></head>` + ' '.repeat(4096)); setTimeout(() => r.end('<body style="margin:0;height:9000px">Long page</body></html>'), 900); return; }
    r.end(`<!doctype html><meta name="viewport" content="width=device-width"><title>Shop</title><body style="margin:0;height:3000px"><h1>Shop</h1><p style="position:absolute;top:200px">Not a link</p><button data-amux-off style="position:absolute;top:400px">Private</button><script async src="${amux}/pub/t/a.js" data-key="${p.key}"></script>`); });
  await new Promise<void>((r) => shop.listen(0, '127.0.0.1', () => r()));
  const home = `http://localhost:${(shop.address() as any).port}`;
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: page.viewportSize()!, userAgent: 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' });
  try {
    const site = await ctx.newPage();
    await site.goto(home + '/');
    await site.waitForFunction(() => !!(window as any).amux);
    for (let i = 0; i < 3; i++) await site.mouse.click(40, 210);
    await site.getByRole('button', { name: 'Private' }).click();
    const sent = site.waitForResponse((r) => r.url().includes('/pub/t/batch/') && (r.request().postData() || '').includes('$heatmap'));
    await site.evaluate(() => history.pushState({}, '', '/next'));
    expect((await sent).status()).toBe(200);

    await at('heatmaps');
    const heat = page.locator('[data-heat="/"]');
    await heat.page().locator('#analytics-view .ck-tabs button', { hasText: phone ? 'Phone' : 'Desktop' }).click();
    const stat = (t: string) => heat.locator('.ck-stat', { hasText: t }).locator('b').first();
    await expect(heat.getByText('Clicks', { exact: true }).locator('xpath=following-sibling::b')).toHaveText('3');
    await expect(stat('Angry clicks')).toHaveText('1');
    await expect(heat.locator('canvas')).toBeVisible();
    expect(await heat.locator('canvas').evaluate((c: HTMLCanvasElement) => c.getContext('2d')!.getImageData(0, 0, c.width, c.height).data.some((v, i) => i % 4 === 3 && v > 0)), 'the picture has heat in it').toBe(true);
    await expect(heat.locator('iframe')).toHaveAttribute('src', home + '/');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);
    await page.screenshot({ path: info.outputPath('heatmap.png') });

    // Looking at the page in the heatmap is not a visit to it.
    const views = await page.evaluate(async (id: string) => (await (window as any).AmuxKit.call('/api/analytics/' + id + '/events?event=%24pageview')).events.length, p.id);
    expect(views).toBe(2);

    // A page that arrives slowly was not read to the bottom because its script came first.
    await site.goto(home + '/slow', { waitUntil: 'load' });
    const slow = site.waitForRequest((r) => r.url().includes('/pub/t/batch/') && (r.postData() || '').includes('$scroll_depth'));
    await site.evaluate(() => history.pushState({}, '', '/slow-next'));
    const depth = JSON.parse((await slow).postData()!).batch.find((e: any) => e.event === '$heatmap').properties.$scroll_depth;
    expect(depth).toBeGreaterThan(0);
    expect(depth).toBeLessThan(0.3);
    await site.goto(home + '/');

    await at('tests');
    await page.getByRole('button', { name: 'New A/B test' }).click();
    await page.locator('.ck-dialog [name=key]').fill('headline');
    await page.locator('.ck-dialog [name=goal]').fill('bought');
    await page.locator('.ck-dialog').getByRole('button', { name: 'Create' }).click();
    const box = page.locator('[data-test="headline"]');
    await expect(box).toContainText('Nobody has seen it yet');
    await at('flags');
    await page.locator('[data-flag="headline"] [role=switch]').click();
    await expect(page.locator('[data-flag="headline"]')).toContainText('On');
    const shown = site.waitForResponse((r) => r.url().includes('/pub/t/batch/') && (r.request().postData() || '').includes('bought'));
    const version = await site.evaluate(async () => { const a = (window as any).amux; a.reset(); const v = await a.flag('headline'); await a.flag('headline'); a.capture('bought'); return v; });
    expect(['control', 'b']).toContain(version);
    await shown;
    await at('tests');
    await expect(box.locator('tbody tr', { hasText: version })).toContainText('100.0%');
    await expect(box.locator('[role=status]')).toHaveText('Too few people to tell yet.');
    await page.screenshot({ path: info.outputPath('ab.png') });
  } finally {
    await cleanup('close the visitor and the test site', async () => { await ctx.close(); shop.close(); }, info);
  }
});
