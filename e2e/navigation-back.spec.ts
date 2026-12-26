// Breadcrumbs and Back across amux's layers (owner, 2026-12-24: "Implement
// proper breadcrumbs/back handling across amux ui do a careful audit and test
// it all on different layers/pages etc."). The model and the audit it came
// from: docs/ux/navigation-audit.md. One history (app.js _nav) drives the
// header's ‹, the browser's Back, a phone's swipe and ⌘[; a layer below a tab
// (a folder, a worker's tab, a Settings pane, a Craft folder, a Social
// section, a Home conversation) is its own entry with its own address; the
// trail is one helper (_navTrail) drawn in the header, beside a worker's name
// and in Settings, and folded into "‹ <where back goes>" on a phone.
//
// Each walk: go down, check the trail at every step, press the visible ‹ once
// and the browser's Back once, check where each lands, and reload a deep layer
// to see its address bring it back.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { mkdtemp, mkdir, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path'; import { cleanup } from './teardown';

declare const _nav: any;

// No side tabs (a phone, a narrow window): no trail row, a labelled ‹ instead.
let narrowNow = false;
const phone = (_page: Page) => narrowNow;
async function readFrame(page: Page) { narrowNow = await page.evaluate(() => !document.body.classList.contains('nav-side')); }
const norm = (s: string) => s.replace(/\s+/g, ' ').replace(/\s*›\s*/g, '›').trim();

async function boot(page: Page, sessions: any[] = []) {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_home_mode', 'chats'); });
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: sessions }));
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);   // a reload can serve the list from the outbox cache first
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._navTrail === 'function' && typeof _nav === 'object' && _nav.pos >= 0);
  await readFrame(page);
}

// The history has caught up with the screen: nothing restoring, the entry is the place on screen.
async function settled(page: Page) {
  await page.waitForTimeout(450);
  await page.waitForFunction(() => {
    const w = window as any;
    return !_nav.restoring && w._navSame(w._navCurrent(), _nav.list[_nav.pos]);
  });
}

const labels = (page: Page) => page.evaluate(() => (window as any)._navTrail().map((c: any) => c.label));

// The trail the model computes, and the one drawn: the full trail on a wide
// screen, and on a phone no trail row at all but a ‹ naming where it goes.
async function trailIs(page: Page, want: string[], backTo?: string) {
  await expect.poll(() => labels(page)).toEqual(want);
  if (!phone(page)) {
    const drawn = await page.evaluate(() => {
      const vis = (id: string) => { const el = document.getElementById(id); return el && el.getClientRects().length ? el.textContent || '' : ''; };
      const peek = document.getElementById('peek-overlay');
      if (peek && peek.classList.contains('active') && !peek.hidden) return vis('peek-trail') + vis('peek-title') + vis('peek-trail-tail');
      if (document.getElementById('settings-menu')!.classList.contains('open')) return vis('settings-trail');
      return vis('page-title');
    });
    // Settings' trail starts at "Settings"; the rest start at the tab.
    const from = want.indexOf('Settings');
    expect(norm(drawn)).toBe(norm((from >= 0 ? want.slice(from) : want).join('›')));
  } else {
    await expect(page.locator('.nav-trail:visible')).toHaveCount(0);
  }
  if (want.length > 1) {
    const back = page.locator('.nav-back-btn:visible').last();
    await expect(back).toBeVisible();
    if (backTo !== undefined) {
      await expect(back).toHaveAttribute('aria-label', 'Back to ' + backTo);
      if (phone(page)) await expect(back.locator('.nav-back-lbl')).toHaveText(backTo);
    }
  }
}

// The ‹ on top: a card's own Back (#bd-back) is the same navBack, and its overlay covers the header's.
async function pressBack(page: Page) {
  const card = await page.locator('#board-detail-overlay.active').count();
  await (card ? page.locator('#bd-back') : page.locator('.nav-back-btn:visible').last()).click();
  await settled(page);
}
async function browserBack(page: Page) {
  await page.goBack();
  await settled(page);
}
async function reloadKeeps(page: Page, want: string[]) {
  const hash = await page.evaluate(() => location.hash);
  expect(hash, 'a deep layer has an address').not.toBe('');
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._navTrail === 'function' && typeof _nav === 'object' && _nav.pos >= 0);
  await settled(page);
  await expect.poll(() => labels(page), { timeout: 15_000 }).toEqual(want);
}

