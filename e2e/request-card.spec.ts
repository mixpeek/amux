// A board card is the record of the owner message it was made for (owner,
// 2026-12-24: "a board item is tied to a message ... present everything about
// the information regarding the message in the board"). Tapping a message's
// card chip opens the card on a Request section: the message, its state, a
// timeline, the commits that cite it and links into the logs. The server
// derives it (GET /api/requests/MSG-n); this spec pins the dashboard half, on
// desktop and on a phone, with the server's answer stubbed.
import { test, expect } from './fixtures';

const MSG = 91501;
const SHA = 'a1b2c3d4e5f60718293a4b5c6d7e8f9012345678';

function answer(card: string, state: string) {
  return {
    measured: true, n_considered: 2, id: MSG, msg: 'MSG-' + MSG,
    message: { text: 'implement the complaints feature across the repo', sender: 'owner', ts: Date.now() - 3_600_000, session: 'w-req' },
    card: { id: card, title: 'request card e2e', status: 'backlog', session: 'w-req', other_messages: 2 },
    card_measured: true, state, state_why: '1 citing commit(s) on origin/main, not yet in the running build',
    commits: [{ sha: SHA, short: SHA.slice(0, 9), ts: Math.floor(Date.now() / 1000) - 600, subject: 'feat(complain): a worker files what slowed it down',
      on_main: true, live: false, session: 'w-req', files: ['crates/amux-server/src/api/complaints.rs', 'e2e/complaints.spec.ts'],
      url: 'https://example.test/o/r/commit/' + SHA }],
    commits_measured: true, files: ['crates/amux-server/src/api/complaints.rs', 'e2e/complaints.spec.ts'],
    progress: [{ day: '2026-12-24', time: '19:40', text: 'w-req: todo -> doing' }], progress_measured: true,
    activity: { measured: true, on_this_card: false },
    timeline: [{ at: Date.now() / 1000 - 3600, what: 'sent', text: 'Sent to w-req' }, { at: Date.now() / 1000 - 600, what: 'landed', text: SHA.slice(0, 9) + ' feat(complain)' }],
    links: { messages: 'MSG-' + MSG, worker: 'w-req', trace: '/api/trace/' + 'ab'.repeat(16), commit_traces: [], conversation: null, transcript_path: null },
  };
}

