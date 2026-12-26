// Highlighting text in a worker's view (owner, 2026-12-23): "When I highlight
// text in terminal and click cmd c it opens a new terminal for some reason.
// Also make sure whenever I highlight text this appears on every device."
//
// The cause: worker names in terminal output are links, and a click that was
// part of selecting (the first click of a double or triple click) opened that
// worker in place of the one being read, right before the Cmd+C. A name click
// now waits out a second click and is dropped when it became a selection; a
// drag that starts on a name selects text. Cmd+C copies and opens nothing.
// The highlight menu (Look up, Copy, Read aloud, Pin) shows for a selection in
// the terminal and the Chat tab, with a mouse and on a touch screen, where a
// phone changes the selection with no touch event the page sees.
import { test, expect, allowUnusedRoute } from './fixtures';
import type { Page } from '@playwright/test';

const W = 'sel-w';
const OTHER = 'sel-other-w';
const OUT = 'first line of worker output\nI landed it as 400e483c0 in the app, ask sel-other-w next\nthird line\n';

async function boot(page: Page) {
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');   // the live stream is cut so frames come from the stub only
  const rows = [W, OTHER].map(name => ({ name, running: true, status: 'idle', dir: '/tmp/' + name, provider: 'claude', tags: [], steering: [] }));
  const list = /\/api\/sessions(?:\?.*)?$/;
  await page.route(list, r => r.request().method() === 'GET' ? r.fulfill({ json: rows }) : r.fallback());
  allowUnusedRoute(page, list);   // the page may read the list from its cache first
  await page.route(/\/api\/sessions\/sel-[a-z-]+\/peek/, r => r.fulfill({ json: { name: W, output: OUT, history: '', pane_cols: 100 } }));
  const beacons: any[] = [];
  page.on('request', r => {
    if (r.url().endsWith('/api/client-debug') && r.method() === 'POST') {
      try { const b = JSON.parse(r.postData() || '{}'); if (b.kind === 'worker-name-link') beacons.push(b); } catch (e) { /* not JSON */ }
    }
  });
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    (window as any).__opened = [];
    (window as any).__winOpen = [];
    window.open = ((u: any) => { (window as any).__winOpen.push(String(u)); return null; }) as any;
  });
  await page.goto('/');
  await page.waitForFunction(`typeof openPeek === 'function' && typeof sessions !== 'undefined' && sessions.some(s => s.name === '${OTHER}')`);
  await page.evaluate((w) => {
    const g = window as any, real = g.openPeek;
    g.openPeek = function (n: string, ...rest: any[]) { g.__opened.push(n); return real.call(this, n, ...rest); };
    g.openPeek(w);
  }, W);
  await expect(page.locator('#peek-body')).toContainText('400e483c0');
  await expect(page.locator('#peek-body a.wk-name-link[data-worker="' + OTHER + '"]')).toHaveCount(1);
  // Opening a worker focuses its composer a moment later with a mouse.
  await page.waitForTimeout(300);
  return { beacons };
}

// The on-screen box of a piece of the terminal text.
async function textBox(page: Page, needle: string) {
  return page.locator('#peek-body').evaluate((b, s) => {
    const w = document.createTreeWalker(b, NodeFilter.SHOW_TEXT);
    let n: any;
    while ((n = w.nextNode())) {
      const i = n.data.indexOf(s);
      if (i >= 0) { const r = document.createRange(); r.setStart(n, i); r.setEnd(n, i + s.length); const c = [...r.getClientRects()].sort((x, y) => y.width - x.width)[0]; /* a name can wrap: its widest line */ return { l: c.left, r: c.right, t: c.top, b: c.bottom, y: c.top + c.height / 2 }; }
    }
    throw new Error('not on screen: ' + s);
  }, needle);
}

async function menuClearOfSelection(page: Page) {
  const pop = page.locator('#peek-sel-popover');
  await expect(pop).toBeVisible();
  const m = await page.evaluate(() => {
    const p = document.getElementById('peek-sel-popover')!.getBoundingClientRect();
    const s = getSelection()!.getRangeAt(0).getBoundingClientRect();
    return { p: { t: p.top, b: p.bottom, l: p.left, r: p.right }, s: { t: s.top, b: s.bottom }, vw: innerWidth, vh: innerHeight };
  });
  expect(m.p.b <= m.s.t || m.p.t >= m.s.b, 'the menu does not cover the selected line').toBe(true);
  expect(m.p.l >= 0 && m.p.r <= m.vw && m.p.t >= 0 && m.p.b <= m.vh, 'the menu is inside the window').toBe(true);
  return m;
}

