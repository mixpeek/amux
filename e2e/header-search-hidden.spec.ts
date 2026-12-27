// The owner, 2026-10-20: "hide the magnifying glass at the top". Search stays
// reachable without a keyboard, from the + menu. On a phone the 🔍 is back in
// the top bar (owner, 2026-12-11; e2e/cmdk-mobile.spec.ts) on a page without a
// search field of its own (e2e/mobile-app-bar.spec.ts).
import {test, expect} from './fixtures';

test('the header magnifying glass is hidden and the + menu opens search', async ({page}) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/', {waitUntil: 'domcontentloaded'});
  await expect(page.locator('#add-btn')).toBeVisible();
  if (page.viewportSize()!.width > 600) await expect(page.locator('#cmdk-btn')).toBeHidden();
  else {
    await page.waitForFunction(() => typeof (window as any).switchView === 'function');
    await page.evaluate(() => (window as any).switchView('calendar'));
    await expect(page.locator('#cmdk-btn')).toBeVisible();
  }
  await page.locator('#add-btn').click();
  await page.locator('#add-menu-search').click();
  await expect(page.locator('#cmdk-overlay')).toHaveClass(/active/);
});