test('a message chip opens its card on the Request section, with the commit that landed it', async ({ page, request }) => {
  const errors: string[] = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const created = await request.post('/api/board', {
    headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
    data: { title: 'request card e2e', status: 'backlog', type: 'chore' },
  });
  expect(created.ok(), 'must create the card under test').toBeTruthy();
  const card = (await created.json()).id as string;

  let reads = 0;
  await page.route(`**/api/requests/MSG-${MSG}`, route => { reads++; return route.fulfill({ json: answer(card, 'landed') }); });
  await page.route(/\/api\/requests\?card=/, route => route.fulfill({
    json: { measured: true, n_considered: 1, card, messages: [{ id: MSG, msg: 'MSG-' + MSG, ts: Date.now(), session: 'w-req', text: 'x', sender: 'owner' }] },
  }));

  await page.waitForFunction(() => typeof (window as any)._cmdHistItemHTML === 'function');
  await page.evaluate(({ id, card }) => {
    const w = window as any;
    const host = document.createElement('div');
    host.id = 'req-fixture';
    host.innerHTML = w._cmdHistItemHTML({ id, text: 'implement the complaints feature', type: 'user', kind: 'human', session: 'w-req',
      ts: Date.now(), card_id: card, card_title: 'request card e2e', card_status: 'backlog' }, w._msgCtxMessages());
    host.style.cssText = 'position:fixed;inset:0;z-index:calc(var(--layer-confirmation) - 1);overflow:auto;background:var(--bg);';
    document.body.prepend(host);
  }, { id: MSG, card });

  await page.locator('#req-fixture .msg-card-chip').click();
  await page.evaluate(() => document.getElementById('req-fixture')?.remove());
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/, { timeout: 15_000 });
  await expect(page.locator('#bd-key')).toHaveText(card);

  const box = page.locator('#bd-request');
  await expect(box).toBeVisible({ timeout: 15_000 });
  await expect(box.locator('.bd-req-pill')).toHaveText('Landed');
  await expect(box.locator('.bd-req-pill')).toHaveAttribute('data-state', 'landed');
  await expect(box.locator('.bd-req-why')).toContainText('on origin/main');
  await expect(box).toContainText('implement the complaints feature across the repo');
  const commit = box.locator(`.bd-req-commit[data-sha="${SHA}"]`);
  await expect(commit).toContainText(SHA.slice(0, 9));
  await expect(commit).toContainText('on main');
  await expect(commit.locator('a')).toHaveAttribute('href', 'https://example.test/o/r/commit/' + SHA);
  // The record behind it is one fold away (owner, 2026-12-25).
  await expect(box.locator('.bd-req-links')).toBeHidden();
  await expect(box.locator('.bd-req-timeline')).toBeHidden();
  await box.locator('.bd-req-more > summary').click();
  await expect(box.locator('.bd-req-links')).toBeVisible();
  await expect(box).toContainText('MSG-' + MSG);
  await expect(box).toContainText('also holds 2 other messages');
  await expect(box.locator('.bd-req-files summary')).toHaveText('2 files changed');
  await expect(box.locator('.bd-req-links')).toContainText('Message');
  await expect(box.locator('.bd-req-links a', { hasText: 'Trace' })).toHaveAttribute('href', /\/api\/trace\/(ab){16}$/);
  // The Request section is the first thing in the card.
  const order = await page.evaluate(() => {
    const req = document.getElementById('bd-request')!;
    const ans = document.getElementById('bd-answer')!;
    return !!(req.compareDocumentPosition(ans) & Node.DOCUMENT_POSITION_FOLLOWING);
  });
  expect(order, 'Request sits above the answer box and the card body').toBe(true);

  // It fits the screen: nothing scrolls sideways, on a phone or a desk.
  const fit = await box.evaluate(el => ({ sw: el.scrollWidth, cw: el.clientWidth, right: el.getBoundingClientRect().right, vw: window.innerWidth }));
  expect(fit.sw, 'no sideways scroll inside the section').toBeLessThanOrEqual(fit.cw + 1);
  expect(fit.right, 'inside the viewport').toBeLessThanOrEqual(fit.vw + 1);
  if ((page.viewportSize()?.width || 1280) <= 600) {
    const h = await box.locator('.bd-req-links .btn').first().evaluate(el => el.getBoundingClientRect().height);
    expect(h, 'log links are 44px touch targets on a phone').toBeGreaterThanOrEqual(44);
  }

  // Opening the card itself (no chip) shows the card's newest owner message.
  await page.evaluate(() => { (window as any).closeBoardDetail(); document.getElementById('bd-request')?.remove(); });
  await page.evaluate(card => (window as any).openBoardDetail(card), card);
  await expect(page.locator('#bd-request .bd-req-pill')).toHaveText('Landed', { timeout: 15_000 });
  await expect.poll(() => reads, { message: 'the section is read from the server on each open' }).toBeGreaterThanOrEqual(2);
  expect(errors, errors.join('\n')).toEqual([]);
});

