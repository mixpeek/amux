import {test, expect} from './fixtures';

// Owner, 2026-11-13: close the worker in one tab of the in-page tab bar, open
// another there, switch tabs, and "the other tab will then also become that
// session". Tabs after the first are iframes, rebuilt after any reload of the
// page from a bare /?_tab=1, so each came back on whichever worker another tab
// opened last. Each tab now keeps its own address and is rebuilt on it.
test('a tab of the in-page tab bar is rebuilt on its own worker, not the one another tab opened', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: [
    {name: 'tab-one-first', running: true, status: 'idle', dir: '/tmp'},
    {name: 'tab-two-own', running: true, status: 'idle', dir: '/tmp'},
    {name: 'tab-one-next', running: true, status: 'idle', dir: '/tmp'},
  ]}));
  const ready = "typeof openPeek === 'function' && typeof _chromeAddTab === 'function'";
  const frame = async (id: number) => {
    const h = await page.waitForSelector(`#chrome-tab-frames iframe[data-tab-id="${id}"]`, {state: 'attached'});
    const f = (await h.contentFrame())!;
    await f.waitForFunction("typeof openPeek === 'function'");
    return f;
  };
  await page.goto('/');
  await page.waitForFunction(ready);
  await page.evaluate(() => (window as any).openPeek('tab-one-first'));
  // _chromeTabs and _chromeActiveId are top-level lets, not window properties.
  const two = await page.evaluate('_chromeAddTab(), _chromeActiveId') as number;
  const one = await page.evaluate('_chromeTabs[0].id') as number;
  const f2 = await frame(two);
  await f2.evaluate(() => (window as any).openPeek('tab-two-own'));
  // Its address is saved under its own key (read on a 1 s timer).
  await expect.poll(() => page.evaluate(id => localStorage.getItem('amux_chrome_tab_view:' + id), two), {timeout: 5000}).toBe('#peek=tab-two-own');

  // Tab 1: close the worker with the X, open another.
  await page.evaluate(id => (window as any)._chromeSwitchTab(id), one);
  await page.click('#peek-close-btn');
  await page.evaluate(() => (window as any).openPeek('tab-one-next'));
  await expect.poll(() => page.evaluate('peekSession')).toBe('tab-one-next');

  // The page reloads (a deploy, a discarded tab); tab 2 is rebuilt when shown.
  await page.reload();
  await page.waitForFunction(ready);
  await page.evaluate(id => (window as any)._chromeSwitchTab(id), two);
  const g2 = await frame(two);
  await expect.poll(() => g2.evaluate('peekSession'), {timeout: 8000}).toBe('tab-two-own');
  await page.waitForTimeout(1200);   // past the delayed restore
  expect(await g2.evaluate('peekSession'), 'tab 2 kept its worker').toBe('tab-two-own');
  // And tab 1 is still on its own.
  await page.evaluate(id => (window as any)._chromeSwitchTab(id), one);
  expect(await page.evaluate('peekSession')).toBe('tab-one-next');
});

const WORKERS = [
  {name: 'w-first', running: true, status: 'idle', dir: '/tmp'},
  {name: 'w-second', running: true, status: 'idle', dir: '/tmp'},
  {name: 'w-third', running: true, status: 'idle', dir: '/tmp'},
  {name: 'w-other-window', running: true, status: 'idle', dir: '/tmp'},
];
const READY = "typeof openPeek === 'function' && typeof _chromeAddTab === 'function'";
async function tabFrame(page: any, id: number) {
  const h = await page.waitForSelector(`#chrome-tab-frames iframe[data-tab-id="${id}"]`, {state: 'attached'});
  const f = (await h.contentFrame())!;
  await f.waitForFunction("typeof openPeek === 'function'");
  return f;
}
// Three tabs: the page on w-first, then iframes on w-second and w-third.
async function threeTabs(page: any) {
  await page.goto('/');
  await page.waitForFunction(READY);
  await page.evaluate(() => (window as any).openPeek('w-first'));
  const ids: number[] = [await page.evaluate('_chromeTabs[0].id')];
  for (const w of ['w-second', 'w-third']) {
    const id = await page.evaluate('_chromeAddTab(), _chromeActiveId') as number;
    const f = await tabFrame(page, id);
    await f.evaluate((n: string) => (window as any).openPeek(n), w);
    await expect.poll(() => page.evaluate((i: number) => localStorage.getItem('amux_chrome_tab_view:' + i), id), {timeout: 5000}).toBe('#peek=' + w);
    ids.push(id);
  }
  return ids;
}

