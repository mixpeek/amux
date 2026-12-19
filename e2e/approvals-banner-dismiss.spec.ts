// Owner, 2026-12-02: the held-email banner gets an X, "saved in the client so
// it stays hidden". Real held emails from the suite's server (a file mailbox
// as the sender, which can never send). Dismissed, it stays hidden across a
// reload; a newly held email brings it back, so the X never hides a send the
// owner was not shown.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import fs from 'fs';
import path from 'path';

// The specs share one server, and an email another spec holds at the same
// moment rightly brings the banner back (nightly, 2026-12). So the page is shown
// the server's real answer, cut down to what this test held.
async function onlyHeldBy(page: any, lane: string) {
  await page.route(/\/api\/(email\/approvals|grants)(\?.*)?$/, async (r: any) => {
    // A dropped connection reaches the page as one, which leaves the banner as it was.
    const answer = await r.fetch().catch(() => null);
    if (!answer) return r.abort();
    if (!answer.ok()) return r.fulfill({ response: answer });
    // The page can close while an answer is being read, at the end of a test.
    const json = await answer.json().catch((e: Error) => { if (/disposed|closed/i.test(e.message)) return null; throw e; });
    if (!json) return r.abort().catch(() => {});
    json.pending = (json.pending || []).filter((x: any) => JSON.stringify(x).includes(lane));
    return r.fulfill({ response: answer, json });
  });
}

test('the approvals banner X hides it across reloads until something new is held', async ({ page, request }, info) => {
  const lane = `pw-dismiss-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const acct = `${lane}@example.com`;
  const box = path.join(home, 'mailboxes', `${acct}.json`);
  fs.mkdirSync(path.dirname(box), { recursive: true });
  fs.writeFileSync(box, JSON.stringify({ account: acct, messages: [] }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amuxApprCollapsed', '0'); });
  await onlyHeldBy(page, lane);
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const ids: string[] = [];
  // One held email per recipient (9a1be8b98), so each hold has its own.
  let buyers = 0;
  const buyer = () => `buyer-${buyers++}-${lane}@customer.example`;
  const hold = async (subject: string) => {
    const r = await request.post('/api/email/send', {
      headers: { ...auth, 'X-Amux-Session': lane },
      data: { from: acct, to: buyer(), subject: `${subject} ${lane}`, body: 'held by the dismiss spec', force_new_thread: true },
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
    // A refresh may redraw the banner between finding the X and measuring it.
    let b: any = null;
    await expect.poll(async () => (b = await x.boundingBox()) !== null).toBe(true);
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

// Owner, 2026-12-06: "maximize usable screen real estate ... progressive
// disclosure". Open by default, one held draft took 45% of an iPhone screen on
// every view. It starts folded to one line that still names the count; a tap
// on that line opens the drafts and this browser remembers it.
test('the approvals banner starts folded to one line and remembers being opened', async ({ page, request }, info) => {
  const lane = `pw-fold-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const acct = `${lane}@example.com`;
  const box = path.join(home, 'mailboxes', `${acct}.json`);
  fs.mkdirSync(path.dirname(box), { recursive: true });
  fs.writeFileSync(box, JSON.stringify({ account: acct, messages: [] }));
  // No stored preference: a device that never touched the banner. Once per
  // tab, since an init script also runs on the reload below and would erase
  // the very preference that reload is checking.
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (sessionStorage.getItem('pw-fold-init')) return;
    sessionStorage.setItem('pw-fold-init', '1');
    localStorage.removeItem('amuxApprCollapsed');
    localStorage.removeItem('amuxApprDismissed');
  });
  await onlyHeldBy(page, lane);
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  let id = '';
  const banner = page.locator('#email-approvals-banner');
  const refresh = () => page.evaluate(() => (window as any)._approvalsRefresh());
  try {
    const r = await request.post('/api/email/send', {
      headers: { ...auth, 'X-Amux-Session': lane },
      data: { from: acct, to: `buyer-${lane}@customer.example`, subject: `Fold ${lane}`, body: 'held by the fold spec', force_new_thread: true },
    });
    id = (await r.json()).approval_id as string;
    expect(id, 'premise: a worker\'s external send is held').toMatch(/^apr_/);
    await refresh();
    await expect(banner).toBeVisible();
    await expect(banner).toContainText('held for your approval');
    // Folded: the count line only, no draft.
    await expect(banner.locator('details')).toHaveCount(0);
    const folded = (await banner.boundingBox())!;
    expect(folded.height, 'one line, not a block').toBeLessThanOrEqual(56);
    // On a phone the long words fold too, so the line does not wrap.
    if (page.viewportSize()!.width <= 600) expect(folded.height, 'one 44px line on a phone').toBeLessThanOrEqual(48);
    // A tap on the line opens the drafts.
    await banner.locator('[role=button]').first().click();
    await expect(banner.locator('details', { hasText: lane })).toBeVisible();
    // This browser remembers it across a reload.
    await page.reload();
    await page.waitForFunction(() => typeof (window as any)._approvalsRefresh === 'function');
    await refresh();
    await expect(banner.locator('details', { hasText: lane })).toBeVisible();
  } finally {
    if (id) await cleanup('withdraw a held draft', () => request.post(`/api/email/reject/${id}`, { headers: auth, data: {} }), info);
    await cleanup('remove the fixture mailbox', async () => fs.rmSync(box, { force: true }), info);
  }
});
