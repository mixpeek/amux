// Turn every tab on or off at once, in the main bar's list and in a worker's
// (owner, 2026-12-25: "in the tabs dropdown make it so I can select all
// disable/enable (global and worker tabs dropdown thing should be the same
// component obviously different values)").
import { test, expect, type Page } from './fixtures';

const LISTS = {
  global: { menu: '#tab-customizer-menu', attr: 'data-tab-id', board: 'board', hidden: 'amux_hidden_tabs', bar: '.tab-bar button[id^="tab-"]' },
  worker: { menu: '#peek-tab-customizer-menu', attr: 'data-ptab-id', board: 'issues', hidden: 'amux_peek_hidden_tabs', bar: '.peek-tabs button.peek-tab' },
} as const;

async function open(page: Page, which: keyof typeof LISTS) {
  await page.route(/\/api\/prefs(?:\?|$)/, r => r.request().method() === 'GET' && r.request().url().includes('peek_tab_layout')
    ? r.fulfill({ json: { value: null } }) : r.continue());
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  if (which === 'worker') {
    await page.evaluate(() => (window as any).openPeek('e2e-probe'));
    await expect(page.locator('#peek-overlay')).toBeVisible();
    await page.locator('#peek-tab-customize').click();
  } else await page.locator('.tab-customize-wrap > .tab-customize-btn').click();
  await expect(page.locator(LISTS[which].menu)).toBeVisible();
}

for (const which of ['global', 'worker'] as const) {
  const L = LISTS[which];
  test(`${which} tabs: All turns every tab off and on, and follows single changes`, async ({ page }, info) => {
    await open(page, which);
    const menu = page.locator(L.menu), all = menu.locator('.tab-cust-all input'), count = menu.locator('.tab-cust-all-n');
    const boxes = menu.locator(`[${L.attr}]:not(.required) input`);
    const n = await boxes.count();
    const on = () => boxes.evaluateAll(els => els.filter(e => (e as HTMLInputElement).checked).length);
    const mixed = () => all.evaluate(e => (e as HTMLInputElement).indeterminate);
    expect(n).toBeGreaterThan(5);
    expect(await mixed(), 'the default layout hides some').toBe(true);
    await page.screenshot({ path: info.outputPath(`tab-list-${which}.png`) });

    await all.click();
    await expect(count).toHaveText(`${n} of ${n} on`);
    expect(await on()).toBe(n);
    await all.click();
    await expect(count).toHaveText(`0 of ${n} on`);
    expect(await on()).toBe(0);
    // Only the tab that is always there is left on the bar.
    expect(await page.locator(L.bar).evaluateAll(els => els.filter(e => getComputedStyle(e).display !== 'none').length)).toBe(1);

    // Board's own hide marker is written, or the next load would bring it back.
    expect(await page.evaluate(k => JSON.parse(localStorage.getItem(k)!), L.hidden)).toEqual(expect.arrayContaining([L.board, L.board + '!']));

    // One tab on: All is mixed, the menu keeps its place, and the layout is stored.
    await boxes.first().check();
    await expect(count).toHaveText(`1 of ${n} on`);
    expect(await mixed()).toBe(true);
  });

  test(`${which} tabs: with a filter, All is only what matches`, async ({ page }) => {
    await open(page, which);
    const menu = page.locator(L.menu), all = menu.locator('.tab-cust-all input');
    const n = await menu.locator(`[${L.attr}]:not(.required) input`).count();
    await all.click();
    const find = menu.getByLabel('Filter tabs');
    await find.fill('board');
    await expect(menu.locator('.tab-cust-all-lbl')).toHaveText('All matching');
    const m = await menu.locator(`[${L.attr}]:not(.required):visible`).count();
    expect(m).toBeGreaterThan(0); expect(m).toBeLessThan(n);
    await all.click();
    await expect(find, 'the filter stays').toHaveValue('board');
    await expect(menu.locator('.tab-cust-all-n')).toHaveText(`0 of ${m} on`);
    await find.fill('');
    await expect(menu.locator('.tab-cust-all-n')).toHaveText(`${n - m} of ${n} on`);
  });
}

test('turning every worker tab off leaves you on the terminal', async ({ page }) => {
  await open(page, 'worker');
  await page.evaluate(() => (window as any).setPeekTab('messages'));
  const all = page.locator('#peek-tab-customizer-menu .tab-cust-all input');
  await all.click(); await all.click();
  await expect(page.locator('#peek-tab-terminal')).toHaveClass(/active/);
  await expect(page.locator('#peek-tab-messages')).toBeHidden();
});
