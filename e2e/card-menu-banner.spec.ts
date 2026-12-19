// A worker's menu stays open when something appears above the list. The browser
// scrolls to keep the list where it is, and that scroll closed the menu although its
// button had not moved. A scroll that does move the button still closes it.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a banner above the list leaves an open worker menu open; scrolling the list closes it', async ({ page, request }, info) => {
  test.setTimeout(150_000);
  await page.setViewportSize({ width: page.viewportSize()!.width, height: 500 });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const headers = { Authorization: `Bearer ${token}` };
  const names = Array.from({ length: 14 }, (_, i) => `menu-banner-${info.project.name}-${i}-${Date.now()}`);
  try {
    for (const name of names) expect((await request.post('/api/sessions', { headers, data: { name, dir: '/tmp' } })).status()).toBe(201);
    await page.reload();
    const cards = page.locator('.card[data-session]').locator('visible=true');
    await expect(cards.nth(12)).toBeVisible({ timeout: 60_000 });
    const name = await cards.nth(12).getAttribute('data-session');
    const btn = page.locator(`.card[data-session="${name}"]`).locator('visible=true').first().locator('.card-menu-btn');
    await btn.evaluate(e => e.scrollIntoView({ block: 'center' }));
    const open = page.locator('.card-menu.open');
    const frames = () => page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => requestAnimationFrame(r)))));
    await btn.click();
    await expect(open).toBeVisible();
    await frames();

    const at = await page.evaluate(() => scrollY);
    expect(at, 'the list is scrolled').toBeGreaterThan(0);
    // The test's own block, where the banners go: the app redraws its banners, and
    // other tests' emails and workers come and go. Tall enough to outweigh those.
    const scrolled = await page.evaluate(async () => {
      const before = scrollY, el = document.createElement('div');
      el.style.height = '600px'; el.textContent = 'A request';
      document.getElementById('email-approvals-banner')!.before(el);
      for (let i = 0; i < 3; i++) await new Promise(r => requestAnimationFrame(r));
      return scrollY - before;
    });
    expect(scrolled, 'the browser scrolled to hold the list in place').toBeGreaterThan(200);
    await frames();
    await expect(open, 'the button did not move').toBeVisible();

    await page.evaluate(() => scrollBy(0, -120));
    await expect(open, 'the button moved').toHaveCount(0);
  } finally {
    for (const n of names) await cleanup('delete worker ' + n, () => request.delete('/api/sessions/' + n, { headers }), info);
  }
});
