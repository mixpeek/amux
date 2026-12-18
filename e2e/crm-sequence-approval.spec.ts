// One approval per sequence (owner, 2026-12-09 22:19: "I want to be able to
// click approve for the sequence and all go out without me approving
// individual emails/LinkedIn stuff etc. if it's tied to a sequence").
//
// REAL PATH, no mocks. A worker makes a two-step LinkedIn sequence and enrolls
// two people, which drafts two connects. The Outbound tab lists the SEQUENCE
// once, with its summary, and not its two touches. The owner clicks Approve
// sequence; the server is read back: the sequence is approved at the version
// shown, and both connects are approved as the sequence. Pause is the kill
// switch. Nothing is typed: the suite has no signed-in browser.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('the Outbound tab asks once for a sequence and its Approve approves every touch', async ({ page, request }, info) => {
  test.setTimeout(120_000);
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `seq-ap-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const asWorker = { ...auth, 'X-Amux-Session': worker };

  const contacts: string[] = [];
  let seq = '';
  try {
    for (const n of ['Ada', 'Bo']) {
      const c = await request.post('/api/crm/contacts', { headers: auth, data: { name: `${n} Seq ${run}`, linkedin: `linkedin.com/in/${n.toLowerCase()}-${run}`, company: 'Acme' } });
      expect(c.ok(), await c.text()).toBeTruthy();
      contacts.push((await c.json()).id);
    }
    const s = await request.post('/api/crm/sequences', { headers: asWorker, data: { name: `Seq approval ${run}`, steps: [
      { day: 0, channel: 'linkedin', action: 'connect', template: `Hi {first_name}, glad to connect ${run}.` },
      { day: 1, channel: 'linkedin', action: 'dm', after: 'accepted', template: 'Thanks for connecting, {first_name}.' },
    ] } });
    expect(s.ok(), await s.text()).toBeTruthy();
    seq = (await s.json()).id;
    const e = await request.post(`/api/crm/sequences/${seq}/enroll`, { headers: asWorker, data: { contact_ids: contacts, assignee: worker } });
    expect(e.ok(), await e.text()).toBeTruthy();
    const touches: string[] = (await e.json()).enrolled.map((t: any) => t.touch_id);
    expect(touches.length).toBe(2);

    const before = await (await request.get(`/api/crm/sequences/${seq}/approval`, { headers: auth })).json();
    expect(before.state).toBe('unapproved');
    expect(before.by_channel.linkedin, 'two people, a connect and a DM each').toBe(4);

    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = page.locator(`#ob-list .ob-row[data-ref="crm:${seq}"]`);
    await expect(row, 'the sequence is one item').toBeVisible({ timeout: 15_000 });
    for (const t of touches) await expect(page.locator(`#ob-list .ob-row[data-ref="crm:${t}"]`), 'not its touches').toHaveCount(0);
    await row.click();
    const detail = page.locator('#ob-detail');
    await expect(detail.locator('.seq-ap')).toContainText('4 messages to 2 people');
    await expect(detail.locator('.seq-ap-step')).toHaveCount(2);
    await expect(detail.locator('.seq-ap')).toContainText('Still automatic');
    await info.attach('outbound-sequence-approval', { body: await page.screenshot(), contentType: 'image/png' });

    await detail.locator('.seq-approve').click();
    await expect.poll(async () => (await (await request.get(`/api/crm/sequences/${seq}/approval`, { headers: auth })).json()).state, { timeout: 10_000 }).toBe('approved');
    const after = await (await request.get(`/api/crm/sequences/${seq}/approval`, { headers: auth })).json();
    expect(after.approval.version, 'approved at the version shown').toBe(before.version);
    const rows = await (await request.get(`/api/crm/touches?sequence=${seq}`, { headers: auth })).json();
    for (const t of touches) {
      const r = rows.find((x: any) => x.id === t);
      expect(r.status).toBe('approved');
      expect(String(r.approved_by)).toMatch(new RegExp(`^sequence:${seq}@`));
    }
    await expect(page.locator(`#ob-list .ob-row[data-ref="crm:${seq}"]`), 'an approved sequence asks nothing').toHaveCount(0, { timeout: 10_000 });

    // The kill switch, from the sequence in the CRM.
    await page.evaluate(`switchView('crm'); _crmOpen('sequence', '${seq}')`);
    // An approved sequence opens on its people; the approval itself is on Results.
    await page.locator('#crm-drawer .crm-stabs button', { hasText: 'Results' }).click();
    const ap = page.locator('#crm-drawer .seq-ap');
    await expect(ap).toContainText('Approved');
    await ap.locator('.seq-pause').click();
    await expect.poll(async () => (await (await request.get(`/api/crm/sequences/${seq}/approval`, { headers: auth })).json()).paused, { timeout: 10_000 }).toBe(true);
    await expect(page.locator('#crm-drawer .seq-ap .seq-pause')).toHaveText('Resume sequence', { timeout: 10_000 });
  } finally {
    if (seq) await cleanup('delete the fixture sequence', () => request.delete(`/api/crm/sequences/${seq}`, { headers: auth }), info);
    for (const c of contacts) await cleanup('delete a fixture contact', () => request.delete(`/api/crm/contacts/${c}`, { headers: auth }), info);
  }
});