async function tree() {
  const root = await mkdtemp(join(tmpdir(), 'amux-navb-'));
  await mkdir(join(root, 'src', 'deep'), { recursive: true });
  await writeFile(join(root, 'src', 'deep', 'notes.md'), '# Notes\n\nhello\n');
  await writeFile(join(root, 'readme.md'), '# Readme\n');
  return root;
}

test('a tab shows no ‹, a layer below it does, and with no history ‹ goes up a layer and says so', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.evaluate(() => (window as any).switchView('scheduler'));
  await settled(page);
  await expect(page.locator('#nav-back-btn'), 'a tab is the top: the tab bar leaves it').toBeHidden();
  // The browser's Back still walks the history between tabs.
  await browserBack(page);
  await expect.poll(() => page.evaluate(() => (window as any).eval('activeView'))).toBe('board');

  // A deep link with nothing behind it: ‹ goes up one layer, in place of the entry, and beacons.
  // A new page load, so nothing is behind it (a same-page hash change keeps the history).
  await page.goto('about:blank');
  // Home's Work side keeps its layers out of the trail, so a Social section is the sample layer.
  await page.goto('/#view=social&at=history');
  await page.waitForFunction(() => typeof _nav === 'object' && _nav.pos >= 0);
  await settled(page);
  const deep = await labels(page);
  expect(deep.slice(-1)).toEqual(['History']);
  await trailIs(page, deep, deep[deep.length - 2]);
  expect(await page.evaluate(() => _nav.pos)).toBe(0);
  const beacons: any[] = [];
  page.on('request', r => { if (r.url().includes('/api/client-debug') && r.method() === 'POST') { try { beacons.push(JSON.parse(r.postData() || '{}')); } catch (e) {} } });
  const before = await labels(page);
  await pressBack(page);
  // Up one layer, to the page above.
  expect(await labels(page)).toEqual(before.slice(0, -1));
  expect(await page.evaluate(() => _nav.pos), 'the fallback replaces the entry, so the browser Back does not return to it').toBe(0);
  await expect.poll(() => beacons.some(b => b.verdict === 'nav_back_fallback')).toBe(true);
});

// Owner, 2026-12-24: the trail names pages of amux, never directories. A
// folder is still a step in history (Back goes up to it and names it, and the
// address keeps it), and the folder path bar shows where you are.
test('Files: folders stay out of the trail, Back still steps out one folder at a time, and a reload keeps the folder', async ({ page }, info) => {
  const root = await tree();
  await boot(page);
  await page.evaluate(r => (window as any).loadFiles(r), root);
  await page.evaluate(() => (window as any).switchView('files'));
  await settled(page);
  const folder = () => page.evaluate(() => (window as any).eval('_filesPath'));
  await trailIs(page, ['Files']);
  await page.locator(`#files-body .fe-row[data-path="${join(root, 'src')}"]`).click();
  await settled(page);
  await trailIs(page, ['Files']);
  await page.locator(`#files-body .fe-row[data-path="${join(root, 'src', 'deep')}"]`).click();
  await settled(page);
  await trailIs(page, ['Files']);
  expect(await folder()).toBe(join(root, 'src', 'deep'));
  await page.screenshot({ path: info.outputPath('files-trail.png') });
  expect(await page.evaluate(() => location.hash)).toContain('#path=');
  // No folder name is drawn as a crumb in the header.
  await expect(page.locator('#page-title .nav-crumb')).toHaveCount(0);
  // A file opened over the folder is a page: it has a crumb, and Back closes it.
  await page.evaluate(p => (window as any).openFilePreview(p), join(root, 'src', 'deep', 'notes.md'));
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  await settled(page);
  await trailIs(page, ['Files', 'notes.md'], 'deep');
  await pressBack(page);
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  expect(await folder()).toBe(join(root, 'src', 'deep'));
  // The browser's Back still walks the folders.
  await browserBack(page);
  await expect.poll(folder).toBe(join(root, 'src'));
  await page.goForward();
  await settled(page);
  await expect.poll(folder).toBe(join(root, 'src', 'deep'));
  await browserBack(page);
  await expect.poll(folder).toBe(join(root, 'src'));
  await page.reload();
  await page.waitForFunction(() => typeof _nav === 'object' && _nav.pos >= 0);
  await settled(page);
  await expect.poll(folder, { timeout: 15_000 }).toBe(join(root, 'src'));
  await trailIs(page, ['Files']);
});

