// An isolated worker may have a board (owner, 2026-12-21: "Isolated should
// still support board, isolated just means it cant communicate with other
// workers"). Isolated x board on/off through the real page and the real API.
import { test, expect } from './fixtures';
import { boot, deleteOwnedWorkers } from './lifecycle/evidence';
import { cleanup } from './teardown';

test('LC-ISOLATED-BOARD: the owner turns an isolated worker\'s board on and off without ending isolation', async ({ page, request }, info) => {
  test.setTimeout(240_000);
  await boot(page);
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const headers = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const tag = `${info.project.name}-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`;
  const raw = `lc-iso-board-${tag}`, peer = `lc-iso-peer-${tag}`;
  const as = (w: string) => ({ ...headers, 'X-Amux-Worker': w, 'X-Amux-Session': w });
  try {
    for (const [name, isolated] of [[raw, true], [peer, false]] as const) {
      const made = await request.post('/api/sessions', { headers, data: { name, dir: '/tmp', start: false, tags: ['e2e-isolation'], isolated } });
      expect(made.status()).toBe(201);
    }
    // The peer has a board, so its refused notes below are refused by isolation.
    expect((await request.patch(`/api/sessions/${peer}/config`, { headers, data: { board_enabled: true } })).ok()).toBe(true);

    // Off until the owner chooses it, and refused as board_off.
    const off = await request.get('/api/board', { headers: as(raw) });
    expect(off.status()).toBe(403);
    expect((await off.json()).code).toBe('board_off');
    const self = await request.patch(`/api/sessions/${raw}/config`, { headers: as(raw), data: { board_enabled: true } });
    expect(self.status(), 'the worker cannot turn it on for itself').toBe(403);

    // The switch in the worker's Board tab.
    await page.evaluate(async (n) => { await (window as any).fetchSessions(); (window as any).openPeek(n); }, raw);
    await page.evaluate(() => (window as any).setPeekTab('issues'));
    const sw = page.locator('#peek-board-config .board-one-switch');
    await expect(sw).toBeEnabled({ timeout: 60_000 });
    await expect(sw).toHaveAttribute('aria-checked', 'false');
    await sw.click();
    await expect(sw).toHaveAttribute('aria-checked', 'true', { timeout: 60_000 });
    await expect(sw).toHaveText('On');

    // It lists, creates, adds to and reads its own card.
    await expect.poll(async () => (await request.get('/api/board', { headers: as(raw) })).status(), { timeout: 60_000 }).toBe(200);
    const made = await request.post('/api/board', { headers: as(raw), data: { title: `Isolated ledger ${tag}`, status: 'backlog' } });
    expect(made.ok(), await made.text()).toBe(true);
    const id = (await made.json()).id;
    expect((await request.patch(`/api/board/${id}`, { headers: as(raw), data: { desc_append: 'step one done' } })).ok()).toBe(true);
    const card = await (await request.get(`/api/board/${id}`, { headers: as(raw) })).json();
    expect(card.session).toBe(raw);
    expect(card.desc).toContain('step one done');

    // Isolation still holds: no message in, and a peer's card note or status
    // request is typed into nobody.
    const send = await request.post(`/api/sessions/${raw}/send`, { headers: as(peer), data: { text: 'hello', record_history: true } });
    expect((await send.json()).code).toBe('isolated_target');
    await request.post(`/api/board/${id}/status-request`, { headers: as(peer), data: { question: 'how far?' } });
    await request.patch(`/api/board/${id}`, { headers: as(peer), data: { desc_append: 'Review request: please look' } });
    expect(await (await request.get(`/api/sessions/${raw}/steer`, { headers })).json()).toEqual([]);
    const row = (await (await request.get('/api/sessions', { headers })).json()).find((s: any) => s.name === raw);
    expect(row.isolated).toBe(true);

    // Off again: refused, and the card is kept.
    await sw.click();
    await expect(sw).toHaveAttribute('aria-checked', 'false', { timeout: 60_000 });
    await expect.poll(async () => (await request.get('/api/board', { headers: as(raw) })).status(), { timeout: 60_000 }).toBe(403);
    expect((await request.get(`/api/board/${id}`, { headers })).status()).toBe(200);
  } finally {
    await cleanup('delete the isolated and peer test workers', () => deleteOwnedWorkers(page, request, headers, [raw, peer]), info);
  }
});
