// First use with progressive disclosure (owner, 2026-12-15: "don't show all tabs
// at once, make it so it's not overwhelming"). A new person sees Chat and More.
// More lists the rest, grouped, one line each; a pick joins the bar and stays
// (kept on the server); a screen restored from last visit whose tab is not in
// the bar does not strand them; "Show every tab" leaves simple mode for good.
// On a phone the bar stays one row.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

async function setPref(page: Page, key: string, value: string) {
  await page.evaluate(([k, v]) => fetch('/api/prefs', { method: 'POST', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ key: k, value: v }) }), [key, value]);
}

async function visibleTabs(page: Page) {
  return page.locator('.tab-bar > button').evaluateAll((bs) => bs.filter((b) => (b as HTMLElement).offsetParent !== null).map((b) => b.id.slice(4)));
}

test('a new person meets Chat and More, and adds tabs one at a time', async ({ page }, info) => {
  test.setTimeout(120_000);
  await page.goto('/');
  await setPref(page, 'home', 'intent');
  await setPref(page, 'tabs_shown', '[]');
  // A first visit: nothing saved from an earlier one.
  await page.evaluate(() => { for (const k of ['amux_home_choice', 'amux_tabs_shown', 'amux_ui_view']) localStorage.removeItem(k); sessionStorage.clear(); localStorage.setItem('amux_walkthrough_done', '1'); });
  // Workers of their own put Workers in the bar from the start (this server is
  // shared with other specs, which may have made some).
  const mine = await page.evaluate(async () => ((await (await fetch('/api/intent/home', { headers: (window as any)._authHeaders() })).json()).workers_counted || 0) > 0);
  const start = ['home', ...(mine ? ['sessions'] : []), 'everything'];
  try {
    await page.reload();
    await expect(page.locator('#home-view')).toBeVisible({ timeout: 20_000 });
    await expect.poll(() => visibleTabs(page)).toEqual(start);
    await expect(page.locator('#tab-everything .tab-lbl')).toHaveText('More');

    // More: grouped, each with what it is for; nothing is added by opening it.
    await page.locator('#tab-everything').click();
    const dialog = page.locator('#more-dialog');
    await expect(dialog).toBeVisible();
    await expect(dialog.locator('.more-group').first()).toHaveText('Start here');
    const files = dialog.locator('.more-row[data-tab="files"]');
    await expect(files).toContainText('Browse, open and edit the files');
    expect(await visibleTabs(page)).toEqual(start);
    const row = await files.boundingBox();
    expect(row && row.height, 'a touch target').toBeGreaterThanOrEqual(44);

    // A pick opens it and joins the bar, before More.
    await files.click();
    await expect(dialog).toBeHidden();
    await expect(page.locator('#tab-files')).toHaveClass(/active/);
    await expect.poll(() => visibleTabs(page)).toEqual([...start.slice(0, -1), 'files', 'everything']);

    // Kept on the server: a fresh device (no local copy) shows it too.
    await page.evaluate(() => localStorage.removeItem('amux_tabs_shown'));
    await page.reload();
    await expect.poll(() => visibleTabs(page), { timeout: 20_000 }).toContain('files');

    // A screen restored from last visit whose tab is not in the bar: Chat instead.
    await page.evaluate(() => (window as any).switchView('home'));
    await page.evaluate(() => { sessionStorage.setItem('amux_ui_view', JSON.stringify({ v: 'board', ts: Date.now() })); });
    await page.reload();
    await expect(page.locator('#home-view')).toBeVisible({ timeout: 20_000 });
    expect(await visibleTabs(page), 'a restore adds nothing').not.toContain('board');

    // On a phone the bar is one row.
    if (info.project.name.includes('mobile') || info.project.name.includes('ios')) {
      const bar = await page.locator('.tab-bar').boundingBox();
      expect(bar && bar.height).toBeLessThanOrEqual(56);
    }

    // Show every tab: simple mode ends, and stays ended.
    await page.locator('#tab-everything').click();
    await page.locator('#more-dialog').getByRole('button', { name: 'Show every tab' }).click();
    await expect(page.locator('#tab-sessions')).toBeVisible();
    await expect(page.locator('#tab-board')).toBeVisible();
    await expect(page.locator('#tab-everything')).toBeHidden();
    await page.reload();
    await expect(page.locator('#tab-board')).toBeVisible({ timeout: 20_000 });
  } finally {
    // This project's server is shared with other specs: leave it as found.
    // Written from the page: the API answers 401 to Playwright's own request
    // client, which lacks the page's credentials.
    for (const key of ['home', 'tabs_shown']) await cleanup('reset ' + key, () => setPref(page, key, ''), info);
  }
});
