// Home (owner, 2026-12-22): one tab with Chats | Work. Chats are dialogue with a
// worker; Work is a raw terminal with nothing tied to it, listed only here, that
// can be promoted to a worker or sent to one with its conversation.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

const now = Date.now();
const OLD = now - 5 * 86_400_000;
const base = { dir: '/tmp/zz', flags: '', steering: [], tags: [] };
const SESSIONS = [
  { ...base, name: 'zz-crm', running: true, status: 'idle' },
  { ...base, name: 'zz-photos', running: true, status: 'active', isolated: true, work: true, work_title: 'Rename the photos', last_activity: now / 1000 },
  { ...base, name: 'zz-ask', running: true, status: 'waiting', waiting_reason: 'owner', isolated: true, work: true, work_title: 'Fix the invoice', last_activity: now / 1000 },
  { ...base, name: 'zz-done', running: false, status: 'stopped', archived: true, isolated: true, work: true, work_title: 'Convert the video', last_activity: OLD / 1000 - 90_000, work_ended_at: OLD / 1000 },
];

const narrow = (page: Page) => page.viewportSize()!.width <= 760;

async function boot(page: Page, mode = 'chats') {
  await page.route(/\/api\/chats(\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: { chats: [], measured: true, n_considered: 0 } }) : r.fallback());   // another spec's chats on the shared server
  allowUnusedRoute(page, /\/api\/chats(\?.*)?$/);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: SESSIONS }));
  await page.route(/\/api\/intent\/outcomes(?:\?.*)?$/, async r => {
    if (r.request().method() === 'POST') return r.fulfill({ status: 400, json: { error: 'kept' } });
    return r.fulfill({ json: { outcomes: [
      { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready', latest_reply: 'Three people are due.', updated_ms: OLD },
      { id: 'c-busy', worker: 'zz-crm', title: 'Draft the note', status: 'working', updated_ms: now }] } });
  });
  allowUnusedRoute(page, /\/api\/intent\/outcomes(?:\?.*)?$/);   // Work and a closed worker card ask nothing about chats

  allowUnusedRoute(page, /\/api\/intent\/outcomes\/c-ready$/);   // only the test that opens this chat asks for it
  await page.route(/\/api\/intent\/outcomes\/c-ready$/, r => r.fulfill({ json: { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready',
    receipt: 'Your zz crm helper is on it', thread: [
      { id: 1, author_key: 'person:owner', author_name: 'You', body: 'who is due?', ts: OLD },
      { id: 2, author_key: 'worker:zz-crm', author_name: 'zz-crm', body: 'zz-crm wrote it to /tmp/zz/due.md', ts: OLD + 1 }] } }));
  await page.addInitScript((m) => { localStorage.setItem('amux_walkthrough_done', '1'); if (!localStorage.getItem('amux_home_mode')) localStorage.setItem('amux_home_mode', m); }, mode);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._homeSetMode === 'function' && (window as any).eval('sessions').length === 4);
  // Most tests here act on a closed terminal, which only the whole list shows.
  await page.evaluate(() => (window as any).eval('_home.workAll = true'));
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(page.locator('#home-view')).toBeVisible();
}

test('a closed worker is done, out of the list, and found by See all and by search', async ({ page }, info) => {
  await boot(page, 'work');
  await page.evaluate(() => { const w = window as any; w.eval('_home.workAll = false'); w._homeRenderWork(); });
  const titles = page.locator('#home-list .home-row-title'), all = page.locator('#home-list .home-see-all');
  await expect(titles).toHaveText(['Fix the invoice', 'Rename the photos']);
  await expect(all).toHaveText('See all 3');
  await page.screenshot({ path: info.outputPath('work-closed-hidden.png') });
  await all.click();
  await expect(titles).toHaveText(['Fix the invoice', 'Rename the photos', 'Convert the video']);
  await expect(page.locator('#home-list [data-work="zz-done"].home-row')).toContainText(/Done .* · closed/);
  await expect(all).toHaveText('Show fewer');
  await all.click();
  await page.evaluate(() => { const w = window as any; w.eval("_home.q = 'convert'"); w._homeRenderWork(); });
  await expect(titles).toHaveText(['Convert the video']);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);
});

