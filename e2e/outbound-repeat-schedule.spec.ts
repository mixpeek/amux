// AF-1812 (owner, 2026-12-11: "nothing goes out twice"): the server refuses
// to release a held message that repeats a send to the same person unless the
// OWNER overrides it. Approve asked "Send anyway"; Schedule did not, so a
// repeat could not be scheduled at all (land review F1). Scheduling now asks
// the same question and retries with the override.
//
// The held message is real (a worker's WhatsApp, as in
// outbound-whatsapp-schedule.spec.ts). The server's repeat answer is stood in
// for the first release, because making a real prior send would mean a real
// send; the repeat rule itself is pinned by api::outbound's tests. The release
// that carries the override reaches the real server and is read back.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

// page.route sees a fetch only when no service worker answers it.
test.use({ serviceWorkers: 'block' });

test('scheduling a repeat asks Send anyway and schedules only with the owner override', async ({ page, request }, info) => {
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-rep-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  const held = await request.post('/api/whatsapp/send', {
    headers: { ...auth, 'X-Amux-Session': worker },
    data: { to: '+1 415 555 0102', text: `see you at 4 ${run}`, reason: 'the owner asked me to confirm' },
  });
  expect(held.status()).toBe(202);
  const id = (await held.json()).id as string;
  const releases: any[] = [];
  await page.route('**/api/approvals/decide', async (route) => {
    const sent = route.request().postDataJSON();
    releases.push(sent);
    if (sent && sent.decision === 'approve' && !(sent.body && sent.body.override_duplicate)) {
      return route.fulfill({ status: 409, contentType: 'application/json', body: JSON.stringify({
        code: 'repeat_needs_override', error: 'this repeats a send that already went to the same person. Nothing was sent.',
        repeats: [{ channel: 'whatsapp', at: Date.now() / 1000 - 3600, text: `see you at 4 ${run}` }] }) });
    }
    return route.continue();
  });
  try {
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = page.locator(`#ob-list .ob-row[data-ref="outbound:${id}"]`);
    await expect(row).toBeVisible({ timeout: 15_000 });
    await row.click();
    const detail = page.locator('#ob-detail');
    const schedule = async () => {
      await detail.locator('.ob-schedule').click();
      await page.locator('#ob-sched-at').evaluate((e: HTMLInputElement) => {
        const d = new Date(Date.now() + 30 * 86400_000); const z = (n: number) => String(n).padStart(2, '0');
        e.value = `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())}T09:00`;
      });
      await page.locator('#ob-sched-row .btn.primary').click();
    };

    // A refresh while the owner picks a time keeps the form, the time and the focus.
    await detail.locator('.ob-schedule').click();
    const form = detail.locator('#ob-sched-row');
    await expect(form).toHaveAttribute('data-ref', 'outbound:' + id);
    const at = page.locator('#ob-sched-at');
    await at.fill('2031-03-04T10:30');
    await at.focus();
    await page.evaluate("_obLoad(false)");
    await page.evaluate("_obRenderDetail()");
    await expect(at).toHaveValue('2031-03-04T10:30');
    await expect(at).toBeFocused();
    await detail.locator('.ob-schedule').click();
    await expect(at).toHaveCount(0);

    // Declined: nothing is scheduled and the toast says why.
    await schedule();
    await expect(page.locator('#modal-btns .btn').filter({ hasText: 'Send anyway' })).toBeVisible();
    await page.locator('#modal-btns .btn').filter({ hasNotText: 'Send anyway' }).first().click();
    await expect(page.locator('#toast, .toast').filter({ hasText: /Not scheduled: it repeats/i }).first()).toBeVisible({ timeout: 10_000 });
    await expect(form).toBeHidden();
    await expect(at).toHaveCount(0);
    expect((await (await request.get(`/api/outbound/${id}`, { headers: auth })).json()).state).toBe('held');

    // Send anyway: the release carries the override and the real server schedules it.
    await schedule();
    await page.locator('#modal-btns .btn').filter({ hasText: 'Send anyway' }).click();
    await expect(page.locator('#toast, .toast').filter({ hasText: /Scheduled: sends/i }).first()).toBeVisible({ timeout: 10_000 });
    expect(releases.filter((b) => b.body && b.body.override_duplicate === true).length).toBe(1);
    expect((await (await request.get(`/api/outbound/${id}`, { headers: auth })).json()).state).toBe('scheduled');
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