test('selecting terminal text shows the menu, and Cmd+C copies without opening anything', async ({ page, context }) => {
  await boot(page);
  const pages = context.pages().length;
  const navs: string[] = [];
  const url = page.url();
  // The worker's own history entry is noted 350 ms after it opens, at this same
  // address. A load of this address would drop __opened, checked below.
  page.on('framenavigated', f => { if (f === page.mainFrame() && f.url() !== url) navs.push(f.url()); });
  const a = await textBox(page, 'landed');
  const b = await textBox(page, '400e483c0');
  await page.mouse.move(a.l + 1, a.y);
  await page.mouse.down();
  await page.mouse.move(b.r - 1, b.y, { steps: 6 });
  await page.mouse.up();
  await expect.poll(() => page.evaluate(() => String(getSelection()))).toBe('landed it as 400e483c0');
  await menuClearOfSelection(page);
  for (const id of ['peek-sel-lookup', 'peek-sel-copy', 'peek-sel-read', 'peek-sel-pin']) await expect(page.locator('#' + id)).toBeVisible();

  await page.evaluate(() => document.addEventListener('copy', e => { (window as any).__copied = (e as ClipboardEvent).clipboardData?.getData('text/plain'); }));
  await page.keyboard.press('Meta+c');
  await page.waitForTimeout(600);
  expect(await page.evaluate(() => (window as any).__copied), 'Cmd+C copied the selection').toBe('landed it as 400e483c0');
  expect(context.pages().length, 'no new tab or window').toBe(pages);
  expect(navs, 'no navigation').toEqual([]);
  expect(page.url()).toBe(url);
  expect(await page.evaluate(() => (window as any).__winOpen)).toEqual([]);
  expect(await page.evaluate(() => (window as any).__opened), 'no worker opened').toEqual([W]);
  expect(await page.evaluate(() => (0, eval)('peekSession'))).toBe(W);
});

// A mouse gesture. A phone selects with a long press, which the touch test
// below covers; WebKit's iPhone emulation draws no selection for a mouse.
const mouseOnly = (info: { project: { use: { hasTouch?: boolean } } }) =>
  test.skip(!!info.project.use.hasTouch, 'a mouse gesture; the touch test covers a phone');

test('double-clicking a worker name in the terminal selects it and opens nothing', async ({ page }, info) => {
  mouseOnly(info);
  const { beacons } = await boot(page);
  const n = await textBox(page, OTHER);
  // Two clicks 200 ms apart, as a person double clicks (the open waits 300 ms),
  // not the instant pair dblclick() sends.
  const x = n.l + (n.r - n.l) * 0.7;
  await page.evaluate(() => { (window as any).__clicks = []; document.addEventListener('click', (e: any) => { if (e.target.closest?.('a.wk-name-link')) (window as any).__clicks.push(e.detail); }, true); });
  await page.mouse.click(x, n.y);
  await page.waitForTimeout(200);
  await page.mouse.down({ clickCount: 2 });
  await page.mouse.up({ clickCount: 2 });
  await page.waitForTimeout(700);
  expect(await page.evaluate(() => (window as any).__clicks), 'both clicks landed on the name').toEqual([1, 2]);
  expect(await page.evaluate(() => (window as any).__opened), 'the double click opened no worker').toEqual([W]);
  expect(await page.evaluate(() => (0, eval)('peekSession'))).toBe(W);
  expect(await page.evaluate(() => String(getSelection()).length), 'part of the name is selected').toBeGreaterThan(0);
  await expect(page.locator('#peek-sel-popover')).toBeVisible();
  expect(beacons.map(x => x.verdict)).toContain('selection_kept');
  expect(beacons.map(x => x.verdict)).not.toContain('opened');
  await page.keyboard.press('Meta+c');
  await page.waitForTimeout(400);
  expect(await page.evaluate(() => (0, eval)('peekSession')), 'Cmd+C after it opens nothing either').toBe(W);

  // A single click on the name still opens that worker.
  await page.evaluate(() => getSelection()!.removeAllRanges());
  await page.locator('#peek-body a.wk-name-link[data-worker="' + OTHER + '"]').click();
  await expect.poll(() => page.evaluate(() => (window as any).__opened)).toEqual([W, OTHER]);
  await expect.poll(() => beacons.map(x => x.verdict)).toContain('opened');
});

