// The owner, 2026-10-01 (iPhone): the peek header's NEEDS INPUT chip was squeezed
// between the worker name and the model pill and clipped mid-word; tapping it
// must open the card with somewhere to answer. And the group row's Reset goes
// first. No real data changes: the worker, card and every write are fakes.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

const ASK = 'Should I go ahead with the shard move to the larger spot instance tonight, or hold until tomorrow?';

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._bdOpenAnswer === 'function');
}

test('needs-input chip has its own row, is not clipped, and opens the card with the answer focused', async ({ page }) => {
  const card: any = { id: 'NI-9001', title: 'Shard move decision', status: 'needsyou', session: 'ni-worker', desc: '', archived: false };
  const sent: any[] = [];
  const patches: any[] = [];
  await page.route('**/api/sessions/ni-worker/send', async r => { sent.push(JSON.parse(r.request().postData() || '{}')); await r.fulfill({ json: { ok: true, submitted: true } }); });
  await page.route('**/api/sessions/ni-worker/**', r => r.request().method() === 'GET' ? r.fulfill({ json: { ok: true, output: '', history: '' } }) : r.fallback());
  await page.route('**/api/board/NI-9001**', async r => {
    if (r.request().method() === 'PATCH') {
      const p = JSON.parse(r.request().postData() || '{}');
      patches.push(p);
      if (p.desc_append) card.desc += '\n' + p.desc_append;
      if (p.status) card.status = p.status;
      return r.fulfill({ json: { ok: true, ...card } });
    }
    return r.fulfill({ json: card });
  });
  await page.route('**/api/needs-input/log', r => r.fulfill({ json: { ok: true } }));
  const worker = { name: 'ni-worker', running: true, status: 'waiting', waiting_reason: 'owner', lifecycle: 'active',
    owner_block: { card: card.id, ask: ASK }, tags: [], dir: '/tmp', flags: '', provider: 'claude', model: 'claude-opus-5-5' };
  // Serve the fake worker from /api/sessions too. Pushed only into memory, a
  // routine sessions refresh replaced the list mid-test and the title row lost
  // its "needs input" status (iOS, run 36989151604).
  const sessionsList = /\/api\/sessions(?:\?.*)?$/;
  // The live stream also replaces the list with its own snapshots; hold it
  // closed so only this route supplies sessions.
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  // The fleet is just this worker: forwarding to the real server made the
  // forced refresh below wait on a loaded host for 30s.
  await page.route(sessionsList, r => r.request().method() === 'GET' ? r.fulfill({ json: [worker] }) : r.fallback());
  allowUnusedRoute(page, sessionsList);
  await boot(page);
  await page.evaluate(({ card, worker }) => {
    const g = globalThis as any;
    if (!g.eval('sessions').some((x: any) => x.name === worker.name)) g.eval('sessions').push({ ...worker });
    g.eval('boardItems').push({ ...card });
    g.openPeek('ni-worker');
  }, { card, worker });
  await page.waitForFunction(() => (document.getElementById('peek-overlay') as HTMLElement).dataset.session === 'ni-worker');
  await page.evaluate(() => (globalThis as any).updatePeekStatus());
  const row = page.locator('#peek-needs-input-row');
  await expect(row).toBeVisible();
  const chip = row.locator('.status-badge.needs-input');
  await expect(chip).toBeVisible();
  // Its own row, below the title row; inside the viewport; not clipped.
  const geo = await page.evaluate(() => {
    const r = document.getElementById('peek-needs-input-row')!.getBoundingClientRect();
    const t = document.getElementById('peek-title-row')!.getBoundingClientRect();
    const c = document.querySelector('#peek-needs-input-row .status-badge.needs-input') as HTMLElement;
    const cr = c.getBoundingClientRect();
    const tb = document.querySelector('#peek-overlay .peek-toolbar')!.getBoundingClientRect();
    return { rowTop: r.top, titleBottom: t.bottom, titleRight: t.right, toolbarLeft: tb.left, left: cr.left, right: cr.right, vw: innerWidth, h: cr.height,
      // A wide desktop puts the ask in the header band, between the name and
      // the toolbar (owner, 2026-10-23); everywhere else it is its own row.
      wide: matchMedia('(min-width: 1100px) and (hover: hover) and (pointer: fine)').matches,
      titleHasChip: !!document.querySelector('#peek-title-row .status-badge.needs-input') };
  });
  if (geo.wide) {
    expect(geo.left).toBeGreaterThanOrEqual(geo.titleRight - 1);
    expect(geo.right).toBeLessThanOrEqual(geo.toolbarLeft + 1);
  } else expect(geo.rowTop).toBeGreaterThanOrEqual(geo.titleBottom - 1);
  expect(geo.left).toBeGreaterThanOrEqual(0);
  expect(geo.right).toBeLessThanOrEqual(geo.vw + 0.5);
  expect(geo.h).toBeGreaterThanOrEqual(44);
  expect(geo.titleHasChip).toBe(false);
  // A sessions refresh in this window is what CI hit; force one so the race is
  // exercised every run instead of by luck.
  await page.evaluate(() => (globalThis as any).fetchSessions());
  await page.waitForTimeout(500);
  await page.evaluate(() => (globalThis as any).updatePeekStatus());
  expect(await page.evaluate(() => (globalThis as any).eval('sessions').some((x: any) => x.name === 'ni-worker'))).toBe(true);
  await expect(page.locator('#peek-title-row')).toContainText('needs input');
  // A status update must not rebuild the chip: polls run constantly, and a
  // button replaced mid-tap swallows the tap.
  // Measured inside one synchronous call, so a background poll that really
  // changed the chip cannot be mistaken for (or hide) a needless rebuild.
  expect(await page.evaluate(() => {
    const row = document.getElementById('peek-needs-input-row')!;
    const seen = new MutationObserver(() => {});
    seen.observe(row, {childList: true, subtree: true});
    (globalThis as any).updatePeekStatus();
    const rebuilt = seen.takeRecords().length;
    seen.disconnect();
    return rebuilt;
  })).toBe(0);
  // Tap: the card opens with the answer box focused.
  await chip.click();
  await expect(page.locator('#board-detail-overlay')).toHaveClass(/active/);
  await expect(page.locator('#bd-answer')).toBeVisible();
  await expect(page.locator('#bd-answer-ask')).toContainText('shard move');
  await expect(page.locator('#bd-answer-text')).toBeFocused();
  // Opening the card only READ it: no "<chip>: done" toast over the answer box.
  await page.waitForTimeout(1200);
  await expect(page.locator('#toast')).not.toContainText(': done');
  // Answer: through the triage path, to the worker and onto the card.
  await page.fill('#bd-answer-text', 'Go ahead tonight.');
  await page.click('#bd-answer-send');
  await expect(page.locator('#toast')).toContainText('Answered', { timeout: 10000 });
  // The toast must say which it was, never claim delivery it has not seen.
  await expect(page.locator('#toast')).toContainText(/queued for ni-worker|sent to ni-worker/);
  // An owner message is accepted durably into the device outbox and delivered
  // by the outbox replay right after (by design: the composer never waits on
  // the terminal). So the toast can precede the HTTP send, and on WebKit it
  // does (CI run 36935815491). Wait for the delivery, then require exactly one:
  // a second, duplicate send would still fail here.
  await expect.poll(() => sent.length, { timeout: 15000 }).toBeGreaterThanOrEqual(1);
  await page.waitForTimeout(1500);
  expect(sent).toHaveLength(1);
  expect(sent[0].text).toContain('Go ahead tonight.');
  expect(String(sent[0].msg_id)).toMatch(/^triage-/);
  expect(patches.some(p => String(p.desc_append || '').includes('Owner reply by owner in the card: Go ahead tonight.'))).toBe(true);
  expect(patches.some(p => p.status === 'todo')).toBe(true);
  // This card is done being asked. Answering opens the next card waiting on the
  // owner, so the box may show another spec's card from the shared board; it
  // must not still show this one.
  await expect(page.locator('#bd-answer:visible').filter({ hasText: 'shard move' })).toHaveCount(0);
});

