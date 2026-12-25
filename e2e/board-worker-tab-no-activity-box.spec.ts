import {test, expect} from './fixtures';

// The owner, 2026-12-25, with a screenshot of a worker's Board tab: "Get rid of
// this in the board". The box repeated the worker whose page this already is
// ("Working · task link missing or out of date", Open terminal) above its columns.
test("a working worker's Board tab goes from the toolbar to the cards, with no activity box", async ({page}) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  // A running worker with an unlinked card is the state in the screenshot.
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: [{
    name: 'boxtest', running: true, status: 'active', dir: '/tmp',
    runtime_board: {measured: true, runtime_status: 'active', observed_card_id: 'BOX-1', status: 'unlinked'},
  }]}));
  await page.route(/\/api\/sessions\/boxtest\/peek\?/, r =>
    r.fulfill({json: {name: 'boxtest', live: 'working', history: ''}}));
  await page.route(/\/api\/board(?:\?.*)?$/, r => r.fulfill({json:
    Array.from({length: 40}, (_, i) => ({
      id: `BOX-${i + 1}`, title: `Card ${i + 1} with a long enough title to wrap`,
      status: 'todo', session: 'boxtest', type: 'chore', created: 1, updated: 1,
    }))}));
  await page.goto('/');

  // The global board still says who is working, so this worker does count as live.
  await page.evaluate(() => (window as any).switchView('board'));
  await expect(page.locator('#board-columns-activity [data-worker="boxtest"]')).toBeVisible();

  await page.evaluate(() => (window as any).openPeek('boxtest'));
  await page.locator('#peek-tab-issues').click();
  const panel = page.locator('#peek-issues-panel');
  for (const view of ['kanban', 'list']) {
    await page.evaluate(v => (window as any).setPeekIssuesView(v), view);
    await expect(panel.locator('[data-id="BOX-1"]').first()).toBeVisible();
    await expect(panel.locator('.board-activity'), view).toHaveCount(0);
    await expect(panel, view).not.toContainText('Open terminal');
  }

  // The tab still scrolls as one page, toolbar included (owner, 2026-09-16).
  const first = panel.locator('[data-id="BOX-1"]').first();
  const before = (await first.boundingBox())!.y;
  await panel.evaluate(el => { el.scrollTop = el.scrollHeight; });
  await expect.poll(async () => (await first.boundingBox())?.y ?? before).toBeLessThan(before - 50);
});
