// One message, two devices (docs/design/realtime-rooms.md, "Shared drafts"): what is
// typed to a worker on one shows on the other, the caret there stays with its words,
// typing done while cut off is kept, and sending empties both.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a message started on one device is finished on another', async ({ browser }) => {
  const worker = 'draft-w-' + Date.now().toString(36);
  const ctxA = await browser.newContext(), ctxB = await browser.newContext();   // two browsers: no shared storage
  try {
    const open = async (ctx: import('@playwright/test').BrowserContext) => {
      const p = await ctx.newPage();
      await p.goto('/');
      await p.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
      const token = await p.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
      await p.goto('/?_token=' + encodeURIComponent(token));
      await p.waitForURL(/_fresh=1/, { timeout: 20000 });
      // Drafts are kept for workers there are.
      const made = await p.request.post('/api/sessions', { headers: { Authorization: 'Bearer ' + token }, data: { name: worker, dir: '/tmp', start: false } });
      expect([201, 409]).toContain(made.status());
      // The card's own box for this worker: the shipped input, by its shipped id.
      await p.evaluate(w => {
        if (!document.getElementById('input-' + w)) { const t = document.createElement('textarea'); t.id = 'input-' + w; document.body.appendChild(t); }
        (window as any)._workerRoomJoin(w);
      }, worker);
      await expect.poll(() => p.evaluate(() => !!(window as any).eval('_workerRoom.doc')), { timeout: 15000 }).toBe(true);
      return p;
    };
    const A = await open(ctxA), B = await open(ctxB);
    const box = (p: import('@playwright/test').Page) => p.locator('#input-' + worker);
    const type = (p: import('@playwright/test').Page, text: string) => p.evaluate(([id, t]) => {
      const el = document.getElementById(id) as HTMLTextAreaElement;
      el.focus(); el.setRangeText(t, el.selectionStart, el.selectionEnd, 'end');
      el.dispatchEvent(new Event('input', { bubbles: true }));
    }, ['input-' + worker, text]);

    await type(A, 'fix the login page');
    await expect(box(B)).toHaveValue('fix the login page');
    // B puts the caret after "fix"; A writes in front of it.
    await B.evaluate(id => { const el = document.getElementById(id) as HTMLTextAreaElement; el.focus(); el.setSelectionRange(3, 3); }, 'input-' + worker);
    await A.evaluate(id => (document.getElementById(id) as HTMLTextAreaElement).setSelectionRange(0, 0), 'input-' + worker);
    await type(A, 'please ');
    await expect(box(B)).toHaveValue('please fix the login page');
    expect(await B.evaluate(id => (document.getElementById(id) as HTMLTextAreaElement).selectionStart, 'input-' + worker)).toBe(10);

    // B is cut off, and both go on writing.
    await B.evaluate(() => { const r = (window as any).eval('_rt'); r.retry = 5; r.ws ? r.ws.close() : r.es.close(); });
    await expect.poll(() => B.evaluate(() => (window as any).eval('_workerRoom.doc === null'))).toBe(true);
    await B.evaluate(id => { const el = document.getElementById(id) as HTMLTextAreaElement; el.setSelectionRange(0, 0); }, 'input-' + worker);
    await type(B, 'Hi, ');
    await A.evaluate(id => { const el = document.getElementById(id) as HTMLTextAreaElement; el.setSelectionRange(el.value.length, el.value.length); }, 'input-' + worker);
    await type(A, ' today 🚀');
    for (const p of [A, B]) await expect(box(p)).toHaveValue('Hi, please fix the login page today 🚀', { timeout: 30000 });

    // Sent from A: nothing is left to send twice from B.
    await A.evaluate(w => (window as any)._draftClear(w), worker);
    for (const p of [A, B]) await expect(box(p)).toHaveValue('');
  } finally {
    await cleanup('close window A', () => ctxA.close());
    await cleanup('close window B', () => ctxB.close());
  }
});
