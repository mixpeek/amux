import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';

// One frame and one page pattern on every tab (docs/design/page-system.md; owner,
// 2026-12-22: "apply it to the full amux experience across every tab every page").
// Widths are set here, so every project checks phone and desktop.

async function boot(page: Page, width: number, theme = 'light') {
  await page.setViewportSize({ width, height: 860 });
  await page.addInitScript(t => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_theme', t); }, theme);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._navSideSync === 'function' && typeof (window as any)._homeSimple === 'function');
  await page.evaluate(() => { (window as any)._homeSimple(false); (window as any).switchView('sessions'); });
}
const tabs = (page: Page) => page.evaluate(() => [...document.querySelectorAll<HTMLElement>('.tab-bar button[id^="tab-"]')].map(b => b.id.slice(4)).filter(t => !['everything', 'chat'].includes(t)));

for (const width of [360, 390, 768, 1100, 1440, 1920]) {
  test(`${width}px: every tab fits the window, and a wide one names its page once`, async ({ page }) => {
    test.setTimeout(120_000);
    await boot(page, width);
    const wide = width >= 1100, bad: string[] = []; let seen = 0;
    for (const t of await tabs(page)) {
      await page.evaluate(v => (window as any).switchView(v), t);
      await page.waitForTimeout(220);
      const r = await page.evaluate(id => {
        const label = document.querySelector('#tab-' + id + ' .tab-lbl')!.textContent!.trim(), title = document.getElementById('page-title')!;
        const shown = getComputedStyle(title).display !== 'none', bar = document.querySelector('.tab-bar-outer')!.getBoundingClientRect();
        const twice = [...document.querySelectorAll<HTMLElement>('h1, h2, .rec-title, .pol-title, .craft-title, .crm-title')].filter(e => { const b = e.getBoundingClientRect(); return b.width > 4 && b.height > 4 && b.top < 200 && b.left > bar.right && e.textContent!.trim() === label; }).length;
        return { label, title: shown ? title.textContent : null, over: document.documentElement.scrollWidth - innerWidth, twice, active: document.getElementById('tab-' + id)!.classList.contains('active') };
      }, t);
      seen++;
      if (r.over > 1) bad.push(`${t}: ${r.over}px wider than the window`);
      // A layer below the tab (a folder in Files) titles it as a trail that starts with the tab.
      if (wide && (r.title || '').split('›')[0] !== r.label) bad.push(`${t}: titled "${r.title}"`);
      if (!wide && r.title !== null) bad.push(`${t}: a second title on a narrow window`);
      if (wide && r.twice) bad.push(`${t}: names itself again`);
    }
    expect(seen).toBeGreaterThan(30);
    expect(bad).toEqual([]);
  });
}

test('the tabs stand at the side on a wide window, in the saved order, without the hidden ones, and fold to icons', async ({ page }) => {
  await page.addInitScript(() => { localStorage.setItem('amux_tab_order', JSON.stringify(['files', 'sessions', 'board'])); localStorage.setItem('amux_hidden_tabs', JSON.stringify(['crm'])); });
  await boot(page, 1440);
  const nav = page.locator('.tab-bar-outer');
  const box = (await nav.boundingBox())!;
  expect(box.x).toBe(0);
  expect(box.height).toBeGreaterThan(700);
  await expect(page.locator('#tab-crm')).toBeHidden();
  const y = async (id: string) => (await page.locator('#tab-' + id).boundingBox())!.y;
  expect(await y('files')).toBeLessThan(await y('sessions'));
  await page.locator('#nav-rail-btn').click();
  expect((await nav.boundingBox())!.width).toBeLessThan(64);
  await expect(page.locator('#tab-board')).toHaveAttribute('aria-label', 'Board');
  await page.reload();
  await expect.poll(async () => (await nav.boundingBox())!.width).toBeLessThan(64);   // kept on this device
  await page.setViewportSize({ width: 1000, height: 860 });
  await expect.poll(async () => (await nav.boundingBox())!.height).toBeLessThan(60);
  // The saved order is the owner's: the frame reads it and never writes it.
  expect(await page.evaluate(() => { const o = JSON.parse(localStorage.getItem('amux_tab_order')!); return o.indexOf('files') < o.indexOf('sessions') && o.indexOf('sessions') < o.indexOf('board'); })).toBe(true);
});

// Owner, 2026-12-25: with the nav folded and tabs set to text (the default), a
// worker's tabs showed only their counts. Folding hides the nav's names alone.
test('folding the side nav to icons leaves a worker\'s tab names', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_nav', 'rail'));
  await boot(page, 1440);
  const shown = await page.evaluate(() => {
    document.body.classList.remove('tabs-icons'); document.body.classList.add('tabs-text');
    const o = document.getElementById('peek-overlay')!; o.classList.add('open'); o.style.display = 'flex';
    const see = (s: string) => [...document.querySelectorAll<HTMLElement>(s)].filter(e => getComputedStyle(e).display !== 'none').length;
    return { rail: document.body.classList.contains('nav-rail'), worker: see('.peek-tabs .tab-lbl'), of: document.querySelectorAll('.peek-tabs .tab-lbl').length, nav: see('.tab-bar .tab-lbl') };
  });
  expect(shown).toEqual({ rail: true, worker: shown.of, of: shown.of, nav: 0 });
  expect(shown.of).toBeGreaterThan(5);
});

