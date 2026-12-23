// Owner, 2026-12-23: "the current amux board is overwhelming so that should be fixed with
// linear ux", dragging, selecting, attribution, and "if I approve/deny with words it should
// go to the worker to learn". Real server, real cards; findings: docs/design/linear-board.md.
import { test, expect } from './fixtures';

const boot = async (page: any) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._boardSetTab === 'function');
};
const mk = async (page: any, title: string, extra: object = {}) => page.evaluate(async ([t, x]: any) => {
  const w = window as any;
  const r = await fetch('/api/board', { method: 'POST', headers: w._authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ title: t, status: 'todo', ...x }) });
  return (await r.json()).id as string;
}, [title, extra]);
const get = (page: any, id: string) => page.evaluate(async (i: string) => (await fetch('/api/board/' + i, { headers: (window as any)._authHeaders() })).json(), id);
const open = async (page: any, ids: string[]) => {
  await page.evaluate(async () => { const w = window as any; w.switchView('board'); await w.fetchBoard(); w._boardSetTab('active'); });
  for (const id of ids) await expect(page.locator(`#board-columns .board-card[data-id="${id}"]`)).toBeVisible();
};

test('the first card is near the top, one control row, and unused columns fold into Hidden columns', async ({ page }) => {
  await boot(page);
  const id = await mk(page, 'zz linear top ' + Date.now());
  await open(page, [id]);
  const m = await page.evaluate(() => {
    const box = (s: string) => { const r = document.querySelector(s)!.getBoundingClientRect(); return { top: r.top, bottom: r.bottom, height: r.height }; };
    return { row: box('#board-view .board-control-row'), card: box('#board-columns .board-card'),
      strip: (document.getElementById('board-columns-activity') as HTMLElement)?.offsetHeight || 0,
      over: document.documentElement.scrollWidth - innerWidth };
  });
  expect(m.row.height, 'one row of controls').toBeLessThanOrEqual(64);
  expect(m.card.top - m.row.bottom - m.strip, 'only a column header stands between the controls and the first card').toBeLessThan(90);
  expect(m.over).toBeLessThanOrEqual(0);
  await expect(page.locator('.board-hidden-col[data-col="backlog"]')).toBeAttached();
  await expect(page.locator('#board-columns > .board-col[data-col="backlog"]')).toHaveCount(0);
  // One press opens it, and it stays open for this tab after a reload.
  await page.locator('.board-hidden-col[data-col="backlog"] .btn').click();
  await expect(page.locator('#board-columns > .board-col[data-col="backlog"]')).toBeAttached();
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._boardSetTab === 'function');
  await page.evaluate(() => (window as any).switchView('board'));
  await expect(page.locator('#board-columns > .board-col[data-col="backlog"]')).toBeAttached();
  // A tab never hides a search hit.
  await page.evaluate(() => (window as any)._boardColSet('active', 'backlog', false));
  const parked = await mk(page, 'zzparkedneedle ' + Date.now(), { status: 'backlog' });
  await page.evaluate(() => (window as any).fetchBoard());
  await page.locator('#board-search').fill('zzparkedneedle');
  await expect(page.locator(`#board-columns .board-card[data-id="${parked}"]`)).toBeAttached();
});