test('a worker: its tabs and a folder in its Files tab are layers, and the address brings them back', async ({ page }, info) => {
  const root = await tree();
  const w = { name: 'nav-w', running: true, status: 'idle', dir: root, flags: '', steering: [], tags: [] };
  await page.route(/\/api\/sessions\/nav-w\/peek\?/, r => r.fulfill({ json: { name: 'nav-w', live: 'output', history: '' } }));
  allowUnusedRoute(page, /\/api\/sessions\/nav-w\/peek\?/);
  await boot(page, [w]);
  await page.evaluate(() => (window as any).switchView('sessions'));
  await settled(page);
  await page.evaluate(() => (window as any).openPeek('nav-w'));
  await expect(page.locator('#peek-overlay')).toHaveClass(/active/);
  await settled(page);
  const workers = (await labels(page))[0];
  await trailIs(page, [workers, 'nav-w'], workers);
  // Which tabs a worker shows depends on it: take one on screen.
  const other = await page.evaluate(() => [...document.querySelectorAll('#peek-overlay .peek-tab')]
    .filter(b => (b as HTMLElement).getClientRects().length && !/^peek-tab-(terminal|files|customize|cli)$/.test(b.id) && b.querySelector('.tab-lbl'))
    .map(b => ({ id: b.id, label: (b.querySelector('.tab-lbl')!.textContent || '').trim() }))[0]);
  expect(other, 'a second tab is on screen').toBeTruthy();
  await page.locator('#' + other.id).click();
  await settled(page);
  await trailIs(page, [workers, 'nav-w', other.label], 'nav-w');
  await page.locator('#peek-tab-files').click();
  await settled(page);
  await trailIs(page, [workers, 'nav-w', 'Files'], other.label);
  await page.locator(`#peek-files-panel .fe-row[data-path="${join(root, 'src')}"]`).click();
  await settled(page);
  const folder = () => page.evaluate(() => (window as any).eval('_filesPath'));
  // A folder is not a page: the trail still ends at the worker's Files tab.
  await trailIs(page, [workers, 'nav-w', 'Files'], 'Files');
  await expect.poll(folder).toBe(join(root, 'src'));
  await page.screenshot({ path: info.outputPath('worker-trail.png') });
  expect(await page.evaluate(() => location.hash)).toBe('#peek=nav-w&tab=files&at=' + encodeURIComponent(join(root, 'src')));
  if (!phone(page)) {
    // "Workers" is further up: a new step, out of the worker.
    await page.locator('#peek-trail .nav-crumb', { hasText: workers }).click();
    await settled(page);
    await expect(page.locator('#peek-overlay')).not.toHaveClass(/active/);
    expect(await labels(page)).toEqual([workers]);
    await browserBack(page);
    await trailIs(page, [workers, 'nav-w', 'Files']);
    await expect.poll(folder).toBe(join(root, 'src'));
  }
  // ‹ steps out of the folder, to the tab's top.
  await pressBack(page);
  await trailIs(page, [workers, 'nav-w', 'Files']);
  await expect.poll(folder).not.toBe(join(root, 'src'));
  await browserBack(page);
  await trailIs(page, [workers, 'nav-w', other.label]);
  await page.goForward();
  await settled(page);
  await page.goForward();
  await settled(page);
  await expect.poll(folder).toBe(join(root, 'src'));
  await reloadKeeps(page, [workers, 'nav-w', 'Files']);
  await expect.poll(folder, { timeout: 15_000 }).toBe(join(root, 'src'));
  // With no history after the reload, ‹ goes up to the page above.
  await pressBack(page);
  await trailIs(page, [workers, 'nav-w']);
});

