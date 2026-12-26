// The right-click menu is amux's own (owner, 2026-12-25): "I want to be able to
// right click and use the native amux functions for everything. Including links
// where I can open in a new tab, outside amux, or if its a link to a page open
// it inside the amux browser".
//
// Real: a mouse right-click on text and links in the page, the menu, and what
// each item does. The Mac app draws the same items as a macOS menu; here a
// stand-in for its bridge records what it is sent, and the app side is proved by
// desktop/test/page-context-menu-e2e.py. The amux browser's server is stubbed,
// so no Chrome starts.
import { test, expect, allowUnusedRoute } from './fixtures';
import type { Page } from '@playwright/test';

const W = 'rc-w';
const DOC = 'https://docs.example.com/document/d/1Ea19/edit';

async function boot(page: Page, mac = false) {
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  const list = /\/api\/sessions(?:\?.*)?$/;
  await page.route(list, r => r.request().method() === 'GET'
    ? r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: '/tmp/rc', provider: 'claude', tags: [], steering: [] }] }) : r.fallback());
  allowUnusedRoute(page, list);
  await page.addInitScript((on) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const w = window as any;
    w.__opened = []; w.__menus = []; w.__panes = [];
    window.open = ((u: any, _t: any, f: any) => { w.__opened.push([String(u), String(f || '')]); return null; }) as any;
    if (on) w.webkit = { messageHandlers: { amuxMenu: { postMessage: (m: any) => w.__menus.push(m) }, amuxPane: { postMessage: (m: any) => w.__panes.push(m) } } };
  }, mac);
  await page.goto('/');
  await page.waitForFunction(`typeof _ctxMenuRoute === 'function' && typeof sessions !== 'undefined' && sessions.some(s => s.name === '${W}')`);
}
// A box of our own over the page, so no re-render takes it away mid-test.
async function put(page: Page, html: string) {
  await page.evaluate(h => {
    document.getElementById('rc-box')?.remove();
    const d = document.createElement('div');
    d.id = 'rc-box'; d.innerHTML = h;
    d.style.cssText = 'position:fixed;top:120px;left:16px;width:340px;padding:12px;z-index:200;background:var(--bg);color:var(--text)';
    document.body.appendChild(d);
  }, html);
}
const labels = async (page: Page) => (await page.locator('#file-ctx-menu .card-menu-item').allTextContents()).map(s => s.trim());
const pick = (page: Page, key: string) => page.locator(`#file-ctx-menu [data-act="${key}"]`).click();
const selectAll = (page: Page, sel: string) => page.evaluate(s => {
  (document.activeElement as HTMLElement | null)?.blur();
  const r = document.createRange(); r.selectNodeContents(document.querySelector(s)!);
  getSelection()!.removeAllRanges(); getSelection()!.addRange(r);
}, sel);
// Did the page take this right-click, or leave it to the system menu?
const taken = (page: Page, sel: string, init: any = {}) => page.evaluate(([s, i]) => {
  const el = document.querySelector(s as string)!, r = el.getBoundingClientRect();
  return !el.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, button: 2, clientX: r.left + 5, clientY: r.top + 5, ...(i as any) }));
}, [sel, init] as const);
const phone = (info: any) => !!info.project.use.hasTouch;

test('a link: amux browser, new tab, new window, copy', async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click; the last test covers it');
  await boot(page);
  await put(page, `<a id="rc-a" href="${DOC}" target="_blank">the term sheet</a>`);
  await page.locator('#rc-a').click({ button: 'right' });
  expect((await labels(page)).slice(0, 4)).toEqual(['Open in amux Browser', 'Open in new tab', 'Open in new window', 'Copy link']);
  const box = (await page.locator('#file-ctx-menu').boundingBox())!, vp = page.viewportSize()!;
  expect(box.x >= 0 && box.y >= 0 && box.x + box.width <= vp.width && box.y + box.height <= vp.height, 'inside the window').toBe(true);
  await page.screenshot({ path: info.outputPath('link-menu.png') });
  await pick(page, 'tab');
  await expect(page.locator('#file-ctx-menu')).toHaveCount(0);
  await page.locator('#rc-a').click({ button: 'right' });
  await pick(page, 'window');
  const opened = await page.evaluate(() => (window as any).__opened);
  expect(opened.map((o: any) => o[0])).toEqual([DOC, DOC]);
  expect(opened[1][1], 'a window has a size, so it is not another tab').toContain('popup');
});

test('a link to this amux opens here, and offers no amux browser', async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click');
  await boot(page);
  await put(page, '<a id="rc-a" href="/#view=board">the board</a>');
  await page.locator('#rc-a').click({ button: 'right' });
  expect((await labels(page)).slice(0, 4)).toEqual(['Open', 'Open in new tab', 'Open in new window', 'Copy link']);
  await pick(page, 'open');
  await expect.poll(() => page.evaluate(() => (0, eval)('activeView'))).toBe('board');
});

