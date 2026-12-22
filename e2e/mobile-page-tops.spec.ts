// Phone tops for Email, Connectors, Scheduler and Board (owner, 2026-10-14:
// "do the same for the other mobile pages"): at phone width the explanations
// fold away, long button labels shorten, nothing overflows sideways; on a
// desktop width all of it is still there.
import { test, expect } from './fixtures';

const shown = (page: any, sel: string) => page.evaluate((s: string) => {
  const e = document.querySelector(s) as HTMLElement | null;
  return !!e && getComputedStyle(e).display !== 'none';
}, sel);

test('phone width folds explanations and shortens labels; desktop keeps them', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const go = (v: string) => page.evaluate((v) => (window as any).switchView(v), v);

  await page.setViewportSize({ width: 390, height: 844 });
  await go('email');
  expect(await shown(page, '#email-view .email-about')).toBe(false);
  expect(await shown(page, '#email-view .email-about-btn')).toBe(true);
  await page.locator('#email-view .email-about-btn').click();
  expect(await shown(page, '#email-view .email-about'), 'the info button reveals the explanation').toBe(true);
  await go('connectors');
  expect(await shown(page, '.cx-intro')).toBe(false);
  expect(await shown(page, '.cx-add-noun')).toBe(false);
  await go('scheduler');
  expect(await shown(page, '.sx-new-text')).toBe(false);
  await expect(page.locator('.sx-new')).toHaveAttribute('aria-label', 'New schedule');
  await go('board');
  expect(await shown(page, '#board-view .board-page-heading p')).toBe(false);
  for (const v of ['email', 'connectors', 'scheduler', 'board']) {
    await go(v);
    expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth), v + ' overflows sideways').toBeLessThanOrEqual(0);
  }

  await page.setViewportSize({ width: 1400, height: 900 });
  await go('email');
  expect(await shown(page, '#email-view .email-about-btn')).toBe(false);
  await go('connectors');
  expect(await shown(page, '.cx-intro')).toBe(true);
  await go('scheduler');
  expect(await shown(page, '.sx-new-text')).toBe(true);
});

// The owner, 2026-12-06: "maximize usable screen real estate ... eliminate
// redundant headers". On a phone the Board has no second title (the tab says
// Board) and its + rides in the control row; the columns open on the first
// open column instead of on the collapsed Backlog and To Do stubs.
test('phone Board: no second title, the + in reach, an open column on the first screen', async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_col_collapsed', JSON.stringify(['backlog', 'todo']));
  });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any).switchView('board'));
  await expect(page.locator('#board-columns > .board-col.col-collapsed').first()).toBeAttached();
  await expect(page.locator('#board-view .board-page-heading h1'), 'no second "Board" title').toBeHidden();
  const plus = page.locator('#board-view .board-page-heading > button');
  await expect(plus).toBeVisible();
  const pb = (await plus.boundingBox())!;
  expect(pb.width, 'touch target').toBeGreaterThanOrEqual(44);
  expect(pb.x + pb.width, 'the + is on screen').toBeLessThanOrEqual(390);
  const row = (await page.locator('#board-view .board-control-row').boundingBox())!;
  expect(pb.y, 'the + shares the control row').toBeLessThan(row.y + row.height);
  // The first open column starts at the left edge, not behind the stubs.
  await expect.poll(() => page.evaluate(() => {
    const c = document.getElementById('board-columns')!;
    const f = c.querySelector(':scope > .board-col:not(.col-collapsed)') as HTMLElement;
    return Math.round(f.getBoundingClientRect().left - c.getBoundingClientRect().left);
  })).toBeLessThanOrEqual(24);
  // The stubs are still one swipe left, in order.
  await page.evaluate(() => { document.getElementById('board-columns')!.scrollLeft = 0; });
  await expect(page.locator('#board-columns > .board-col').first()).toHaveAttribute('data-col', 'backlog');

  await page.setViewportSize({ width: 1400, height: 900 });
  await expect(page.locator('#page-title'), 'a wide window names the page in its top bar').toHaveText('Board');
});

// Same request: the phone Scheduler keeps one row of pills (with the + at its
// end) and one sideways row of search and filters above the list.
test('phone Scheduler: the + rides the pills row and the filters share one row', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any).switchView('scheduler'));
  await expect(page.locator('#scheduler-view .sx-head-title h2')).toBeHidden();
  const plus = (await page.locator('#scheduler-view .sx-new').boundingBox())!;
  const pills = (await page.locator('#sched-pills').boundingBox())!;
  expect(plus.width, 'touch target').toBeGreaterThanOrEqual(44);
  expect(plus.x + plus.width, 'the + is on screen').toBeLessThanOrEqual(390);
  expect(plus.y, 'the + shares the pills row').toBeLessThan(pills.y + pills.height);
  const tops = await page.evaluate(() => ['#sched-search', '#sched-f-worker', '#sched-f-type', '#sched-f-status']
    .map(s => Math.round(document.querySelector(s)!.getBoundingClientRect().top)));
  expect(Math.max(...tops) - Math.min(...tops), 'search and filters on one row').toBeLessThanOrEqual(4);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth), 'no sideways page scroll').toBeLessThanOrEqual(0);

  await page.setViewportSize({ width: 1400, height: 900 });
  await expect(page.locator('#scheduler-view .sx-head-title h2'), 'desktop keeps its title').toBeVisible();
});