test('a board card: its trail, ‹ closes it, the browser Back reopens nothing, and its address reopens it', async ({ page, request }) => {
  await boot(page);
  const headers = await page.evaluate(() => ({ Authorization: 'Bearer ' + (window as any)._AMUX_AUTH_TOKEN }));
  const made = await request.post('/api/board', { headers, data: { title: 'nav back card', status: 'todo' } });
  expect(made.ok()).toBeTruthy();
  const id = (await made.json()).id;
  await page.evaluate(() => (window as any).switchView('scheduler'));
  await settled(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.evaluate(i => (window as any).openBoardDetail(i), id);
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
  await settled(page);
  expect(await labels(page)).toEqual(['Board', id + ' · nav back card']);
  expect(await page.evaluate(() => location.hash)).toBe('#issue=' + id);
  await reloadKeeps(page, ['Board', id + ' · nav back card']);
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
  // Nothing behind a reloaded card: its Back goes up to its board.
  await pressBack(page);
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  expect(await labels(page)).toEqual(['Board']);
  await page.evaluate(() => (window as any).switchView('scheduler'));
  await settled(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.evaluate(i => (window as any).openBoardDetail(i), id);
  await settled(page);
  await pressBack(page);
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  expect(await labels(page)).toEqual(['Board']);
  expect(await page.evaluate(() => location.hash), 'a closed card leaves no address that would reopen it').not.toContain('#issue=');
  await browserBack(page);
  await expect.poll(() => page.evaluate(() => (window as any).eval('activeView'))).toBe('scheduler');
});

test('one press of ‹ closes a card opened from a link', async ({ page, request }) => {
  await boot(page);
  await settled(page);
  const headers = await page.evaluate(() => ({ Authorization: 'Bearer ' + (window as any)._AMUX_AUTH_TOKEN }));
  const made = await request.post('/api/board', { headers, data: { title: 'nav linked card', status: 'todo' } });
  const id = (await made.json()).id;
  await page.evaluate(i => { location.hash = '#issue=' + i; }, id);
  await expect(page.locator('#bd-key')).toHaveText(id);
  await settled(page);
  await page.locator('#bd-back').click();
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  await expect.poll(() => page.evaluate(() => location.hash)).not.toContain('#issue=');
  // And a second one after it: its Back lands on the first link's entry.
  await page.evaluate(i => { location.hash = '#issue=' + i; }, id);
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
  await settled(page);
  await page.locator('#bd-back').click();
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
});

test('‹ on a card opened over a worker closes the card and keeps the worker', async ({ page, request }) => {
  await boot(page, [{ name: 'nav-over', dir: '/tmp', running: true, status: 'idle', flags: '' }]);
  await settled(page);
  const headers = await page.evaluate(() => ({ Authorization: 'Bearer ' + (window as any)._AMUX_AUTH_TOKEN }));
  const id = (await (await request.post('/api/board', { headers, data: { title: 'nav card over a worker', status: 'todo' } })).json()).id;
  const over = async () => {
    await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
    await settled(page);
    expect(await page.evaluate(() => location.hash), 'the address stays the worker\'s').toContain('#peek=nav-over');
  };
  const worker = () => page.evaluate(() => (window as any).eval('peekSession'));
  await page.evaluate(() => { _nav.inputAt = Date.now(); (window as any).openPeek('nav-over'); });
  await settled(page);
  await page.evaluate(i => { _nav.inputAt = Date.now(); (window as any).openBoardDetail(i); }, id);
  await over();
  await page.locator('#bd-back').click();
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  expect(await worker(), 'the worker is still open').toBe('nav-over');
  // The browser's own Back, or a swipe, does the same.
  await page.evaluate(i => { _nav.inputAt = Date.now(); (window as any).openBoardDetail(i); }, id);
  await over();
  await page.goBack();
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  expect(await worker()).toBe('nav-over');
});

test('Settings: each pane is a layer, Back walks the panes then closes Settings, and #settings= reopens a pane', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.locator('#settings-btn').click();
  await expect(page.locator('#settings-menu')).toHaveClass(/open/);
  await settled(page);
  const pane = (p: string) => phone(page) ? page.locator(`#settings-tabs .settings-tab-btn[data-stab="${p}"]`) : page.locator(`#settings-sidebar .settings-sidebar-item[data-stab="${p}"]`);
  await pane('account').click();
  await settled(page);
  expect(await labels(page)).toEqual(['Board', 'Settings']);
  await pane('workers').click();
  await settled(page);
  await trailIs(page, ['Board', 'Settings', 'Workers']);
  await pane('notifications').click();
  await settled(page);
  await trailIs(page, ['Board', 'Settings', 'Notifications']);
  expect(await page.evaluate(() => location.hash)).toBe('#settings=notifications');
  if (!phone(page)) {
    // Settings' own Back is the same Back.
    await page.locator('#settings-sidebar .settings-sidebar-back').click();
    await settled(page);
    await trailIs(page, ['Board', 'Settings', 'Workers']);
  } else {
    await browserBack(page);
    await trailIs(page, ['Board', 'Settings', 'Workers']);
  }
  await browserBack(page);
  expect(await labels(page)).toEqual(['Board', 'Settings']);
  await browserBack(page);
  await expect(page.locator('#settings-menu')).not.toHaveClass(/open/);
  expect(await labels(page)).toEqual(['Board']);
  expect(await page.evaluate(() => location.hash)).not.toContain('#settings=');
  await page.goto('/#settings=workers');
  await page.waitForFunction(() => typeof _nav === 'object' && _nav.pos >= 0);
  await settled(page);
  await expect(page.locator('#settings-menu')).toHaveClass(/open/);
  expect((await labels(page)).slice(-2)).toEqual(['Settings', 'Workers']);
});

test('Settings left by its own Back at once returns to the page under it', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  // One task, so no place is recorded between opening Settings and leaving it.
  await page.evaluate(() => {
    (document.getElementById('settings-btn') as HTMLElement).click();
    (document.querySelector('#settings-sidebar .settings-sidebar-back') as HTMLElement).click();
  });
  await expect(page.locator('#settings-menu')).not.toHaveClass(/open/);
  await settled(page);
  expect(await page.evaluate(() => (0, eval)('activeView'))).toBe('board');
  expect(await labels(page)).toEqual(['Board']);
});

