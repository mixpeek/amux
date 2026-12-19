// CI, 2026-12-19: a refresh that landed just after New opened rebuilt the empty
// add form under the cursor (crm-tab.spec.ts measured it mid-rebuild).
import { test, expect } from './fixtures';

test('a refresh leaves an open add form in place', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._crmOpen === 'function');
  await page.evaluate(() => { (window as any).switchView('crm'); (window as any)._crmOpen('new', 'person'); });
  await expect(page.locator('#crm-drawer #crm-new-name')).toBeVisible();
  const same = await page.evaluate(async () => {
    const was = document.querySelector('#crm-drawer .cx-drawer');
    await (window as any)._crmLoad();
    return was === document.querySelector('#crm-drawer .cx-drawer');
  });
  expect(same, 'the form on screen is the one that was opened').toBe(true);
  // Another kind still replaces it.
  await page.evaluate(() => (window as any)._crmOpen('new', 'company'));
  await expect(page.locator('#crm-drawer #crm-new-domain')).toBeVisible();
});