test('select with a modifier click, act on all of them from the bar, and Escape clears', async ({ page }, info) => {
  await boot(page);
  const t = Date.now(), ids = [await mk(page, 'zz sel a ' + t), await mk(page, 'zz sel b ' + t), await mk(page, 'zz sel c ' + t)];
  await open(page, ids);
  const card = (id: string) => page.locator(`#board-columns .board-card[data-id="${id}"]`);
  await card(ids[0]).locator('.board-card-title').click({ modifiers: ['ControlOrMeta'] });
  await card(ids[1]).locator('.board-card-title').click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#board-detail-overlay')).not.toHaveClass(/active/);
  await expect(page.locator('#board-sel-n')).toHaveText('2 selected');
  await expect(card(ids[2])).not.toHaveClass(/board-selected/);
  // The selection survives a repaint.
  await page.evaluate(() => (window as any).renderBoard());
  await expect(card(ids[0])).toHaveClass(/board-selected/);
  const bar = (await page.locator('#board-sel-bar').boundingBox())!;
  expect(bar.x, 'the bar is on screen').toBeGreaterThanOrEqual(0);
  expect(bar.x + bar.width).toBeLessThanOrEqual(page.viewportSize()!.width);
  await page.locator('#board-sel-bar').getByRole('button', { name: /Status/ }).click();
  await page.locator('#board-pick-q').fill('backl');
  await page.locator('#board-pick-q').press('Enter');
  for (const id of ids.slice(0, 2)) await expect.poll(async () => (await get(page, id)).status).toBe('backlog');
  expect((await get(page, ids[2])).status, 'a card that was not selected stays').toBe('todo');
  await page.evaluate(() => (window as any)._boardSelClear());
  await card(ids[2]).locator('.board-card-title').click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#board-sel-n')).toHaveText('1 selected');
  await page.keyboard.press('Escape');
  await expect(page.locator('#board-sel-bar')).toHaveCount(0);
  await page.screenshot({ path: info.outputPath('board.png') });
});

test('keys: X selects the card under the pointer, S opens status, typing in a field is left alone', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'a phone has no pointer or keys');
  await boot(page);
  const id = await mk(page, 'zz keys ' + Date.now());
  await open(page, [id]);
  await page.locator(`#board-columns .board-card[data-id="${id}"]`).hover();
  await page.keyboard.press('x');
  await expect(page.locator('#board-sel-n')).toHaveText('1 selected');
  await page.keyboard.press('s');
  await expect(page.locator('#board-pick')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.locator('#board-pick')).toHaveCount(0);
  await page.keyboard.press('Escape');
  await page.locator('#board-search').pressSequentially('sax');
  await expect(page.locator('#board-search')).toHaveValue('sax');
  await expect(page.locator('#board-pick')).toHaveCount(0);
});

test('a mouse drags the whole card, several at once, and a hidden column takes the drop', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'mouse drag; a phone presses and holds');
  await boot(page);
  const t = Date.now(), ids = [await mk(page, 'zz drag a ' + t), await mk(page, 'zz drag b ' + t)];
  await open(page, ids);
  for (const id of ids) await page.locator(`.board-card[data-id="${id}"] .board-card-title`).click({ modifiers: ['ControlOrMeta'] });
  const target = page.locator('.board-hidden-col[data-col="backlog"]');
  await target.scrollIntoViewIfNeeded();
  const sent: string[] = [];
  page.on('request', r => { if (r.method() === 'PATCH') sent.push(r.url().split('/').pop() + ' ' + r.postData()); });
  await page.locator(`.board-card[data-id="${ids[0]}"] .board-card-title`).hover();
  // Measured after the hover, which can scroll the board, and near the row's
  // left end: the board's right edge scrolls it during a drag.
  const b = (await target.boundingBox())!;
  await page.mouse.down();
  await page.mouse.move(b.x + 20, b.y + b.height / 2, { steps: 12 });
  await page.mouse.move(b.x + 40, b.y + b.height / 2, { steps: 4 });
  await page.mouse.up();
  await expect.poll(() => sent.length, 'the drop writes both cards').toBe(2);
  expect(sent.every(x => x.includes('"status":"backlog"')), sent.join(' | ')).toBe(true);
  for (const id of ids) await expect.poll(async () => (await get(page, id)).status, { message: id }).toBe('backlog');
  await expect(page.locator('#board-detail-overlay'), 'a drag is not a click').not.toHaveClass(/active/);
});