test('a drag that starts on a worker name selects text instead of dragging the link', async ({ page }, info) => {
  mouseOnly(info);
  await boot(page);
  const n = await textBox(page, OTHER);
  const t = await textBox(page, 'next');
  await page.mouse.move(n.l + 8, n.y);
  await page.mouse.down();
  await page.mouse.move(t.r - 1, t.y, { steps: 6 });
  await page.mouse.up();
  await page.waitForTimeout(500);
  expect(await page.evaluate(() => String(getSelection())), 'the drag selected text').toMatch(/next$/);
  expect(await page.evaluate(() => (window as any).__opened)).toEqual([W]);
  await menuClearOfSelection(page);
});

test('selecting text on the Chat tab shows the menu too', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => {
    const b = document.getElementById('peek-body')!;
    b.classList.add('peek-chat');
    b.innerHTML = '<div class="chat-bubble"><p>The reply says the build is green and ready to land.</p></div>';
    const p = b.querySelector('p')!.firstChild!;
    const r = document.createRange(); r.setStart(p, 4); r.setEnd(p, 23);
    (document.activeElement as HTMLElement | null)?.blur(); getSelection()!.removeAllRanges(); getSelection()!.addRange(r);
  });
  await menuClearOfSelection(page);
});

// Puts a message body in the worker's Outbound tab and selects part of it, as
// a long press would. The tab loads its (empty) list first, then the text goes in.
async function selectInOutbound(page: Page) {
  await page.evaluate(() => (window as any).setPeekTab('outbound'));
  await expect(page.locator('#peek-outbound-panel')).toBeVisible();
  await page.waitForTimeout(800);
  await page.evaluate(() => {
    const panel = document.getElementById('peek-outbound-panel')!;
    const d = document.createElement('div');
    d.id = 'sel-ob-body';
    d.style.padding = '24px';
    d.textContent = 'Hi Sam, the approved reply goes out at nine tomorrow.';
    panel.prepend(d);
    const t = d.firstChild!;
    const r = document.createRange(); r.setStart(t, 8); r.setEnd(t, 26);
    (document.activeElement as HTMLElement | null)?.blur(); getSelection()!.removeAllRanges(); getSelection()!.addRange(r);
  });
}

test('selecting a message in the Outbound tab shows the menu; a text box keeps its own', async ({ page }) => {
  await boot(page);
  await selectInOutbound(page);
  await menuClearOfSelection(page);
  // Text selected inside a text box (editing that message) is the box's own
  // editing, not the menu's.
  await page.evaluate(() => {
    const i = document.createElement('textarea');
    i.value = 'a draft in the box';
    document.getElementById('peek-outbound-panel')!.prepend(i);
    i.focus(); i.setSelectionRange(2, 7);
  });
  await page.waitForTimeout(500);
  await expect(page.locator('#peek-sel-popover')).toBeHidden();
});

test.describe('on a touch screen', () => {
  test.use({ hasTouch: true, isMobile: true });

  test('a selection the phone made shows the menu below it, clear of the system menu', async ({ page }) => {
    await boot(page);
    expect(await page.evaluate(() => matchMedia('(pointer: coarse)').matches), 'a coarse pointer').toBe(true);
    // A long press or a handle drag: the selection changes with no touchend.
    await page.evaluate(() => {
      const b = document.getElementById('peek-body')!;
      const w = document.createTreeWalker(b, NodeFilter.SHOW_TEXT);
      let n: any;
      while ((n = w.nextNode())) { const i = n.data.indexOf('landed'); if (i >= 0) { const r = document.createRange(); r.setStart(n, i); r.setEnd(n, i + 6); (document.activeElement as HTMLElement | null)?.blur(); getSelection()!.removeAllRanges(); getSelection()!.addRange(r); return; } }
    });
    const m = await menuClearOfSelection(page);
    expect(m.p.t, 'below the selection').toBeGreaterThanOrEqual(m.s.b);
    const h = await page.locator('#peek-sel-copy').evaluate(e => e.getBoundingClientRect().height);
    expect(h, 'a 44px touch target').toBeGreaterThanOrEqual(44);
    // Clearing the selection hides it.
    await page.evaluate(() => getSelection()!.removeAllRanges());
    await expect(page.locator('#peek-sel-popover')).toBeHidden();
  });

  // Owner, 2026-12-23, on his iPhone in a worker's Outbound tab: only iOS's
  // "Copy Link with Highlight" showed for a selected message body.
  test('a selection in the Outbound tab shows the menu on a phone', async ({ page }) => {
    await boot(page);
    await selectInOutbound(page);
    const m = await menuClearOfSelection(page);
    expect(m.p.t, 'below the selection').toBeGreaterThanOrEqual(m.s.b);
  });
});