test('Chats and Work are one toggle, each list grouped, and nothing overflows', async ({ page }, info) => {
  await boot(page);
  await expect(page.locator('#tab-home .tab-lbl')).toHaveText('Home');
  await expect(page.locator('#tab-chat'), 'its chats are in Home').toHaveCount(0);
  await expect(page.locator('#home-list .home-row')).toHaveCount(2);
  await expect(page.locator('#home-list .home-group > span')).toHaveText(['Today', 'Older']);
  await page.screenshot({ path: info.outputPath('home-chats.png') });

  await page.locator('#home-mode-work').click();
  await expect(page.locator('#home-mode-work')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#home-list .home-group > span')).toHaveText(['Needs you', 'Working', 'Older']);
  await expect(page.locator('#home-list .home-row-title')).toHaveText(['Fix the invoice', 'Rename the photos', 'Convert the video']);
  const snips = page.locator('#home-list .home-row-snip');
  await expect(snips.nth(0)).toHaveText(/^Waiting for you since \d+:\d\d [AP]M$/);
  await expect(snips.nth(1)).toHaveText(/^Working since \d+:\d\d [AP]M$/);
  const day = await page.evaluate(t => new Date(t).toLocaleDateString([], { month: 'short', day: 'numeric' }), OLD);
  await expect(snips.nth(2), 'another day is just the day, and the day it finished').toHaveText('Done ' + day + ' · closed');
  await expect(page.locator('#home-list .home-row-when'), 'the time is said once').toHaveCount(0);
  const wide = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  expect(wide).toBeLessThanOrEqual(0);
  const toggle = (await page.locator('.home-mode').boundingBox())!, box = (await page.locator('#home-composer').boundingBox())!, list = (await page.locator('#home-list').boundingBox())!;
  expect(toggle.y, 'the toggle tops the list').toBeLessThan(list.y);
  expect(box.y + box.height, 'the composer ends the screen').toBeLessThanOrEqual(page.viewportSize()!.height);
  if (narrow(page)) {
    expect(list.y + list.height, 'a phone shows the list, then the composer').toBeLessThanOrEqual(box.y);
    expect(list.height, 'the list keeps most of what is left under the tabs').toBeGreaterThan(page.viewportSize()!.height * 0.4);
  } else {
    expect(list.x + list.width, 'the list is a sidebar beside the pane').toBeLessThanOrEqual(box.x);
    await expect(page.locator('#home-greet')).toHaveText('What needs doing?');
  }
  await page.screenshot({ path: info.outputPath('home-work.png') });

  // The choice is kept.
  await page.reload();
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(page.locator('#home-mode-work')).toHaveAttribute('aria-selected', 'true');
});

test('a Work terminal is listed in Home and never among Workers', async ({ page }) => {
  await boot(page, 'work');
  await expect(page.locator('#home-list [data-work="zz-photos"].home-row')).toBeVisible();
  await page.evaluate(() => (window as any).switchView('sessions'));
  await expect(page.locator('.card[data-session="zz-crm"]')).toBeVisible();
  await expect(page.locator('.card[data-session="zz-photos"]')).toHaveCount(0);
  await expect(page.locator('#archived-section')).not.toContainText('zz-done');
});

async function stubStart(page: Page, answers: Array<number | 'drop'>) {
  const sent: any[] = [];
  let status = 'starting';
  await page.route(/\/api\/work$/, r => {
    sent.push(r.request().postDataJSON());
    const a = answers[Math.min(sent.length - 1, answers.length - 1)];
    if (a === 'drop') return r.abort();
    return a < 300 ? r.fulfill({ status: a, json: { ok: true, name: 'zz-photos', title: 'rename these' } }) : r.fulfill({ status: a, json: { error: 'no room' } });
  });
  allowUnusedRoute(page, /\/api\/work\/zz-photos\?/);   // a refused start never asks how it is going
  await page.route(/\/api\/work\/zz-photos\?/, r => r.fulfill({ json: { name: 'zz-photos', title: 'Rename the photos', status } }));
  return { sent, up: () => { status = 'working'; } };
}

test('starting Work says so at once, keeps the words and files, then shows the terminal when it is up', async ({ page }, info) => {
  await boot(page, 'work');
  const api = await stubStart(page, [201]);
  await page.evaluate(() => {
    const w = window as any;
    w.eval('peekFiles').push({ name: 'a.png', path: '/tmp/zz/a.png' });
    w.renderPeekFiles();
  });
  // Home has no box of its own: the worker view's composer is docked in it.
  await expect(page.locator('#home-composer #peek-cmd-row #peek-attach-bar .peek-attach-chip')).toHaveCount(1);
  await expect(page.locator('#home-composer #peek-chips')).toBeHidden();
  await page.locator('#home-composer #peek-cmd-input').fill('rename these');
  await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
  await expect(page.locator('.home-starting .chat-bubble')).toHaveText('rename these @/tmp/zz/a.png');
  await expect(page.locator('.home-starting-say')).toHaveText('Starting Claude Code');
  await expect(page.locator('#home-composer #peek-cmd-input')).toHaveValue('');
  await expect(page.locator('#home-composer #peek-attach-bar .peek-attach-chip')).toHaveCount(0);
  if (!narrow(page)) await expect(page.locator('#home-list .home-line.on')).toContainText('Starting');
  await expect(page.locator('#home-term'), 'not while its shell is still loading').toBeHidden();
  await page.screenshot({ path: info.outputPath('work-starting.png') });
  expect(api.sent[0].text).toBe('rename these @/tmp/zz/a.png');
  api.up();
  const at = narrow(page) ? page : page.frameLocator('#home-term');
  await expect(at.locator('#peek-title')).toHaveText('Rename the photos', { timeout: 20_000 });
  if (!narrow(page)) await expect(page.locator('#home-list .home-line.on')).toContainText('Rename the photos');
  const tabs = await at.locator('[id^="peek-tab-"].peek-tab').evaluateAll(els => els.filter(e => (e as HTMLElement).style.display !== 'none' && e.id !== 'peek-tab-customize').map(e => e.id));
  expect(tabs.sort()).toEqual(['peek-tab-files', 'peek-tab-messages', 'peek-tab-steering', 'peek-tab-terminal']);
  await expect(at.locator('#peek-tab-customize'), 'no tab list on a terminal').toBeHidden();
  expect(await at.locator('#peek-body').evaluate(e => (e as HTMLElement).style.zoom || '1'), 'the size of everything around it').toBe('1');
  // The worker view itself, not a Workspace tile (MSG-163224): its header shows and the page is not shrunk.
  await expect(at.locator('#peek-overlay .overlay-header')).toBeVisible();
  await expect(at.locator('#peek-session-status')).toBeVisible();
  expect(await at.locator('body').evaluate(e => getComputedStyle(e).zoom), 'no tile zoom').toBe('1');
  await page.screenshot({ path: info.outputPath('work-terminal.png') });
});

test('a server that stalls loses nothing: it is retried as one request, survives a reload, and a refusal gives the words back', async ({ page }) => {
  await boot(page, 'work');
  const api = await stubStart(page, ['drop', 503, 201]);
  await page.locator('#home-composer #peek-cmd-input').fill('sort the folders');
  await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
  await expect(page.locator('.home-starting-say')).toContainText('Your task is kept');
  await page.reload();
  await page.waitForFunction(() => (window as any).eval('typeof sessions !== "undefined" && sessions.length === 4'));
  await page.evaluate(() => (window as any).switchView('home'));
  await expect.poll(() => api.sent.length, { timeout: 20_000 }).toBeGreaterThanOrEqual(3);
  expect(new Set(api.sent.map(s => s.request_id)).size, 'every try is the same request').toBe(1);
  api.up();
  await expect.poll(() => page.evaluate(() => localStorage.getItem('amux_work_starts')), { timeout: 20_000 }).toBe('[]');

  await page.unroute(/\/api\/work$/);
  await stubStart(page, [400]);
  if (narrow(page)) await page.evaluate(() => (window as any).closePeek());
  else await page.locator('#home-new').click();
  await page.locator('#home-composer #peek-cmd-input').fill('do it');
  await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
  await expect(page.locator('.home-starting-say')).toHaveText('Not started: no room');
  await page.getByRole('button', { name: 'Edit it' }).click();
  await expect(page.locator('#home-composer #peek-cmd-input')).toHaveValue('do it');
});

test('a row menu closes on Escape, on a click elsewhere, and when the terminal beside it takes the click', async ({ page }) => {
  await boot(page, 'work');
  const more = page.locator('.home-more[data-work="zz-photos"]'), menu = page.locator('#file-ctx-menu');
  await more.click(); await expect(menu).toBeVisible();
  await page.keyboard.press('Escape'); await expect(menu).toHaveCount(0);
  await more.click(); await expect(menu).toBeVisible();
  await page.locator('#home-mode-work').click(); await expect(menu).toHaveCount(0);
  await more.click(); await expect(menu).toBeVisible();
  await page.evaluate(() => window.dispatchEvent(new Event('blur'))); await expect(menu).toHaveCount(0);
});

test('Working means its worker is on it; a chat is deleted from its menu', async ({ page }) => {
  await boot(page);
  const busy = page.locator('.home-row[data-outcome="c-busy"]');
  await expect(busy, 'just asked').toContainText('Working');
  await page.evaluate(() => { const w = window as any; w.eval('_home').outcomes.find((o: any) => o.id === 'c-busy').updated_ms = Date.now() - 3600_000; w._homeRenderList(); });
  await expect(busy, 'asked an hour ago and its worker is idle').toContainText('No answer yet');
  let gone = '';
  await page.route(/\/api\/intent\/outcomes\/c-busy$/, r => { gone = r.request().method(); return r.fulfill({ json: { ok: true } }); });
  await page.locator('.home-more[data-id="c-busy"]').click();
  await page.locator('#file-ctx-menu [data-act="delete"]').click();
  await page.locator('#modal-btns .btn').filter({ hasText: 'Delete' }).click();
  await expect(busy).toHaveCount(0);
  expect(gone).toBe('DELETE');
});

test('the box is the worker input itself: commands, history, saved messages, full screen, a draft per side', async ({ page }) => {
  await boot(page);
  const input = page.locator('#home-composer #peek-cmd-input'), items = page.locator('#home-composer .ac-list.open .ac-item');
  await expect(page.locator('#home-composer #peek-cmd-row'), 'one composer, docked here').toHaveCount(1);
  await input.click();
  await input.pressSequentially('/comp');
  await expect(items.first()).toContainText('/comp');
  await input.press('Tab');
  await expect(input).toHaveValue(/^\/comp\w* ?$/);
  await input.fill('a chat draft');
  await page.locator('#home-mode-work').click();
  await expect(input).toHaveValue('');
  await input.fill('a work draft');
  await page.locator('#home-mode-chats').click();
  await expect(input).toHaveValue('a chat draft');
  await page.locator('#home-composer #peek-composer-more-btn').click();
  // The worker's menu, less what opens a worker's tabs.
  await expect(page.locator('#peek-more-menu button:visible')).toHaveText([/Attach file/, /Message history/, /Saved messages/, /Schedule send/, /^\s*Dictate$/, /Clear input/]);
  await page.locator('#home-composer #peek-composer-more-btn').click();
  await page.locator('#home-composer #peek-input-expand').click();
  await page.locator('#peek-input-fs-ta').fill('a longer draft');
  await page.locator('#peek-input-fs').getByRole('button', { name: /Collapse/ }).click();
  await expect(input).toHaveValue('a longer draft');
  await page.locator('#home-composer #peek-composer-more-btn').click();
  await page.locator('#peek-more-menu').getByText('Clear input').click();
  await expect(input).toHaveValue('');
  const over = await input.evaluate(e => e.scrollHeight - e.clientHeight);
  expect(over, 'an empty box shows no scrollbar').toBeLessThanOrEqual(0);
});

test('the helper picker lists each worker in its own readable row', async ({ page }, info) => {
  await boot(page);
  await page.route(/\/api\/intent\/helpers$/, r => r.fulfill({ json: { helpers: Array.from({ length: 24 }, (_, i) => ({ name: 'zz-w' + i, desc: 'Handles a long list of things that wraps over more than one line in this dialog, every time. '.repeat(2) })) } }));
  await page.locator('.home-more[data-id="c-ready"]').click();
  await page.locator('#file-ctx-menu [data-act="change"]').click();
  await expect(page.locator('.home-choice').first()).toBeVisible();
  const clash = await page.locator('.home-choice').evaluateAll(els => els.some((e, i) => e.scrollHeight > e.clientHeight + 1 || (i > 0 && e.getBoundingClientRect().top < els[i - 1].getBoundingClientRect().bottom)));
  expect(clash, 'no row overlaps the next or spills its text').toBe(false);
  await page.screenshot({ path: info.outputPath('helper-picker.png') });
});

test('a terminal and a chat with a worker are renamed from their row menu', async ({ page }) => {
  await boot(page, 'work');
  const sent: any[] = [];
  await page.route(/\/api\/work\/zz-photos$/, r => { sent.push(r.request().method(), r.request().postDataJSON()); return r.fulfill({ json: { ok: true, title: 'Trip photos' } }); });
  await page.locator('.home-more[data-work="zz-photos"]').click();
  await page.locator('#file-ctx-menu [data-act="rename"]').click();
  await expect(page.locator('#modal-prompt-input')).toHaveValue('Rename the photos');
  await page.locator('#modal-prompt-input').fill('Trip photos');
  await page.keyboard.press('Enter');
  await expect.poll(() => sent).toEqual(['PATCH', { title: 'Trip photos' }]);
  await expect(page.locator('#home-list .home-row-title').filter({ hasText: 'Trip photos' })).toBeVisible();

  await page.evaluate(() => (window as any)._homeSetMode('chats'));
  await page.route(/\/api\/intent\/outcomes\/c-ready$/, r => r.request().method() === 'PATCH' ? r.fulfill({ status: 500, json: { error: 'disk full' } }) : r.fallback());
  const row = page.locator('#home-list .home-row').filter({ hasText: 'Who is due a reply' });
  await expect(row).toBeVisible();
  await page.evaluate(() => { (window as any)._homeRename('c-ready'); });
  await page.locator('#modal-prompt-input').fill('Replies due');
  await page.keyboard.press('Enter');
  await expect(page.locator('#toast')).toContainText('Not renamed: disk full');
  await expect(row, 'a refused rename keeps the title').toBeVisible();
});

test('a Work terminal is promoted, or sent to a worker with a note', async ({ page }) => {
  await boot(page, 'work');
  let promoted = '', exported: any = null;
  await page.route(/\/api\/work\/([^/]+)\/promote$/, r => { promoted = r.request().url(); return r.fulfill({ json: { ok: true, message: 'zz-photos is a worker now.' } }); });
  await page.route(/\/api\/work\/([^/]+)\/export$/, r => { exported = r.request().postDataJSON(); return r.fulfill({ json: { ok: true, path: '/x.md', sent_to: 'zz-crm' } }); });
  const more = page.locator('.home-more[data-work="zz-photos"]');
  await more.click();
  await page.locator('#file-ctx-menu [data-act="work-export"]').click();
  await expect(page.locator('#work-to option')).toHaveText(['Just save the file', 'zz-crm']);
  await page.locator('#work-to').selectOption('zz-crm');
  await page.locator('#work-note').fill('Land this');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => exported).toEqual({ worker: 'zz-crm', note: 'Land this' });
  await more.click();
  await page.locator('#file-ctx-menu [data-act="work-promote"]').click();
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => promoted).toContain('/api/work/zz-photos/promote');
});

