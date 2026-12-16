// Ctrl/Cmd-click and Shift-click select workers for a bulk action (owner,
// 2026-12-07: "control-select multiple workers and that way I can do a bulk
// delete of, say, stopped workers ... through a Control and Shift select").
//
// The fleet is served by a routed /api/sessions with the event stream cut, so
// no background refresh replaces it mid-test. Deletes are routed and recorded:
// nothing reaches a real worker.
import { test, expect } from './fixtures';

const mk = (name: string, extra: any = {}) => ({ name, tags: [], dir: '/tmp', running: false, lifecycle: 'active', ...extra });
const FLEET = [
  mk('ms-run', { running: true, status: 'idle' }),
  mk('ms-stop1'), mk('ms-stop2'), mk('ms-stop3'),
  mk('ms-paused', { lifecycle: 'paused' }),
];

async function setup(page: any, routeDeletes = false) {
  const deleted: string[] = [];
  await page.route('**/api/events**', (route: any) => route.abort());
  await page.route(/\/api\/sessions(\?.*)?$/, (route: any) => route.request().method() === 'GET'
    ? route.fulfill({ json: FLEET }) : route.fallback());
  if (routeDeletes) await page.route(/\/api\/sessions\/[^/]+\/delete$/, (route: any) => {
    deleted.push(decodeURIComponent(route.request().url().split('/').slice(-2)[0]));
    return route.fulfill({ json: { ok: true } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._wselClick === 'function'
    && typeof (window as any).fetchSessions === 'function');
  await page.evaluate(async () => {
    const g = globalThis as any;
    g.eval('activeTag = ""; hiddenTags.clear(); filterProviders.clear(); filterModels.clear(); searchQuery = ""; sortMode = "alpha"');
    await g.fetchSessions();
    g.render();
  });
  await expect(page.locator('#cards .card[data-session="ms-stop3"]')).toBeVisible();
  return deleted;
}
const selected = (page: any) => page.evaluate(() =>
  [...document.querySelectorAll('#cards .card.wsel-on')].map((c: any) => c.dataset.session).sort());
const card = (page: any, n: string) => page.locator(`#cards .card[data-session="${n}"] .card-name`);
const bar = (page: any) => page.locator('#worker-selbar');

test('Ctrl and Cmd click toggle one worker, Shift click adds the range, and the bar acts on them', async ({ page }) => {
  const deleted = await setup(page, true);
  // Screen order of the shown main cards, so the range assertion does not
  // depend on the sort the dashboard picked.
  const order: string[] = await page.evaluate(() =>
    [...document.querySelectorAll('#cards .card[data-session]')].map((c: any) => c.dataset.session)
      .filter((n: string) => n.startsWith('ms-')));
  const stopped = order.filter(n => n.startsWith('ms-stop'));
  expect(stopped).toHaveLength(3);

  // Shift starts a selection with this one card (with nothing selected, a
  // Ctrl or Cmd click opens the worker in a new tab: see the last test), and
  // does not fold or open it.
  await card(page, stopped[0]).click({ modifiers: ['Shift'] });
  expect(await selected(page)).toEqual([stopped[0]]);
  await expect(page.locator(`#cards .card[data-session="${stopped[0]}"]`)).not.toHaveClass(/expanded/);
  await expect(page.locator('#peek-overlay')).not.toHaveClass(/active/);
  await expect(bar(page)).toContainText('1 selected');

  // Shift adds every shown card between the anchor and this one.
  await card(page, stopped[2]).click({ modifiers: ['Shift'] });
  const range = order.slice(order.indexOf(stopped[0]), order.indexOf(stopped[2]) + 1).sort();
  expect(await selected(page)).toEqual(range);

  // Cmd toggles too, and a second toggle removes.
  await card(page, 'ms-run').click({ modifiers: ['Meta'] });
  expect(await selected(page)).toContain('ms-run');
  await card(page, 'ms-run').click({ modifiers: ['Meta'] });
  expect(await selected(page)).not.toContain('ms-run');
  await card(page, 'ms-run').click({ modifiers: ['Control'] });

  // The highlight survives a full re-render.
  await page.evaluate(() => (globalThis as any).render());
  expect(await selected(page)).toEqual([...range, 'ms-run'].sort());

  // Each button counts only the workers its action applies to.
  const n = range.length + 1;
  await expect(bar(page)).toContainText(n + ' selected');
  await expect(bar(page).getByRole('button', { name: 'Stop 1' })).toBeVisible();
  await expect(bar(page).getByRole('button', { name: 'Start ' + range.filter(x => x !== 'ms-run').length })).toBeVisible();
  await expect(bar(page).getByRole('button', { name: 'Delete ' + n })).toBeVisible();

  // Drop the running one, then delete only the stopped selection.
  await card(page, 'ms-run').click({ modifiers: ['Control'] });
  await bar(page).getByRole('button', { name: 'Delete ' + range.length }).click();
  await expect(page.locator('#modal-msg')).toContainText('Delete ' + range.length + ' worker');
  await page.locator('#modal-btns .btn.danger').click();
  await expect.poll(() => deleted.slice().sort()).toEqual(range);
  expect(deleted).not.toContain('ms-run');
});

test('the paused rows join the same selection, Escape clears it, and a plain click still folds a card', async ({ page }) => {
  await setup(page);
  await page.evaluate(() => { const g = globalThis as any; g.eval('pausedExpanded = true'); g._renderPausedSection(); });
  await card(page, 'ms-stop1').click({ modifiers: ['Shift'] });
  await page.locator('#paused-section .paused-card[data-session="ms-paused"] .paused-card-top').click({ modifiers: ['Control'], position: { x: 60, y: 4 } });
  await expect(page.locator('#paused-section .paused-card[data-session="ms-paused"]')).toHaveClass(/wsel-on/);
  await expect(bar(page)).toContainText('2 selected');
  await expect(bar(page).getByRole('button', { name: 'Resume 1' })).toBeVisible();

  // Escape clears on desktop. At phone widths the generic Escape backstop
  // claims the closed #board-edit-overlay as the open dialog and consumes the
  // key first (pre-existing), so a phone clears with the bar's own button.
  if ((page.viewportSize()?.width || 0) > 600) {
    await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    await page.keyboard.press('Escape');
  } else {
    await bar(page).getByRole('button', { name: 'Clear' }).click();
  }
  await expect(bar(page)).toHaveCount(0);
  expect(await selected(page)).toEqual([]);

  // No modifier: the card's own click behaviour is unchanged.
  await page.locator('#cards .card[data-session="ms-stop2"] .card-header-meta, #cards .card[data-session="ms-stop2"] .card-header').first().click({ position: { x: 4, y: 4 } });
  expect(await selected(page)).toEqual([]);
});

test('the card menu selects too, for a phone, and the bar fits a 375px screen', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 740 });
  await setup(page);
  await page.locator('#cards .card[data-session="ms-stop1"] .card-menu-btn').click();
  await page.locator('#menu-ms-stop1 [data-worker-action="select"]').click();
  expect(await selected(page)).toEqual(['ms-stop1']);
  const box = await bar(page).boundingBox();
  expect(box).not.toBeNull();
  expect(box!.x).toBeGreaterThanOrEqual(0);
  expect(box!.x + box!.width).toBeLessThanOrEqual(375);
  // The keyboard hint is desktop only; the bar stays one row on a phone.
  await expect(bar(page).locator('.worker-selbar-hint')).toBeHidden();
  expect(box!.height).toBeLessThan(80);
});