test('on a phone a dialog and a menu rise from the bottom edge at full width', async ({ page }) => {
  await boot(page, 390);
  await page.evaluate(() => (window as any).openCreate());
  await page.waitForTimeout(260);
  const d = await page.locator('#create-overlay .edit-box').boundingBox();
  expect(d!.x).toBe(0); expect(d!.width).toBe(390);
  expect(Math.abs(d!.y + d!.height - 860)).toBeLessThanOrEqual(1);
  expect(d!.y, 'the page still shows above it').toBeGreaterThan(20);
});

test('needs input is a queue beside the item it opens, and says what the button will do', async ({ page }) => {
  const ask = (n: number, q: string, extra = {}) => ({ key: 'card:ZZ-' + n, kind: 'card', card: 'ZZ-' + n, worker: 'zz-w' + n, question: q, unblocks: '', context: '', rank: 1, since: Date.now() / 1000 - n * 60, chips: [], category: 'money', ask_type: 'access', ...extra });
  await page.route(/\/api\/needs-input(?:\?.*)?$/, r => r.fulfill({ json: { items: [ask(1, 'Reconnect the ledger?'), ask(2, 'Reconnect the ledger?'), ask(3, 'Pay the hosting bill?', { category: 'decision', ask_type: 'decision' })], snoozed: [] } }));
  await boot(page, 1440);
  await page.evaluate(async () => { (0, eval)('_niShowOlder = true'); await (window as any)._niFetch(); await (window as any).openNeedsInput(); (0, eval)('_niRender()'); });
  const rows = page.locator('#ni-list .ni-row');
  await expect(rows).toHaveCount(2);
  await expect(rows.filter({ hasText: 'Reconnect the ledger?' })).toContainText('2 of these');
  await rows.filter({ hasText: 'Pay the hosting bill?' }).click();
  await expect(page.locator('#ni-question')).toHaveText('Pay the hosting bill?');
  await expect(page.locator('.ni-effect')).toHaveText('Approve tells zz-w3 to go ahead and moves ZZ-3 to To do.');
  const list = (await page.locator('#ni-list').boundingBox())!, body = (await page.locator('#ni-body').boundingBox())!;
  expect(body.x).toBeGreaterThanOrEqual(list.x + list.width - 1);
  expect(body.width).toBeGreaterThan(list.width);
  await page.screenshot({ path: test.info().outputPath('needs-input.png') });
  await page.setViewportSize({ width: 390, height: 860 });
  await expect(page.locator('#ni-list')).toBeHidden();   // one at a time on a phone
  await expect(page.locator('.ni-approve')).toBeInViewport();
});

// Owner, 2026-12-25: "the sidebar thing should always be there but still be
// minimizable. For example it goes away when I open a worker details view."
// Every page-sized view (.overlay) was fixed from the left edge above the nav.
test('the side nav stays beside an open worker or card, and still folds', async ({ page }) => {
  await boot(page, 1440);
  const look = (id: string) => page.evaluate(id => {
    const o = document.getElementById(id)!; o.hidden = false; o.removeAttribute('inert'); o.classList.add('open', 'active'); o.style.display = 'flex';
    const nav = document.querySelector('.tab-bar-outer')!.getBoundingClientRect(), box = o.getBoundingClientRect();
    const btn = document.getElementById('nav-rail-btn')!.getBoundingClientRect();
    const at = (x: number, y: number) => document.querySelector('.tab-bar-outer')!.contains(document.elementFromPoint(x, y));
    const r = { nav: Math.round(nav.width), left: Math.round(box.left), navOnTop: at(nav.width / 2, innerHeight / 2), foldReachable: at(btn.left + btn.width / 2, btn.top + btn.height / 2) };
    o.classList.remove('open', 'active'); o.style.display = ''; o.hidden = true;
    return r;
  }, id);
  for (const id of ['peek-overlay', 'board-detail-overlay']) {
    const r = await look(id);
    expect(r, id).toEqual({ nav: r.nav, left: r.nav, navOnTop: true, foldReachable: true });
    expect(r.nav, id).toBeGreaterThan(150);
  }
  await page.locator('#nav-rail-btn').click();
  const folded = await look('peek-overlay');
  expect(folded.nav).toBeLessThan(64);
  expect(folded.left).toBe(folded.nav);   // folding gives the room to the worker
  expect(folded.navOnTop).toBe(true);
});