test('Craft: a kind, a folder in it and a document, each one Back apart, and the address keeps the folder', async ({ page }) => {
  const root = await tree();
  const docs = join(root, 'decks');
  await mkdir(join(docs, 'q4'), { recursive: true });
  await writeFile(join(docs, 'q4', 'plan.md'), '# Plan\n');
  const tool = { id: 'deckcraft', label: 'DeckCraft', folder: docs, files: true, chosen: true, registered: true, installed: true, web: false, native: ['.deckcraft'], also: ['.md'] };
  await page.route(/\/api\/tools(?:\?.*)?$/, r => r.fulfill({ json: { tools: [tool], measured: true } }));
  await boot(page);
  await page.evaluate(() => (window as any).switchView('craft'));
  await expect(page.locator('#craft-body .craft-kind[data-kind="deckcraft"]')).toBeVisible();
  await settled(page);
  expect(await labels(page)).toEqual(['Craft']);
  await page.locator('#craft-body .craft-kind[data-kind="deckcraft"]').click();
  await settled(page);
  await trailIs(page, ['Craft', 'Slides'], 'Craft');
  const at = () => page.evaluate(() => (window as any).eval('_craft.path'));
  await page.locator(`#craft-body .craft-card[data-path="${join(docs, 'q4')}"] .art-open`).click();
  await settled(page);
  // A folder inside a kind is not a page: no crumb for it (owner, 2026-12-24).
  await trailIs(page, ['Craft', 'Slides'], 'Slides');
  await expect.poll(at).toBe(join(docs, 'q4'));
  expect(await page.evaluate(() => location.hash)).toContain('#view=craft&at=');
  await page.locator(`#craft-body .craft-card[data-path="${join(docs, 'q4', 'plan.md')}"] .art-open`).click();
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  await settled(page);
  expect(await labels(page)).toEqual(['Craft', 'Slides', 'plan.md']);
  await pressBack(page);
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  await expect.poll(at).toBe(join(docs, 'q4'));
  // Back still steps out of the folder, to the kind's top.
  await pressBack(page);
  await trailIs(page, ['Craft', 'Slides']);
  await expect.poll(at).not.toBe(join(docs, 'q4'));
  await browserBack(page);
  expect(await labels(page)).toEqual(['Craft']);
  await page.goForward();
  await settled(page);
  await page.goForward();
  await settled(page);
  await reloadKeeps(page, ['Craft', 'Slides']);
  await expect.poll(at, { timeout: 15_000 }).toBe(join(docs, 'q4'));
});