test('Work is tracked under a worker, in its own copy of the repo, and the worker is not messaged', async ({ page }, info) => {
  await boot(page, 'work');
  const sent: any[] = [], messaged: string[] = [];
  page.on('request', r => { if (r.method() === 'POST' && /\/api\/(sessions|workers)\/zz-crm\/send/.test(r.url())) messaged.push(r.url()); });
  await page.route(/\/api\/work$/, r => { sent.push(r.request().postDataJSON()); return r.fulfill({ status: 201, json: { ok: true, name: 'zz-photos' } }); });
  let opened = 0;
  await page.route(/\/api\/work\/zz-photos\?tail=0$/, r => { opened++; return r.fulfill({ json: { name: 'zz-photos', status: 'working' } }); });
  await expect(page.locator('#work-for option'), 'workers only, no other terminal').toHaveText(['no worker', 'zz-crm']);
  await expect(page.locator('#work-in-wrap')).toBeHidden();
  if (narrow(page)) {
    // Owner, 2026-12-25: "remove this section this row". A phone shows no Track
    // under row under the composer; a job is tracked from its row's menu.
    await expect(page.locator('#home-track')).toBeHidden();
    await page.locator('#home-composer #peek-cmd-input').fill('fix the export');
    await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
    await expect.poll(() => sent.length).toBe(1);
    expect(sent[0].text).toBe('fix the export');
    expect(sent[0].worker, 'no hidden pick rides along').toBeUndefined();
    await page.screenshot({ path: info.outputPath('work-no-track-row.png') });
    return;
  }
  // Owner, 2026-12-24: "In home workers this should be at the top of the window",
  // beside Default folder, not under the composer.
  await expect(page.locator('#home-top #home-track + #home-dir'), 'Track under sits just before the folder button').toHaveCount(1);
  await expect(page.locator('#home-composer #home-track')).toHaveCount(0);
  const tb = (await page.locator('#work-for').boundingBox())!, cb = (await page.locator('#home-composer #peek-cmd-input').boundingBox())!;
  expect(tb.y + tb.height, 'the picker is above the composer').toBeLessThan(cb.y);
  await page.locator('#work-for').selectOption('zz-crm');
  await expect(page.locator('#work-in')).toHaveValue('copy');
  await expect(page.locator('#home-trust')).toHaveText('');
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);
  await page.screenshot({ path: info.outputPath('work-track.png') });
  await page.locator('#home-composer #peek-cmd-input').fill('fix the export');
  await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
  await expect.poll(() => sent.length).toBe(1);
  expect(sent[0]).toMatchObject({ text: 'fix the export', worker: 'zz-crm', checkout: 'copy' });
  await expect.poll(() => opened, 'the started job is opened').toBeGreaterThan(0);
  expect(messaged).toEqual([]);
});

test('Work opened before the workers load offers them once they arrive, and keeps what is picked', async ({ page }) => {
  test.skip(narrow(page), 'a phone shows no Track under picker');
  // MSG-163049: with nothing cached the list stayed at "no worker" until Chats and back.
  let release = () => {}, rows = SESSIONS;
  const held = new Promise<void>(done => { release = done; });
  await page.route(/\/api\/chats(\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: { chats: [], measured: true, n_considered: 0 } }) : r.fallback());
  allowUnusedRoute(page, /\/api\/chats(\?.*)?$/);
  await page.route(/\/api\/sessions(?:\?.*)?$/, async r => { await held; await r.fulfill({ json: rows }); });
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_home_mode', 'work'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._homeSetMode === 'function');
  await page.evaluate(() => (window as any).switchView('home'));
  const pick = page.locator('#work-for');
  await expect(pick).toBeVisible();
  await expect(pick.locator('option'), 'nothing has loaded yet').toHaveText(['no worker']);
  release();
  await expect(pick.locator('option')).toHaveText(['no worker', 'zz-crm']);
  await pick.selectOption('zz-crm');
  await page.locator('#work-in').selectOption('scratch');
  rows = [{ ...base, name: 'zz-books', running: true, status: 'idle' }, ...SESSIONS];
  await page.evaluate(() => (window as any).fetchSessions());
  await expect(pick.locator('option')).toHaveText(['no worker', 'zz-books', 'zz-crm']);
  await expect(pick, 'a refresh keeps the worker').toHaveValue('zz-crm');
  await expect(page.locator('#work-in'), 'and where it works').toHaveValue('scratch');
  // A list that is short when it is opened is reported once, and filled.
  const said: any[] = [];
  page.on('request', r => { if (r.url().includes('/api/client-debug') && (r.postData() || '').includes('work-track-list')) said.push(r.postDataJSON()); });
  await pick.focus();
  expect(said, 'a full list says nothing').toEqual([]);
  await pick.blur();
  await pick.evaluate((el: HTMLSelectElement) => { el.options.length = 1; (el as any)._html = ''; });
  await pick.focus();
  await expect(pick.locator('option')).toHaveText(['no worker', 'zz-books', 'zz-crm']);
  await expect(pick).toHaveValue('zz-crm');
  await expect.poll(() => said.length).toBe(1);
  expect(said[0]).toMatchObject({ verdict: 'work_track_list_stale', n_considered: 2, shown: 0 });
});

