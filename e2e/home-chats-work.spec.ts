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
  { ...base, name: 'zz-done', running: false, status: 'stopped', archived: true, isolated: true, work: true, work_title: 'Convert the video', last_activity: OLD / 1000 },
];

const narrow = (page: Page) => page.viewportSize()!.width <= 760;

async function boot(page: Page, mode = 'chats') {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: SESSIONS }));
  await page.route(/\/api\/intent\/outcomes(?:\?.*)?$/, async r => {
    if (r.request().method() === 'POST') return r.fulfill({ status: 400, json: { error: 'kept' } });
    return r.fulfill({ json: { outcomes: [
      { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready', latest_reply: 'Three people are due.', updated_ms: OLD },
      { id: 'c-busy', worker: 'zz-crm', title: 'Draft the note', status: 'working', updated_ms: now }] } });
  });
  allowUnusedRoute(page, /\/api\/intent\/outcomes\/c-ready$/);   // only the test that opens this chat asks for it
  await page.route(/\/api\/intent\/outcomes\/c-ready$/, r => r.fulfill({ json: { id: 'c-ready', worker: 'zz-crm', title: 'Who is due a reply', status: 'ready',
    receipt: 'Your zz crm helper is on it', thread: [
      { id: 1, author_key: 'person:owner', author_name: 'You', body: 'who is due?', ts: OLD },
      { id: 2, author_key: 'worker:zz-crm', author_name: 'zz-crm', body: 'zz-crm wrote it to /tmp/zz/due.md', ts: OLD + 1 }] } }));
  await page.addInitScript((m) => { localStorage.setItem('amux_walkthrough_done', '1'); if (!localStorage.getItem('amux_home_mode')) localStorage.setItem('amux_home_mode', m); }, mode);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._homeSetMode === 'function' && (window as any).eval('sessions').length === 4);
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(page.locator('#home-view')).toBeVisible();
}

test('Chats and Work are one toggle, each list grouped, and nothing overflows', async ({ page }, info) => {
  await boot(page);
  await expect(page.locator('#tab-home .tab-lbl')).toHaveText('Home');
  await expect(page.locator('#home-list .home-row')).toHaveCount(2);
  await expect(page.locator('#home-list .home-group')).toHaveText(['Today', 'Older']);
  await page.screenshot({ path: info.outputPath('home-chats.png') });

  await page.locator('#home-mode-work').click();
  await expect(page.locator('#home-mode-work')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#home-list .home-group')).toHaveText(['Needs you', 'Today', 'Older']);
  await expect(page.locator('#home-list .home-row-title')).toHaveText(['Fix the invoice', 'Rename the photos', 'Convert the video']);
  await expect(page.locator('#home-list .home-row-snip').last()).toContainText('Finished');
  for (const id of ['home-ideas', 'home-goals', 'home-upcoming']) await expect(page.locator('#' + id)).toBeHidden();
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

test('starting Work sends the words and the files, and opens its terminal with only Terminal and Files', async ({ page }, info) => {
  await boot(page, 'work');
  let sent: any = null;
  await page.route(/\/api\/work$/, r => { sent = r.request().postDataJSON(); return r.fulfill({ status: 201, json: { ok: true, name: 'zz-photos' } }); });
  await page.evaluate(() => {
    const w = window as any;
    w.eval('_cardFiles')['__home__'] = [{ name: 'a.png', path: '/tmp/zz/a.png' }];
    w.renderCardFiles('__home__');
  });
  await expect(page.locator('#card-attach-__home__ .peek-attach-chip')).toHaveCount(1);
  await page.locator('#home-input').fill('rename these');
  await page.locator('#home-input').press('Enter');
  // Beside the list on a wide screen, the whole screen on a phone.
  const at = narrow(page) ? page : page.frameLocator('#home-term');
  await expect(at.locator('#peek-title')).toHaveText('Rename the photos', { timeout: 20_000 });
  if (!narrow(page)) await expect(page.locator('#home-list .home-line.on')).toContainText('Rename the photos');
  expect(sent.text).toBe('rename these @/tmp/zz/a.png');
  await expect(page.locator('#home-input')).toHaveValue('');
  const tabs = await at.locator('[id^="peek-tab-"].peek-tab').evaluateAll(els => els.filter(e => (e as HTMLElement).style.display !== 'none' && e.id !== 'peek-tab-customize').map(e => e.id));
  expect(tabs.sort()).toEqual(['peek-tab-files', 'peek-tab-terminal']);
  await page.screenshot({ path: info.outputPath('work-terminal.png') });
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

test('@ offers workers in Chats and nobody in Work, and Enter picks before it sends', async ({ page }) => {
  await boot(page);
  const input = page.locator('#home-input'), open = page.locator('#home-composer .ac-list.open .at-item');
  await input.click();
  await input.pressSequentially('@zz');
  await expect(open).toHaveCount(1);
  await expect(open).toContainText('zz-crm');
  await input.press('Enter');
  await expect(input).toHaveValue('@zz-crm ');
  await page.locator('#home-mode-work').click();
  await input.fill('');
  await input.pressSequentially('@zz');
  await expect(open).toHaveCount(0);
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

test('search narrows the list, and ideas and goals wait behind one quiet row', async ({ page }, info) => {
  await boot(page);
  await expect(page.locator('#home-goals')).toBeHidden();
  await page.locator('#home-find').fill('draft');
  await expect(page.locator('#home-list .home-row-title')).toHaveText(['Draft the note']);
  await page.locator('#home-find').fill('');
  await page.locator('#home-extras-btn').click();
  await expect(page.locator('#home-goals')).toBeVisible();
  await page.screenshot({ path: info.outputPath('home-extras.png') });
  await page.locator('#home-extras-btn').click();
  await expect(page.locator('#home-goals')).toBeHidden();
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
