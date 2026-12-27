// The phone layout model (crates/amux-dashboard/CLAUDE.md). The owner,
// 2026-12-26, with a phone screenshot of Workers: "fix this real estate on
// mobile use whatever is best practice. It doesn't make sense to somebody
// that's first logging in." The top row was a search box, a bare green dot, a
// bell, a "+" and a gear; under it the tabs, the Workers search row and the
// group pills, four rows before the first worker (y=208 at 375x812).
//
// Pinned here, on every project: one app bar whose controls all have a name and
// a 44px target, the light only when something is wrong, a "New" with its word,
// no second search on a page with its own, the Workers controls and pills in
// one row, and the worker view's name given the width of its Back label. The
// desktop bar and Workers layout are measured unchanged.
import { test, expect, Page } from './fixtures';

test.describe.configure({ timeout: 180_000 });

const workers = Array.from({ length: 6 }, (_, i) => ({
  name: i === 1 ? 'amux-frustrations' : 'worker-' + i, running: true, status: i % 2 ? 'active' : 'idle',
  dir: '/Users/x/Dev/proj' + i, provider: 'claude', flags: '--model claude-opus-5-5', desc: 'Does thing ' + i,
  tags: ['admin', 'amux', 'ops'].slice(0, 1 + (i % 3)),
}));
const phone = (page: Page) => page.viewportSize()!.width <= 600;
const box = (page: Page, sel: string) => page.locator(sel).first().evaluate(e => {
  const r = e.getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height };
});

async function openWorkers(page: Page) {
  if (phone(page)) await page.setViewportSize({ width: 375, height: 812 });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: workers }));
  await page.goto('/', { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => typeof (window as any).switchView === 'function', null, { timeout: 60_000 });
  await page.evaluate(() => (window as any).switchView('sessions'));
  await expect(page.locator('#cards .card').first()).toBeVisible({ timeout: 30_000 });
  await expect(page.locator('#tag-filters .tag-filter').first()).toBeVisible();
}