test('at every desktop width the pickers at the top are apart and each arrow opens its own', async ({ page }) => {
  test.skip(narrow(page), 'a phone shows no Track under picker');
  await boot(page, 'work');
  const long = 'zz-a-worker-with-quite-a-long-name-for-a-picker';
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ ...base, name: long, running: true, status: 'idle' }, ...SESSIONS] }));
  await page.evaluate(() => (window as any).fetchSessions());
  await page.locator('#work-for').selectOption(long);
  for (const width of [1024, 1280, 1512]) {
    await page.setViewportSize({ width, height: 800 });
    // What a click on each control's right end, where a picker's arrow is, would reach.
    const hit = await page.evaluate(() => ['work-for', 'work-in', 'home-dir', 'home-engine'].filter(id => document.getElementById(id)!.offsetWidth).map(id => {
      const el = document.getElementById(id)!, b = el.getBoundingClientRect();
      const at = document.elementFromPoint(b.right - 8, b.top + b.height / 2);
      return id + ':' + (at && el.contains(at) && b.right <= innerWidth ? 'ok' : (at?.id || at?.className || 'off screen'));
    }));
    expect(hit, 'at ' + width).toEqual(expect.arrayContaining(['work-for:ok', 'work-in:ok', 'home-dir:ok']));
    expect(hit.filter(h => !h.endsWith(':ok')), 'at ' + width).toEqual([]);
  }
});

test('a tracked job uses the chosen folder only when it is not a copy of the repo', async ({ page }) => {
  test.skip(narrow(page), 'a phone shows no Track under picker');
  await page.addInitScript(() => localStorage.setItem('amux_work_dir', '/tmp/zz-picked'));
  await boot(page, 'work');
  const sent: any[] = [];
  await page.route(/\/api\/work$/, r => { sent.push(r.request().postDataJSON()); return r.fulfill({ status: 201, json: { ok: true, name: 'zz-photos' } }); });
  await page.locator('#work-for').selectOption('zz-crm');
  await expect(page.locator('#work-in option')).toHaveText(['its own copy of the repo', 'the folder chosen above']);
  await page.evaluate(() => (window as any)._workStart('in a copy'));
  await expect.poll(() => sent.length).toBe(1);
  expect(sent[0]).toMatchObject({ worker: 'zz-crm', checkout: 'copy' });
  expect(sent[0]).not.toHaveProperty('dir');
  await page.evaluate(() => { (document.getElementById('work-in') as HTMLSelectElement).value = 'scratch'; (window as any)._workStart('in the folder'); });
  await expect.poll(() => sent.length).toBe(2);
  expect(sent[1]).toMatchObject({ worker: 'zz-crm', checkout: 'scratch', dir: '/tmp/zz-picked' });
});

test('a terminal is pinned to the top of the list from its menu, and unpinned', async ({ page }, info) => {
  await boot(page, 'work');
  // The server's own answer: the list says what the last toggle stored.
  let pinned = false;
  const sent: any[] = [];
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: SESSIONS.map(s => s.name === 'zz-done' ? { ...s, pinned } : s) }));
  await page.route(/\/api\/sessions\/zz-done\/config$/, r => { sent.push(r.request().postDataJSON()); pinned = !pinned; return r.fulfill({ json: { ok: true } }); });
  const titles = page.locator('#home-list .home-row-title'), groups = page.locator('#home-list .home-group > span');
  const more = page.locator('.home-more[data-work="zz-done"]'), act = (k: string) => page.locator(`#file-ctx-menu [data-act="${k}"]`);
  await page.locator('#home-list [data-work="zz-done"].home-row').hover();
  await more.click();
  await expect(act('delete')).toHaveCount(1);
  await expect(act('pin')).toContainText('Pin to top');
  await act('pin').click();
  await expect(titles, 'above one that needs the owner').toHaveText([/Convert the video/, 'Fix the invoice', 'Rename the photos']);
  await expect(groups).toHaveText(['Pinned', 'Needs you', 'Working']);
  await expect(titles.first().locator('.pin-icon')).toBeVisible();
  await expect.poll(() => sent).toEqual([{ toggle_pin: true }]);
  await page.screenshot({ path: info.outputPath('work-pinned.png') });

  // Kept by the server, so a reload shows it first too.
  await page.reload();
  await page.waitForFunction(() => (window as any).eval('typeof sessions !== "undefined" && sessions.length === 4'));
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(titles.first()).toContainText('Convert the video');
  await page.locator('#home-list [data-work="zz-done"].home-row').hover();
  await more.click();
  await expect(act('delete'), 'the server refuses to delete a pinned one').toHaveCount(0);
  await expect(act('pin')).toContainText('Unpin');
  await act('pin').click();
  await expect(titles, 'closed and no longer pinned, it leaves the list').toHaveText(['Fix the invoice', 'Rename the photos']);
  await expect(groups).toHaveText(['Needs you', 'Working']);
});

test('a terminal is tracked under a worker later, from its menu', async ({ page }) => {
  await boot(page, 'work');
  let tracked: any = null;
  await page.route(/\/api\/work\/zz-photos\/track$/, r => { tracked = r.request().postDataJSON(); return r.fulfill({ json: { ok: true } }); });
  await page.locator('.home-more[data-work="zz-photos"]').click();
  await page.locator('#file-ctx-menu [data-act="work-track"]').click();
  await page.locator('#work-track-to').selectOption('zz-crm');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => tracked).toEqual({ worker: 'zz-crm' });
});

