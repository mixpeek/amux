// A new tab starts hidden (owner, 2026-12-15: "When I make new tabs they should
// be default off hidden dont override the users presets/displays ever"). A saved
// layout that has never seen a tab keeps it off; a shared layout link from before
// it existed keeps it off; a worker's tab layout does the same; someone with no
// saved layout still gets the defaults.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

// ALL_TABS, PEEK_TABS, hiddenTabs and peekHiddenTabs are top-level let/const: globals by name, not window properties.
async function ids(page: Page, list: 'ALL_TABS' | 'PEEK_TABS') {
  return page.evaluate(`${list}.map(t => t.id)`) as Promise<string[]>;
}

test('a tab shipped after a saved layout starts hidden, and nothing else changes', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const all = await ids(page, 'ALL_TABS');
  expect(all, 'premise: the Craft tab exists').toContain('craft');
  // No saved layout: the defaults, Craft among the visible tabs.
  await expect(page.locator('#tab-craft')).not.toHaveCSS('display', 'none');

  // A layout saved before Craft existed: Craft joins it hidden; Files (seen) stays as it was.
  await page.evaluate((order) => {
    localStorage.setItem('amux_tab_order', JSON.stringify(order));
    localStorage.setItem('amux_hidden_tabs', '[]');
    localStorage.removeItem('amux_tabs_known');
  }, all.filter((id) => id !== 'craft'));
  await page.reload();
  await expect(page.locator('#tab-craft')).toHaveCSS('display', 'none');
  await expect(page.locator('#tab-files')).not.toHaveCSS('display', 'none');
  const known = await page.evaluate(() => JSON.parse(localStorage.getItem('amux_tabs_known') || '[]'));
  expect(known, 'the layout has now seen it').toContain('craft');

  // Turned on by the person, it stays on across reloads: a seen tab is theirs to show.
  await page.evaluate(`hiddenTabs.delete('craft'); _saveHiddenTabs();`);
  await page.reload();
  await expect(page.locator('#tab-craft')).not.toHaveCSS('display', 'none');

  // A shared layout link from before Craft existed keeps it hidden.
  const layout = Buffer.from(JSON.stringify({ hidden: [], tab_order: all.filter((id) => id !== 'craft') })).toString('base64');
  await page.goto('/?layout=' + encodeURIComponent(layout));
  await expect(page.locator('#tab-craft')).toHaveCSS('display', 'none');
  // An empty saved order records nothing seen: it hides nothing (land review F2).
  const empty = Buffer.from(JSON.stringify({ hidden: [], tab_order: [] })).toString('base64');
  await page.goto('/?layout=' + encodeURIComponent(empty));
  await expect(page.locator('#tab-craft')).not.toHaveCSS('display', 'none');
  await expect(page.locator('#tab-files')).not.toHaveCSS('display', 'none');

  // A worker's tab layout, kept on the server (peek_tab_layout): a tab it has not
  // seen starts hidden there too. The server's copy wins over this browser's.
  const peek = await ids(page, 'PEEK_TABS');
  const newest = peek[peek.length - 1];
  const setLayout = (value: string) => page.evaluate(([v]) => fetch('/api/prefs', { method: 'POST', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ key: 'peek_tab_layout', value: v }) }), [value] as const);
  const before = await page.evaluate(async () => (await (await fetch('/api/prefs?key=peek_tab_layout', { headers: (window as any)._authHeaders() })).json()).value || '');
  await setLayout(JSON.stringify({ hidden: [], tab_order: peek.slice(0, -1) }));
  try {
    await page.reload();
    await expect.poll(() => page.evaluate(`[...peekHiddenTabs]`) as Promise<string[]>, { message: `the worker tab ${newest} starts hidden` }).toContain(newest);
  } finally {
    await cleanup('restore the worker tab layout', () => setLayout(before), info);   // this project's server is shared with other specs
  }
});