// Owner, 2026-11-13: "if I'm in a tab and I close the tab, the next tab, which
// replaces the now-closed tab, becomes the session of the tab I closed." The
// first tab is the page itself; the next one was shown AS the page, still on
// the closed tab's worker.
for (const [activeBefore, label] of [[0, 'while it is open'], [1, 'while the next tab is open']] as const) {
  test('closing the first tab ' + label + ' shows the next tab on its own worker', async ({page}, testInfo) => {
    test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
    await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
    const ids = await threeTabs(page);
    await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[activeBefore]);
    await page.evaluate((id: number) => (window as any)._chromeCloseTab(id), ids[0]);
    expect(await page.evaluate('_chromeTabs.map(t => t.id)')).toEqual([ids[1], ids[2]]);
    expect(await page.evaluate('_chromeActiveId'), 'the next tab is the open one').toBe(ids[1]);
    await expect.poll(() => page.evaluate('peekSession'), {timeout: 8000}).toBe('w-second');
    expect(await page.locator(`#chrome-tab-frames iframe[data-tab-id="${ids[1]}"]`).count(), 'its iframe is gone; the page is it now').toBe(0);
    // The third tab is untouched.
    await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[2]);
    expect(await (await tabFrame(page, ids[2])).evaluate('peekSession')).toBe('w-third');
  });
}

// Owner, 2026-12-07: "if I change the view I'm in or the worker I'm in in an
// Amux tab, any other browser tab which is also viewing that should change as
// well", and closing a tab in one browser tab left it in the other. The strip
// and what each tab shows are shared by every browser tab; which tab is open
// is each browser tab's own.
async function secondWindow(page: any) {
  const other = await page.context().newPage();
  await other.goto('/');
  await other.waitForFunction(READY);
  return other;
}
test('sync: two browser tabs share one strip; a close, a new tab and a rename follow, the open tab does not', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  const ids = await threeTabs(page);
  const other = await secondWindow(page);
  expect(await other.evaluate('_chromeTabs.map(t => t.id)')).toEqual(ids);
  expect(await other.evaluate('[_chromeActiveId, _chromePageId]'), 'a new browser tab opens the tab last open, as its page').toEqual([ids[2], ids[2]]);
  await expect.poll(() => other.evaluate('peekSession'), {timeout: 8000}).toBe('w-third');

  // Closed in the first window: gone here too, and the page moves to its neighbour's worker.
  await page.evaluate((id: number) => (window as any)._chromeCloseTab(id), ids[2]);
  await expect.poll(() => other.evaluate('_chromeTabs.map(t => t.id)'), {timeout: 5000}).toEqual([ids[0], ids[1]]);
  expect(await other.evaluate('[_chromeActiveId, _chromePageId]')).toEqual([ids[1], ids[1]]);
  await expect.poll(() => other.evaluate('peekSession'), {timeout: 8000}).toBe('w-second');

  // A tab added in the second window shows in the first, which stays where it was.
  await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[0]);
  const added = await other.evaluate('_chromeAddTab(), _chromeActiveId') as number;
  await expect.poll(() => page.evaluate('_chromeTabs.map(t => t.id)'), {timeout: 5000}).toEqual([ids[0], ids[1], added]);
  expect(await page.evaluate('_chromeActiveId'), 'the first window keeps its open tab').toBe(ids[0]);
  await expect(page.locator(`#chrome-tabs-bar .chrome-tab[data-tab-id="${added}"]`)).toBeVisible();

  // Renamed in the first window, renamed in the second.
  await page.locator(`#chrome-tabs-bar .chrome-tab[data-tab-id="${ids[1]}"]`).dblclick();
  await page.locator('.chrome-tab-rename').fill('review');
  await page.locator('.chrome-tab-rename').press('Enter');
  await expect(other.locator(`#chrome-tabs-bar .chrome-tab[data-tab-id="${ids[1]}"] .chrome-tab-label`)).toHaveText('review', {timeout: 5000});
  await other.close();
});