test("a worker's Tasks tab lists its separate jobs, and New job starts one under it", async ({ page }, info) => {
  await boot(page);
  await page.route(/\/api\/work\/zz-crm\/jobs$/, r => r.fulfill({ json: { measured: true, total: 2, jobs: [
    { name: 'zz-photos', title: 'Rename the photos', checkout: 'copy', archived: false, messages: 2, last_message_ms: now, commits_measured: true,
      commits: [{ sha: 'abc1234', subject: 'fix(photos): landed', on_main: true }, { sha: 'def5678', subject: 'wip: more', on_main: false }] },
    { name: 'zz-done', title: 'Convert the video', checkout: 'copy', archived: true, messages: 1, last_message_ms: OLD, commits_measured: false, commits: [] }] } }));
  await page.evaluate(() => { const w = window as any; w.openPeek('zz-crm'); w.setPeekTab('tasks'); });
  const jobs = page.locator('#peek-jobs .peek-job');
  await expect(jobs).toHaveCount(2);
  await expect(jobs.first()).toContainText('Working · 2 messages · 1 on main, 1 not on main');
  await expect(jobs.first()).toContainText('wip: more (not on main)');
  await expect(jobs.last(), 'an unread repo never reads as no commits').toContainText('Done · closed · 1 message · commits not readable');
  await page.screenshot({ path: info.outputPath('worker-jobs.png') });
  await page.locator('#peek-jobs .btn', { hasText: 'New job' }).click();
  await expect(page.locator('#home-mode-work')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#work-for')).toHaveValue('zz-crm');
});

test('@ offers workers on both sides, and Tab picks', async ({ page }) => {
  await boot(page);
  const input = page.locator('#home-composer #peek-cmd-input'), open = page.locator('#home-composer .ac-list.open .at-item');
  await input.click();
  await input.pressSequentially('@zz');
  await expect(open).toHaveCount(1);
  await expect(open).toContainText('zz-crm');
  await input.press('Tab');
  await expect(input).toHaveValue('@zz-crm ');
  await page.locator('#home-mode-work').click();
  await input.fill('');
  await input.pressSequentially('@zz');
  await expect(open, 'terminals are not workers to name').toHaveCount(1);
});

test('a file and a worker named in an answer open on a click', async ({ page }, info) => {
  await boot(page);
  await page.locator('.home-row[data-outcome="c-ready"]').click();
  const answer = page.locator('.cv-post[data-from="helper"] .cv-post-body');
  await expect(answer.locator('.wk-name-link')).toHaveText('zz-crm');
  await expect(answer.locator('[data-path="/tmp/zz/due.md"]')).toBeVisible();
  await expect(page.locator('#home-hello')).toBeHidden();
  if (narrow(page)) {
    await expect(page.locator('.home-side'), 'a phone shows the chat alone').toBeHidden();
    await page.locator('.home-back').click();
    await expect(page.locator('.home-side')).toBeVisible();
    await page.locator('.home-row[data-outcome="c-ready"]').click();
  } else {
    await expect(page.locator('#home-list .home-line.on')).toContainText('Who is due a reply');
  }
  await expect(answer.first()).toBeVisible();
  await page.screenshot({ path: info.outputPath('home-thread.png') });
});

test('search narrows the list; no ideas, goals, small print or tab numbers', async ({ page }) => {
  await boot(page);
  const clear = page.locator('#as-wrap-home .search-clear');
  await expect(clear, 'no x while the box is empty').toBeHidden();
  await page.locator('#as-home').fill('draft');
  await expect(page.locator('#home-list .home-row-title')).toHaveText(['Draft the note']);
  // Owner, 2026-12-26: "add an x so i can clear".
  await expect(clear).toBeVisible();
  await clear.click();
  await expect(page.locator('#as-home')).toHaveValue('');
  await expect(clear).toBeHidden();
  expect(await page.locator('#home-list .home-row-title').count(), 'clearing brings the whole list back').toBeGreaterThan(1);
  // Owner, 2026-12-22: "get rid of all the goals and ideas", "get rid of these".
  await expect(page.locator('#home-view')).not.toContainText(/ideas|goals|without your OK/i);
  await page.evaluate(() => { const w = window as any; w.eval('_cv').list = { totals: { mentions: 1822, unread: 9 }, channels: [], people: [] }; });
  await page.waitForTimeout(300);
  expect(await page.locator('.tab-bar').first().innerText(), 'no numbers on the tabs').not.toMatch(/\d/);
});

test('the list is resized by dragging its edge, keeps its width, and resets', async ({ page }) => {
  await boot(page);
  const side = page.locator('.home-side'), grip = page.locator('#home-grip');
  if (narrow(page)) { await expect(grip).toBeHidden(); return; }
  const before = (await side.boundingBox())!.width, g = (await grip.boundingBox())!;
  await page.mouse.move(g.x + g.width / 2, g.y + 200);
  await page.mouse.down();
  await page.mouse.move(g.x + g.width / 2 + 90, g.y + 200, { steps: 4 });
  await page.mouse.up();
  await expect.poll(async () => Math.round((await side.boundingBox())!.width - before)).toBe(90);
  await page.reload();
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  await page.evaluate(() => (window as any).switchView('home'));
  await expect.poll(async () => Math.round((await side.boundingBox())!.width - before)).toBe(90);
  await grip.dblclick();
  await expect.poll(async () => Math.round((await side.boundingBox())!.width - before)).toBe(0);
});

test('the terminal pane is at its own tab\'s zoom, when it opens and when that changes', async ({ page }) => {
  await boot(page, 'work');
  if (narrow(page)) return;   // a phone opens the worker view itself, not a page inside the page
  await page.evaluate(() => { const w = window as any; w._zoomFollow(130); localStorage.setItem('amux_zoom', '100'); });   // another tab saved its own level
  await page.locator('#home-list [data-work="zz-photos"].home-row').click();
  const inner = page.frameLocator('#home-term');
  await expect(inner.locator('#peek-title')).toHaveText('Rename the photos', { timeout: 20_000 });
  const size = (l: any) => l.evaluate((e: Element) => e.ownerDocument.defaultView!.getComputedStyle(e.ownerDocument.documentElement).fontSize + ' ' + ((e.ownerDocument.documentElement as HTMLElement).style.zoom || '1'));
  await expect.poll(() => size(inner.locator('body'))).toBe(await size(page.locator('body')));
  await page.evaluate(() => (window as any).zoomOut());
  await expect.poll(() => size(inner.locator('body'))).toBe(await size(page.locator('body')));
  expect(await page.evaluate(() => (window as any)._zoomNow())).toBe(120);
});

test('narrowing the window with a terminal open leaves no empty half', async ({ page }) => {
  await boot(page, 'work');
  if (narrow(page)) return;
  await page.locator('#home-list [data-work="zz-photos"].home-row').click();
  await expect(page.locator('#home-term')).toBeVisible();
  await page.setViewportSize({ width: 480, height: 800 });
  await expect(page.locator('#home-term')).toBeHidden();
  await expect(page.locator('#peek-title')).toHaveText('Rename the photos');
  expect((await page.locator('#peek-body').boundingBox())!.height, 'the terminal has the screen').toBeGreaterThan(300);
});

test('an open chat fills a narrow screen', async ({ page }) => {
  await boot(page);
  await page.setViewportSize({ width: 390, height: 780 });
  await page.evaluate(() => { const w = window as any; w.eval('_chatx').list = [{ id: 'zz-t', title: 'A chat', updated: Date.now() / 1000 }]; w._homeShowThread('zz-t'); });
  const head = (await page.locator('.home-chatx').boundingBox())!, view = (await page.locator('#home-view').boundingBox())!;
  expect(head.y - view.y, 'nothing empty above it').toBeLessThan(12);
});

test('a long title is cut short before its time, never under it', async ({ page }) => {
  await boot(page);   // a chat keeps its time at the right; a terminal's is in its own line
  const t = page.locator('#home-list [data-outcome="c-ready"]').first();
  await t.locator('.home-row-title').evaluate(e => { e.textContent = 'A very long title that does not fit in this narrow list at all, whatever its width is'; });
  const title = (await t.locator('.home-row-title').boundingBox())!, when = (await t.locator('.home-row-when').boundingBox())!;
  expect(title.x + title.width).toBeLessThanOrEqual(when.x);
});

test('a long title is cut short before its row menu, never under it', async ({ page }) => {
  await boot(page, 'work');
  const t = page.locator('#home-list [data-work="zz-done"]').first();
  await t.locator('.home-row-title').evaluate(e => { e.textContent = 'A very long title that does not fit in this narrow list at all, whatever its width is'; });
  if (await page.evaluate(() => matchMedia('(hover: hover)').matches)) await t.hover();   // where the button shows on hover
  const title = (await t.locator('.home-row-title').boundingBox())!, more = (await page.locator('.home-more[data-work="zz-done"]').boundingBox())!;
  expect(title.x + title.width).toBeLessThanOrEqual(more.x);
  await expect(page.locator('#home-list')).not.toContainText('Clear');
});

test('a message to a terminal that shut down says it is waking up, here and in the list', async ({ page }) => {
  await boot(page, 'work');
  let sent = 0;
  await page.route(/\/api\/sessions\/zz-done\/send$/, async r => { sent++; await new Promise(z => setTimeout(z, 1500)); return r.fulfill({ json: { ok: true, message: 'sent' } }); });
  await page.evaluate(() => { const w = window as any; w.openPeek('zz-done'); });
  await expect(page.locator('#peek-session-status')).toContainText(/done/i);
  await page.evaluate(() => { (window as any).doSend('zz-done', 'carry on'); });
  await expect(page.locator('#work-waking')).toHaveText(/Waking it up/);
  await expect(page.locator('#peek-session-status')).toContainText(/starting/i);
  await expect.poll(() => sent).toBe(1);
  await page.evaluate(() => (window as any).closePeek());
  await expect(page.locator('#home-list [data-work="zz-done"].home-row')).toContainText('Starting');
});

test('work on its way to main shows its step, not the word Landing', async ({ page }, info) => {
  await boot(page, 'work');
  const row = page.locator('#home-list [data-work="zz-done"].home-row');
  const land = (landing_step: unknown, landing = 1) => page.evaluate(v => {
    const w = window as any; Object.assign(w.eval('sessions').find((s: any) => s.name === 'zz-done'), v); w._homeRenderWork();
  }, { landing, landing_step });
  const height = (await row.boundingBox())!.height;
  for (const [step, words, done] of [
    [{ step: 'checking' }, 'Running checks', 0],
    [{ step: 'in_line', place: 4 }, 'In line to merge, 3 ahead', 1],
    [{ step: 'in_line', place: 1 }, 'Next to merge', 1],
    [{ step: 'merging' }, 'Merging', 2],
  ] as const) {
    await land(step);
    await expect(row.locator('.home-row-snip')).toHaveText(words);
    await expect(row.locator('.stage-strip i')).toHaveCount(3);
    await expect(row.locator('.stage-strip i.done')).toHaveCount(done);
    await expect(row.locator('.stage-strip i.now')).toHaveCount(1);
    await expect(row.locator('.stage-strip')).toHaveAttribute('aria-label', 'Step ' + (done + 1) + ' of 3: checks, line, merge');
    expect((await row.boundingBox())!.height, 'the mark adds no height').toBe(height);
    await page.screenshot({ path: info.outputPath('land-' + done + '.png') });
  }
  await land({ step: 'merging' }, 2);
  await expect(row).toContainText('Merging · 2 changes');
  await land(null);
  await expect(row, 'a server that names no step').toContainText('Running checks');
  await land(null, 0);
  await expect(row).toContainText(/^.*Done .* · closed/);
  await expect(row.locator('.stage-strip')).toHaveCount(0);
});

test('a terminal marked shut down but still running reads as running', async ({ page }) => {
  await boot(page, 'work');
  await page.evaluate(() => { const w = window as any, l = w.eval('sessions'); Object.assign(l.find((s: any) => s.name === 'zz-done'), { running: true, archived: true, status: 'active' }); w._homeRenderWork(); });
  await expect(page.locator('#home-list [data-work="zz-done"].home-row')).toContainText('Working');
});

test('the sidebar hides and comes back, and stays as it was left', async ({ page }, info) => {
  await boot(page, 'work');
  const b = page.locator('#home-side-toggle');
  if (narrow(page)) { await expect(b, 'a phone shows one column at a time').toBeHidden(); await expect(page.locator('#home-list')).toBeVisible(); return; }
  const pane = async () => (await page.locator('.home-pane-col').boundingBox())!;
  const wide = await pane();
  await b.click();
  await expect(page.locator('#home-list')).toBeHidden();
  await expect(page.locator('#home-new')).toBeVisible();
  await expect(b).toHaveAttribute('aria-label', 'Show the sidebar');
  expect((await pane()).width).toBeGreaterThan(wide.width + 150);
  await page.screenshot({ path: info.outputPath('home-slim.png') });
  await page.reload();
  await expect(b).toBeVisible();
  await expect(page.locator('#home-list'), 'still hidden after a reload').toBeHidden();
  await b.click();
  await expect(page.locator('#home-list .home-row').first()).toBeVisible();
  expect(Math.abs((await pane()).width - wide.width)).toBeLessThan(3);
});

// Owner, 2026-12-24: "Make these 2 the same icon on the same level", then
// 2026-12-25: "All this empty space and the sidebar thing shuld be on the right
// too". The side nav's toggle and Home's list toggle are one icon and one size;
// the nav's sits at the nav's top right with the first tab right under it, and
// centres when folded to icons. Below 1100px the tabs are a row on top and the
// nav's toggle does not show.
test('the nav toggle and the list toggle are one icon, the nav toggle at the top right, and both work', async ({ page }, info) => {
  if (!narrow(page)) await page.setViewportSize({ width: 1440, height: 900 });
  await boot(page, 'work');
  const nav = page.locator('#nav-rail-btn'), list = page.locator('#home-side-toggle');
  if (narrow(page)) { await expect(nav, 'the tabs are a row on top here').toBeHidden(); return; }
  await expect(nav).toBeVisible();
  const path = (l: typeof nav) => l.evaluate(b => b.querySelector('svg')!.innerHTML);
  expect(await path(nav)).toContain('M9 3v18');
  expect(await path(nav), 'the same icon').toBe(await path(list));
  const nb = (await nav.boundingBox())!, lb = (await list.boundingBox())!;
  expect([nb.width, nb.height]).toEqual([lb.width, lb.height]);
  expect(nb.width).toBeGreaterThanOrEqual(32);
  const outer = page.locator('.tab-bar-outer');
  const ob = (await outer.boundingBox())!;
  expect(ob.x + ob.width - (nb.x + nb.width), 'at the right of the nav').toBeLessThanOrEqual(12);
  expect(nb.y - ob.y, 'at the top of the nav').toBeLessThanOrEqual(12);
  const first = page.locator('.tab-bar > button:visible').first();
  expect((await first.boundingBox())!.y - ob.y, 'no empty band above the first tab').toBeLessThan(56);
  await expect(nav).toHaveAttribute('aria-label', 'Show icons only');
  await page.screenshot({ path: info.outputPath('toggles-top-right.png') });

  await nav.click();
  await expect.poll(async () => (await outer.boundingBox())!.width, 'folded to icons').toBeLessThan(64);
  await expect(nav).toHaveAttribute('aria-label', 'Show tab names');
  await expect(nav).toBeVisible();
  const rb = (await nav.boundingBox())!, rob = (await outer.boundingBox())!;
  expect(Math.abs(rb.x + rb.width / 2 - (rob.x + rob.width / 2)), 'centred in the rail').toBeLessThanOrEqual(2);
  expect(rb.y, 'above the first tab').toBeLessThan((await first.boundingBox())!.y);
  await nav.click();
  await expect.poll(async () => (await outer.boundingBox())!.width, 'names back').toBeGreaterThan(150);

  await list.click();
  await expect(page.locator('#home-list')).toBeHidden();
  await expect(list).toHaveAttribute('aria-label', 'Show the sidebar');
  await list.click();
  await expect(page.locator('#home-list')).toBeVisible();
});

const CATALOG = { measured: true, n_considered: 3, models: [
  { id: 'claude-opus-5-6', provider: 'claude', model_type: 'opus', worker_selectable: true },
  { id: 'gpt-6.3-astra', provider: 'codex', model_type: 'gpt', worker_selectable: true },
  { id: 'gemini-4-pro', provider: 'gemini', model_type: 'pro', worker_selectable: true }] };

test('the model picker chooses what a new terminal and a new chat start on', async ({ page }) => {
  await page.route(/\/api\/models$/, r => r.fulfill({ json: CATALOG }));
  let work: any = null, chat: any = null;
  await page.route(/\/api\/work$/, r => { if (r.request().method() === 'POST') { work = r.request().postDataJSON(); return r.fulfill({ status: 400, json: { error: 'stop here' } }); } return r.fulfill({ json: { work: [] } }); });
  await boot(page, 'work');
  const pick = page.locator('#home-engine');
  await expect(pick.locator('option'), 'three models, the default and a plain shell').toHaveCount(5);
  await pick.selectOption('gemini|gemini-4-pro');
  await page.locator('#home-composer #peek-cmd-input').fill('look at this');
  await page.locator('#home-composer .send-split-main').click();
  await expect.poll(() => work && [work.provider, work.model]).toEqual(['gemini', 'gemini-4-pro']);
  // A phone shows the refused start over the list, so the side is switched from code there.
  if (narrow(page)) await page.evaluate(() => (window as any)._homeSetMode('chats')); else await page.locator('#home-mode-chats').click();
  await expect(pick.locator('option'), 'chats run on Claude or Codex').toHaveCount(3);
  await expect(pick, 'each side keeps its own pick').toHaveValue('');
  await pick.selectOption('codex|gpt-6.3-astra');
  await page.route(/\/api\/chats$/, r => { if (r.request().method() === 'POST') { chat = r.request().postDataJSON(); return r.fulfill({ status: 500, json: { error: 'stop here' } }); } return r.fallback(); });
  await page.locator('#home-composer #peek-cmd-input').fill('hello');
  await page.locator('#home-composer .send-split-main').click();
  await expect.poll(() => chat).toEqual({ provider: 'codex', model: 'gpt-6.3-astra' });
  const box = (await page.locator('#home-composer #peek-cmd-input').boundingBox())!;
  expect(box.width, 'the picker leaves room to type').toBeGreaterThan(120);
});

test('the folder beside the model is where a new terminal and a new chat start, until it is changed', async ({ page }, info) => {
  await page.route(/\/api\/models$/, r => r.fulfill({ json: CATALOG }));
  await page.route(/\/api\/ls\?/, r => {
    const p = new URL(r.request().url()).searchParams.get('path')!;
    return p === '/nope' ? r.fulfill({ status: 400, json: { error: 'not a directory' } }) : r.fulfill({ json: { path: p === '~' ? '/Users/zz' : p, parent: '/Users', entries: [{ name: 'photos', type: 'dir' }] } });
  });
  await page.route(/\/api\/autocomplete\/dir/, r => r.fulfill({ json: [] }));
  allowUnusedRoute(page, /\/api\/autocomplete\/dir/);   // asked only once typing pauses
  let work: any = null, chat: any = null;
  await page.route(/\/api\/work$/, r => { if (r.request().method() === 'POST') { work = r.request().postDataJSON(); return r.fulfill({ status: 400, json: { error: 'stop here' } }); } return r.fulfill({ json: { work: [] } }); });
  await boot(page, 'work');
  const btn = page.locator('#home-dir'), pick = page.locator('#files-pick'), use = page.locator('#files-pick-use');
  // The picker is the Files tab's own viewer in a dialog: its breadcrumb, typed path and rows.
  const goTo = async (path: string) => {
    await pick.locator('#files-breadcrumb .fe-crumb-edit').click();
    await pick.locator('#files-breadcrumb .fe-path-input').fill(path + '/');
    await pick.locator('#files-breadcrumb .fe-path-input').press('Enter');
    await expect(pick.locator('#files-breadcrumb .fe-crumb').last()).toHaveText(path.split('/').pop()!);
  };
  await expect(btn).toHaveAttribute('aria-label', /Folder: default/);
  const b = (await btn.boundingBox())!, m = (await page.locator('#home-engine').boundingBox())!;
  expect(Math.abs(b.y + b.height / 2 - m.y - m.height / 2), 'on the model\'s row').toBeLessThan(4);
  expect(b.x + b.width, 'beside it').toBeLessThanOrEqual(m.x);
  if (narrow(page)) expect(Math.min(b.width, b.height), 'a thumb can hit it').toBeGreaterThanOrEqual(44);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);

  await btn.click();
  await expect(pick.locator('#files-view'), 'the Files viewer, in a dialog').toBeVisible();
  await expect(page.locator('#outcome-dir'), 'no folder box of its own').toHaveCount(0);
  await goTo('/Users/zz/Dev/amux');
  await expect(use).toHaveText('Use amux');
  await page.screenshot({ path: info.outputPath('home-folder-pick.png') });
  await use.click();
  await expect(pick).toHaveCount(0);
  await expect(page.locator('#files-view'), 'the viewer went back to the Files tab, hidden').toBeHidden();
  expect(await page.evaluate(() => location.hash), 'picking leaves the address alone').not.toMatch(/path=/);
  await expect(btn).toHaveAttribute('aria-label', 'New terminals start in /Users/zz/Dev/amux');
  if (!narrow(page)) await expect(btn).toHaveText('amux');
  await page.screenshot({ path: info.outputPath('home-folder.png') });
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._homeSetMode === 'function' && (window as any).eval('sessions').length === 4);
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(btn, 'kept').toHaveAttribute('aria-label', /amux$/);
  await page.locator('#home-composer #peek-cmd-input').fill('look at this');
  await page.locator('#home-composer .send-split-main').click();
  await expect.poll(() => work && work.dir).toBe('/Users/zz/Dev/amux');

  await page.evaluate(() => (window as any)._homeSetMode('chats'));
  await expect(btn, 'each side keeps its own').toHaveAttribute('aria-label', /Folder: default/);
  await btn.click();
  await goTo('/Users/zz');
  await pick.locator('#files-body .fe-row', { hasText: 'photos' }).click();
  await expect(use).toHaveText('Use photos');
  await use.click();
  await expect(btn).toHaveAttribute('aria-label', 'New chats start in /Users/zz/photos');
  await page.route(/\/api\/chats$/, r => { if (r.request().method() === 'POST') { chat = r.request().postDataJSON(); return r.fulfill({ status: 500, json: { error: 'stop here' } }); } return r.fallback(); });
  await page.locator('#home-composer #peek-cmd-input').fill('hello');
  await page.locator('#home-composer .send-split-main').click();
  await expect.poll(() => chat).toEqual({ dir: '/Users/zz/photos' });

  // Cleared, it is the default again; an open chat shows its own folder and cannot change it.
  await btn.click();
  await page.locator('#files-pick-default').click();
  await expect(btn).toHaveAttribute('aria-label', /Folder: default/);
  // Cancel keeps what was there.
  await btn.click();
  await page.locator('#files-pick .modal-close').click();
  await expect(pick).toHaveCount(0);
  await expect(btn).toHaveAttribute('aria-label', /Folder: default/);
  await page.evaluate(() => { const w = window as any; w.eval('_chatx').list = [{ id: 'zz-c', title: 'A chat', provider: 'claude', model: 'claude-opus-5-6', model_is_default: true, dir: '/Users/zz/photos', updated: Date.now() / 1000 }]; w._homeShowThread('zz-c'); });
  await expect(btn).toBeDisabled();
  await expect(btn).toHaveAttribute('aria-label', 'This chat works in /Users/zz/photos');
});

