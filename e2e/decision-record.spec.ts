// Every decision is recorded once, with its text, who made it and why
// (docs/design/training-record.md; owner, 2026-12-23: "store every
// interaction/override/approval/denial").
//
// REAL PATH. A worker files four messages. The owner edits and approves one on
// the page, approves one as written, and declines one with a reason; the worker
// takes the last back. The record is then read over the API. Nothing is mocked
// and nothing is sent.
import { test, expect } from './fixtures';

test('an edited approval, a plain one, a refusal with its reason and a withdrawal are each recorded once', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const run = `${Math.random().toString(36).slice(2, 8)}-r${testInfo.retry}`;
  const worker = `dec-${testInfo.project.name}-${run}`;
  const asWorker = { ...auth, 'X-Amux-Session': worker };
  const file = async (to: string, text: string) => {
    const r = await request.post('/api/outbound', { headers: asWorker,
      data: { channel: 'x', action: 'dm', to, target_url: 'https://x.com/messages/compose', text, reason: 'they asked' } });
    expect(r.status(), await r.text()).toBe(202);
    return (await r.json()).id as string;
  };
  const edited = await file('@ada_' + run, `Hi Ada, just circling back ${run}`);
  const plain = await file('@bo_' + run, `Hi Bo, it ships Thursday ${run}`);
  const refused = await file('@cy_' + run, `Hi Cy, buy now ${run}`);
  const taken = await file('@di_' + run, `Hi Di, wrong person ${run}`);

  await page.waitForFunction("typeof _obEnter === 'function'");
  await page.evaluate("switchView('outbound')");
  await page.locator(`#ob-list .ob-row[data-ref="outbound:${edited}"]`).click();
  const detail = page.locator('#ob-detail');
  // Reading time counts while the message is on the screen, and stops on another view.
  await expect(detail.locator('.ob-body')).toContainText('circling back');
  await page.waitForTimeout(1500);
  await page.evaluate("switchView('sessions')");
  await expect(detail).toBeHidden();
  const before = await page.evaluate("Math.round(_obRead.seen.get(_obRead.ref) || 0)") as number;
  await page.waitForTimeout(1200);
  expect(await page.evaluate("Math.round(_obRead.seen.get(_obRead.ref) || 0)"), 'no time counts on another view').toBe(before);
  await page.evaluate("switchView('outbound')");
  if (!await detail.locator('.ob-edit-btn').isVisible()) await page.locator(`#ob-list .ob-row[data-ref="outbound:${edited}"]`).click();
  await detail.locator('.ob-edit-btn').click();
  await page.locator('#ob-edit-box').fill(`Hi Ada, are you free Thursday? ${run}`);
  await detail.locator('.ob-approve').click();
  await expect.poll(async () => (await (await request.get(`/api/outbound/${edited}`, { headers: auth })).json()).state).toBe('approved');
  const post = async (path: string, headers: any, data: any = {}) => {
    const r = await request.post(path, { headers, data });
    expect(r.ok(), `${path}: ${await r.text()}`).toBe(true);
  };
  await post(`/api/outbound/${plain}/approve`, auth);
  await post(`/api/outbound/${refused}/reject`, auth, { reason: 'too pushy for a first message' });
  await post(`/api/outbound/${taken}/withdraw`, asWorker, { reason: 'wrong person' });

  const read = async () => {
    const r = await request.get(`/api/decisions?worker=${worker}&limit=50`, { headers: auth });
    expect(r.status(), await r.text()).toBe(200);
    return (await r.json()).decisions as any[];
  };
  await expect.poll(async () => (await read()).length).toBe(4);
  const by = Object.fromEntries((await read()).map(d => [d.item_id, d]));
  const at = (id: string) => by[id] || by[id.replace('OUT-', '')];
  expect(at(edited)).toMatchObject({ action: 'edited', authority: 'person', content_captured: true, workflow: 'outbound/x/dm' });
  expect(at(edited).proposal).toContain('circling back');
  expect(at(edited).final).toContain('free Thursday');
  expect(at(edited).review.shown_ms, JSON.stringify(at(edited).review)).toBeGreaterThan(1400);
  expect(at(edited).review.queue_len).toBeGreaterThanOrEqual(4);
  // Decided over the API, without the page: nothing is claimed about reading it.
  expect(at(plain).review).toEqual({});
  expect(at(plain)).toMatchObject({ action: 'approved', authority: 'person' });
  expect(at(plain).final).toBe(at(plain).proposal);
  expect(at(refused)).toMatchObject({ action: 'rejected', authority: 'person', reason: 'too pushy for a first message', final: '' });
  expect(at(taken)).toMatchObject({ action: 'withdrawn', authority: 'worker', final: '' });

  // A worker reads none of it, and exports none of it, even with the owner's bearer beside its name.
  expect((await request.get('/api/decisions', { headers: asWorker })).status()).toBe(403);
  const want = { workflow: 'outbound/x/dm', format: 'edits', use: 'own' };
  expect((await request.post('/api/decisions/export', { headers: asWorker, data: want })).status()).toBe(403);
  // With no consent set, the owner's own export holds nothing either.
  const ex = await (await request.post('/api/decisions/export', { headers: auth, data: want })).json();
  expect(ex.rows ?? 0, JSON.stringify(ex)).toBe(0);
});