// Owner, 2026-12-25, on a card listing 594 files from its worker's other
// commits: "its overwhelming idk what's happening too much going on".
test('a busy card opens on where it stands; guessed links stay out, and the rest is in its own tab', async ({ page, request }) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const headers = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const title = 'Improve the scheduler with this design';
  const created = await request.post('/api/board', { headers, data: { title, status: 'todo', type: 'chore', desc: '**Prompt:** ' + title } });
  const card = (await created.json()).id as string;
  const add = (ref: string, description: string) => request.post(`/api/board/${card}/artifacts`, { headers, data: { kind: 'implementation', state: 'created', ref, description } });
  for (let i = 0; i < 12; i++) expect((await add(`src/unrelated-${i}.rs`, 'automatically captured by commit-report from w-req; task selected by unique-in-flight')).ok()).toBe(true);
  expect((await add('src/scheduler.rs', 'the new scheduler')).ok()).toBe(true);
  const body = answer(card, 'live');
  Object.assign(body.message, { text: title + ' @/tmp/design.html' });
  body.progress = [{ day: '2026-12-24', time: '12:44', text: 'commit ' + 'f'.repeat(40) + ' fix(terminal): something else' }];
  await page.route(`**/api/requests/MSG-${MSG}`, route => route.fulfill({ json: body }));
  await page.route(/\/api\/requests\?card=/, route => route.fulfill({ json: { measured: true, n_considered: 1, card, messages: [{ id: MSG, sender: 'owner' }] } }));
  await page.evaluate(card => (window as any).openBoardDetail(card), card);
  const ov = page.locator('#board-detail-overlay'), box = page.locator('#bd-request');
  await expect(box.locator('.bd-req-pill')).toHaveText('Live', { timeout: 15_000 });
  await expect(page.locator('#bd-count-files')).toHaveText('1');
  await expect(ov, 'the prompt is said once, by the title').toHaveClass(/bd-desc-repeats/);
  await expect(page.locator('#bd-description-card')).toBeHidden();
  await expect(box.locator('.bd-req-text')).toBeHidden();
  await expect(page.locator('#bd-status-banner')).toBeHidden();
  for (const t of ['Produced output', 'Source message', 'Linked messages', 'Evidence', 'Nothing linked yet', 'fix(terminal)'])
    expect(await ov.evaluate((e: HTMLElement) => e.innerText), t).not.toContain(t);
  const tall = await page.locator('#board-detail-overlay .board-detail-body').evaluate(e => e.scrollHeight / innerHeight);
  expect(tall, 'the whole card is about one screen').toBeLessThan(1.5);

  await page.locator('#bd-tab-files').click();
  const files = page.locator('#bd-meta');
  await expect(files).toContainText('src/scheduler.rs');
  await expect(files).toContainText("12 files and commits are left out");
  await expect(files).not.toContainText('src/unrelated-');
  await request.delete(`/api/board/${card}`, { headers });
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});

// A message split into several cards is linked to their epic.
test('a card split out of a larger request says the state is the whole request\'s', async ({ page, request }) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const headers = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const make = async (data: object) => {
    const r = await request.post('/api/board', { headers, data });
    expect(r.ok(), await r.text()).toBeTruthy();
    return (await r.json()).id as string;
  };
  const epic = await make({ title: 'split request epic e2e', status: 'backlog', type: 'epic' });
  const child = await make({ title: 'split request child e2e', status: 'backlog', type: 'chore' });
  // A card joins an epic by an edit; the create form has no such field.
  const joined = await request.patch(`/api/board/${child}`, { headers, data: { epic } });
  expect(joined.ok(), await joined.text()).toBeTruthy();
  await page.route(`**/api/requests/MSG-${MSG}`, route => route.fulfill({ json: answer(epic, 'landed') }));
  await page.route(/\/api\/requests\?card=/, route => route.fulfill({ json: { measured: true, n_considered: 1, card: child, messages: [{ id: MSG, sender: 'owner' }] } }));
  const part = page.locator('#bd-request .bd-req-part');
  await page.evaluate(id => (window as any).openBoardDetail(id), child);
  await expect(part).toHaveText(`Part of ${epic}. This is where the whole request stands.`, { timeout: 15_000 });
  await page.evaluate(id => { (window as any).closeBoardDetail(); (window as any).openBoardDetail(id); }, epic);
  await expect(page.locator('#bd-key')).toHaveText(epic);
  await expect(page.locator('#bd-request .bd-req-pill')).toHaveText('Landed', { timeout: 15_000 });
  await expect(part).toHaveCount(0);
  for (const id of [child, epic]) await request.delete(`/api/board/${id}`, { headers });
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});

test('a card with no message shows no Request section', async ({ page, request }) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN);
  const created = await request.post('/api/board', {
    headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' },
    data: { title: 'request card e2e, no message', status: 'todo', type: 'chore' },
  });
  const card = (await created.json()).id as string;
  await page.route(/\/api\/requests\?card=/, route => route.fulfill({ json: { measured: true, n_considered: 0, card, messages: [] } }));
  await page.evaluate(card => (window as any).openBoardDetail(card), card);
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/, { timeout: 15_000 });
  await page.waitForTimeout(500);
  await expect(page.locator('#bd-request')).toBeHidden();
});