test('sync: a worker changed in a tab follows in another browser tab showing that tab, page or iframe', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  const ids = await threeTabs(page);
  const other = await secondWindow(page);   // its page is the third tab
  await expect.poll(() => other.evaluate('peekSession'), {timeout: 8000}).toBe('w-third');

  // An iframe here moves the tab; the other window's page follows.
  await (await tabFrame(page, ids[2])).evaluate(() => (window as any).openPeek('w-other-window'));
  await expect.poll(() => other.evaluate('peekSession'), {timeout: 8000}).toBe('w-other-window');
  expect(await other.evaluate('location.hash')).toBe('#peek=w-other-window');

  // This page moves its tab; the other window's iframe of that tab follows.
  await other.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[0]);
  const of0 = await tabFrame(other, ids[0]);
  await expect.poll(() => of0.evaluate('peekSession'), {timeout: 8000}).toBe('w-first');
  await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[0]);
  await page.evaluate(() => (window as any).openPeek('w-second'));
  await expect.poll(() => of0.evaluate('peekSession'), {timeout: 8000}).toBe('w-second');

  // Back to the list in one window, back to the list in the other.
  await page.click('#peek-close-btn');
  await expect.poll(() => of0.evaluate('peekSession'), {timeout: 8000}).toBeFalsy();

  // Each window still has its own open tab.
  expect(await page.evaluate('_chromeActiveId')).toBe(ids[0]);
  expect(await other.evaluate('_chromeActiveId')).toBe(ids[0]);
  await other.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[1]);
  expect(await page.evaluate('_chromeActiveId'), 'switching tabs is not shared').toBe(ids[0]);

  // A window reloaded after its tab moved elsewhere comes back on the new worker.
  await other.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[2]);
  await other.close();
  await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[2]);
  await (await tabFrame(page, ids[2])).evaluate(() => (window as any).openPeek('w-third'));
  await expect.poll(() => page.evaluate((i: number) => localStorage.getItem('amux_chrome_tab_view:' + i), ids[2]), {timeout: 5000}).toBe('#peek=w-third');
});

// Each browser tab kept its own bar before the strip was shared. The first to
// load seeds the shared strip; another joins it once, keeping every tab.
test('sync: a browser tab with its own older bar joins the shared strip without losing a tab', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    // Seeded on the reload below, as a browser tab coming back after a deploy.
    const nav = (performance.getEntriesByType('navigation')[0] as any || {}).type;
    if (nav !== 'reload' || sessionStorage.getItem('seeded')) return;
    sessionStorage.setItem('seeded', '1');
    sessionStorage.removeItem('amux_chrome_joined');
    history.replaceState(null, '', '/#peek=w-first');
    // The shared strip another window wrote: tab 1 on w-first, tab 2 on w-second.
    localStorage.setItem('amux_chrome_strip', JSON.stringify({tabs: [{id: 1, name: ''}, {id: 2, name: ''}]}));
    localStorage.setItem('amux_chrome_tab_view:1', '#peek=w-first');
    localStorage.setItem('amux_chrome_tab_view:2', '#peek=w-second');
    // This browser tab's own bar, from before: its tab 2 shows w-third, its
    // tab 3 shows w-second (the shared tab 2).
    sessionStorage.setItem('amux_chrome_state', JSON.stringify({tabs: [{id: 1, name: ''}, {id: 2, name: 'mine'}, {id: 3, name: ''}], active: 2, page: 1}));
    sessionStorage.setItem('amux_chrome_tab_view:2', '#peek=w-third');
    sessionStorage.setItem('amux_chrome_tab_view:3', '#peek=w-second');
  });
  await page.goto('/');
  await page.waitForFunction(READY);
  await page.reload();
  await page.waitForFunction(READY);
  expect(await page.evaluate('_chromeTabs.map(t => [t.id, t.name])'), 'w-third is added after tab 1, where it sat; w-second is the shared tab 2').toEqual([[1, ''], [3, 'mine'], [2, '']]);
  expect(await page.evaluate('_chromeActiveId'), 'the open tab is still the one on w-third, in its place (second)').toBe(3);
  expect(await page.evaluate(() => localStorage.getItem('amux_chrome_tab_view:3'))).toBe('#peek=w-third');
  expect(JSON.parse(await page.evaluate(() => localStorage.getItem('amux_chrome_strip') || '{}')).tabs.map((t: any) => t.id)).toEqual([1, 3, 2]);
  await expect.poll(async () => (await tabFrame(page, 3)).evaluate('peekSession'), {timeout: 8000}).toBe('w-third');
});

