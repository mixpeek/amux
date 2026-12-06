// Owner, 2026-12-02: the held-email banner gets an X, "saved in the client so
// it stays hidden". Real held emails from the suite's server (a file mailbox
// as the sender, which can never send). Dismissed, it stays hidden across a
// reload; a newly held email brings it back, so the X never hides a send the
// owner was not shown.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import fs from 'fs';
import path from 'path';

test('the approvals banner X hides it across reloads until something new is held', async ({ page, request }, info) => {
  const lane = `pw-dismiss-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const acct = `${lane}@example.com`;
  const box = path.join(home, 'mailboxes', `${acct}.json`);
  fs.mkdirSync(path.dirname(box), { recursive: true });
  fs.writeFileSync(box, JSON.stringify({ account: acct, messages: [] }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amuxApprCollapsed'); });
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const ids: string[] = [];
  const hold = async (subject: string) => {
    const r = await request.post('/api/email/send', {
      headers: { ...auth, 'X-Amux-Session': lane },
      data: { from: acct, to: 'buyer@customer.example', subject: `${subject} ${lane}`, body: 'held by the dismiss spec', force_new_thread: true },
    });
    const id = (await r.json()).approval_id as string;
    expect(id, 'premise: a worker\'s external send is held').toMatch(/^apr_/);
    ids.push(id);
  };
  const banner = page.locator('#email-approvals-banner');
  const refresh = () => page.evaluate(() => (window as any)._approvalsRefresh());
  try {
    await hold('First');
    await refresh();
    await expect(banner).toBeVisible();
    const x = banner.locator('button.appr-dismiss');
    const b = (await x.boundingBox())!;
    expect(b.width, 'touch target').toBeGreaterThanOrEqual(44);
    expect(b.height, 'touch target').toBeGreaterThanOrEqual(44);
    expect(b.x + b.width, 'fits the screen').toBeLessThanOrEqual(page.viewportSize()!.width + 1);
    await x.click();
    await expect(banner).toBeHidden();
    // Hidden after the next poll and after a reload: saved in this browser.
    await refresh();
    await expect(banner).toBeHidden();
    await page.reload();
    await page.waitForFunction(() => typeof (window as any)._approvalsRefresh === 'function');
    await refresh();
    await expect(banner).toBeHidden();
    // Something new held: the banner is back.
    await hold('Second');
    await refresh();
    await expect(banner).toBeVisible();
    await expect(banner.locator('button.appr-dismiss')).toBeVisible();
  } finally {
    for (const id of ids) {
      await cleanup('withdraw a held draft', () => request.post(`/api/email/reject/${id}`, { headers: auth, data: {} }), info);
    }
    await cleanup('remove the fixture mailbox', async () => fs.rmSync(box, { force: true }), info);
  }
});
