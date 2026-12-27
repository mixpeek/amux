// Owner, 2026-12-08: in a sequence, every enrolled person by step (what
// happened: sent, from which inbox, bounced, replied, connect accepted) and
// per step the totals and rates. Opens and clicks are not tracked, so the view
// says so once rather than showing 0. Real server, driven through the page;
// the table must scroll inside itself on a 375 px phone.
import { test, expect, Page } from './fixtures';

const api = (page: Page, method: string, path: string, body?: any, worker?: string) => page.evaluate(async ([m, p, b, w]) => {
  const h: Record<string, string> = b ? { 'Content-Type': 'application/json' } : {};
  if (w) h['X-Amux-Session'] = w;
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(h), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body, worker || ''] as const);

async function crmView(page: Page, label: string) {
  const item = page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: label }).first();
  await item.click();
  await expect(item).toHaveClass(/\bon\b/);
}

test('a sequence shows each person by step with per-step totals, and opens and clicks as not tracked', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'gtm-progress-e2e-' + R;
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');

  const seq = (await api(page, 'POST', '/sequences', { name: 'Progress ' + R, steps: [
    { day: 0, channel: 'email', action: 'email' }, { day: 3, channel: 'email', action: 'email' }] }, W)).body.id;
  const en = await api(page, 'POST', '/sequences/' + seq + '/enroll', { people: [
    { email: `sent.${R}@one-${R}.io`.toLowerCase(), first_name: 'Sent', last_name: 'Person ' + R, company_name: 'One ' + R, copy: ['Hi, one ' + R, 'Again ' + R] },
    { email: `wait.${R}@two-${R}.io`.toLowerCase(), first_name: 'Wait', last_name: 'Person ' + R, company_name: 'Two ' + R, copy: ['Hi, two ' + R, 'Again ' + R] }] }, W);
  expect(en.status, JSON.stringify(en.body)).toBe(200);

  // The first person's step 1 is approved and sent; the second's is not sent (drafted from their own copy).
  const t1 = (await api(page, 'GET', '/touches?sequence=' + seq)).body.find((t: any) => t.step === 1 && String(t.contact_name).startsWith('Sent'));
  expect(t1, 'step 1 planned for the first person').toBeTruthy();
  expect((await api(page, 'POST', '/touches/' + t1.id + '/approve')).status).toBe(200);
  expect((await api(page, 'POST', '/touches/' + t1.id + '/done', { result: 'sent' }, W)).status).toBe(200);
  const all = (await api(page, 'GET', '/touches?sequence=' + seq)).body;
  expect(all.every((t: any) => t.sequence === seq), 'the sequence filter holds').toBe(true);

  const prog = (await api(page, 'GET', '/sequences/' + seq + '/progress')).body;
  expect([prog.measured, prog.n_people, prog.per_step[0].sent, prog.per_step[0].bounce_rate, prog.per_step[0].reply_rate]).toEqual([true, 2, 1, 0, 0]);
  expect(prog.per_step[1].reply_rate, 'nothing sent at step 2: no rate').toBeNull();
  const sentRow = prog.people.find((p: any) => p.contact_id === t1.contact_id);
  expect([sentRow.steps['1'].sent, sentRow.steps['1'].opened, sentRow.steps['1'].opened_reason]).toEqual([true, null, 'not_tracked']);

  await page.locator('#tab-crm').click();
  await crmView(page, 'Sequences');
  await page.locator('#as-crm').fill(R);
  await page.locator('#crm-list .crm-row', { hasText: 'Progress ' + R }).click();
  const rec = page.locator('#crm-drawer .cx-drawer');
  await rec.locator('.crm-stabs button', { hasText: 'Results' }).click();
  const table = rec.locator('table.crm-prog');
  await expect(table).toBeVisible();
  await expect(rec).toContainText('Opens and clicks are not tracked');
  await expect(table.locator('tbody tr')).toHaveCount(2);
  const row = table.locator('tbody tr', { hasText: 'Sent Person ' + R });
  await expect(row.locator('td').nth(0)).toContainText('Sent ');
  await expect(table.locator('tbody tr', { hasText: 'Wait Person ' + R }).locator('td').nth(0)).toContainText(/drafted|planned/);
  await expect(table.locator('tr.crm-prog-total td').nth(0)).toContainText('1 sent');
  await expect(table.locator('tr.crm-prog-total td').nth(0)).toContainText('0 bounced (0%)');

  // On a phone the table scrolls inside its own frame; the page does not widen.
  const vw = page.viewportSize()!.width;
  // boundingBox() does not wait, and a drawer refresh between the asserts above
  // and this read left it null (CI, 2026-12-23).
  await expect(rec.locator('.crm-prog-wrap')).toBeVisible();
  // A live refresh can replace the table between two calls, and one that is gone has no size.
  let right = 0;
  await expect.poll(async () => (right = await rec.locator('.crm-prog-wrap').evaluate(el => el.getBoundingClientRect().right))).toBeGreaterThan(0);
  expect(right).toBeLessThanOrEqual(vw + 1);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
  await page.screenshot({ path: info.outputPath('sequence-progress.png') });

  // Cleanup: the open steps skipped.
  for (const t of (await api(page, 'GET', '/touches?open=1&sequence=' + seq)).body) {
    await api(page, 'PATCH', '/touches/' + t.id, { status: 'skipped', result: 'e2e cleanup' });
  }
});