// Owner, 2026-12-09: coming back to amux, the strip held "duplicates of
// duplicates" (Marketplace, Image Service three times each). Every old window
// had the shared tabs' ids and names but had moved them to other workers, and
// the join matched on the view alone, so each old window added its moved tabs
// again on its first reload after the deploy. A tab with the same id and name,
// or a renumbered tab with the same name, is that tab: nothing is added.
test('sync: an old window whose tabs show other workers joins without duplicating a named tab', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const nav = (performance.getEntriesByType('navigation')[0] as any || {}).type;
    if (nav !== 'reload' || sessionStorage.getItem('seeded')) return;
    sessionStorage.setItem('seeded', '1');
    sessionStorage.removeItem('amux_chrome_joined');
    history.replaceState(null, '', '/#peek=w-third');
    localStorage.setItem('amux_chrome_strip', JSON.stringify({tabs: [{id: 1, name: 'Showcase'}, {id: 2, name: 'Marketplace'}, {id: 3, name: 'Image Service'}]}));
    localStorage.setItem('amux_chrome_tab_view:1', '#peek=w-first');
    localStorage.setItem('amux_chrome_tab_view:2', '#peek=w-second');
    localStorage.setItem('amux_chrome_tab_view:3', '');
    // This window's bar: the same tabs, each moved elsewhere, and Image
    // Service renumbered as 7.
    sessionStorage.setItem('amux_chrome_state', JSON.stringify({tabs: [{id: 1, name: 'Showcase'}, {id: 2, name: 'Marketplace'}, {id: 7, name: 'Image Service'}], active: 2, page: 1}));
    sessionStorage.setItem('amux_chrome_tab_view:2', '#view=board');
    sessionStorage.setItem('amux_chrome_tab_view:7', '#peek=w-first&tab=files');
  });
  await page.goto('/');
  await page.waitForFunction(READY);
  await page.reload();
  await page.waitForFunction(READY);
  expect(await page.evaluate('_chromeTabs.map(t => [t.id, t.name])'), 'no tab is added: each is the shared tab of its id or name').toEqual([[1, 'Showcase'], [2, 'Marketplace'], [3, 'Image Service']]);
  expect(await page.evaluate('_chromeStripMerge'), 'the join says how each tab matched').toEqual({kept: 2, mapped: 0, named: 1, added: 0});
  expect(await page.evaluate('_chromeActiveId'), 'the open tab stays Marketplace').toBe(2);
  expect(JSON.parse(await page.evaluate(() => localStorage.getItem('amux_chrome_strip') || '{}')).tabs.map((t: any) => t.id)).toEqual([1, 2, 3]);
  expect(await page.evaluate(() => location.hash), 'the address shows the open tab\'s shared view, not this window\'s old one').toBe('#peek=w-second');
  // The page (tab 1) took its shared view; its old w-third is not written back.
  await page.waitForTimeout(1500);
  expect(await page.evaluate(() => localStorage.getItem('amux_chrome_tab_view:1'))).toBe('#peek=w-first');
});

