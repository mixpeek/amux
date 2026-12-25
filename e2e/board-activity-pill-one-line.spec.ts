import {test, expect} from './fixtures';

// The owner, 2026-12-25, with a screenshot of the Board page: one worker's pill in the
// "who is working now" row showed its linked card title a word per line, stretching the
// pill into a tall oval beside its one-line neighbours. Each pill stays one line high.
test('a worker pill above the board stays one line however long its card title is', async ({page}) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const long = 'PQ/crypto audit: user-added secrets plus API keys, post-quantum readiness and strength across every service we run';
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: [
    {name: 'pilltest', running: true, status: 'active', dir: '/tmp',
     runtime_board: {measured: true, runtime_status: 'active', observed_card_id: 'PILL-1', status: 'unlinked'}},
    {name: 'pillshort', running: true, status: 'active', dir: '/tmp',
     runtime_board: {measured: true, runtime_status: 'active', status: 'cardless-allowed'}},
  ]}));
  await page.route(/\/api\/board(?:\?.*)?$/, r => r.fulfill({json: [
    {id: 'PILL-1', title: long, status: 'doing', session: 'pilltest', type: 'chore', created: 1, updated: 1},
  ]}));
  await page.goto('/#view=board');
  const pill = page.locator('#board-columns-activity .board-activity-item[data-worker="pilltest"]');
  const short = page.locator('#board-columns-activity .board-activity-item[data-worker="pillshort"]');
  await expect(pill).toBeVisible();
  await expect(short).toBeVisible();
  // The title really is there, so a pass is not an empty pill.
  await expect(pill.locator('.board-activity-task')).toContainText('PQ/crypto audit');
  // One read of the live DOM: the strip redraws as reads land, so two separate boundingBox
  // calls can straddle a redraw and find the element gone.
  await expect.poll(() => page.evaluate(() => {
    const q = (w: string) => document.querySelector(`#board-columns-activity .board-activity-item[data-worker="${w}"]`) as HTMLElement | null;
    const a = q('pilltest'), b = q('pillshort'), t = a?.querySelector('.board-activity-task') as HTMLElement | null;
    if (!a || !b || !t) return 'missing';
    const cs = getComputedStyle(t), line = parseFloat(cs.lineHeight) || parseFloat(cs.fontSize) * 1.5;
    const h = a.getBoundingClientRect().height, hs = b.getBoundingClientRect().height, th = t.getBoundingClientRect().height;
    return h <= hs + 2 && th <= line + 2 ? 'one line' : `pill ${h}px beside ${hs}px, title ${th}px for a ${line}px line`;
  }), {timeout: 10000}).toBe('one line');
});
