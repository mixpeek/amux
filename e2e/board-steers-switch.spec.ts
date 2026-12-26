import { test, expect } from './fixtures';

// Owner, 2026-12-26: "should be able to set this in the board ux", on the
// worker Board tab's "Records only ... Set AMUX_BOARD_STEERS=1 in its scope"
// warning. The warning now carries a Starts cards switch that writes that key
// at the worker's scope, and the warning goes away once it is on.
const W = { name: 'steer-me', running: true, status: 'idle', dir: '/tmp', board_decompose: false,
  board_used: true, board_steers: false, auto_pickup: true };

test('the Board tab sets whether the board starts this worker\'s cards', async ({ page }) => {
  const writes: any[] = [];
  let steers = false;
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ ...W, board_steers: steers }] }));
  await page.route('**/api/scope', async r => {
    if (r.request().method() !== 'PUT') return r.fallback();
    const b = r.request().postDataJSON();
    writes.push(b);
    steers = b.value.AMUX_BOARD_STEERS === '1';
    return r.fulfill({ json: { ok: true } });
  });
  await page.goto('/#view=sessions');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  await page.waitForFunction(n => (globalThis as any).eval('sessions').some((s: any) => s.name === n), W.name);
  await page.evaluate(n => (window as any).openPeek(n), W.name);
  await page.locator('#peek-tab-issues').click();
  const note = page.locator('#peek-board-config details.row-note');
  await expect(note).toHaveClass(/warn/);
  await note.locator('summary').click();
  await expect(note).toContainText('Turn on Starts cards to let the board start them.');
  const sw = note.locator('.board-steers-switch');
  await expect(sw).toHaveAttribute('aria-checked', 'false');
  await sw.click();
  await expect.poll(() => writes.length).toBe(1);
  expect(writes[0]).toEqual({ level: 'worker', name: W.name, capability: 'env', value: { AMUX_BOARD_STEERS: '1' } });
  await expect(sw).toHaveAttribute('aria-checked', 'true');
  await expect(note, 'the records-only warning is gone once the board starts cards').not.toHaveClass(/warn/);
  await expect(note).not.toContainText('Records only');
  // And back off.
  await note.locator('.board-steers-switch').click();
  await expect.poll(() => writes.length).toBe(2);
  expect(writes[1].value).toEqual({ AMUX_BOARD_STEERS: '0' });
  await expect(note.locator('.board-steers-switch')).toHaveAttribute('aria-checked', 'false');
});