test('an open chat and an open terminal can change model', async ({ page }) => {
  await page.route(/\/api\/models$/, r => r.fulfill({ json: CATALOG }));
  await boot(page);
  let patched: any = null;
  await page.route(/\/api\/chats\/zz-c$/, r => { if (r.request().method() === 'PATCH') { patched = r.request().postDataJSON(); return r.fulfill({ json: { id: 'zz-c', title: 'A chat', provider: 'codex', model: 'gpt-6.3-astra', updated: Date.now() / 1000 } }); } return r.fulfill({ json: { id: 'zz-c', title: 'A chat', provider: 'claude', model: 'claude-opus-5-6', model_is_default: true, updated: Date.now() / 1000 } }); });
  await page.evaluate(() => { const w = window as any; w.eval('_chatx').list = [{ id: 'zz-c', title: 'A chat', provider: 'claude', model: 'claude-opus-5-6', model_is_default: true, updated: Date.now() / 1000 }]; w._homeShowThread('zz-c'); });
  await page.locator('#home-engine').selectOption('codex|gpt-6.3-astra');
  await expect.poll(() => patched).toEqual({ provider: 'codex', model: 'gpt-6.3-astra' });
  await page.evaluate(() => { (window as any)._homeSetMode('work'); (window as any).openPeek('zz-photos'); });
  await page.locator('#peek-model-badge').click();
  await expect(page.locator('#edit-title')).toHaveText('Change model');
  await expect(page.locator('#edit-select')).toBeVisible();
});

