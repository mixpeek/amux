import {test, expect, Page, allowUnusedRoute} from './fixtures';
import {mkdtemp, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
// Top-level let/const in app.js are global bindings, not window properties.
declare const _nav: any;
declare const activeView: string;
declare const _HK_IS_MAC: boolean;
declare let _NAV_MAX: number;

// The owner, 2026-10-28: "create some kind of back functionality that doesnt take
// up a lot of real estate ... so i can go back to a previous page i had in
// amux some kind of breadcrumbs". One ‹ button at the left of the header,
// hidden until there is somewhere to go back to; a long press lists the
// recent places; the browser's Back and Mod+[ use the same history.

test.beforeEach(async ({page}) => {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: []}));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).navBack === 'function' && typeof _nav === 'object');
  await page.waitForFunction(() => _nav.pos === 0);
});

const view = (page: Page) => page.evaluate(() => activeView);
async function go(page: Page, v: string) {
  await page.evaluate(x => (window as any).switchView(x), v);
  await page.waitForFunction(x => !_nav.restoring && _nav.list[_nav.pos] && _nav.list[_nav.pos].id === x, v);
}

// The owner, 2026-12-26: "a back button so we can go backwards across pages and
// tabs". A tab has ‹ too: the Mac and phone apps have no browser Back. Beside the
// side tabs ‹ › are always drawn, dimmed with nowhere to go, so the title never
// moves; a narrow header draws ‹ alone, once it goes somewhere.
const wide = (page: Page) => page.evaluate(() => document.body.classList.contains('nav-side'));
const noBack = async (page: Page) => (await wide(page)) ? expect(page.locator('#nav-back-btn')).toBeDisabled() : expect(page.locator('#nav-back-btn')).toBeHidden();

test('‹ on a tab returns to the previous tab, and › goes forward again', async ({page}) => {
  const back = page.locator('#nav-back-btn'), fwd = page.locator('.header-row .nav-fwd-btn');
  await noBack(page);
  const start = await view(page), side = await wide(page);
  const titleX = () => page.evaluate(() => document.getElementById('page-title')!.getBoundingClientRect().x);
  const x0 = await titleX();
  await go(page, 'board');
  await go(page, 'scheduler');
  await expect(back).toHaveAttribute('title', /^Back to Board/);
  if (side) { await expect(fwd).toBeDisabled(); expect(await titleX()).toBe(x0); } else await expect(fwd).toBeHidden();
  // It joins the header's one row and nothing leaves the screen.
  const box = (await back.boundingBox())!, bell = (await page.locator('#notif-btn').boundingBox())!;
  expect(Math.abs(box.y + box.height / 2 - bell.y - bell.height / 2)).toBeLessThan(14);
  expect(await page.evaluate(() => { const r = document.querySelector('.header-row')!; return [...r.querySelectorAll('button')].filter(b => b.getClientRects().length && b.getBoundingClientRect().right > innerWidth + 1).map(b => b.id || b.className); })).toEqual([]);
  if (!side) { expect(box.width).toBeGreaterThanOrEqual(44); expect(box.height).toBeGreaterThanOrEqual(44); }
  await back.click();
  await expect.poll(() => view(page)).toBe('board');
  if (side) await expect(fwd).toHaveAttribute('title', /^Forward to Scheduler/);
  await back.click();
  await expect.poll(() => view(page)).toBe(start);
  await noBack(page);
  if (side) await fwd.click(); else await page.evaluate(() => (window as any).navForward());
  await expect.poll(() => view(page)).toBe('board');
});

test('Back still works after a reload', async ({page}) => {
  await go(page, 'board');
  await go(page, 'scheduler');
  await page.reload();
  await page.waitForFunction(() => typeof _nav === 'object' && _nav.pos === 2 && !_nav.restoring);
  await expect.poll(() => view(page)).toBe('scheduler');
  await page.locator('#nav-back-btn').click();
  await expect.poll(() => view(page)).toBe('board');
  await page.waitForFunction(() => !_nav.restoring);
  await page.goBack();
  await page.waitForFunction(() => _nav.pos === 0);
  expect(await view(page)).not.toBe('board');
});

test('a view\'s own sub-pages are steps, and Back from another tab returns to the one left', async ({page}) => {
  const lit = () => page.evaluate(() => (window as any)._navCurrent().page);
  await go(page, 'board');
  const first = await lit();
  expect(first).toBeTruthy();
  const other = first === 'needsyou' ? 'active' : 'needsyou';
  // Pressed as the person's click is: a phone folds these into a menu.
  await page.evaluate(t => (document.querySelector('.board-quick-filters button[data-tab="' + t + '"]') as HTMLElement).click(), other);
  await page.keyboard.press('Shift');
  await page.waitForFunction(t => !_nav.restoring && _nav.list[_nav.pos].page === t, other);
  await go(page, 'scheduler');
  await page.locator('#nav-back-btn').click();
  await expect.poll(() => view(page)).toBe('board');
  expect(await lit()).toBe(other);
  await page.waitForFunction(() => !_nav.restoring);
  await page.locator('#nav-back-btn').click();
  await expect.poll(lit).toBe(first);
  expect(await view(page)).toBe('board');
});