test('Social: a section is a layer, and Back returns to the calendar', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).switchView('social'));
  await expect(page.locator('#social-view')).toBeVisible();
  await settled(page);
  expect(await labels(page)).toEqual(['Social']);
  // A wide screen lists the sections at the side; a phone picks one from a select in its one row.
  const pick = async (v: string) => {
    const side = page.locator(`.sq-nav[data-v="${v}"]:visible`);
    if (await side.count()) { await side.first().click(); return; }
    const sel = page.locator('#sq-sec-pick');
    await sel.click();
    // A person's choice is input of its own; selectOption's change event is not a trusted one.
    await page.evaluate(() => { _nav.inputAt = Date.now(); });
    await sel.selectOption(v);
  };
  await pick('review');
  await settled(page);
  await trailIs(page, ['Social', 'Needs review'], 'Social');
  await pick('history');
  await settled(page);
  await trailIs(page, ['Social', 'History'], 'Needs review');
  expect(await page.evaluate(() => location.hash)).toBe('#view=social&at=history');
  await pressBack(page);
  await trailIs(page, ['Social', 'Needs review']);
  await browserBack(page);
  expect(await labels(page)).toEqual(['Social']);
  await page.goForward();
  await settled(page);
  await reloadKeeps(page, ['Social', 'Needs review']);
});