test('Open in amux Browser loads the page there, in a tab that has nothing open', async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click');
  const starts: any[] = [];
  let open: any[] = [{ session: 'amux', title: 'Mail', url: 'https://mail.example.com/', profile: 'p' }];
  await page.route('**/api/browser/**', r => {
    const u = r.request().url();
    if (u.includes('/browser/start')) {
      const b = JSON.parse(r.request().postData() || '{}'); starts.push(b);
      open = [...open, { session: b.session, title: 'Doc', url: b.url, profile: 'p' }];
      return r.fulfill({ json: { ok: true, profile: 'p', launch_url: b.url } });
    }
    if (u.includes('/browser/routing/request')) {
      const q = JSON.parse(r.request().postData() || '{}');
      if (q.verb === 'start') { starts.push({ ...q.body, session: q.session }); return r.fulfill({ json: { ok: true, profile: 'p', launch_url: q.body.url } }); }
      return r.fulfill({ json: { ok: true } });
    }
    if (u.includes('/browser/control')) return r.fulfill({ json: { open, control: null } });
    if (u.includes('/browser/profiles')) return r.fulfill({ json: { profiles: [], chrome_profiles: [], backends: ['native'] } });
    if (u.includes('/browser/screenshot')) return r.fulfill({ status: 503, json: { error: 'stub' } });
    return r.fulfill({ json: {} });
  });
  await boot(page);
  await page.evaluate(w => (window as any).openPeek(w), W);
  await expect(page.locator('#peek-overlay')).toHaveClass(/active/);
  await put(page, `<a id="rc-a" href="${DOC}">the term sheet</a>`);
  await page.locator('#rc-a').click({ button: 'right' });
  await pick(page, 'amux-browser');
  await expect.poll(() => starts.length, { timeout: 15000 }).toBe(1);
  expect(starts[0].url).toBe(DOC);
  expect(starts[0].session, 'the open Mail page is left alone').toBe('owner-tab-2');
  expect(await page.evaluate(() => (0, eval)('activeView'))).toBe('browser');
  await expect(page.locator('#peek-overlay'), 'the worker does not cover the browser').not.toHaveClass(/active/);

  // A new amux tab takes the address from storage, once.
  const token = await page.evaluate(u => { localStorage.setItem('amux_bw_open_tok1', JSON.stringify({ url: u, at: Date.now() })); return 'tok1'; }, DOC + '?2');
  await page.evaluate(t => (window as any)._handleDeeplink('#browser=amux&open=' + t), token);
  await expect.poll(() => starts.length, { timeout: 15000 }).toBe(2);
  expect(starts[1].url).toBe(DOC + '?2');
  expect(await page.evaluate(() => localStorage.getItem('amux_bw_open_tok1'))).toBeNull();
  // An address in the hash itself drives nothing.
  await page.evaluate(() => (window as any)._handleDeeplink('#browser=amux&open=https://evil.example.com'));
  await page.waitForTimeout(800);
  expect(starts.length).toBe(2);
});

test('selected text: copy, look up, read aloud, search; the highlight menu steps aside', async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click');
  await boot(page);
  await page.evaluate(w => (window as any).openPeek(w), W);
  await expect(page.locator('#peek-overlay')).toHaveClass(/active/);
  await page.evaluate(() => {
    const d = document.createElement('div'); d.id = 'rc-in'; d.style.cssText = 'position:absolute;top:200px;left:20px;z-index:50;padding:8px;background:var(--bg)';
    d.innerHTML = '<span id="rc-t">50/50, but each half is earned</span>';
    document.getElementById('peek-overlay')!.appendChild(d);
  });
  await page.waitForTimeout(400);
  await selectAll(page, '#rc-t');
  await expect(page.locator('#peek-sel-popover')).toBeVisible();
  await page.screenshot({ path: info.outputPath('highlight-menu.png') });
  await page.locator('#rc-t').click({ button: 'right' });
  expect(await labels(page)).toEqual(['Copy', 'Look up', 'Read aloud', 'Pin to worker', 'Search with Google']);
  await expect(page.locator('#peek-sel-popover'), 'one menu at a time').toBeHidden();
  await page.screenshot({ path: info.outputPath('text-menu.png') });
  await page.route('**/api/lookup', r => r.fulfill({ json: { text: 'Vesting, explained.' } }));
  await pick(page, 'lookup');
  await expect(page.locator('#peek-lookup-result')).toHaveText('Vesting, explained.');
  await expect(page.locator('#peek-lookup-query')).toHaveText('50/50, but each half is earned');
});