test('group row: Reset is the first control when a group is active, absent otherwise', async ({ page }) => {
  const workers = [
    { name: 'gr-a', tags: ['alpha'], running: true, status: 'idle', lifecycle: 'active', dir: '/tmp' },
    { name: 'gr-b', tags: ['beta'], running: true, status: 'idle', lifecycle: 'active', dir: '/tmp' },
  ];
  // The fleet must have one source of truth through boot, refresh and SSE.
  // CI's real inventory replaced the memory-only workers with [] mid-assertion.
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  const sessionsList = /\/api\/sessions(?:\?.*)?$/;
  await page.route(sessionsList, r => r.request().method() === 'GET'
    ? r.fulfill({ json: workers }) : r.fallback());
  await boot(page);
  await page.evaluate(() => (globalThis as any).fetchSessions());
  const first = () => page.evaluate(() => {
    const el = document.getElementById('tag-filters')!.firstElementChild as HTMLElement | null;
    return { cls: el?.className || '', text: el?.textContent || '', resets: document.querySelectorAll('#tag-filters .tag-reset-btn').length };
  });
  await page.evaluate(() => {
    const g = globalThis as any;
    g.eval('activeTag = ""; hiddenTags.clear()');
    g.render();
  });
  expect((await first()).resets).toBe(0);
  await page.evaluate(() => { (globalThis as any).eval('activeTag = "alpha"'); (globalThis as any).render(); });
  // Force the same inventory refresh that replaced the memory-only fleet in CI.
  await page.evaluate(() => (globalThis as any).fetchSessions());
  const f = await first();
  expect(f.cls).toContain('tag-reset-btn');
  expect(f.text).toContain('Reset');
  expect(f.resets).toBe(1);
});

