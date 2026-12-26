// The account's theme (pref ui_theme) wins over a device's older saved one.
// It used to apply only on a device with none saved, so a Mac app window kept
// amux Light while the browser showed the chosen Ayu Light, and the terminal
// was two colors for one owner (owner, 2026-12-14).
import { test, expect } from './fixtures';

async function bootWith(page: any, local: string | null, account: string | null) {
  await page.addInitScript((l: string | null) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (l) localStorage.setItem('amux_theme', l); else localStorage.removeItem('amux_theme');
  }, local);
  // The account pref comes from this route only, so no other spec's theme
  // leaks in and this spec writes nothing server-wide.
  await page.route(/\/api\/prefs(\?keys=[^&]*)?$/, async (route: any) => {
    if (route.request().method() !== 'GET') return route.fulfill({ json: { ok: true } });
    const res = await route.fetch();
    const prefs = await res.json();
    if (account) prefs.ui_theme = account; else delete prefs.ui_theme;
    await route.fulfill({ response: res, json: prefs });
  });
  await page.goto('/#view=sessions');
  await page.waitForFunction(() => typeof (window as any).themeActivate === 'function' && !!document.body.dataset.theme);
}

test('a device with an older saved theme takes the account theme', async ({ page }) => {
  await bootWith(page, 'amux-light', 'ayu-light');
  await expect.poll(() => page.evaluate(() => document.body.dataset.theme)).toBe('ayu-light');
  expect(await page.evaluate(() => localStorage.getItem('amux_theme'))).toBe('ayu-light');
  // The terminal ground is the account theme's, not amux Light's #171717.
  const termBg = await page.evaluate(() => getComputedStyle(document.body).getPropertyValue('--term-bg').trim().toLowerCase());
  expect(termBg).toBe('#1f2430');
});

test('with no account theme, the device keeps its own', async ({ page }) => {
  await bootWith(page, 'amux-light', null);
  await page.waitForTimeout(1500);
  expect(await page.evaluate(() => document.body.dataset.theme)).toBe('amux-light');
});