test('Home: a conversation and the Work side are layers, and Back returns to the list', async ({ page }) => {
  const OLD = Date.now() - 5 * 86_400_000;
  await page.route(/\/api\/chats(\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: { chats: [], measured: true, n_considered: 0 } }) : r.fallback());
  allowUnusedRoute(page, /\/api\/chats(\?.*)?$/);
  await page.route(/\/api\/intent\/outcomes(?:\?.*)?$/, r => r.fulfill({ json: { outcomes: [
    { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready', latest_reply: 'Three people are due.', updated_ms: OLD }] } }));
  allowUnusedRoute(page, /\/api\/intent\/outcomes(?:\?.*)?$/);
  await page.route(/\/api\/intent\/outcomes\/c-ready$/, r => r.fulfill({ json: { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready', thread: [
    { id: 1, author_key: 'person:owner', author_name: 'You', body: 'who is due?', ts: OLD }] } }));
  allowUnusedRoute(page, /\/api\/intent\/outcomes\/c-ready$/);
  const base = { dir: '/tmp/zz', flags: '', steering: [], tags: [] };
  await page.route(/\/api\/sessions\/zz-photos\/peek\?/, r => r.fulfill({ json: { name: 'zz-photos', live: 'output', history: '' } }));
  allowUnusedRoute(page, /\/api\/sessions\/zz-photos\/peek\?/);   // the embedded worker page may not ask before the step ends
  await boot(page, [{ ...base, name: 'zz-crm', running: true, status: 'idle' },
    { ...base, name: 'zz-photos', running: true, status: 'active', isolated: true, work: true, work_title: 'Rename the photos', last_activity: Date.now() / 1000 }]);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(page.locator('#home-view')).toBeVisible();
  await settled(page);
  expect(await labels(page)).toEqual(['Home']);
  await page.locator('#home-list .home-row', { hasText: 'Who is due a reply' }).click();
  await settled(page);
  await trailIs(page, ['Home', 'Conversation'], 'Home');
  expect(await page.evaluate(() => location.hash)).toBe('#view=home&at=o%3Ac-ready');
  await pressBack(page);
  expect(await labels(page)).toEqual(['Home']);
  await browserBack(page);
  await expect.poll(() => page.evaluate(() => (window as any).eval('activeView'))).toBe('board');
  await page.goForward();
  await settled(page);
  // Work: the Chats/Work switch and the highlighted worker row already say
  // where you are, so the trail stays "Home"; Back still steps through it.
  await page.locator('#home-mode-work').click();
  await settled(page);
  await trailIs(page, ['Home']);
  expect(await page.evaluate(() => location.hash)).toBe('#view=home&at=work');
  await page.locator('#home-list .home-row', { hasText: 'Rename the photos' }).click();
  await settled(page);
  if (page.viewportSize()!.width <= 760) {
    // A narrow screen opens the worker itself in place of the embedded page.
    expect((await labels(page)).slice(-1)).toEqual(['zz-photos']);
    await pressBack(page);
  } else {
    await trailIs(page, ['Home']);
    await expect(page.locator('.nav-back-btn:visible'), 'no ‹ on the Home header').toHaveCount(0);
    expect(await page.evaluate(() => location.hash)).toBe('#view=home&at=' + encodeURIComponent('work:zz-photos'));
    await browserBack(page);
    expect(await page.evaluate(() => location.hash), 'Back steps from the worker to the Work list').toBe('#view=home&at=work');
    await page.goForward();
    await settled(page);
    expect(await page.evaluate(() => location.hash), 'Forward reopens the worker').toBe('#view=home&at=' + encodeURIComponent('work:zz-photos'));
    await reloadKeeps(page, ['Home']);
    expect(await page.evaluate(() => location.hash), 'the reload kept the worker').toBe('#view=home&at=' + encodeURIComponent('work:zz-photos'));
  }
  expect(await labels(page)).toEqual(['Home']);
});

test('a dialog closes on Back and goes nowhere else; a dialog closed by its button leaves no entry', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).switchView('board'));
  await settled(page);
  await page.evaluate(() => (window as any).switchView('scheduler'));
  await settled(page);
  const pos = await page.evaluate(() => _nav.pos);
  page.evaluate(() => (window as any).showConfirm('Navigate test?', 'OK'));
  await expect(page.locator('#modal-backdrop')).toHaveClass(/open/);
  await page.waitForFunction(() => history.state && history.state.amuxModal === 1);
  await page.goBack();
  await expect(page.locator('#modal-backdrop')).not.toHaveClass(/open/);
  await settled(page);
  expect(await page.evaluate(() => (window as any).eval('activeView')), 'Back closed the dialog and stayed').toBe('scheduler');
  expect(await page.evaluate(() => _nav.pos)).toBe(pos);
  // Closed by its own button: the entry it added is taken off, so one Back leaves the tab.
  page.evaluate(() => (window as any).showConfirm('Navigate test again?', 'OK'));
  await expect(page.locator('#modal-backdrop')).toHaveClass(/open/);
  await page.waitForFunction(() => history.state && history.state.amuxModal === 1);
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await page.waitForFunction(() => !(history.state && history.state.amuxModal));
  await settled(page);
  await browserBack(page);
  await expect.poll(() => page.evaluate(() => (window as any).eval('activeView'))).toBe('board');
});

// A link is a new entry, and it was read as the dialog's Back: the dialog closed
// and the link opened nothing. Seen as a person's link that kept the open
// sequence, and as cards that stayed shut right after a dialog.
test('a link opened over a dialog, or just as one closes, opens its place; a reload just as one closes loads', async ({ page, browserName }) => {
  const said: any[] = [];
  page.on('request', r => { if (r.url().endsWith('/api/client-debug') && r.method() === 'POST') said.push(r.postDataJSON()); });
  await boot(page);
  await settled(page);
  const view = () => page.evaluate(() => (window as any).eval('activeView'));
  const dialog = async () => {
    page.evaluate(() => { (window as any).showConfirm('Navigate test?', 'OK'); });
    await expect(page.locator('#modal-backdrop')).toHaveClass(/open/);
    await page.waitForFunction(() => history.state && history.state.amuxModal === 1);
  };
  await dialog();
  await page.evaluate(() => { location.hash = '#view=scheduler'; });
  await expect.poll(view, { message: 'a link over an open dialog' }).toBe('scheduler');
  await expect.poll(() => said.find(b => b.verdict === 'nav_link_over_dialog'), { message: 'and says it did' })
    .toMatchObject({ kind: 'nav', back_pending: 0, link: '#view=', address_kept: 1, measured: true });
  await expect.poll(() => said.some(b => b.verdict === 'nav_link_entry_adopted')).toBe(true);
  // One odd page cannot flood the log: five of a kind a minute.
  const before = said.filter(b => b.verdict === 'nav_dialog_back_never_came').length;
  await page.evaluate(() => { for (let i = 0; i < 40; i++) (window as any)._navRecovered('nav_dialog_back_never_came', { after_ms: 1 }); });
  await page.waitForTimeout(300);
  expect(said.filter(b => b.verdict === 'nav_dialog_back_never_came').length - before).toBeLessThanOrEqual(5);
  if (await page.locator('#modal-backdrop.open').count()) await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await settled(page);

  // At once, as code that closes a dialog and opens a link does; and 65 ms later, just
  // after the dialog's Back was sent. Safari drops a link in those few milliseconds itself.
  for (const [ms, tab] of (browserName === 'webkit' ? [[0, 'board']] : [[0, 'board'], [65, 'scheduler']]) as [number, string][]) {
    await dialog();
    await page.evaluate(([ms, tab]) => new Promise<void>(done => {
      (document.querySelector('#modal-btns .btn') as HTMLElement).click();
      const go = () => { location.hash = '#view=' + tab; done(); };
      if (ms) setTimeout(go, ms as number); else go();
    }), [ms, tab] as const);
    await expect.poll(view, { message: `a link ${ms} ms after a dialog closed` }).toBe(tab);
    await settled(page);
  }

  await dialog();
  await page.evaluate(() => { (window as any).__before = 1; (document.querySelector('#modal-btns .btn') as HTMLElement).click(); });
  await page.reload();
  expect(await page.evaluate(() => (window as any).__before), 'the page loaded again').toBeUndefined();
});

test('Apps: managing an app and its tabs are layers, Back walks them, and a reload keeps the tab', async ({ page, request }, info) => {
  await boot(page);
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const headers = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `navapp-${info.project.name}-${Date.now() % 100000}`.toLowerCase();
  const made = await request.post('/api/pages', { headers, data: { name, title: name, html: '<h1>Nav</h1>' } });
  expect(made.ok(), await made.text()).toBe(true);
  try {
    await page.evaluate(() => (window as any).switchView('pages'));
    await settled(page);
    await page.locator('#pages-view .pages-card', { hasText: name }).getByRole('button', { name: 'Manage' }).click();
    const detail = page.locator('#apps-detail');
    await expect(detail.getByRole('tab', { name: 'Overview' })).toHaveAttribute('aria-selected', 'true');
    await settled(page);
    await trailIs(page, ['Apps', name], 'Apps');
    await detail.getByRole('tab', { name: 'Metrics' }).click();
    await settled(page);
    await trailIs(page, ['Apps', name, 'Metrics'], name);
    expect(await page.evaluate(() => location.hash)).toBe(`#view=apps&app=${name}&tab=metrics`);
    await browserBack(page);
    await expect.poll(() => labels(page)).toEqual(['Apps', name]);
    await expect(detail.getByRole('tab', { name: 'Overview' })).toHaveAttribute('aria-selected', 'true');
    await pressBack(page);
    await expect.poll(() => labels(page)).toEqual(['Apps']);
    await expect(detail).toBeHidden();
    await expect(page.locator('#pages-view .pages-card', { hasText: name })).toBeVisible();
    await page.goForward();
    await settled(page);
    await page.goForward();
    await settled(page);
    await reloadKeeps(page, ['Apps', name, 'Metrics']);
  } finally {
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers }));
  }
});
