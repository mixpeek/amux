// Owner, 2026-12-18: "improve the amux sequence ux so i can inspect and see what
// each contact receives at each stage ... make sure its mobile optimized". A
// sequence opens on its people; a person opens on every message in order, as
// they read it, with arrows to the next person. Real server, through the page.
import { test, expect, Page } from './fixtures';

const api = (page: Page, method: string, path: string, body?: any, worker?: string) => page.evaluate(async ([m, p, b, w]) => {
  const h: Record<string, string> = b ? { 'Content-Type': 'application/json' } : {};
  if (w) h['X-Amux-Session'] = w;
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(h), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body, worker || ''] as const);

test('a person in a sequence shows each message they received and will receive, and the arrows walk the people', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'gtm-person-e2e-' + R, phone = info.project.name !== 'desktop';
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const seq = (await api(page, 'POST', '/sequences', { name: 'Inspect ' + R, steps: [
    { day: 0, channel: 'email', action: 'email', template: 'Subject: Search {company} footage\n\nHi {first_name}, a short note.' },
    { day: 3, channel: 'email', action: 'followup', template: 'Still the {role} at {company}, {first_name}?' },
    { day: 1, channel: 'linkedin', action: 'connect', template: 'Hi {first_name}' },
    { day: 1, channel: 'linkedin', action: 'dm', after: 'accepted', template: 'Thanks for connecting, {first_name}. ' + 'A longer second thought. '.repeat(12) }] }, W)).body.id;
  const en = await api(page, 'POST', '/sequences/' + seq + '/enroll', { people: ['Ada', 'Bea', 'Cal'].map(n => (
    { email: `${n}.${R}@${n}-${R}.io`.toLowerCase(), first_name: n, last_name: 'Person ' + R, company_name: n + ' Co ' + R })) }, W);
  expect(en.status, JSON.stringify(en.body)).toBe(200);
  const t1 = (await api(page, 'GET', '/touches?sequence=' + seq)).body.find((t: any) => String(t.contact_name).startsWith('Ada'));
  expect((await api(page, 'POST', '/touches/' + t1.id + '/approve')).status).toBe(200);
  expect((await api(page, 'POST', '/touches/' + t1.id + '/done', { result: 'sent' }, W)).status).toBe(200);

  await page.evaluate(`switchView('crm'); _crmOpen('sequence', ${JSON.stringify(seq)})`);
  const rec = page.locator('#crm-drawer .cx-drawer');
  // It opens on its people: one row each, a dot per step.
  await expect(rec.locator('.crm-stabs .on')).toContainText('People');
  await expect(rec.locator('.crm-sperson')).toHaveCount(3);
  const ada = rec.locator('.crm-sperson', { hasText: 'Ada Person ' + R });
  await expect(ada.locator('.crm-sdot')).toHaveCount(4);
  await expect(ada.locator('.crm-sdot.sent')).toHaveCount(1);
  await expect(ada).toContainText('1 of 4 sent');
  await page.screenshot({ path: info.outputPath('sequence-people.png') });

  // Ada: what she was sent, then what each later step will say to her.
  await ada.click();
  const step = (n: number) => rec.locator('.crm-stl[data-step="' + n + '"]');
  await expect(rec.locator('.crm-stl')).toHaveCount(4);
  await expect(step(1).locator('.cx-pill')).toHaveText('Sent');
  await expect(step(1).locator('.crm-smsg-subj')).toHaveText('Search Ada Co ' + R + ' footage');
  await expect(step(1).locator('.crm-smsg-body')).toContainText('Hi Ada, a short note.');
  await expect(step(2).locator('.crm-smsg-subj')).toHaveText('Re: Search Ada Co ' + R + ' footage');
  await expect(step(2)).toContainText('Empty for them: {role}');
  await expect(step(3).locator('.crm-smsg-body')).toHaveText('Hi Ada');
  await expect(step(4).locator('.cx-pill')).toHaveText('Waits for accept');
  await expect(step(4).locator('.crm-smsg-body')).toContainText('Thanks for connecting, Ada.');
  await page.screenshot({ path: info.outputPath('sequence-person.png') });

  // Every message fits the screen, and the controls are one row.
  // Measured in one go: a live event may repaint between two calls.
  const vw = page.viewportSize()!.width;
  const boxes = await page.evaluate(() => {
    const of = (q: string) => [...document.querySelectorAll('#crm-drawer ' + q)].map(e => { const r = e.getBoundingClientRect(); return { x: r.x, right: r.right, side: Math.min(r.width, r.height) }; });
    return { msgs: of('.crm-smsg'), buttons: of('.cx-dhead button'), overflow: document.documentElement.scrollWidth - window.innerWidth };
  });
  expect(boxes.msgs.length).toBe(4);
  expect(boxes.msgs.filter(b => b.x < 0 || b.right > vw + 1), 'messages that run off the screen').toEqual([]);
  expect(boxes.overflow).toBeLessThanOrEqual(1);
  expect(boxes.buttons.length).toBe(3);
  if (phone) expect(boxes.buttons.filter(b => b.side < 44), 'header buttons under 44px').toEqual([]);

  // A refresh while reading keeps the reader's place.
  const body = rec.locator('.cx-dbody');
  // A live event can repaint between two calls, so scroll until it holds.
  // The place is the one that held: read again, it can be the 0 of an element just replaced.
  let top = 0;
  await expect.poll(async () => (top = await body.evaluate(el => { if (!el.scrollTop) el.scrollTo(0, 160); return el.scrollTop; })), { message: 'the messages scroll' }).toBeGreaterThan(0);
  await page.evaluate('_crmDrawerRender()');
  expect(await page.locator('#crm-drawer .cx-dbody').evaluate(el => el.scrollTop)).toBe(top);

  // The arrows walk the people in list order, and stop at the ends.
  const names: string[] = [];
  const name = rec.locator('.cx-dhead .crm-name');
  while (!(await rec.getByLabel('Previous person').isDisabled())) { const was = await name.innerText(); await rec.getByLabel('Previous person').click(); await expect(name).not.toHaveText(was); }
  names.push(await name.innerText());
  while (!(await rec.getByLabel('Next person').isDisabled())) { await rec.getByLabel('Next person').click(); await expect(name).not.toHaveText(names[names.length - 1]); names.push(await name.innerText()); }
  expect(names.map(n => n.split(' ')[0]).sort()).toEqual(['Ada', 'Bea', 'Cal']);

  // Back goes to the people; the results grid opens the same person.
  await rec.getByLabel('Back to the sequence').click();
  await expect(rec.locator('.crm-sperson')).toHaveCount(3);
  await rec.locator('.crm-stabs button', { hasText: 'Results' }).click();
  await rec.locator('table.crm-prog tbody tr', { hasText: 'Bea Person ' + R }).locator('td').first().click();
  await expect(name).toHaveText('Bea Person ' + R);
  await expect(step(1).locator('.cx-pill')).toHaveText('Needs approval');
  // A waiting message opens for review.
  await step(1).locator('button', { hasText: 'Review' }).click();
  await expect(page.locator('#crm-drawer')).toContainText('Bea Person ' + R);
  await expect(page.locator('#crm-drawer .crm-stls')).toHaveCount(0);

  for (const t of (await api(page, 'GET', '/touches?open=1&sequence=' + seq)).body) {
    await api(page, 'PATCH', '/touches/' + t.id, { status: 'skipped', result: 'e2e cleanup' });
  }
});
