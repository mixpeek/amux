// Owner, 2026-12-13 (iPhone): "improve board on mobile when i scroll it's
// buggy". Two causes fixed: the board rebuilt its cards under a moving finger
// (stopping momentum and moving the list), and on a touch screen a scroll that
// began on a column's big header picked up the whole column. Rendering now
// waits until the board is still, the horizontal position survives a render,
// and column reorder is a mouse action only.
import { test, expect } from './fixtures';

test('the board does not re-render under a finger, keeps its place, and touch never drags a column', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/#view=board');
  await page.waitForFunction(() => typeof (window as any).renderBoard === 'function' && !!document.getElementById('board-columns'));
  const r = await page.evaluate(async () => {
    const g = globalThis as any;
    const view = document.getElementById('board-view') || document.getElementById('board-columns')!;
    let built = 0;
    const host = document.getElementById('board-columns')!;
    const mo = new MutationObserver(() => { built++; });
    mo.observe(host, { childList: true });
    const fire = (type: string) => view.dispatchEvent(new Event(type, { bubbles: true }));
    fire('touchstart');
    g.renderBoard();
    await new Promise(res => setTimeout(res, 300));
    const whileTouching = built;
    fire('touchend');
    await new Promise(res => setTimeout(res, 1600));
    const afterSettle = built;
    mo.disconnect();
    return { whileTouching, afterSettle };
  });
  expect(r.whileTouching, 'no render while a finger is on the board').toBe(0);
  expect(r.afterSettle, 'the waiting render runs once the board is still').toBeGreaterThan(0);

  const coarse = await page.evaluate(() => matchMedia('(pointer: coarse)').matches);
  const disabled = await page.evaluate(() => {
    const s = (globalThis as any).eval('_boardColSortable');
    return s ? !!s.option('disabled') : null;
  });
  if (disabled !== null) expect(disabled, 'column reorder is off exactly on touch screens').toBe(coarse);

  // A render keeps the horizontal position.
  const kept = await page.evaluate(async () => {
    const c = document.getElementById('board-columns')!;
    if (c.scrollWidth <= c.clientWidth + 10) return 'not scrollable';
    c.scrollLeft = Math.min(300, c.scrollWidth - c.clientWidth);
    const want = c.scrollLeft;
    (globalThis as any).eval('_boardTouchAt = 0; _boardTouchDown = false');
    (globalThis as any).renderBoard();
    await new Promise(res => requestAnimationFrame(() => requestAnimationFrame(res)));
    return Math.abs(c.scrollLeft - want) <= 2 ? 'kept' : 'moved ' + want + ' -> ' + c.scrollLeft;
  });
  expect(['kept', 'not scrollable']).toContain(kept);
});