test('the app bar: one row, every control named and thumb-sized, the first worker high on the screen', async ({ page }, info) => {
  await openWorkers(page);
  const card = await box(page, '#cards .card');
  if (!phone(page)) {
    // Desktop is unchanged: the bar names the page, the light says Live, + is a
    // bare +, the search field spans the page above the pills (measured 183
    // before this change at 1280x800).
    await expect(page.locator('#page-title')).toHaveText('Workers');
    await expect(page.locator('#conn-status')).toBeVisible();
    await expect(page.locator('#add-btn .header-add-lbl')).toBeHidden();
    await expect(page.locator('#add-btn .header-add-plus')).toBeVisible();
    expect((await box(page, '#search-input')).w).toBeGreaterThan(600);
    expect(Math.abs(card.y - 183), 'desktop first card: ' + card.y).toBeLessThanOrEqual(3);
    return;
  }
  // Before: 208. The app bar, the tabs and one row of controls, then the work.
  expect(card.y, 'first worker card y at 375x812').toBeLessThanOrEqual(160);
  const bar = await box(page, '.header-row');
  expect(bar.h, 'one app bar row').toBeLessThanOrEqual(57);
  await expect(page.locator('#page-title')).toHaveText('Workers');
  // The light is gone while all is well; Workers has its own search, so the
  // bar's search waits for a page without one.
  await expect(page.locator('#conn-status')).toBeHidden();
  await expect(page.locator('#cmdk-btn')).toBeHidden();
  await expect(page.locator('#add-btn .header-add-lbl')).toHaveText('New');
  await expect(page.locator('#add-btn .header-add-lbl')).toBeVisible();
  const ids = await page.locator('.header-row :is(button, [role="button"])').evaluateAll(els => els
    .filter(e => e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden'
      && !(e as HTMLElement).closest('#notif-panel, #add-menu, #settings-menu, #active-dropdown, #header-alerts [hidden]'))
    .map(e => e.id));
  expect(ids.length, 'controls in the bar: ' + ids.join(',')).toBeGreaterThanOrEqual(3);
  for (const id of ids) {
    expect(id, 'every bar control has an id').toBeTruthy();
    const b = await box(page, '#' + id);
    expect(b.w, id + ' width').toBeGreaterThanOrEqual(44);
    expect(b.h, id + ' height').toBeGreaterThanOrEqual(44);
    expect(b.x + b.w, id + ' on screen').toBeLessThanOrEqual(375.5);
    await expect(page.locator('#' + id), id + ' has an accessible name').toHaveAccessibleName(/\S/);
  }
  // Workers: the controls and the group pills share one row.
  const pills = await box(page, '#tag-filters');
  const ctl = await box(page, '.session-controls');
  expect(Math.abs(pills.y + pills.h / 2 - (ctl.y + ctl.h / 2)), 'pills and controls on one row').toBeLessThanOrEqual(4);
  for (const sel of ['#search-input', '#filters-btn']) {
    const b = await box(page, sel);
    expect(b.w, sel).toBeGreaterThanOrEqual(44); expect(b.h, sel).toBeGreaterThanOrEqual(44);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth), 'no sideways page scroll').toBeLessThanOrEqual(0);
  await page.screenshot({ path: info.outputPath('workers-375.png') });
  // The folded search opens to the row's width, keeps its query, and folds back.
  await page.locator('#search-input').click();
  expect((await box(page, '#search-input')).w, 'search opens').toBeGreaterThan(150);
  await expect(page.locator('#tag-filters')).toBeHidden();
  await page.locator('#search-input').fill('worker-2');
  await page.locator('#page-title').click();
  expect((await box(page, '#search-input')).w, 'a query keeps it open').toBeGreaterThan(150);
  await expect(page.locator('#cards .card')).toHaveCount(1);
  await page.locator('#search-wrap .search-clear').click();
  await page.locator('#page-title').click();
  expect((await box(page, '#search-input')).w, 'empty and unfocused folds it').toBeLessThanOrEqual(44.5);
  // A page with no search of its own shows the bar's.
  await page.evaluate(() => (window as any).switchView('calendar'));
  await expect(page.locator('#cmdk-btn')).toBeVisible();
  await expect(page.locator('#cmdk-btn')).toHaveAccessibleName(/search/i);
  // Trouble brings the light back, with its words.
  await page.evaluate(() => { const el = document.getElementById('conn-status')!; el.className = 'conn-status offline'; el.textContent = 'Offline'; });
  await expect(page.locator('#conn-status')).toBeVisible();
  await expect(page.locator('#conn-status')).toHaveText('Offline');
  expect((await box(page, '#conn-status')).h).toBeGreaterThanOrEqual(44);
  await expect.poll(() => page.evaluate(() => (window as any)._headerLayoutCheck())).toEqual([]);
});

test('the worker view: the name is the title, the Back keeps its target and its words', async ({ page }) => {
  await openWorkers(page);
  await page.evaluate(() => (window as any).openPeek('amux-frustrations'));
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-session', 'amux-frustrations');
  const back = page.locator('#peek-title-row > .nav-back-btn');
  await expect(back).toBeVisible();
  await expect(back).toHaveAccessibleName(/^Back to /);
  const name = await page.locator('#peek-title').evaluate(e => {
    const rg = document.createRange(); rg.selectNodeContents(e);
    return { shown: e.getBoundingClientRect().width, full: rg.getBoundingClientRect().width };
  });
  // A wide window keeps its trail beside the name (the label is the phone's).
  if (!phone(page)) return;
  const b = await box(page, '#peek-title-row > .nav-back-btn');
  expect(b.w).toBeGreaterThanOrEqual(44); expect(b.h).toBeGreaterThanOrEqual(44);
  expect((await box(page, '#peek-title-row > .nav-back-btn .nav-back-lbl')).w, 'the label is for a screen reader').toBeLessThanOrEqual(1);
  expect(name.shown, 'the whole name shows: ' + JSON.stringify(name)).toBeGreaterThanOrEqual(name.full - 0.5);
});