// Owner, 2026-12-04: after a server restart or a trial rebuild "all tabs get
// reset to the last open worker". A tab is an iframe at /?_tab=N, and the Files
// view, leaving Files and board search rewrote its address from
// location.pathname alone, dropping ?_tab=. The deploy's version reload then
// booted that iframe as the whole app, which drew its own tab bar from the
// state it shares with the page and covered itself with a copy of the open tab.
// What each tab SHOWS is asserted, not only its own peekSession: the broken
// tabs kept the right peekSession under a nested iframe of another worker.
async function tabShows(page: any, id: number) {
  const f = await tabFrame(page, id);
  return f.evaluate(`({fresh: !window.__beforeReload, peek: peekSession, inTab: _isInTab, search: location.search,
    nested: document.querySelectorAll('#chrome-tab-frames iframe').length,
    bar: !!document.querySelector('#chrome-tab-frames.active')})`);
}
test('reload-identity: a tab that passed through Files and board search comes back on its own worker after it reloads itself', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  test.setTimeout(90_000);
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  await page.goto('/');
  await page.waitForFunction(READY);
  await page.evaluate(() => (window as any).openPeek('w-first'));
  const ids: number[] = [];
  for (const w of ['w-second', 'w-third']) {
    const id = await page.evaluate('_chromeAddTab(), _chromeActiveId') as number;
    const f = await tabFrame(page, id);
    await f.evaluate(() => (window as any).switchView('files'));
    await f.waitForTimeout(800);
    await f.evaluate(() => (window as any).switchView('board'));
    await f.evaluate("boardSearchQuery = 'x'; _bfSyncHash(); boardSearchQuery = ''; _bfSyncHash()");   // a top-level let
    await f.evaluate(() => (window as any).switchView('sessions'));
    await f.evaluate((n: string) => (window as any).openPeek(n), w);
    await expect.poll(() => f.evaluate('location.search'), {timeout: 5000}).toBe('?_tab=' + id);
    ids.push(id);
  }
  // The deploy: every tab's own page reloads (the version reload), the last
  // selected tab (w-third) open.
  for (const id of ids) {
    await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), id);
    await (await tabFrame(page, id)).evaluate(() => { (window as any).__beforeReload = 1; location.reload(); });
  }
  for (const [i, w] of [[0, 'w-second'], [1, 'w-third']] as const) {
    await page.evaluate((id: number) => (window as any)._chromeSwitchTab(id), ids[i]);
    await expect.poll(() => tabShows(page, ids[i]), {timeout: 10_000})
      .toEqual({fresh: true, peek: w, inTab: true, search: '?_tab=' + ids[i], nested: 0, bar: false});
  }
});

test('reload-identity: a tab whose address already lost ?_tab= is still that tab: its iframe names it', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  const ids = await threeTabs(page);   // w-third's tab is open
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), ids[1]);
  // A page from before this fix: the address with no tab id, then a reload.
  const f = await tabFrame(page, ids[1]);
  await f.evaluate(() => { (window as any).__beforeReload = 1; location.replace('/#peek=w-second'); });
  await expect.poll(() => tabShows(page, ids[1]), {timeout: 10_000})
    .toEqual({fresh: true, peek: 'w-second', inTab: true, search: '?_tab=' + ids[1], nested: 0, bar: false});
  // The page's bar still has its three tabs, the third still on its worker.
  expect(await page.evaluate('_chromeTabs.length')).toBe(3);
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), ids[2]);
  expect((await tabShows(page, ids[2])).peek).toBe('w-third');
});

// Owner, 2026-12-05: after a deploy every browser tab came back on its first
// in-page tab instead of the one that was open. The page tab need not be first
// (a drag moves it), and a deploy reloads every frame at once. The open tab
// comes back, and the page says what it left and what it restored
// (kind=chrome-tab-restore), so a deploy that loses it names itself.
test('open-tab: the open tab survives a reload of every frame, and the page reports it', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  test.setTimeout(90_000);
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  // What the server received (a beacon sent as the page goes is not routable).
  const beacons = async () => ((await page.evaluate("fetch('/api/client-debug?kind=chrome-tab-restore&limit=200').then(r => r.json())") as any).beacons || [])
    .map((r: any) => r.body || r).filter((b: any) => b.win === win);
  const [first, second, third] = await threeTabs(page);
  // The page tab dragged to second place: [second, page, third], third open.
  await page.evaluate(`_chromeReorder([${second}, ${first}, ${third}])`);
  await page.evaluate(id => (window as any)._chromeSwitchTab(id), third);
  const win = await page.evaluate('_whereTab') as string;
  await page.evaluate('window.__beforeReload = 1');
  for (const fr of page.frames()) fr.evaluate('setTimeout(() => location.reload(), 0)').catch(() => { /* the frame went with its page */ });
  await page.waitForFunction('!window.__beforeReload && typeof _chromeActiveId === "number"', null, {timeout: 20000});
  expect(await page.evaluate('_chromeActiveId'), 'the open tab is the one that was open').toBe(third);
  const g3 = await tabFrame(page, third);
  await expect.poll(() => g3.evaluate('peekSession'), {timeout: 8000}).toBe('w-third');
  await expect.poll(async () => (await beacons()).map((b: any) => b.verdict).slice(-2), {timeout: 8000}).toEqual(['left', 'restored']);
  const got = await beacons();
  const left = got[got.length - 2], back = got[got.length - 1];
  expect(left).toMatchObject({active: third, active_at: 2, page: first, page_at: 1, n_tabs: 3});
  expect(back).toMatchObject({active: third, saved_active: third, source: 'session', nav: 'reload', link_boot_from: 0});
});

