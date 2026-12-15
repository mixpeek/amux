// worker:<name> rooms (owner, 2026-12-14: the typing indicator on the one
// multiplayer layer): a window with a worker open sees who else has it open,
// and gets the typing list through the room. Window B carries another
// identity (a lane header), so A sees it as someone else; A's own other tabs
// would not count.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a worker room shows who else is there and carries who is typing', async ({ browser }) => {
  const worker = 'room-w-' + Date.now().toString(36);
  const ctxA = await browser.newContext();
  const ctxB = await browser.newContext({ extraHTTPHeaders: { 'X-Amux-Session': 'peer-lane' } });
  try {
    const signIn = async (p: import('@playwright/test').Page) => {
      await p.goto('/');
      await p.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
      const token = await p.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
      await p.goto('/?_token=' + encodeURIComponent(token));
      await p.waitForURL(/_fresh=1/, { timeout: 20000 });
      return token;
    };
    const A = await ctxA.newPage(), B = await ctxB.newPage();
    await signIn(A);
    const token = await signIn(B);
    for (const p of [A, B]) await p.evaluate(w => (window as any)._workerRoomJoin(w), worker);
    // A sees B (another identity) in the room; B's identity is the lane.
    await expect.poll(() => A.evaluate(() => (window as any).eval('_workerRoom.h.peers().map(p => p.actor)')), { timeout: 15000 }).toContain('peer-lane');
    // B types to the worker; A gets it through the room.
    const r = await B.request.post(`/api/sessions/${worker}/typing`, { headers: { Authorization: 'Bearer ' + token, 'X-Amux-Session': 'peer-lane' }, data: { active: true } });
    expect(r.ok()).toBeTruthy();
    await expect.poll(() => A.evaluate(w => { const s = (window as any).eval('_typingState').get(w); return s ? [...s.keys()] : []; }, worker), { timeout: 15000 }).toContain('peer-lane');
    // Leaving the worker leaves the room: A no longer counts B.
    await B.evaluate(() => (window as any)._workerRoomJoin(null));
    await expect.poll(() => A.evaluate(() => (window as any).eval('_workerRoom.h.peers().length')), { timeout: 15000 }).toBe(0);
  } finally {
    await cleanup('close window A', () => ctxA.close());
    await cleanup('close window B', () => ctxB.close());
  }
});