test('one input everywhere: Home borrows the worker\'s own, at the same size, with the model at the top right', async ({ page }) => {
  await boot(page, 'work');
  const row = page.locator('#peek-cmd-row');
  await expect(page.locator('#peek-cmd-row')).toHaveCount(1);
  const look = () => row.evaluate(e => { const t = e.querySelector('textarea')!, s = e.querySelector('.send-split-main')!, g = getComputedStyle(t), b = getComputedStyle(s); return [g.fontSize, g.borderRadius, g.borderColor, Math.round(t.getBoundingClientRect().height), b.backgroundColor, b.fontSize, Math.round(s.getBoundingClientRect().height)]; });
  await expect(page.locator('#home-composer #peek-cmd-row')).toBeVisible();
  await page.evaluate(() => (document.activeElement as HTMLElement)?.blur());
  const home = await look();
  const pick = (await page.locator('#home-engine').boundingBox())!, view = (await page.locator('#home-view').boundingBox())!;
  expect(pick.y - view.y, 'the model is at the top').toBeLessThan(narrow(page) ? 130 : 30);
  expect(view.x + view.width - pick.x - pick.width, 'and on the right').toBeLessThan(40);
  await page.evaluate(() => (window as any).openPeek('zz-photos'));
  await expect(page.locator('#peek-overlay #peek-cmd-row')).toBeVisible();
  // Opening a worker focuses the box a moment later, so the blur is asked for until it holds.
  await expect.poll(async () => { await page.evaluate(() => (document.activeElement as HTMLElement)?.blur()); return look(); }, { message: 'the same box in the worker' }).toEqual(home);
  await page.evaluate(() => (window as any).closePeek());
  await expect(page.locator('#home-composer #peek-cmd-row'), 'back in Home').toBeVisible();
});