// Owner, 2026-12-07: a tab left on a worker's terminal "did not open into the
// terminal view where I left it after the server restarted. It instead brought
// me to the File Explorer." A worker's open tab and split were remembered per
// worker, shared by every amux tab, so a tab rebuilt on #peek=<worker> (the
// terminal) took the Files tab another amux tab last showed for that worker.
test('worker-view: a tab rebuilt after a restart shows its own tab of the worker, not the one another tab chose', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  await page.goto('/');
  await page.waitForFunction(READY);
  // The page tab: w-first, on its terminal.
  await page.evaluate(() => (window as any).openPeek('w-first'));
  await expect.poll(() => page.evaluate('_peekTab')).toBe('terminal');
  const one = await page.evaluate('_chromePageId') as number;
  // Another tab: the same worker, on its Files tab, opened after.
  const two = await page.evaluate('_chromeAddTab(), _chromeActiveId') as number;
  const f2 = await tabFrame(page, two);
  await f2.evaluate(() => (window as any).openPeek('w-first'));
  await f2.evaluate(() => (window as any).setPeekTab('files'));
  await expect.poll(() => f2.evaluate('_peekTab')).toBe('files');
  await expect.poll(() => page.evaluate((i: number) => localStorage.getItem('amux_chrome_tab_view:' + i), two), {timeout: 5000}).toMatch(/^#peek=w-first&tab=files(&at=|$)/);   // &at= is the folder it shows
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), one);
  await page.waitForTimeout(1200);
  // The server restarts: the page reloads, every tab is rebuilt.
  await page.reload();
  await page.waitForFunction(READY);
  await expect.poll(() => page.evaluate('peekSession'), {timeout: 8000}).toBe('w-first');
  await page.waitForTimeout(1200);   // past the deeplink's own tab switch
  expect(await page.evaluate('_peekTab'), 'the page tab is back on the terminal it was left on').toBe('terminal');
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), two);
  const g2 = await tabFrame(page, two);
  await expect.poll(() => g2.evaluate('_peekTab'), {timeout: 8000}).toBe('files');
});

// Owner, 2026-12-07: "regardless of what tab I'm on, this is the URL I have:
// .../#peek=amux-tab-state". Only the page is in the address bar; the other
// tabs are iframes. The bar now shows the open tab's address, and the page
// keeps its own aside, so a reload still boots the page on its own worker.
test('address-bar: the address shows the open tab, and a reload still puts the page on its own worker', async ({page}, testInfo) => {
  test.skip(testInfo.project.name !== 'desktop', 'the in-page tab bar is hidden on a phone');
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({json: WORKERS}));
  const ids = await threeTabs(page);
  const hash = () => page.evaluate(() => location.hash);
  await expect.poll(hash, {timeout: 5000}).toBe('#peek=w-third');
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), ids[0]);
  expect(await hash(), 'the page tab shows its own address').toBe('#peek=w-first');
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), ids[1]);
  expect(await hash()).toBe('#peek=w-second');
  // A move inside the open tab shows in the bar.
  await (await tabFrame(page, ids[1])).evaluate(() => (window as any).openPeek('w-other-window'));
  await expect.poll(hash, {timeout: 5000}).toBe('#peek=w-other-window');
  // The page's own tab was not touched by what the bar showed.
  expect(await page.evaluate((i: number) => localStorage.getItem('amux_chrome_tab_view:' + i), ids[0])).toBe('#peek=w-first');
  expect(await page.evaluate('peekSession'), 'the hidden page still shows its worker').toBe('w-first');
  // A reload while on that tab: the same tab, the bar on it, the page on its own worker.
  await page.reload();
  await page.waitForFunction(READY);
  expect(await page.evaluate('_chromeActiveId')).toBe(ids[1]);
  await expect.poll(() => page.evaluate('peekSession'), {timeout: 8000}).toBe('w-first');
  await expect.poll(hash, {timeout: 5000}).toBe('#peek=w-other-window');
  await page.evaluate((i: number) => (window as any)._chromeSwitchTab(i), ids[0]);
  expect(await hash()).toBe('#peek=w-first');
});
