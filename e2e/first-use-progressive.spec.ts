// First use with progressive disclosure (owner, 2026-12-15: "don't show all tabs
// at once, make it so it's not overwhelming"). A new person sees Chat and More.
// More opens "Your view": a pick joins the bar and stays (kept on the server),
// and can be taken away again; a screen restored from last visit whose tab is
// not in the bar does not strand them; "Everything" leaves simple mode, and the
// same dialog brings it back.
// On a phone the bar stays one row.
import { test, expect, Page } from './fixtures';
import { reloadPage } from './helpers';
import { ownView } from './view-prefs';

async function visibleTabs(page: Page) {
  return page.locator('.tab-bar > button').evaluateAll((bs) => bs.filter((b) => (b as HTMLElement).offsetParent !== null).map((b) => b.id.slice(4)));
}

test('a new person meets Workers and More, and adds tabs one at a time', async ({ page }, info) => {
  test.setTimeout(120_000);
  const kept = await ownView(page, { home: 'intent', tabs_shown: '[]' });
  await page.goto('/');
  // A first visit: nothing saved from an earlier one.
  await page.evaluate(() => { for (const k of ['amux_home_choice', 'amux_tabs_shown', 'amux_ui_view']) localStorage.removeItem(k); sessionStorage.clear(); localStorage.setItem('amux_walkthrough_done', '1'); });
  // Workers first (owner, 2026-12-17): Intent and Factories are not in a new person's bar.
  const start = ['sessions', 'everything'];
  await reloadPage(page);
  await expect(page.locator('#session-view')).toBeVisible({ timeout: 20_000 });
  await expect.poll(() => visibleTabs(page)).toEqual(start);
  await expect(page.locator('#tab-everything .tab-lbl')).toHaveText('More');

  // More: three presets and the tabs as switches; nothing is added by opening it.
  await page.locator('#tab-everything').click();
  const dialog = page.locator('#more-dialog');
  await expect(dialog.getByRole('heading', { name: 'Your view' })).toBeVisible();
  await expect(dialog.locator('.view-preset')).toHaveCount(3);
  const files = dialog.locator('.view-chip[data-tab="files"]');
  await expect(files).toHaveAttribute('aria-pressed', 'false');
  expect(await visibleTabs(page)).toEqual(start);
  const row = await files.boundingBox();
  expect(row && row.height, 'a touch target').toBeGreaterThanOrEqual(44);

  // A pick joins the bar, before More, and the dialog stays for the next one.
  await files.click();
  await expect(files).toHaveAttribute('aria-pressed', 'true');
  await dialog.getByRole('button', { name: 'Close' }).click();
  await expect.poll(() => visibleTabs(page)).toContain('files');

  expect(kept.view_home, 'adding a tab does not change what opens first').toBe('');

  // Kept on the server: a fresh device (no local copy) shows it too.
  await page.evaluate(() => localStorage.removeItem('amux_tabs_shown'));
  await reloadPage(page);
  await expect.poll(() => visibleTabs(page), { timeout: 20_000 }).toContain('files');

  // A screen restored from last visit whose tab is not in the bar: Workers instead.
  await page.evaluate(() => (window as any).switchView('sessions'));
  await page.evaluate(() => { sessionStorage.setItem('amux_ui_view', JSON.stringify({ v: 'board', ts: Date.now() })); });
  await reloadPage(page);
  await expect(page.locator('#session-view')).toBeVisible({ timeout: 20_000 });
  expect(await visibleTabs(page), 'a restore adds nothing').not.toContain('board');

  // On a phone the bar is one row.
  if (info.project.name.includes('mobile') || info.project.name.includes('ios')) {
    const bar = await page.locator('.tab-bar').boundingBox();
    expect(bar && bar.height).toBeLessThanOrEqual(56);
  }

  // The short view has no header and no side nav: who is signed in, Settings and signing out are in More.
  await page.locator('#tab-everything').click();
  await expect(dialog.locator('.view-me')).toContainText(/owner|member/i);
  await expect(dialog.getByRole('button', { name: 'Sign out' })).toBeVisible();
  // That click starts outside Settings, so the click-outside rule sees it next: it is let through, and said.
  const said = page.waitForRequest(r => r.url().endsWith('/api/client-debug') && (r.postData() || '').includes('settings_open_click_not_outside'));
  await dialog.getByRole('button', { name: 'Settings', exact: true }).click();
  await said;
  await expect(dialog).toHaveCount(0);
  await expect(page.locator('#settings-team-section')).toBeVisible();
  await page.evaluate(() => (window as any).closeSettings());
  await expect(page.locator('.header-row')).toBeHidden();

  // Everything: simple mode ends, and stays ended.
  await page.locator('#tab-everything').click();
  await page.locator('.view-preset[data-preset="everything"]').click();
  await page.locator('#more-dialog').getByRole('button', { name: 'Close' }).click();
  await expect(page.locator('#tab-sessions')).toBeVisible();
  await expect(page.locator('#tab-board')).toBeVisible();
  await expect(page.locator('#tab-everything')).toBeHidden();
  await expect(page.locator('#tab-home'), 'Intent stays out of every tab too').toBeHidden();
  await expect(page.locator('#tab-factories'), 'Factories has no tab').toHaveCount(0);
  await reloadPage(page);
  await expect(page.locator('#tab-board')).toBeVisible({ timeout: 20_000 });

  // And back: there was no way to a short bar once every tab showed (owner, 2026-12-16).
  await page.evaluate(() => (window as any)._viewOpen());
  await page.locator('.view-preset[data-preset="results"]').click();
  await page.locator('#more-dialog').getByRole('button', { name: 'Close' }).click();
  await expect(page.locator('#session-view')).toBeVisible();
  await expect.poll(() => visibleTabs(page)).toEqual(['sessions', 'board', 'files', 'everything']);
  await reloadPage(page);
  await expect(page.locator('#session-view')).toBeVisible({ timeout: 20_000 });
});