test('a tab picked in the side nav while a worker is open goes to that tab', async ({ page }) => {
  await boot(page, 1440);
  await page.evaluate(() => { const o = document.getElementById('peek-overlay')!; o.hidden = false; o.removeAttribute('inert'); o.classList.add('active'); });
  let closed = 0;
  await page.exposeFunction('_sawClose', () => { closed++; });
  await page.evaluate(() => { const w = window as any, c = w.closePeek; w.closePeek = (...a: unknown[]) => { w._sawClose(); try { return c(...a); } finally { const o = document.getElementById('peek-overlay')!; o.classList.remove('active'); o.hidden = true; } }; });
  await page.locator('#tab-board').click();
  await expect.poll(() => closed).toBe(1);
  await expect(page.locator('#tab-board')).toHaveClass(/active/);
  await expect(page.locator('#peek-overlay')).toBeHidden();
});

// Owner, 2026-12-26: "make the left hand sidebar have the nested pages ... collapsible via a carot
// it kinda acts like breadcrumbs", and "it should apply to all tabs as i navigate the sub pages".
// The branch under the page you are on lists the view's own sub-pages, follows the one picked
// there or in the view, folds by its caret and stays folded, and is not drawn in the icon rail.
const branch = (page: Page) => page.evaluate(() => {
  const br = document.getElementById('nav-branch');
  return br ? { after: br.previousElementSibling?.id, rows: [...br.querySelectorAll(':scope > .nav-tree > .nav-node')].map(n => (n.classList.contains('cur') ? '*' : '') + n.querySelector('.nav-sub-lbl')!.textContent) } : null;
});
test('the side nav opens the page you are on into its sub-pages, and a caret folds them', async ({ page }) => {
  await boot(page, 1440);
  await page.evaluate(() => (window as any).switchView('board'));
  const want = await page.evaluate(() => [...document.querySelectorAll<HTMLElement>('.board-quick-filters button[data-tab]')].filter(b => b.getClientRects().length).map(b => b.dataset.tab));
  expect(want.length).toBeGreaterThan(2);
  await expect.poll(async () => (await branch(page))?.rows.length).toBe(want.length);
  await expect.poll(async () => (await branch(page))!.after).toBe('tab-board');
  // The bar re-orders its tabs when the tab list settles; the tree stays under its tab.
  await page.evaluate(() => (window as any)._applyTabVisibility());
  expect((await branch(page))!.after).toBe('tab-board');
  // Picked in the tree: the view follows. Picked in the view: the tree follows.
  const pick = await page.locator('#nav-branch .nav-sub').nth(2);
  const name = (await pick.locator('.nav-sub-lbl').textContent())!;
  await pick.click();
  await expect.poll(async () => (await branch(page))!.rows).toContain('*' + name);
  await expect(page.locator('.board-quick-filters button[data-tab="' + want[2] + '"]')).toHaveAttribute('aria-pressed', 'true');
  await page.locator('.board-quick-filters button[data-tab="' + want[0] + '"]').click();
  await expect.poll(async () => (await branch(page))!.rows[0].startsWith('*')).toBe(true);
  // The caret folds and does not navigate; the fold survives a reload.
  await page.locator('#nav-branch .nav-caret-top').click();
  await expect(page.locator('#nav-branch .nav-tree')).toHaveCount(0);
  await expect(page.locator('#nav-branch .nav-caret-top')).toHaveAttribute('aria-expanded', 'false');
  expect(await page.evaluate(() => (0, eval)('activeView'))).toBe('board');
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._navTreeSync === 'function');
  await page.evaluate(() => { (window as any)._homeSimple(false); (window as any).switchView('board'); });
  await expect(page.locator('#nav-branch .nav-caret-top')).toHaveAttribute('aria-expanded', 'false');
  await page.locator('#nav-branch .nav-caret-top').click();
  await expect.poll(async () => (await branch(page))?.rows.length).toBe(want.length);
  // Folded to icons there is no room to name a page.
  await page.locator('#nav-rail-btn').click();
  await expect(page.locator('#nav-branch')).toBeHidden();
});

