import { test, expect } from './fixtures';

// The server's half (who may act, and when it lapses) is tested in
// api/browser_takeover.rs. This is what the owner sees and presses.
test('the owner picks a worker, takes over its browser and hands it back', async ({ page }, info) => {
  const phone = info.project.name !== 'desktop';
  const control: any = { session: 'seller', taken_over: false, worker_active: true, refused: 0 };
  const posts: any[] = [], asked: string[] = [];
  await page.route('**/api/browser/control*', async route => {
    if (route.request().method() === 'POST') {
      const b = route.request().postDataJSON();
      posts.push(b);
      control.taken_over = b.taken_over; control.worker_active = false;
      const told = b.taken_over ? null : control.refused > 0;
      if (!b.taken_over) control.refused = 0;
      return route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, control, told_worker: told }) });
    }
    const s = new URL(route.request().url()).searchParams.get('session');
    await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ open: [{ session: 'seller', profile: 'shop' }], control: s === 'seller' ? control : { session: s, taken_over: false, worker_active: false, refused: 0 } }) });
  });
  await page.route('**/api/browser/routing/request', async route => {
    const { verb, session } = route.request().postDataJSON();
    asked.push(verb + ':' + session);
    await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, running: true, ...(session === 'seller' ? { control } : {}) }) });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._bwTakeOver === 'function');
  await page.evaluate(() => (window as any).switchView('browser'));

  const bar = page.locator('#bw-control'), btn = page.locator('#bw-control-btn');
  // A phone has a picker where a wide window has tabs.
  const show = (who: string) => phone ? page.locator('#bw-watch').selectOption(who) : page.locator(`#bw-tabs [data-session="${who}"][role="tab"]`).click();
  await expect(page.locator(phone ? '#bw-watch' : '#bw-tabs [data-session="seller"]')).toBeVisible();
  await expect(bar).toBeHidden();
  await show('seller');
  await expect(bar).toContainText('seller is using this page');
  await expect.poll(() => asked.includes('screenshot:seller')).toBe(true);

  // The page has most of the window: one row above it on a phone, two on a desktop.
  const height = page.viewportSize()!.height;
  const room = async () => (await page.locator('#bw-viewport').boundingBox())!.height;
  await expect(page.locator('#bw-url')).toBeVisible();
  expect(await room()).toBeGreaterThan(height / 2);

  await btn.click();
  await expect.poll(() => posts).toEqual([{ session: 'seller', taken_over: true }]);
  await expect(bar).toContainText('You have this page');
  await expect(btn).toHaveText('Hand back');
  expect(await room()).toBeGreaterThan(height / 2);

  control.refused = 2;   // the next live picture says the worker tried
  await expect(bar).toContainText('2 actions held back');
  await btn.click();
  await expect(btn).toHaveText('Take over');
  await expect(page.locator('#bw-status')).toContainText('seller was told');

  await show('amux');
  await expect(bar).toBeHidden();
  if (!phone) await expect(page.locator('#bw-profile')).toBeVisible();
});
