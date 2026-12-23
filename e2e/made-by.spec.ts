// Workers and Home chats name the person who made them (owner, 2026-12-23:
// "Workers have attribution for the users that created stuff (the human user,
// that is), as well as home chat/work").
//
// REAL PATH: the owner creates a worker, that worker creates another, and the
// owner starts a chat. Each is read back from the API and from the page. No
// worker is started, so nothing runs.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a worker, a worker it made, and a Home chat each name the person behind them', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_home_mode', 'chats'); });
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const run = `${testInfo.project.name}-${testInfo.repeatEachIndex}-${Math.random().toString(36).slice(2, 7)}`.toLowerCase();
  const lead = `mb-lead-${run}`, child = `mb-child-${run}`, title = `Made by ${run}`;
  let chat = '';
  try {
    // From the page, as the Create dialog does, so the device is a browser.
    const made = await page.evaluate(async ([name, t]) => {
      const r = await fetch('/api/sessions', { method: 'POST', headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + t },
        body: JSON.stringify({ name, dir: '/tmp', start: false, creator: 'Somebody Else' }) });
      return { status: r.status, body: await r.json() };
    }, [lead, token]);
    expect(made.status, JSON.stringify(made.body)).toBe(201);
    expect(made.body.created_by).toMatchObject({ human: 'owner', by: 'owner', by_kind: 'person', recorded: true });
    expect(made.body.created_by.device).toMatch(/ on (Mac|iPhone|Windows|Linux|Android)/);
    expect(made.body.created_by.text, 'the typed creator is not who made it').not.toContain('Somebody Else');

    const spawned = await request.post('/api/sessions', { headers: { ...auth, 'X-Amux-Session': lead }, data: { name: child, dir: '/tmp', start: false } });
    expect(spawned.status(), await spawned.text()).toBe(201);
    expect((await spawned.json()).created_by).toMatchObject({ by: `worker:${lead}`, by_kind: 'worker', human: 'owner' });

    const list = await (await request.get('/api/sessions', { headers: auth })).json();
    const row = (Array.isArray(list) ? list : list.sessions).find((s: any) => s.name === child);
    expect(row.created_by.text).toMatch(new RegExp(`^${lead}, for .+`));
    const led = await (await request.get(`/api/ledger?resource=item:worker:${child}`, { headers: auth })).json();
    expect(led.events.map((e: any) => e.action)).toContain('worker.created');

    const c = await (await request.post('/api/chats', { headers: auth, data: { title } })).json();
    chat = c.id;
    expect(c.created_by).toMatchObject({ human: 'owner', recorded: true });
    await page.waitForFunction("typeof _chatxLoad === 'function'");
    await page.evaluate("switchView('home')");
    await page.evaluate('_chatxLoad()');
    const line = page.locator('.home-line', { has: page.locator(`[data-chat="${chat}"]`) });
    await expect(line).toBeVisible();
    await line.locator('.home-more').click();
    const by = page.locator('#file-ctx-menu .home-menu-by');
    await expect(by).toContainText(/^Started by .+/);
    const box = (await page.locator('#file-ctx-menu').boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width, 'the menu stays on the screen').toBeLessThanOrEqual(page.viewportSize()!.width + 1);
    await page.screenshot({ path: testInfo.outputPath('made-by-chat.png') });
  } finally {
    if (chat) await cleanup('delete the seeded chat', () => request.delete(`/api/chats/${chat}`, { headers: auth }), testInfo);
    for (const n of [child, lead]) await cleanup('delete a seeded worker', () => request.post(`/api/sessions/${n}/delete`, { headers: auth }), testInfo);
  }
});
