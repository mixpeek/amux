// Owner, 2026-12-24: "When I go thru approvals in board and click approve
// approve decline it should cycle thru only the items in that board in
// sequence". Answering a card opens the next card waiting on you on the board
// the first card was opened from, in that board's display order, and the end
// of that board says so. Every card, worker and write here is a stub.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

// Board A is worker apx-a's three asks. apx-b's asks are interleaved before
// and between them in the board list, so any fall back to the whole board
// lands on one of them first.
const CARDS = [
  { id: 'APX-B1', session: 'apx-b' },
  { id: 'APX-A1', session: 'apx-a' },
  { id: 'APX-B2', session: 'apx-b' },
  { id: 'APX-A2', session: 'apx-a' },
  { id: 'APX-B3', session: 'apx-b' },
  { id: 'APX-A3', session: 'apx-a' },
];

async function stub(page: Page) {
  const cards: any[] = CARDS.map((c, i) => ({ ...c, title: 'Ask ' + c.id, status: 'needsyou', desc: '', archived: false,
    owner_type: 'human', type: 'decision', created: 1000 + i, updated: 1000 + i }));
  const patches: Record<string, any[]> = {};
  for (const w of ['apx-a', 'apx-b']) {
    await page.route(`**/api/sessions/${w}/send`, r => r.fulfill({ json: { ok: true, submitted: true } }));
    await page.route(`**/api/sessions/${w}/**`, r => r.request().method() === 'GET' ? r.fulfill({ json: { ok: true, output: '', history: '' } }) : r.fallback());
    allowUnusedRoute(page, `**/api/sessions/${w}/send`);
    allowUnusedRoute(page, `**/api/sessions/${w}/**`);
  }
  await page.route(/\/api\/board\/APX-[AB]\d/, async r => {
    const id = (r.request().url().match(/APX-[AB]\d/) || [''])[0];
    const card = cards.find(c => c.id === id)!;
    if (r.request().method() === 'PATCH') {
      const p = JSON.parse(r.request().postData() || '{}');
      (patches[id] = patches[id] || []).push(p);
      if (p.desc_append) card.desc += '\n' + p.desc_append;
      if (p.status) card.status = p.status;
      // The live server broadcasts the change and the board redraws before
      // the answer returns: the answered card leaves a "needs you" view first.
      if (p.status) await page.evaluate(async () => { const g = window as any; await g.fetchBoard(); g.renderBoard(); }).catch(() => {});
      return r.fulfill({ json: { ok: true, ...card } });
    }
    return r.fulfill({ json: card });
  });
  // The board list is these cards only, so a background refresh keeps them.
  await page.route(/\/api\/board(?:\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: cards }) : r.fallback());
  allowUnusedRoute(page, /\/api\/board(?:\?.*)?$/);
  await page.route('**/api/needs-input/log', r => r.fulfill({ json: { ok: true } }));
  allowUnusedRoute(page, '**/api/needs-input/log');
  const workers = ['apx-a', 'apx-b'].map(name => ({ name, running: true, status: 'waiting', waiting_reason: 'owner', lifecycle: 'active',
    tags: [], dir: '/tmp', flags: '', provider: 'claude', model: 'claude-opus-5-5' }));
  await page.route('**/api/events**', r => r.abort());
  allowUnusedRoute(page, '**/api/events**');
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: workers }) : r.fallback());
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openBoardDetail === 'function' && typeof (window as any).renderBoard === 'function');
  await page.evaluate(async () => { await (window as any).fetchBoard(); });
  await page.waitForFunction(() => (globalThis as any).eval('boardItems').filter((i: any) => /^APX-/.test(i.id)).length === 6);
  return { patches };
}

// Approve, approve, decline from the first card of `order`, asserting each
// next card is the board's next and the end of the board closes the card.
async function walk(page: Page, order: string[], patches: Record<string, any[]>) {
  expect(order, 'board A shows its three asks and nothing of apx-b').toEqual(
    expect.arrayContaining(['APX-A1', 'APX-A2', 'APX-A3']));
  expect(order.filter(id => id.startsWith('APX-B')), 'no apx-b card is on board A').toEqual([]);
  const ov = page.locator('#board-detail-overlay');
  await expect(ov).toHaveClass(/active/);
  await expect(page.locator('#bd-key')).toContainText(order[0]);
  await expect(page.locator('#bd-answer')).toBeVisible();
  await page.click('#bd-answer-approve');
  await expect(page.locator('#bd-key'), 'approve opens board A\'s second ask').toContainText(order[1], { timeout: 10000 });
  await expect(page.locator('#toast')).toContainText('Next: ' + order[1]);
  await page.click('#bd-answer-approve');
  await expect(page.locator('#bd-key'), 'approve opens board A\'s third ask').toContainText(order[2], { timeout: 10000 });
  await page.click('#bd-answer-decline');
  await expect(ov, 'the end of board A closes the card').not.toHaveClass(/active/, { timeout: 10000 });
  await expect(page.locator('#toast')).toContainText('No more approvals on this board');
  for (const id of order) expect((patches[id] || []).length, id + ' was answered').toBeGreaterThan(0);
  for (const id of ['APX-B1', 'APX-B2', 'APX-B3']) expect(patches[id] || [], id + ' was never answered').toHaveLength(0);
}

test('the Board tab: approve, approve, decline walks only the filtered board, in its order', async ({ page }) => {
  const { patches } = await stub(page);
  await page.evaluate(() => {
    const g = globalThis as any;
    g.switchView('board');
    // The board on screen: apx-a's cards waiting on the owner. Answering a card
    // takes it out of this filter, which is when the old queue fell back to
    // every card on the board.
    g.eval('boardSearchQuery = "worker:apx-a status:needsyou"');
    g.renderBoard();
  });
  const main = page.locator('#board-columns');
  await expect(main.locator('[data-id="APX-A1"]').first()).toBeVisible();
  const order = await page.evaluate(() => [...new Set([...document.querySelectorAll('#board-columns .board-card[data-id], #board-columns .peek-issue-item[data-id]')]
    .map(e => (e as HTMLElement).dataset.id!))]);
  expect(order).toHaveLength(3);
  await main.locator(`[data-id="${order[0]}"]`).first().click();
  await walk(page, order, patches);
});

test('a worker\'s Board tab: approve, approve, decline walks only that worker\'s board', async ({ page }) => {
  const { patches } = await stub(page);
  await page.evaluate(() => (window as any).openPeek('apx-a'));
  await page.locator('#peek-tab-issues').click();
  const list = page.locator('#peek-issues-list');
  await expect(list.locator('[data-id="APX-A1"]').first()).toBeVisible();
  const order = await page.evaluate(() => [...new Set([...document.querySelectorAll('#peek-issues-list [data-id]')]
    .map(e => (e as HTMLElement).dataset.id!).filter(id => /^APX-/.test(id)))]);
  expect(order).toHaveLength(3);
  await list.locator(`[data-id="${order[0]}"]`).first().click();
  await walk(page, order, patches);
});