// Owner, 2026-12-13: "when i approve it should go to the next one so i can go
// thru 1 by 1". Answering a card opens the next card waiting on you; Skip
// moves on without answering; the last one closes the card and says so.
test('answering a card opens the next one waiting on you; skip and the end of the queue', async ({ page }) => {
  const cards: any[] = [
    { id: 'NI-9101', title: 'First call', status: 'needsyou', session: 'ni-q', desc: '', archived: false },
    { id: 'NI-9102', title: 'Second call', status: 'needsyou', session: 'ni-q', desc: '', archived: false },
    { id: 'NI-9103', title: 'Third call', status: 'needsyou', session: 'ni-q', desc: '', archived: false },
  ];
  const patches: Record<string, any[]> = {};
  await page.route('**/api/sessions/ni-q/send', r => r.fulfill({ json: { ok: true, submitted: true } }));
  await page.route('**/api/sessions/ni-q/**', r => r.request().method() === 'GET' ? r.fulfill({ json: { ok: true, output: '', history: '' } }) : r.fallback());
  await page.route(/\/api\/board\/NI-91\d\d/, async r => {
    const id = (r.request().url().match(/NI-91\d\d/) || [''])[0];
    const card = cards.find(c => c.id === id)!;
    if (r.request().method() === 'PATCH') {
      const p = JSON.parse(r.request().postData() || '{}');
      (patches[id] = patches[id] || []).push(p);
      if (p.desc_append) card.desc += '\n' + p.desc_append;
      if (p.status) card.status = p.status;
      return r.fulfill({ json: { ok: true, ...card } });
    }
    return r.fulfill({ json: card });
  });
  allowUnusedRoute(page, /\/api\/board\/NI-91\d\d/);
  // The board list is these cards only: a background board refresh would
  // otherwise replace them with the server's and empty the queue mid-test.
  await page.route(/\/api\/board(?:\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: cards }) : r.fallback());
  allowUnusedRoute(page, /\/api\/board(?:\?.*)?$/);
  await page.route('**/api/needs-input/log', r => r.fulfill({ json: { ok: true } }));
  const worker = { name: 'ni-q', running: true, status: 'waiting', waiting_reason: 'owner', lifecycle: 'active', tags: [], dir: '/tmp', flags: '', provider: 'claude', model: 'claude-opus-5-5' };
  const sessionsList = /\/api\/sessions(?:\?.*)?$/;
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  await page.route(sessionsList, r => r.request().method() === 'GET' ? r.fulfill({ json: [worker] }) : r.fallback());
  allowUnusedRoute(page, sessionsList);
  await boot(page);
  await page.evaluate(({ cards, worker }) => {
    const g = globalThis as any;
    if (!g.eval('sessions').some((x: any) => x.name === worker.name)) g.eval('sessions').push({ ...worker });
    // The board's order is the queue's order; off screen it is the filtered list.
    g.eval('boardItems').push(...cards.map((c: any) => ({ ...c })));
    g.eval('_boardLastVisible = boardItems.filter(i => i.session === "ni-q")');
    g._bdOpenAnswer('NI-9101', 'ni-q');
  }, { cards, worker });
  const ov = page.locator('#board-detail-overlay');
  await expect(ov).toHaveClass(/active/);
  await expect(page.locator('#bd-key')).toContainText('NI-9101');
  await expect(page.locator('#bd-answer-left'), 'how many are waiting').toContainText('3 waiting on you');
  // One row of actions under the answer, on a phone too (Skip lives in the head row).
  const rows = await page.evaluate(() => new Set([...document.querySelectorAll('#bd-answer .bd-answer-actions button')]
    .map(b => Math.round((b as HTMLElement).getBoundingClientRect().top))).size);
  expect(rows, 'the answer actions are one row').toBe(1);
  const clipped = await page.evaluate(() => [...document.querySelectorAll('#bd-answer .bd-answer-actions button')]
    .filter(b => (b as HTMLElement).scrollWidth > (b as HTMLElement).clientWidth + 1).map(b => b.textContent));
  expect(clipped, 'no answer label is cut off').toEqual([]);

  // Approve: the next card opens with its answer box, and the toast says both.
  await page.click('#bd-answer-approve');
  await expect(page.locator('#bd-key')).toContainText('NI-9102', { timeout: 10000 });
  await expect(page.locator('#bd-answer')).toBeVisible();
  await expect(page.locator('#toast')).toContainText('Approved');
  await expect(page.locator('#toast')).toContainText('Next: NI-9102');
  await expect(page.locator('#bd-answer-left')).toContainText('2 waiting on you');
  expect((patches['NI-9101'] || []).length, 'the first card was answered').toBeGreaterThan(0);

  // Skip: on to the third, nothing sent for the second.
  await page.click('#bd-answer-skip');
  await expect(page.locator('#bd-key')).toContainText('NI-9103', { timeout: 10000 });
  expect(patches['NI-9102'] || [], 'skip answers nothing').toHaveLength(0);

  // The last answer: the second (skipped) card is still waiting, so it comes back.
  await page.fill('#bd-answer-text', 'Hold until Monday.');
  await page.click('#bd-answer-send');
  await expect(page.locator('#bd-key')).toContainText('NI-9102', { timeout: 10000 });
  // Skip on the only card left stays on it: it is still waiting.
  await page.click('#bd-answer-skip');
  await expect(page.locator('#toast')).toContainText('only card waiting on you');
  await expect(page.locator('#bd-key')).toContainText('NI-9102');
  await page.click('#bd-answer-decline');
  // Nothing left: the card closes and says so.
  await expect(ov).not.toHaveClass(/active/, { timeout: 10000 });
  await expect(page.locator('#toast')).toContainText('Nothing else is waiting on you');
});