// Owner, 2026-12-22 (screenshot): Home drew itself again inside its own terminal pane, list and all.
test('the terminal in Home never shows a second Home, even when it is closed inside', async ({ page }) => {
  test.skip(narrow(page), 'a phone opens the terminal as the worker view, with no page inside the page');
  await boot(page, 'work');
  await page.evaluate(() => (window as any)._workOpen('zz-photos'));
  const inner = () => page.frames().find(f => f.url().includes('peekEmbed='))!;
  await expect.poll(() => !!inner()).toBe(true);
  const pane = page.frameLocator('#home-term');
  await expect(pane.locator('#peek-overlay')).toHaveClass(/active/);
  await expect(pane.locator('#home-view')).toBeHidden();
  await inner().evaluate(() => (window as any).closePeek());
  await expect(pane.locator('#peek-overlay')).toHaveClass(/active/);
  await inner().evaluate(() => (window as any).switchView('home'));
  await expect(pane.locator('#home-view')).toBeHidden();
  expect(page.frames().filter(f => f.url().includes('peekEmbed=')).length, 'one terminal, not one inside another').toBe(1);
});

// Owner, 2026-12-23 (two phone screenshots): the expand button sat over the
// placeholder of an empty box (WebKit ignores the padding there), the resize
// mark stuck out of the corner, and Work showed a hint line under the box.
test('an empty Home composer shows no expand button, a phone shows no resize mark, and Work has no hint line', async ({ page }) => {
  await boot(page, 'work');
  const input = page.locator('#home-composer #peek-cmd-input');
  await expect(input).toBeVisible();
  await input.fill('');
  await expect(page.locator('#home-composer #peek-input-expand'), 'nothing to expand in an empty box').toBeHidden();
  await expect(page.locator('#home-trust'), 'no hint under the Work composer').toHaveText('');
  await expect(page.locator('#home-trust')).toBeHidden();
  if (page.viewportSize()!.width <= 600) await expect(page.locator('#home-composer #peek-composer-grip'), 'no resize mark on a phone').toBeHidden();
  else await expect(page.locator('#home-composer #peek-composer-grip')).toBeVisible();
  await input.fill('something to expand');
  await expect(page.locator('#home-composer #peek-input-expand'), 'text brings the expand button back').toBeVisible();
});

// Owner, 2026-12-25: "make sure the status of scratch workers on the sidebar is
// correct and up to date, and it moves appropriately", and idle "only when its
// definitely done (rather than waiting on something from the user, which should
// be clear)".
test('a terminal says whether it needs you, is working or is done, and moves between them', async ({ page }, info) => {
  await boot(page, 'work');
  const set = (row: any) => page.evaluate(r => { const w = window as any, l = w.eval('sessions'), i = l.findIndex((x: any) => x.name === 'zz-photos');
    l[i] = { name: 'zz-photos', dir: '/tmp/zz', flags: '', steering: [], tags: [], running: true, isolated: true, work: true, work_title: 'Rename the photos', last_activity: Date.now() / 1000 - 60, work_ended_at: Date.now() / 1000 - 30, ...r };
    w._homeRenderWork(); }, row);
  const row = page.locator('#home-list [data-work="zz-photos"].home-row');
  const group = () => row.evaluate(e => { let n: Element | null = e.parentElement; while (n && !n.classList.contains('home-group')) n = n.previousElementSibling; return n!.textContent; });
  const is = async (state: any, g: string, line: RegExp) => { await set(state); await expect(row.locator('.home-row-snip')).toHaveText(line); expect(await group()).toBe(g); };
  await is({ status: 'active' }, 'Working', /^Working since /);
  await is({ status: 'waiting', waiting_reason: 'owner', owner_block: { card: '', ask: 'Should I land it?', source: 'asked' } }, 'Needs you', /^Waiting for you · Should I land it\?$/);
  await page.screenshot({ path: info.outputPath('work-asks.png') });
  await is({ status: 'waiting', waiting_reason: 'owner', owner_block: { card: '', ask: 'Next I\'ll rerun the tests.', source: 'partway' } }, 'Needs you', /^Ended partway · Next I'll rerun the tests\.$/);
  await is({ status: 'blocked' }, 'Needs you', /^Waiting for your OK since /);
  await is({ status: 'api_error' }, 'Needs you', /^Ended on an error /);
  await is({ status: 'active', activity: 'background_shell', background_jobs: [{ label: 'build.sh', elapsed_s: 120, waiting: false }] }, 'Working', /^Waiting on build · /);
  await is({ status: 'idle', landing: 1, landing_step: { step: 'merging' } }, 'Working', /^Merging$/);
  await is({ status: 'idle', background_jobs: [{ label: 'watch-live.sh', elapsed_s: 120, waiting: true }] }, 'Working', /^Waiting on watch-live · /);
  await is({ status: 'idle' }, 'Today', /^Done \d+:\d\d [AP]M$/);
  await is({ status: 'idle', work_idle_minutes: 10 }, 'Today', /^Done .* · closes \d+:\d\d [AP]M$/);
  await page.screenshot({ path: info.outputPath('work-done.png') });
  await is({ running: false, status: 'stopped', last_activity: 1, work_ended_at: 1 }, 'Older', /^Done .* · closed$/);
  expect(await page.evaluate(() => (window as any)._needsInputSessions().length), 'its question stays in Home, not the triage count').toBe(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)).toBeLessThanOrEqual(0);
});

test('a worker link inside a terminal opens that worker on the page, not inside the terminal', async ({ page }) => {
  await boot(page, 'work');
  if (narrow(page)) return;   // a phone opens the worker view itself, with no page inside the page
  await page.evaluate(() => (window as any)._workOpen('zz-photos'));
  const pane = page.frameLocator('#home-term'), inner = () => page.frames().find(f => f.url().includes('peekEmbed='))!;
  await expect(pane.locator('#peek-title')).toHaveText('Rename the photos', { timeout: 20_000 });
  const link = (html: string) => inner().evaluate(h => { document.getElementById('zz-link')?.remove(); const d = document.createElement('div'); d.id = 'zz-link'; d.style.cssText = 'position:fixed;top:0;left:0;z-index:99999;background:#fff'; d.innerHTML = h; document.body.appendChild(d); }, html);
  const back = async () => { await page.evaluate(() => (window as any).closePeek()); await expect(page.locator('#home-term')).toBeVisible(); };
  // A worker's name in what the terminal said, a deep link, and code that opens a worker.
  for (const html of ['<a href="#peek=zz-crm" class="md-worker-link wk-name-link" data-worker="zz-crm" onclick="return _wkNameLinkClick(event,this)">zz-crm</a>',
    '<a href="' + new URL('/#peek=zz-crm', page.url()).href + '">zz-crm</a>', '<button onclick="openPeek(\'zz-crm\')">zz-crm</button>']) {
    await link(html);
    await pane.locator('#zz-link > *').click();
    const direct = page.locator('#peek-overlay.active #peek-title'), ask = pane.locator('.mtc-term');
    await expect.poll(async () => await direct.isVisible() || await ask.isVisible()).toBe(true);
    if (!(await direct.isVisible())) await ask.click();   // a mention opens its small card first
    await expect(direct).toHaveText('zz-crm');
    await expect(pane.locator('#peek-title'), 'the terminal still shows itself').toHaveText('Rename the photos');
    await back();
  }
  // Another terminal is picked in the list beside it.
  await link('<button onclick="openPeek(\'zz-ask\')">zz-ask</button>');
  await pane.locator('#zz-link > *').click();
  await expect(page.locator('#home-list .home-line.on')).toContainText('Fix the invoice');
  await expect(pane.locator('#peek-title')).toHaveText('Fix the invoice', { timeout: 20_000 });
});