// Vision A4: a tree failure reaches the server's client log, where a sweep looks.
test('a page tree moved away from its tab or unable to read the trail is reported to the client log', async ({ page }) => {
  const sent: any[] = [];
  await page.route('**/api/client-debug', r => { try { const b = JSON.parse(r.request().postData() || '{}'); if (b.kind === 'nav-tree') sent.push(b); } catch { /* not ours */ } return r.fulfill({ status: 200, body: '{}' }); });
  await boot(page, 1440);
  await page.evaluate(() => (window as any).switchView('board'));
  await expect.poll(async () => (await branch(page))?.after).toBe('tab-board');
  await page.evaluate(() => { const bar = document.querySelector('.tab-bar')!; bar.prepend(document.getElementById('nav-branch')!); (window as any)._navTreeSync(); });
  await expect.poll(() => sent.map(b => b.verdict)).toContain('nav_tree_displaced');
  expect(sent.find(b => b.verdict === 'nav_tree_displaced')).toMatchObject({ owner: 'tab-board', after: '(first)' });
  expect((await branch(page))!.after).toBe('tab-board');
  await page.evaluate(() => { (window as any)._navTrail = () => { throw new Error('boom'); }; (0, eval)("_navTree.sig = ''"); (window as any)._navTreeSync(); });
  await expect.poll(() => sent.map(b => b.verdict)).toContain('nav_tree_trail_failed');
  expect(sent.find(b => b.verdict === 'nav_tree_trail_failed').error).toBe('boom');
});

test('an open worker is a page of Workers in the side nav, with its tabs under it', async ({ page }) => {
  await boot(page, 1440);
  await page.evaluate(() => {
    (window as any).switchView('board');
    (0, eval)("peekSession = 'zz-tree'");
    const o = document.getElementById('peek-overlay')!; o.hidden = false; o.removeAttribute('inert'); o.classList.add('active');
    (window as any).setPeekTab('steering');
    (window as any)._navTreeSync();
  });
  const tree = () => page.evaluate(() => {
    const br = document.getElementById('nav-branch')!, w = br.querySelector(':scope > .nav-tree > .nav-node')!;
    return { after: br.previousElementSibling!.id, worker: w.querySelector('.nav-sub-lbl')!.textContent, onPath: w.classList.contains('on-path'),
      cur: [...w.querySelectorAll('.nav-node.cur .nav-sub-lbl')].map(e => e.textContent), tabs: w.querySelectorAll(':scope > .nav-tree > .nav-node').length };
  });
  const t = await tree();
  expect(t).toEqual({ after: 'tab-sessions', worker: 'zz-tree', onPath: true, cur: ['Steering'], tabs: t.tabs });
  expect(t.tabs).toBeGreaterThan(3);
  await expect(page.locator('#tab-sessions')).toHaveClass(/nav-owner/);
  await page.locator('#nav-branch .nav-sub', { hasText: 'Chat' }).first().click();
  await expect.poll(() => page.evaluate(() => (0, eval)('_peekTab'))).toBe('chat');
  await expect.poll(async () => (await tree()).cur).toEqual(['Chat']);
});

// Owner, 2026-12-26 (Mac app): "when we have these sub tabs open, we dont need the
// horizontal tabs for the view". While the side tree lists the open worker's tabs, the
// worker's own row of them is hidden; the tree still lists every tab and still switches,
// and folding the worker in the tree, or the icon rail, brings the row back.
test('the worker tab row hides while the side tree lists its tabs', async ({ page }) => {
  await page.addInitScript(() => localStorage.removeItem('amux_peek_tabs_row'));
  await boot(page, 1440);
  await page.evaluate(() => {
    (window as any).switchView('board');
    (0, eval)("peekSession = 'zz-tree'");
    const o = document.getElementById('peek-overlay')!; o.hidden = false; o.removeAttribute('inert'); o.classList.add('active');
    (window as any).setPeekTab('steering');
    (window as any)._navTreeSync();
  });
  const row = page.locator('#peek-overlay .peek-tabs');
  await expect(row).toBeHidden();
  const listed = () => page.locator('#nav-branch > .nav-tree > .nav-node > .nav-tree > .nav-node').count();
  await expect.poll(async () => { await page.evaluate(() => { (0, eval)("_navTree.sig = ''"); (window as any)._navTreeSync(); }); return listed(); }).toBeGreaterThan(3);
  await page.locator('#nav-branch .nav-sub', { hasText: 'Chat' }).first().click();
  await expect.poll(() => page.evaluate(() => (0, eval)('_peekTab'))).toBe('chat');
  await expect(row).toBeHidden();
  // Fold the worker: its tabs leave the tree and the row comes back.
  await page.locator('#nav-branch .nav-caret[data-nf="worker"]').click();
  await expect(row).toBeVisible();
  await page.locator('#nav-branch .nav-caret[data-nf="worker"]').click();
  await expect(row).toBeHidden();
  // The icon rail has no tree: the row is back.
  await page.locator('#nav-rail-btn').click();
  await expect(row).toBeVisible();
});