test('a selected link offers both: the link first, then the text', async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click');
  await boot(page);
  await put(page, `<a id="rc-a" href="${DOC}">${DOC}</a><p id="rc-p">https://plain.example.com/page</p>`);
  await selectAll(page, '#rc-a');
  await page.locator('#rc-a').click({ button: 'right' });
  const both = await labels(page);
  expect(both.slice(0, 5)).toEqual(['Open in amux Browser', 'Open in new tab', 'Open in new window', 'Copy link', 'Copy']);
  expect(both).toContain('Read aloud');
  await expect(page.locator('#file-ctx-menu .card-menu-sep')).toHaveCount(2);
  await page.keyboard.press('Escape');
  await expect(page.locator('#file-ctx-menu')).toHaveCount(0);
  await selectAll(page, '#rc-p');
  expect(await taken(page, '#rc-p')).toBe(true);
  expect((await labels(page))[0], 'an address in plain text is a link too').toBe('Open in amux Browser');
});

test('the system menu stays for text boxes, pictures, empty space and Shift', async ({ page }) => {
  await boot(page);
  await put(page, `<textarea id="rc-ta">draft</textarea><img id="rc-img" width="20" height="20" src="data:image/gif;base64,R0lGODlhAQABAAAAACw="><div id="rc-e" style="height:20px"></div><a id="rc-a" href="${DOC}">link</a><a id="rc-m" href="mailto:a@example.com">mail</a>`);
  await page.evaluate(() => getSelection()!.removeAllRanges());
  for (const s of ['#rc-ta', '#rc-img', '#rc-e', '#rc-m']) expect(await taken(page, s), s).toBe(false);
  expect(await taken(page, '#rc-a', { shiftKey: true }), 'Shift').toBe(false);
  await expect(page.locator('#file-ctx-menu')).toHaveCount(0);
});

test("a worker's card opens its own menu at the pointer", async ({ page }, info) => {
  test.skip(phone(info), 'a phone has no right-click');
  await boot(page);
  await page.evaluate(() => (window as any).switchView('sessions'));
  const card = page.locator(`.card[data-session="${W}"]`);
  await expect(card).toBeVisible();
  const at = await card.evaluate(c => { const r = c.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + 14 }; });
  await page.mouse.click(at.x, at.y, { button: 'right' });
  const menu = page.locator(`#menu-${W}`);
  await expect(menu).toBeVisible();
  const b = (await menu.boundingBox())!, vp = page.viewportSize()!;
  expect(b.x >= 0 && b.y >= 0 && b.x + b.width <= vp.width && b.y + b.height <= vp.height, 'inside the window').toBe(true);
  expect(Math.abs(b.x - at.x) < 4 || b.x + b.width > vp.width - 12, 'at the pointer').toBe(true);
  await page.screenshot({ path: info.outputPath('card-menu.png') });
  await page.keyboard.press('Escape');
  await page.mouse.click(5, vp.height - 5);
  await expect(menu).toBeHidden();
});

test('in the Mac app the items go to a macOS menu, and its answer runs one', async ({ page }, info) => {
  test.skip(phone(info), 'the Mac app has a mouse');
  await boot(page, true);
  await put(page, `<a id="rc-a" href="${DOC}">link</a>`);
  expect(await taken(page, '#rc-a')).toBe(true);
  await expect(page.locator('#file-ctx-menu'), 'no page menu under the macOS one').toHaveCount(0);
  const m = await page.evaluate(() => (window as any).__menus.at(-1));
  expect(m.items.map((i: any) => i.sep ? '-' : i.title)).toEqual(['Open in amux Browser', 'Open in New Tab', 'Open in Default Browser', '-', 'Copy Link']);
  expect(m.items[2].external).toBe(DOC);
  expect(m.items[4].copy).toBe(DOC);
  // Not done by the app: the page does it. A stale or repeated answer does nothing.
  await page.evaluate(t => { const w = window as any; w._ctxMenuPicked('old', 2, false); w._ctxMenuPicked(t, 2, false); w._ctxMenuPicked(t, 2, false); }, m.token);
  expect(await page.evaluate(() => (window as any).__opened.map((o: any) => o[0]))).toEqual([DOC]);
});

test('a long press on a phone keeps the phone\'s own menu', async ({ page }, info) => {
  test.skip(!phone(info), 'the phone');
  await boot(page);
  await put(page, `<a id="rc-a" href="${DOC}">link</a>`);
  const fine = await page.evaluate(() => matchMedia('(any-pointer: fine)').matches);
  test.skip(fine, 'this engine reports a mouse as well');
  expect(await taken(page, '#rc-a')).toBe(false);
});
