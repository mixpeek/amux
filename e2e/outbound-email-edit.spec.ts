// Owner, 2026-12-02: "test e2e that editing an outbound email and sending it
// sends the edited one", and "when I edit something the edited/saved/original
// should be sent to the original worker so that it understands it as feedback".
//
// REAL PATH, no mocks. A worker's email is held by the suite's real server, the
// owner opens it in the Outbound tab, rewrites it with Edit and releases it with
// Schedule. The server is then read back: the release carries the edited words
// (the approvals list shows what will go out), and the worker that drafted it
// has the owner's edit in its queue with both its draft and the edited text.
//
// Why Schedule and not Send now: the suite's server has no mail provider, and
// its only sender is a file mailbox, which can never send (local_mailbox.rs).
// Scheduling records the release with the body that the scheduled-send job hands
// to Gmail at its time. That last hop, the edited bytes in the MIME Gmail
// receives, is pinned by the handler test
// `email::tests::a_released_draft_still_carries_its_attachment` (mock Gmail),
// both for an immediate release and a scheduled one.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import fs from 'fs';
import path from 'path';

test('an email edited in the Outbound tab goes out edited, and its worker is told what changed', async ({ page, request }, info) => {
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-edit-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const acct = `${worker}@example.com`;
  const box = path.join(home, 'mailboxes', `${acct}.json`);
  fs.mkdirSync(path.dirname(box), { recursive: true });
  fs.writeFileSync(box, JSON.stringify({ account: acct, messages: [] }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  // A real worker (not started): a queue only takes messages for a worker that exists.
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  const draft = `Max, just circling back on the assets ${run}.`;
  const edited = `Max, the metadata for all 96 files is below ${run}. Thursday at 2 works.`;

  const held = await request.post('/api/email/send', {
    headers: { ...auth, 'X-Amux-Session': worker },
    data: { from: acct, to: 'max@customer.example', subject: `Assets ${run}`, body: draft, force_new_thread: true },
  });
  const id = (await held.json()).approval_id as string;
  expect(id, 'premise: a worker\'s external send is held').toMatch(/^apr_/);
  try {
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = page.locator(`#ob-list .ob-row[data-ref="email:${id}"]`);
    await expect(row).toBeVisible({ timeout: 15_000 });
    await row.click();
    const detail = page.locator('#ob-detail');
    await expect(detail).toContainText(draft);

    await detail.locator('.ob-edit-btn').click();
    const edit = page.locator('#ob-edit-box');
    await expect(edit).toHaveValue(draft);
    await edit.fill(edited);
    await detail.locator('.ob-schedule').click();
    await page.locator('#ob-sched-at').evaluate((e: HTMLInputElement) => {
      const d = new Date(Date.now() + 30 * 86400_000); const z = (n: number) => String(n).padStart(2, '0');
      e.value = `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())}T09:00`;
    });
    await page.locator('#ob-sched-row .btn.primary').click();
    await expect(page.locator('#toast, .toast').filter({ hasText: /Scheduled/i }).first()).toBeVisible({ timeout: 10_000 });

    // What goes out is the edit.
    const pending = await (await request.get('/api/email/approvals', { headers: auth })).json();
    const rows: any[] = [...(pending.scheduled || []), ...(pending.pending || [])];
    const mine = rows.find((r) => r.id === id);
    expect(mine, 'the scheduled release is on record').toBeTruthy();
    expect(mine.scheduled?.edited, 'recorded as edited').toBe(true);
    expect(mine.review?.body, 'the words that will go out are the edit').toContain(edited);
    expect(mine.review?.body).not.toContain('circling back');
    const log = await (await request.get('/api/email/log?limit=200', { headers: auth })).json();
    const entry = (log.log || []).find((x: any) => x.approval_id === id && x.scheduled === true);
    expect(entry?.approved_by, 'released by the proven owner').toBe('owner-token');

    // The worker that drafted it has the owner's edit, both texts, once.
    await expect.poll(async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
      return (Array.isArray(q) ? q : []).filter((m: any) => String(m.text).includes('edited your email')).map((m: any) => m.text);
    }, { timeout: 10_000 }).toHaveLength(1);
    const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
    const told = q.find((m: any) => String(m.text).includes('edited your email')).text as string;
    expect(told).toContain(id);
    expect(told).toContain(`Your draft:\n<<<\n${draft}\n>>>`);
    expect(told).toContain(`What the owner approved:\n<<<\n${edited}\n>>>`);
    await page.screenshot({ path: info.outputPath('outbound-email-edited.png') });
  } finally {
    await cleanup('withdraw the held draft', () => request.post(`/api/email/reject/${id}`, { headers: auth, data: {} }), info);
    await cleanup('clear the worker queue', async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json().catch(() => []);
      for (const m of Array.isArray(q) ? q : []) await request.delete(`/api/sessions/${worker}/steer/${m.id}`, { headers: auth }).catch(() => {});
    }, info);
    await cleanup('delete the fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }), info);
    await cleanup('remove the fixture mailbox', async () => fs.rmSync(box, { force: true }), info);
  }
});

// Owner, 2026-12-03: "In outbound I edited an email and it didnt send the edited
// one". Approve repainted the detail pane to show "Working…" before it read the
// edit box, so the box it read had been rebuilt from the worker's draft and the
// release carried the original words (apr_a714bbf2ee776741: a 656-byte body
// posted, `approver_edited: false` in the send log). The test above only used
// Schedule, which reads before any repaint, so it stayed green.
//
// This drives the path the owner used: Edit, type, Approve edited. The suite's
// mailbox cannot deliver, so the proof is the release request itself (observed,
// not stubbed: it reaches the real server) plus the server's record of the
// edit, which it makes before it tries to send.
test('Approve edited releases the edited words, not the draft', async ({ page, request }, info) => {
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-appr-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const acct = `${worker}@example.com`;
  const box = path.join(home, 'mailboxes', `${acct}.json`);
  fs.mkdirSync(path.dirname(box), { recursive: true });
  fs.writeFileSync(box, JSON.stringify({ account: acct, messages: [] }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  const draft = `Rick, thanks for the handoff ${run}.`;
  const edited = `Jill, Rick looped you in so here is the short version ${run}.`;
  const held = await request.post('/api/email/send', {
    headers: { ...auth, 'X-Amux-Session': worker },
    data: { from: acct, to: 'jill@customer.example', subject: `Persona ${run}`, body: draft, force_new_thread: true },
  });
  const id = (await held.json()).approval_id as string;
  expect(id, 'premise: a worker\'s external send is held').toMatch(/^apr_/);
  try {
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = page.locator(`#ob-list .ob-row[data-ref="email:${id}"]`);
    await expect(row).toBeVisible({ timeout: 15_000 });
    await row.click();
    const detail = page.locator('#ob-detail');
    await expect(detail).toContainText(draft);
    await detail.locator('.ob-edit-btn').click();
    const editBox = page.locator('#ob-edit-box');
    await expect(editBox).toHaveValue(draft);
    await editBox.fill(edited);
    // A repaint while editing keeps the owner's words.
    await page.evaluate('_obRenderDetail()');
    await expect(editBox).toHaveValue(edited);

    const release = page.waitForRequest((r) => r.method() === 'POST' && r.url().includes(`/${id}`) && r.url().includes('/api/email/'));
    await detail.locator('.ob-approve').click();
    const posted = (await release).postDataJSON();
    expect(posted?.body, 'the release carries the edited words').toBe(edited);

    // The server took it as the owner's edit: the worker hears both texts.
    await expect.poll(async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
      return (Array.isArray(q) ? q : []).filter((m: any) => String(m.text).includes('edited your email')).map((m: any) => m.text);
    }, { timeout: 10_000 }).toHaveLength(1);
    const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json();
    const told = q.find((m: any) => String(m.text).includes('edited your email')).text as string;
    expect(told).toContain(`Your draft:\n<<<\n${draft}\n>>>`);
    expect(told).toContain(`What the owner approved:\n<<<\n${edited}\n>>>`);
    await page.screenshot({ path: info.outputPath('outbound-approve-edited.png') });
  } finally {
    await cleanup('withdraw the held draft', () => request.post(`/api/email/reject/${id}`, { headers: auth, data: {} }), info);
    await cleanup('clear the worker queue', async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json().catch(() => []);
      for (const m of Array.isArray(q) ? q : []) await request.delete(`/api/sessions/${worker}/steer/${m.id}`, { headers: auth }).catch(() => {});
    }, info);
    await cleanup('delete the fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }), info);
    await cleanup('remove the fixture mailbox', async () => fs.rmSync(box, { force: true }), info);
  }
});