test('the open card says who, saves a property when it is set, and keeps a comment', async ({ page }, info) => {
  await boot(page);
  const id = await mk(page, 'zz detail ' + Date.now(), { desc: 'Body text.' });
  await open(page, [id]);
  await page.locator(`#board-columns .board-card[data-id="${id}"] .board-card-title`).click();
  await expect(page.locator('#bd-key')).toHaveText(id);
  await page.waitForFunction(() => (0, eval)('_bdHydrated'));
  await expect(page.locator('#bd-record-summary')).toContainText(/Worker|Owner/);
  await page.locator('#bd-status-select').selectOption('backlog');
  await expect.poll(async () => (await get(page, id)).status).toBe('backlog');
  await expect(page.locator('#bd-status-select')).toHaveValue('backlog');
  await page.locator('#bd-comment-text').fill('Use the short version.');
  await page.locator('#bd-comment-send').click();
  await expect.poll(async () => (await get(page, id)).desc).toContain('Owner comment: Use the short version.');
  expect((await get(page, id)).status, 'a comment does not move the card').toBe('backlog');
  const side = (await page.locator('.bd-side').boundingBox())!, main = (await page.locator('.bd-main').boundingBox())!;
  if (info.project.name === 'desktop') expect(side.x, 'properties sit beside the work').toBeGreaterThan(main.x + main.width - 1);
  else expect(side.height, 'properties leave most of a phone screen').toBeLessThan(page.viewportSize()!.height * 0.45);
  await page.evaluate(() => (window as any).closeBoardDetail());
  expect(await page.evaluate(i => (0, eval)('_boardDrafts')[i as string], id), 'a saved property leaves no draft').toBeUndefined();
});

test('words given with Approve or Decline are kept in the worker\'s memory; a bare one is not', async ({ page, request }, info) => {
  await boot(page);
  const w = 'zz-learn-' + info.project.name + '-' + Date.now().toString(36);
  const auth = await page.evaluate(() => (window as any)._authHeaders({ 'Content-Type': 'application/json' }));
  const made = await request.post('/api/sessions', { headers: auth, data: { name: w, dir: '/tmp', start: false } });
  expect(made.ok(), await made.text()).toBe(true);
  // The send itself has its own specs; here it only has to be accepted.
  await page.route('**/api/sessions/' + w + '/send', r => r.fulfill({ json: { ok: true } }));
  const memory = async () => JSON.stringify(await (await request.get('/api/workers/' + w + '/memory', { headers: auth })).json());
  const decide = async (action: string, typed: string) => {
    const id = await mk(page, 'zz ask ' + action, { session: w, status: 'needsyou', ask_actor: 'owner', ask_type: 'decision', ask_question: 'Ship the ' + action + ' variant?', ask_unblocks: 'I ship it.' });
    return page.evaluate(([i, s, a, t]: any) => (window as any)._niApply({ key: 'card:' + i, kind: 'card', card: i, worker: s, question: 'Ship the ' + a + ' variant?' }, a, t, null, 'the card'), [id, w, action, typed]);
  };
  const bare = await decide('approve', '');
  expect(bare.errs).toEqual([]);
  expect(await memory()).not.toContain('Owner decision');
  const no = await decide('decline', 'Never use stock photos.');
  expect(no.errs).toEqual([]);
  expect(no.done.join(' ')).toContain('saved to ' + w);
  expect(await memory()).toContain('DECLINED');
  expect(await memory()).toContain('Never use stock photos.');
  await decide('approve', 'Good, keep titles short.');
  const all = await memory();
  expect(all).toContain('keep titles short');
  expect(all, 'a second lesson adds to the first').toContain('Never use stock photos.');
  // A memory write that fails is said, and the decision still stands.
  await page.route('**/api/workers/' + w + '/memory', r => r.fulfill({ status: 500, json: { error: 'disk full' } }));
  const failed = await decide('decline', 'Not this one either.');
  expect(failed.errs).toEqual([]);
  expect(failed.done.join(' ')).toContain('NOT saved');
});