// Review F1: after skipping, answering moves FORWARD (to E), not back to the
// first skipped card.
test('the queue moves forward past answered and skipped cards', async ({ page }) => {
  const ids = ['NI-9201', 'NI-9202', 'NI-9203', 'NI-9204', 'NI-9205'];
  const cards: any[] = ids.map(id => ({ id, title: 'Call ' + id, status: 'needsyou', session: 'ni-f', desc: '', archived: false }));
  await page.route('**/api/sessions/ni-f/send', r => r.fulfill({ json: { ok: true, submitted: true } }));
  await page.route('**/api/sessions/ni-f/**', r => r.request().method() === 'GET' ? r.fulfill({ json: { ok: true, output: '', history: '' } }) : r.fallback());
  await page.route(/\/api\/board\/NI-92\d\d/, async r => {
    const id = (r.request().url().match(/NI-92\d\d/) || [''])[0];
    const card = cards.find(c => c.id === id)!;
    if (r.request().method() === 'PATCH') {
      const p = JSON.parse(r.request().postData() || '{}');
      if (p.desc_append) card.desc += '\n' + p.desc_append;
      if (p.status) card.status = p.status;
      return r.fulfill({ json: { ok: true, ...card } });
    }
    return r.fulfill({ json: card });
  });
  allowUnusedRoute(page, /\/api\/board\/NI-92\d\d/);
  // The board list is these cards only: a background board refresh would
  // otherwise replace them with the server's and empty the queue mid-test.
  await page.route(/\/api\/board(?:\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: cards }) : r.fallback());
  allowUnusedRoute(page, /\/api\/board(?:\?.*)?$/);
  await page.route('**/api/needs-input/log', r => r.fulfill({ json: { ok: true } }));
  const worker = { name: 'ni-f', running: true, status: 'waiting', waiting_reason: 'owner', lifecycle: 'active', tags: [], dir: '/tmp', flags: '', provider: 'claude', model: 'claude-opus-5-5' };
  const sessionsList = /\/api\/sessions(?:\?.*)?$/;
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  await page.route(sessionsList, r => r.request().method() === 'GET' ? r.fulfill({ json: [worker] }) : r.fallback());
  allowUnusedRoute(page, sessionsList);
  await boot(page);
  await page.evaluate(({ cards, worker }) => {
    const g = globalThis as any;
    if (!g.eval('sessions').some((x: any) => x.name === worker.name)) g.eval('sessions').push({ ...worker });
    g.eval('boardItems').push(...cards.map((c: any) => ({ ...c })));
    g.eval('_boardLastVisible = boardItems.filter(i => i.session === "ni-f")');
    g._bdOpenAnswer('NI-9201', 'ni-f');
  }, { cards, worker });
  const key = page.locator('#bd-key');
  await expect(key).toContainText('NI-9201');
  await page.click('#bd-answer-approve');
  await expect(key).toContainText('NI-9202', { timeout: 10000 });
  await page.click('#bd-answer-skip');
  await expect(key).toContainText('NI-9203');
  await page.click('#bd-answer-skip');
  await expect(key).toContainText('NI-9204');
  await page.click('#bd-answer-approve');
  await expect(key, 'forward to E, not back to the skipped B').toContainText('NI-9205', { timeout: 10000 });
});
