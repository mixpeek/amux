// AF-1661 (owner, 12-07: "Make sure editing an outbound, then sending sends
// the edited version"). Email and the messages amux sends itself already took
// an edit. A drafted CRM touch and a message the worker types in a browser
// had no Edit button, so the only way to change a word was to discard it.
//
// REAL PATH, no mocks. A worker files a LinkedIn DM through the CRM and an X
// DM through Outbound. The owner opens each in Outbound, rewrites it with
// Edit and approves. The server is read back: the stored words are the
// owner's, and the worker is told the exact text to post. Neither is ever
// posted: the suite has no signed-in browser, and approval only opens the
// worker's window.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a CRM touch and a browser-typed message are edited and approved from Outbound', async ({ page, request }, info) => {
  // Two messages, each opened, edited and decided, with server read-backs.
  test.setTimeout(120_000);
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-ed-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  const asWorker = { ...auth, 'X-Amux-Session': worker };

  // A browser-typed X DM, held for the owner.
  const xDraft = `hi ${run}`;
  const xEdit = `Hi Jane, thanks for the intro ${run}`;
  const held = await request.post('/api/outbound', {
    headers: asWorker, data: { channel: 'x', action: 'dm', to: '@jane', text: xDraft, reason: 'she asked for the deck' },
  });
  expect(held.status(), await held.text()).toBe(202);
  const xid = (await held.json()).id as string;

  // A drafted LinkedIn DM in the CRM.
  const c = await request.post('/api/crm/contacts', { headers: auth, data: { name: `Ada Edit ${run}`, linkedin: `linkedin.com/in/ada-${run}` } });
  expect(c.ok(), await c.text()).toBeTruthy();
  const contact = (await c.json()).id as string;
  const tDraft = `Hi Ada, saw your post ${run}`;
  const tEdit = `Hi Ada, your post on intake forms was useful ${run}`;
  const t = await request.post('/api/crm/touches', {
    headers: asWorker, data: { contact_id: contact, channel: 'linkedin', action: 'dm', body: tDraft, assignee: worker },
  });
  expect(t.ok(), await t.text()).toBeTruthy();
  const tid = (await t.json()).id as string;
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  try {

    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const detail = page.locator('#ob-detail');

    // The X DM: Edit, no Schedule (the worker posts it in its window).
    const xrow = page.locator(`#ob-list .ob-row[data-ref="outbound:${xid}"]`);
    await expect(xrow).toBeVisible({ timeout: 15_000 });
    await xrow.click();
    await expect(detail).toContainText(xDraft);
    await expect(detail.locator('.ob-schedule'), 'a browser post has no time to pick').toHaveCount(0);
    await detail.locator('.ob-edit-btn').click();
    await page.locator('#ob-edit-box').fill(xEdit);
    await page.evaluate('_obRenderDetail()');
    await expect(page.locator('#ob-edit-box')).toHaveValue(xEdit);
    await expect(detail.locator('.ob-hint')).toContainText('to post exactly what is in this box');
    await detail.locator('.ob-approve').click();
    await expect.poll(async () => (await (await request.get(`/api/outbound/${xid}`, { headers: auth })).json()).state, { timeout: 10_000 }).toBe('approved');
    const xr = await (await request.get(`/api/outbound/${xid}`, { headers: auth })).json();
    expect(xr.text, 'what the worker posts is the edit').toBe(xEdit);
    expect(xr.draft_body, 'the worker\'s draft is kept').toBe(xDraft);
    await expect.poll(async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
      return (Array.isArray(q) ? q : []).map((m: any) => String(m.text)).filter((s: string) => s.includes(xid) && s.includes(`What goes out:\n<<<\n${xEdit}\n>>>`)).length;
    }, { timeout: 10_000 }).toBe(1);

    // The CRM touch: Edit saves through the CRM, then approve.
    await page.waitForTimeout(800); // the settle after the last decision
    await page.evaluate('_obLoad()');
    // On a phone the list and the open message are separate screens: go back
    // to the list, as the owner would, before picking the next one.
    await page.evaluate('_obBack()');
    const trow = page.locator(`#ob-list .ob-row[data-ref="crm:${tid}"]`);
    await expect(trow).toBeVisible({ timeout: 15_000 });
    await trow.click();
    await expect(detail).toContainText(tDraft);
    await detail.locator('.ob-edit-btn').click();
    await page.locator('#ob-edit-box').fill(tEdit);
    await detail.locator('.ob-approve').click();
    await expect.poll(async () => {
      const all = await (await request.get(`/api/crm/touches?contact_id=${encodeURIComponent(contact)}`, { headers: auth })).json();
      const rows = Array.isArray(all) ? all : (all.touches || all.items || []);
      const row = rows.find((r: any) => r.id === tid);
      return row ? `${row.status}|${row.body}` : 'missing';
    }, { timeout: 10_000 }).toBe(`approved|${tEdit}`);
  } finally {
    await cleanup('skip the touch', () => request.patch(`/api/crm/touches/${tid}`, { headers: auth, data: { status: 'skipped', result: 'e2e fixture' } }), info);
    await cleanup('reject the X message', () => request.post(`/api/outbound/${xid}/reject`, { headers: auth, data: {} }), info);
    await cleanup('clear the worker queue', async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json().catch(() => []);
      for (const m of Array.isArray(q) ? q : []) await request.delete(`/api/sessions/${worker}/steer/${m.id}`, { headers: auth }).catch(() => {});
    }, info);
    await cleanup('delete the fixture contact', () => request.delete(`/api/crm/contacts/${contact}`, { headers: auth }), info);
    await cleanup('delete the fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }), info);
  }
});