test('Messages: each conversation opened is a step with an address', async ({page}) => {
  await go(page, 'board');
  await go(page, 'messages');
  const cur = () => page.evaluate(() => (window as any)._navCurrent().sub);
  const open = async (c: string) => {
    await page.keyboard.press('Shift');   // a person's input: only that adds a step
    await page.evaluate(x => (window as any)._cvSelect(x), c);
    await page.waitForFunction(x => !_nav.restoring && _nav.list[_nav.pos].sub === x, c);
  };
  await page.waitForTimeout(1200);   // the view's own first pick settles in place
  await open('@mentions');
  await open('@later');
  expect(await page.evaluate(() => location.hash)).toBe('#view=messages&at=%40later');
  await page.evaluate(() => (window as any).navBack());
  await expect.poll(cur).toBe('@mentions');
  expect(await view(page)).toBe('messages');
});

test('back closes a file and returns to where it was opened from', async ({page}) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-nav-'));
  const f = join(dir, 'notes.md');
  await writeFile(f, '# Notes\n\nhello\n');
  await go(page, 'board');
  const before = await page.evaluate(() => _nav.pos);
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await page.waitForFunction(b => _nav.pos === b + 1, before);
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  await page.evaluate(() => (window as any).navBack());
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  await expect.poll(() => view(page)).toBe('board');
});

test('a long press lists recent places, newest first, and picking one goes there', async ({page}) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-nav-'));
  const f = join(dir, 'menu.md');
  await writeFile(f, '# Menu\n');
  const start = await view(page);
  await go(page, 'board');
  await go(page, 'scheduler');
  // The ‹ shows on a layer below a tab: the file's.
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await page.waitForFunction(() => !_nav.restoring && _nav.list[_nav.pos] && _nav.list[_nav.pos].k === 'file');
  await page.locator('#file-overlay .nav-back-btn').click({button: 'right'});
  const items = page.locator('#nav-history-menu .nav-history-item');
  await expect(items).toHaveCount(4);
  await expect(items.nth(0)).toHaveClass(/current/);
  await items.nth(3).click();
  await expect.poll(() => view(page)).toBe(start);
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  await expect(page.locator('#nav-history-menu')).toHaveCount(0);
});

test('Mod+[ and the browser\'s own Back go back too', async ({page}) => {
  await go(page, 'board');
  await go(page, 'scheduler');
  const mac = await page.evaluate(() => _HK_IS_MAC);
  await page.locator('body').click({position: {x: 5, y: 300}});
  await page.keyboard.press((mac ? 'Meta' : 'Control') + '+BracketLeft');
  await expect.poll(() => view(page)).toBe('board');
  await go(page, 'calendar');
  await page.goBack();
  await expect.poll(() => view(page)).toBe('board');
});

// Land review F1: past the cap the oldest place is dropped, and Back must
// still land on the right place (the stored browser indices did not shift).
test('back still lands on the right place after the oldest places are dropped', async ({page}) => {
  await page.evaluate(() => { _NAV_MAX = 3; });
  for (const v of ['board', 'scheduler', 'calendar', 'files', 'messages']) await go(page, v);
  expect(await page.evaluate(() => _nav.list.map((p: any) => p.id))).toEqual(['calendar', 'files', 'messages']);
  await page.evaluate(() => (window as any).navBack());
  await expect.poll(() => view(page)).toBe('files');
  await page.evaluate(() => (window as any).navBack());
  await expect.poll(() => view(page)).toBe('calendar');
  await noBack(page);
});

// Owner, 2026-10-29: "when i click a file i should have the same back button -
// make sure the back button is throughout amux ... and make sure its not in
// the way". The file view and the worker view cover the header, so each shows
// the same ‹ in its own title row, beside the title and never over it.
async function inRowBesideTitle(page: Page, back: string, title: string) {
  const [b, t] = await Promise.all([page.locator(back).boundingBox(), page.locator(title).boundingBox()]);
  expect(b && t, 'both drawn').toBeTruthy();
  // Same row: their centres line up.
  expect(Math.abs((b!.y + b!.height / 2) - (t!.y + t!.height / 2))).toBeLessThan(14);
  // Not in the way: it ends before the title starts.
  expect(b!.x + b!.width).toBeLessThanOrEqual(t!.x + 1);
}

test('a file shows the same back button in its own header, and it goes back', async ({page}) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-nav-'));
  const f = join(dir, 'plan.md');
  await writeFile(f, '# Plan\n\nhello\n');
  await go(page, 'board');
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await page.waitForFunction(() => !_nav.restoring && _nav.list[_nav.pos] && _nav.list[_nav.pos].k === 'file');
  const back = page.locator('#file-overlay .nav-back-btn');
  await expect(back).toBeVisible();
  await expect(back).toHaveAttribute('title', /Back to/);
  await inRowBesideTitle(page, '#file-overlay .nav-back-btn', '#file-title');
  await back.click();
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  await expect.poll(() => view(page)).toBe('board');
});

test('a worker shows the same back button beside its name, and it goes back', async ({page}) => {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: [{name: 'nav-w', running: true, status: 'idle', dir: '/tmp'}]}));
  await page.route(/\/api\/sessions\/nav-w\/peek\?/, r => r.fulfill({json: {name: 'nav-w', live: 'output', history: ''}}));
  allowUnusedRoute(page, /\/api\/sessions\/nav-w\/peek\?/);
  // Registered after the page loaded, so the worker list may not poll again first.
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);
  await go(page, 'board');
  await page.evaluate(() => (window as any).openPeek('nav-w'));
  await page.waitForFunction(() => _nav.list[_nav.pos] && _nav.list[_nav.pos].k === 'peek');
  const back = page.locator('#peek-overlay .nav-back-btn');
  await expect(back).toBeVisible();
  await inRowBesideTitle(page, '#peek-overlay .nav-back-btn', '#peek-title');
  await back.click();
  await expect(page.locator('#peek-overlay')).toBeHidden();
  await expect.poll(() => view(page)).toBe('board');
});
