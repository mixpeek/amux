// The owner, 2026-12-18 (MSG-156614): "The system should open a sidecar, perform the action through
// it, and then ... keep it open for the duration of the Converse session. When the Converse session
// ends, the sidecar should close as well." And (MSG-156643): a sidecar "may message the same workers
// its parent worker can message, but it should not gain access to other workers' files, peek view, or
// internal state". Every call is the shipped route; nothing is stubbed.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a voice call opens its sidecar, its end closes it, and a sidecar reads only its worker', async ({ page }, info) => {
  test.setTimeout(240_000);
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const tag = Date.now().toString(36) + info.project.name[0];
  const [w, other] = ['cvs-' + tag, 'cvo-' + tag];
  const call = 'cv-' + Math.random().toString(16).slice(2, 12);
  const list = async () => (await page.request.get(`/api/sessions/${w}/sidecars`, { headers: auth })).json();
  const saved = (body: any) => page.request.post(`/api/converse/${w}/conversations`, { headers: auth, data: {
    id: call, engine: 'openai', started_at: Date.now() - 60_000, turns: [{ role: 'user', text: 'check the build', t_ms: 10 }], ...body } });
  const row = page.locator('#peek-sidecars-panel .sc-converse');
  const openTab = async () => {
    await page.evaluate(n => (window as any).openPeek(n), w);
    await page.evaluate(() => (window as any).setPeekTab('terminal'));
    await page.evaluate(() => (window as any).setPeekTab('sidecars'));
  };
  try {
    for (const name of [w, other]) expect((await page.request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp' } })).status()).toBe(201);
    await page.reload();
    await page.waitForFunction(n => typeof (window as any).openPeek === 'function'
      && (globalThis as any).eval('typeof sessions') !== 'undefined'
      && (globalThis as any).eval('sessions').some((s: any) => s.name === n), w, { timeout: 20000 });

    // What the voice knows without asking: the question on screen, the screen, who it can message.
    const ctx = await (await page.request.get(`/api/converse/${w}/context`, { headers: auth })).json();
    expect(Object.keys(ctx.facts)).toEqual(expect.arrayContaining(['status', 'waiting', 'card', 'reach', 'terminal']));
    expect(Object.keys(ctx.stable), 'a redrawn screen is not a live update').not.toContain('terminal');

    // The call's first question opens its sidecar.
    expect((await list()).converse?.open ?? false, 'closed before the call').toBe(false);
    await page.request.post(`/api/sessions/${encodeURIComponent(w + '@converse')}/send`, { headers: auth, timeout: 90_000,
      data: { text: 'check the build', msg_id: 'm-' + tag, conversation_id: call } });
    expect((await list()).converse.open, 'open for the call').toBe(true);
    // And one the voice opens by name, beside one of the owner's.
    const tool = await (await page.request.post(`/api/converse/${w}/tool`, { headers: auth, timeout: 90_000,
      data: { name: 'worker_sidecar', arguments: JSON.stringify({ action: 'open', name: 'By voice' }), call_id: 'c1', conversation_id: call } })).json();
    expect(tool.ok, tool.output).toBe(true);
    expect((await page.request.post(`/api/sessions/${w}/sidecars`, { headers: auth, data: { name: 'Mine' } })).ok()).toBe(true);
    // The tab's Start button sends a JSON header and no body.
    const owned = (await list()).sidecars.find((s: any) => s.name === 'Mine').id;
    expect((await page.request.post(`/api/sessions/${w}/sidecars/${owned}/start`, { headers: auth })).status(), 'Start with an empty body').toBe(200);
    await openTab();
    await expect(row.locator('.sc-meta')).toHaveText('open', { timeout: 20_000 });

    // A save in the middle of the call ends nothing.
    expect((await saved({ rev: 1 })).ok()).toBe(true);
    await expect.poll(async () => (await list()).sidecars.some((s: any) => s.starting), { timeout: 120_000 }).toBe(false);
    expect((await list()).converse.open).toBe(true);

    // The call ends: its sidecars close, the owner's stays as it was.
    const mine = (await list()).sidecars.find((s: any) => s.name === 'Mine').running;
    expect((await saved({ rev: 2, ended_at: Date.now() })).ok()).toBe(true);
    await expect.poll(async () => (await list()).converse.open, { timeout: 30_000 }).toBe(false);
    await expect.poll(async () => (await list()).sidecars.find((s: any) => s.name === 'By voice').conversation_ended, { timeout: 60_000 }).toBe(true);
    await expect.poll(async () => (await list()).sidecars.find((s: any) => s.name === 'By voice').running, { timeout: 60_000 }).not.toBe(true);
    expect((await list()).sidecars.find((s: any) => s.name === 'Mine').running, "the owner's own sidecar is not the call's to stop").toBe(mine);
    if (process.env.AMUX_E2E_TMUX_SPAWN === '1') expect(mine, 'spawns are on, so it runs').toBe(true);
    await openTab();
    await expect(row).toContainText('closed; opens when you talk or type to it', { timeout: 20_000 });
    await page.setViewportSize({ width: 375, height: 812 });
    await expect(row).toBeVisible({ timeout: 20_000 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways page on a phone').toBe(true);
    await page.screenshot({ path: info.outputPath('converse-closed-375.png') });

    // What a sidecar may read: its worker, and no other. Both kinds of sidecar.
    const id = (await list()).sidecars[0].id;
    for (const who of [`${w}@converse`, `${w}@sc-${id}`]) {
      const as = { ...auth, 'X-Amux-Session': who };
      for (const own of [`/api/sessions/${w}/peek`, `/api/board?session=${w}`, `/api/history?session=${w}`, '/api/ls?path=/tmp'])
        expect((await page.request.get(own, { headers: as })).status(), `${who} ${own}`).toBe(200);
      for (const far of [`/api/sessions/${other}/peek`, `/api/workers/${other}/log`, `/api/history?session=${other}`, '/api/sessions', '/api/board', '/api/ls?path=/etc']) {
        const r = await page.request.get(far, { headers: as });
        expect(r.status(), `${who} ${far}`).toBe(403);
        expect((await r.json()).code).toBe('sidecar_read_refused');
      }
      // Sending is judged as its worker would be, and gets the same answer.
      const send = async (from: string) => {
        const r = await page.request.post(`/api/sessions/${other}/send`, { headers: { ...auth, 'X-Amux-Session': from }, data: { text: 'hello', msg_id: `s-${from}-${tag}` } });
        const b = await r.json().catch(() => ({}));
        expect(b.code, 'the read limit does not touch sending').not.toBe('sidecar_read_refused');
        return /boundary|group|polic/i.test(String(b.error || ''));
      };
      expect(await send(who), `${who} reaches what ${w} reaches`).toBe(await send(w));
    }
  } finally {
    await cleanup('stop the sidecars', async () => {
      for (const s of (await list()).sidecars || []) await page.request.delete(`/api/sessions/${w}/sidecars/${s.id}`, { headers: auth });
    });
    await cleanup('delete the workers', async () => {
      const ui = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
      for (const name of [w, other]) await page.request.post(`/api/sessions/${name}/delete`, { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} });
    });
  }
});