// Board off (owner, 2026-12-25: "The board isnt always enabled"): a message
// with no card still has its request record, opened from the message itself
// through the same derivation and renderer, without the board parts.
test('a message with no card opens its request view from the message', async ({ page }) => {
  const errors: string[] = [];
  page.on('pageerror', e => errors.push(e.message));
  const id = 91601;
  const body = answer('', 'working');
  Object.assign(body, { id, msg: 'MSG-' + id, card: null, card_note: 'no card is linked to this message', commits: [], files: [],
    progress: [], progress_measured: false, state_why: 'the worker started a turn after the message arrived' });
  await page.route(`**/api/requests/MSG-${id}`, route => route.fulfill({ json: body }));
  await page.route(/\/api\/requests\/rollup\?sessions=w-req/, route => route.fulfill({ json: { measured: true, n_considered: 1, by: {
    'w-req': { measured: true, n_considered: 4, session: 'w-req', measured_at: Math.floor(Date.now() / 1000) - 120,
      counts: { moving: 1, waiting: 1, done: 2 },
      lines: [{ msg: 'MSG-91602', bucket: 'waiting', on: 'you: which account?', measured_at: 0 }] } } } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._cmdHistItemHTML === 'function');
  await page.evaluate(id => {
    const w = window as any;
    const host = document.createElement('div');
    host.id = 'req-fixture';
    host.innerHTML = w._cmdHistItemHTML({ id, text: 'track the status of this', type: 'user', kind: 'human', session: 'w-req', ts: Date.now() }, w._msgCtxMessages());
    host.style.cssText = 'position:fixed;inset:0;z-index:calc(var(--layer-confirmation) - 1);overflow:auto;background:var(--bg);';
    document.body.prepend(host);
  }, id);
  const chip = page.locator('#req-fixture .msg-req-chip');
  await expect(chip).toHaveText('\u2192 status');
  await chip.click();
  const modal = page.locator('#modal-backdrop.open');
  await expect(modal).toContainText('Request MSG-' + id);
  const view = modal.locator('.bd-request-modal');
  await expect(view.locator('.bd-req-pill')).toHaveText('Working');
  await expect(view).toContainText('No commit cites MSG-' + id);
  await expect(view.locator('.bd-req-rollup')).toContainText('1 moving');
  await expect(view.locator('.bd-req-rollup')).toContainText('measured');
  await expect(view).toContainText('Waiting on you: which account?');
  await expect(view.locator('.bd-req-links button', { hasText: 'Card' })).toHaveCount(0);
  const fit = await view.evaluate(el => ({ sw: el.scrollWidth, cw: el.clientWidth }));
  expect(fit.sw, 'no sideways scroll in the request view').toBeLessThanOrEqual(fit.cw + 1);
  expect(errors, errors.join('\n')).toEqual([]);
});

// Board on: the hourly rollup shows on Home's Work rows, with when it was measured.
test("Home's Work rows carry the worker's request rollup", async ({ page }) => {
  await page.route(/\/api\/requests\/rollup\?sessions=/, route => route.fulfill({ json: { measured: true, n_considered: 1, by: {
    'w-work': { measured: true, n_considered: 3, session: 'w-work', measured_at: Math.floor(Date.now() / 1000) - 60,
      counts: { moving: 2, waiting: 0, done: 1 }, lines: [] } } } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._homeRenderWork === 'function' && document.getElementById('home-list'));
  const line = await page.evaluate(async () => {
    // Page globals declared with let are reachable by bare name, not on window.
    await (0, eval)("_reqRollupLoad(['w-work'])");
    (0, eval)("sessions.push({ name: 'w-work', work: true, work_title: 'rollup row', status: 'idle', last_activity: Date.now() / 1000 }); _homeRenderWork();");
    return document.querySelector('#home-list [data-work="w-work"]')?.textContent || '';
  });
  expect(line).toContain('Requests: 2 moving');
  expect(line).toContain('1 done');
  expect(line).toContain('measured');
});
