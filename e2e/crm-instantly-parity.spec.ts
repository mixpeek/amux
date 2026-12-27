// Owner, 2026-12-02: "fully replace instantly ... look at how gtm-campaigns
// uses instantly as success criteria". gtm-campaigns builds a campaign with a
// weekday schedule in one time zone and a daily limit, loads each lead with
// the copy written for that person for every step, and activating it is the
// owner's one approval. Real server, driven through the page: a worker loads
// people by email with their copy; the owner reads every later email on the
// review, approves once, and the later steps are approved as written; the
// campaign's schedule and limit are set from its record, a bad time zone is
// refused, and an inbox that is not connected offers Connect.
import { test, expect, Page } from './fixtures';

const api = (page: Page, method: string, path: string, body?: any, worker?: string) => page.evaluate(async ([m, p, b, w]) => {
  const h: Record<string, string> = b ? { 'Content-Type': 'application/json' } : {};
  if (w) h['X-Amux-Session'] = w;
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(h), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body, worker || ''] as const);

async function crmView(page: Page, label: string) {
  if (!(await page.locator('#crm-view').isVisible())) await page.locator('#tab-crm').click();
  const item = page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: label }).first();
  await item.click();
  await expect(item).toHaveClass(/\bon\b/);
}

test('people loaded with their own copy are approved once for every step, and a campaign carries its schedule and limit', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'gtm-campaigns-e2e-' + R;
  const phone = (page.viewportSize()?.width || 1280) < 1000;
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');

  // The campaign and its three-email sequence, as gtm-campaigns builds them.
  const camp = (await api(page, 'POST', '/campaigns', { name: 'Assets ' + R, status: 'active' }, W)).body.id;
  const seq = (await api(page, 'POST', '/sequences', { name: 'Three emails ' + R, steps: [
    { day: 0, channel: 'email', action: 'email' }, { day: 7, channel: 'email', action: 'email' }, { day: 7, channel: 'email', action: 'email' }] }, W)).body.id;
  expect((await api(page, 'PATCH', '/sequences/' + seq, { campaign_id: camp }, W)).status).toBe(200);
  const email1 = `Max, the metadata for all 96 files is below ${R}.`;
  const email2 = `Max, did the metadata land? ${R}`;
  const email3 = `Max, last note from me on this ${R}.`;
  const en = await api(page, 'POST', '/sequences/' + seq + '/enroll', { people: [
    { email: `max.${R}@hollywood-${R}.io`, first_name: 'Max', last_name: 'Ray ' + R, company_name: 'Hollywood ' + R,
      copy: [{ subject: 'assets', body: email1 }, email2, email3] }] }, W);
  expect(en.status, JSON.stringify(en.body)).toBe(200);
  expect(en.body.people_made).toBe(1);
  const max = en.body.enrolled[0].contact_id;

  // The owner approves the sequence once, for every step (186005a81). The CRM's
  // Outbound entry is the Outbound tab filtered to CRM items.
  await page.locator('#tab-crm').click();
  await page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: 'Outbound' }).first().click();
  await expect(page.locator('#ob-kind .ob-kind-chip')).toBeVisible();
  await page.evaluate('_obLoad(true)');
  await page.locator('.ob-search').fill(R);
  const row = page.locator('#ob-list .ob-row[data-ref="crm:' + seq + '"]');
  await expect(row).toHaveCount(1);
  await row.click();
  const ap = page.locator('#ob-detail .seq-ap');
  await expect(ap.locator('.seq-ap-step')).toHaveCount(3);
  await expect(ap.locator('.seq-ap-total')).toContainText('3 messages to 1 person');
  await page.screenshot({ path: info.outputPath('sequence-approval.png') });
  await ap.locator('.seq-approve').click();

  // Step 1 approved; recorded sent, step 2 is planned approved and waits its 7 days.
  await expect.poll(async () => (await api(page, 'GET', '/touches?contact_id=' + max)).body.find((t: any) => t.step === 1)?.status).toBe('approved');
  const s1 = (await api(page, 'GET', '/touches?contact_id=' + max)).body.find((t: any) => t.step === 1);
  expect((await api(page, 'POST', '/touches/' + s1.id + '/done', { result: 'sent' }, W)).status).toBe(200);
  const s2 = (await api(page, 'GET', '/touches?contact_id=' + max)).body.find((t: any) => t.step === 2);
  // Covered by the sequence's approval: it waits for its day and asks nobody.
  expect(s2.status).toBe('drafted');
  expect(s2.covered_by?.sequence).toBe(seq);
  expect(s2.body).toBe(email2);
  const in7 = await page.evaluate(() => { const d = new Date(Date.now() + 7 * 86400_000); const z = (n: number) => String(n).padStart(2, '0'); return `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())}`; });
  expect(s2.due_date).toBe(in7);

  // The campaign's schedule and daily limit, from its record.
  // On a phone the review closes itself after the last decision; close it only if it is still open.
  if (phone) {
    const close = page.locator('#crm-drawer .crm-back:visible, #crm-drawer [aria-label="Close"]:visible').first();
    if (await close.count()) await close.click();
  }
  await crmView(page, 'Campaigns');
  await page.locator('#as-crm').fill(R);
  await page.locator('#crm-list .crm-row', { hasText: 'Assets ' + R }).click();
  const rec = page.locator('#crm-drawer .cx-drawer');
  await expect(rec.locator('.cx-dhead .crm-name')).toHaveText('Assets ' + R);
  await rec.locator('#crmf-sched-hours').fill('9-16');
  await rec.locator('#crmf-sched-hours').blur();
  await rec.locator('#crmf-sched-days').fill('1-5');
  await rec.locator('#crmf-sched-days').blur();
  await rec.locator('#crmf-sched-tz').fill('America/Detroit');
  await rec.locator('#crmf-sched-tz').blur();
  await expect.poll(async () => (await api(page, 'GET', '/campaigns/' + camp)).body.schedule).toEqual({ hours: '9-16', days: '1,2,3,4,5', tz: 'America/Detroit' });
  await rec.locator('#crmf-daily_limit').fill('20');
  await rec.locator('#crmf-daily_limit').blur();
  await expect.poll(async () => (await api(page, 'GET', '/campaigns/' + camp)).body.daily_limit).toBe(20);
  // A zone that does not exist is refused, and the saved one stays.
  await rec.locator('#crmf-sched-tz').fill('Mars/Olympus');
  await rec.locator('#crmf-sched-tz').blur();
  await expect(page.locator('#toast, .toast').filter({ hasText: /not a time zone/ }).first()).toBeVisible({ timeout: 10_000 });
  expect((await api(page, 'GET', '/campaigns/' + camp)).body.schedule.tz).toBe('America/Detroit');

  // An inbox that is not a connected Google account offers Connect, which asks amux for its sign-in.
  const inbox = `cold.${R}@try-${R}.io`.toLowerCase();
  expect((await api(page, 'PATCH', '/campaigns/' + camp, { mailboxes: [inbox] })).status).toBe(200);
  // Reopen the record to read the new inbox; on a phone the open record covers the sections.
  const closeRec = page.locator('#crm-drawer [aria-label="Close"]:visible').first();
  if (phone && await closeRec.count()) await closeRec.click();
  await crmView(page, 'Campaigns');
  await page.locator('#crm-list .crm-row', { hasText: 'Assets ' + R }).click();
  const mbox = rec.locator('.crm-mbox[data-address="' + inbox + '"]');
  await expect(mbox).toBeVisible();
  // Connect goes through the connector broker, the same grant the Connectors tab starts (MSG-165372).
  await page.route(/\/api\/connectors\/google\/auth\?/, (r) => r.fulfill({ json: { ok: false, error: 'stubbed in e2e' } }));
  const asked = page.waitForRequest((r) => r.url().includes('/api/connectors/google/auth?account=' + encodeURIComponent(inbox)));
  await page.evaluate(() => { (window as any).open = () => null; });
  await mbox.locator('button', { hasText: 'Connect' }).click();
  await asked;
  await page.screenshot({ path: info.outputPath('campaign-schedule-and-connect.png') });

  // Cleanup: the campaign done, the person's open steps skipped.
  await api(page, 'PATCH', '/campaigns/' + camp, { status: 'done' });
  for (const t of (await api(page, 'GET', '/touches?contact_id=' + max)).body.filter((x: any) => ['planned', 'drafted', 'approved'].includes(x.status))) {
    await api(page, 'PATCH', '/touches/' + t.id, { status: 'skipped', result: 'e2e cleanup' });
  }
});