// Owner, 2026-12-16: "Cmd click should open a new tab". With nothing
// selected, a Cmd (or Ctrl) click on a card opens that worker in a new tab of
// the strip and leaves this tab where it was; once a selection is under way it
// toggles cards, as above.
test('Cmd click on a card with nothing selected opens the worker in a new tab', async ({ page }) => {
  await setup(page);
  const before = await page.evaluate(() => (globalThis as any).eval('_chromeTabs.length'));
  const activeBefore = await page.evaluate(() => (globalThis as any).eval('_chromeActiveId'));
  // On the card itself, away from the name (a real link, which a browser
  // opens in a tab of its own: worker-card-open-new-worker.spec.ts).
  await page.evaluate(() => {
    const c = document.querySelector('#cards .card[data-session="ms-run"]')!;
    c.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, metaKey: true, button: 0 }));
  });
  await expect.poll(() => page.evaluate(() => (globalThis as any).eval('_chromeTabs.length'))).toBe(before + 1);
  const r = await page.evaluate(() => { const g = globalThis as any; const id = g.eval('_chromeActiveId'); return { id, hash: g.eval('_chromeViewShared(' + id + ')') }; });
  expect(r.id).not.toBe(activeBefore);
  expect(r.hash).toBe('#peek=ms-run');
  expect(await selected(page)).toEqual([]);
});
