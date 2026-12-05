// Owner, 2026-12-05: "Im having trouble sending WhatsApp messages when my Mac
// is locked ... Then run thru same outbound flow thing but all the same
// primitives we allow like scheduling."
//
// REAL PATH, no mocks. A worker asks to WhatsApp someone through the same
// route the /whatsapp script uses (POST /api/whatsapp/send with its session):
// a message to anyone but the owner is held in Outbound, never sent. The owner
// opens it, rewrites it with Edit, and Schedules it, as with email. The server
// is read back: the row is scheduled for that time with the edited words and
// the worker's draft kept, and the worker is told amux sends it itself. Then
// the owner cancels it, so nothing ever reaches the suite's WhatsApp (the
// suite's home has no linked device; the send itself is pinned by
// runtime_jobs::outbound_sender's tests).
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a held WhatsApp message is edited, scheduled and cancelled from Outbound', async ({ page, request }, info) => {
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-wa-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  const draft = `hey, running late ${run}`;
  const edited = `Running ten minutes late, sorry! ${run}`;
  const held = await request.post('/api/whatsapp/send', {
    headers: { ...auth, 'X-Amux-Session': worker },
    data: { to: '+1 415 555 0101', text: draft, reason: 'the owner asked me to tell Sam' },
  });
  expect(held.status(), 'a worker\'s WhatsApp to someone else is held, not sent').toBe(202);
  const id = (await held.json()).id as string;
  expect(id).toMatch(/^OUT-\d+$/);
  try {
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = page.locator(`#ob-list .ob-row[data-ref="outbound:${id}"]`);
    await expect(row).toBeVisible({ timeout: 15_000 });
    await row.click();
    const detail = page.locator('#ob-detail');
    await expect(detail).toContainText(draft);
    await expect(page.locator('#ob-side')).toContainText('WhatsApp');

    await detail.locator('.ob-edit-btn').click();
    const box = page.locator('#ob-edit-box');
    await expect(box).toHaveValue(draft);
    await box.fill(edited);
    // A repaint must not lose the edit (the 2026-12-03 email bug).
    await page.evaluate('_obRenderDetail()');
    await expect(box).toHaveValue(edited);
    await detail.locator('.ob-schedule').click();
    const when = await page.locator('#ob-sched-at').evaluate((e: HTMLInputElement) => {
      const d = new Date(Date.now() + 30 * 86400_000); d.setHours(9, 0, 0, 0); const z = (n: number) => String(n).padStart(2, '0');
      e.value = `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())}T09:00`;
      return Math.floor(d.getTime() / 1000);
    });
    await page.locator('#ob-sched-row .btn.primary').click();
    await expect(page.locator('#toast, .toast').filter({ hasText: /Scheduled/i }).first()).toBeVisible({ timeout: 10_000 });

    const rec = await (await request.get(`/api/outbound/${id}`, { headers: auth })).json();
    expect(rec.state, 'approved for later').toBe('scheduled');
    expect(rec.send_at).toBe(when);
    expect(rec.text, 'what goes out is the edit').toBe(edited);
    expect(rec.draft_body, 'the worker\'s draft is kept').toBe(draft);
    await expect.poll(async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
      return (Array.isArray(q) ? q : []).map((m: any) => String(m.text)).filter((t: string) => t.includes(id) && t.includes('Do not send it yourself')).length;
    }, { timeout: 10_000 }).toBe(1);

    // Reopen it after a reload: scheduled, with Cancel send and its time.
    await page.reload();
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    await page.waitForFunction((ref) => !!(window as any)._obItem(ref), `outbound:${id}`, { timeout: 15_000 });
    // The list opens on "needs approval"; a scheduled message is under Scheduled.
    await page.evaluate("_obSetView('scheduled')");
    const srow = page.locator(`#ob-list .ob-row[data-ref="outbound:${id}"]`);
    await expect(srow).toBeVisible({ timeout: 10_000 });
    await srow.click();
    await expect(detail).toContainText(edited);
    await expect(detail.locator('.ob-cancel')).toBeVisible();
    await expect(detail.locator('.ob-approve')).toHaveCount(0);
    await page.screenshot({ path: info.outputPath('outbound-whatsapp-scheduled.png') });
    await detail.locator('.ob-cancel').click();
    await page.locator('#modal-btns .btn').filter({ hasText: 'Cancel send' }).click();
    await expect.poll(async () => (await (await request.get(`/api/outbound/${id}`, { headers: auth })).json()).state, { timeout: 10_000 }).toBe('cancelled');
  } finally {
    await cleanup('cancel the scheduled message', () => request.post(`/api/outbound/${id}/cancel`, { headers: auth, data: {} }), info);
    await cleanup('clear the worker queue', async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json().catch(() => []);
      for (const m of Array.isArray(q) ? q : []) await request.delete(`/api/sessions/${worker}/steer/${m.id}`, { headers: auth }).catch(() => {});
    }, info);
    await cleanup('delete the fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }), info);
  }
});
