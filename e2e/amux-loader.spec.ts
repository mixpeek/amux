// The amux loader (owner, 2026-12-25): the mark with work running through its
// three lanes, on the boot screen and in every pane that is loading. The boot
// screen holds its own copy of the markup, because app.js is what it waits for.
import { test, expect } from './fixtures';

test('the boot screen shows the loader, moving, and still when asked', async ({ page }) => {
  await page.route(/\/app\.js(\?.*)?$/, () => { /* never answered: the boot screen stays */ });
  await page.goto('/', { waitUntil: 'commit' });
  const loader = page.locator('#js-fallback .amux-loader');
  await expect(loader).toBeVisible();
  const lanes = () => loader.locator('i').evaluateAll(els => els.map(e => getComputedStyle(e, '::before').animationName));
  expect(await lanes()).toEqual(['amux-loader', 'amux-loader', 'amux-loader']);
  const box = (await loader.boundingBox())!;
  expect([Math.round(box.width), Math.round(box.height)]).toEqual([40, 40]);
  const width = page.viewportSize()!.width;
  expect(Math.abs(box.x + box.width / 2 - width / 2)).toBeLessThan(2);
  await page.emulateMedia({ reducedMotion: 'reduce' });
  expect(await lanes()).toEqual(['none', 'none', 'none']);
});

test('the markup app.js writes matches the boot screen copy', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._amuxLoader === 'function');
  const [made, boot] = await page.evaluate(() => [
    (window as any)._amuxLoader('lg'),
    document.querySelector('#js-fallback .amux-loader')?.outerHTML]);
  expect(boot).toBe(made);
});
