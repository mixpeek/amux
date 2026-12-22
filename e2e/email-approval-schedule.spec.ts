// A held outbound email can be scheduled instead of sent now (owner,
// 2026-11-08: "when i approve outbound email there should be another button to
// schedule for a date/time in the approval flow test e2e including mobile").
// The banner's Schedule opens a date and time row, Schedule send posts the time
// with the approver marker. A scheduled draft is no longer a decision, so it
// leaves the banner and is listed in the Email tab's Scheduled folder with Send
// now, Reschedule and Discard (owner, 2026-11-09: "When an email is approved ->
// scheduled it shouldnt be in the scheduled thing anymore but we should be able
// to see the scheduled list of emails being sent somewhere (maybe the email
// tab)"). Runs in every project, the 375px phone included.
//
// THE QUEUE IS MOCKED IN THIS PAGE, NOT FILLED ON THE SERVER. A real held email
// shows its banner on every page served by the same test server, and the first
// version of this spec created one: draw-realtime, running beside it on the
// mobile server, drew its rectangle under the banner and failed on two CI runs
// (2026-11-08). The server side (held, sent once at its time, recovery) is
// covered by the email tests in crates/amux-server/src/api/email.rs.
import { test, expect } from './fixtures';

const ID = 'apr_5c4ed01e5c4ed01e';

function held(scheduled?: { send_at: number }) {
  return {
    id: ID, session: 'gtm-engine', age_s: 120, expires: false, expires_in_s: null, requests: 1,
    ...(scheduled ? { scheduled: { ...scheduled, approver: 'dashboard', edited: false } } : {}),
    preview: { endpoint: 'send', from: 'info@example.com', to: 'buyer@example.org', subject: 'Pricing follow-up' },
    review: { body: 'Hello from the schedule test.', body_complete: true, attachment_count: 0, complete: true },
  };
}

test('schedule a held email for a date and time from the approval banner', async ({ page }) => {
  let scheduledAt: number | null = null;
  const posts: { body: any; approver: string | undefined }[] = [];
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amuxApprCollapsed', '0'); });
  // The server's split: undecided drafts in `pending`, scheduled ones in `scheduled`.
  await page.route(/\/api\/email\/approvals(?:\?.*)?$/, (r) =>
    r.fulfill({ json: scheduledAt ? { pending: [], scheduled: [held({ send_at: scheduledAt })] } : { pending: [held()], scheduled: [] } }));
  await page.route(/\/api\/gmail\/accounts(?:\?.*)?$/, (r) => r.fulfill({ json: { accounts: ['info@example.com'], health: {} } }));
  // The Email tab opens on the Gmail Inbox (2026-12-22), so it lists threads
  // and counts before the Scheduled folder is picked.
  await page.route(/\/api\/gmail\/counts(?:\?.*)?$/, (r) => r.fulfill({ json: { labels: [], counts: {} } }));
  await page.route(/\/api\/gmail\/threads\?/, (r) => r.fulfill({ json: { threads: [], next_page_token: '', result_size_estimate: 0, failed: 0 } }));
  await page.route(/\/api\/grants(?:\?.*)?$/, (r) => r.fulfill({ json: { pending: [] } }));
  await page.route(new RegExp(`/api/email/approve/${ID}$`), async (r) => {
    const body = r.request().postDataJSON();
    posts.push({ body, approver: r.request().headers()['x-amux-approver'] });
    scheduledAt = body.send_at;
    await r.fulfill({ json: { ok: true, scheduled: true, delivered: false, approval_id: ID, send_at: body.send_at, sent_for_session: 'gtm-engine' } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._approvalsRefresh === 'function');
  await page.evaluate(() => (window as any)._approvalsRefresh());
  const card = page.locator('#email-approvals-banner details', { hasText: 'gtm-engine' });
  await expect(card).toBeVisible();
  const schedule = card.locator('button.appr-schedule');
  await expect(schedule).toHaveText('Schedule');
  await expect(card.locator('button', { hasText: 'Approve' })).toBeVisible();

  // Schedule opens a date and time row, defaulting to a future time.
  await schedule.click();
  const at = page.locator(`#appr-sched-at-${ID}`);
  await expect(at).toBeVisible();
  expect(new Date(await at.inputValue()).getTime()).toBeGreaterThan(Date.now());
  const confirm = card.locator('button.appr-sched-confirm');
  await expect(confirm).toBeVisible();

  // Phone: the row fits the screen and its controls are touch-sized.
  const vw = page.viewportSize()!.width;
  for (const el of [at, confirm, card.locator('button.appr-sched-cancel')]) {
    const b = (await el.boundingBox())!;
    expect(b.x).toBeGreaterThanOrEqual(0);
    expect(b.x + b.width).toBeLessThanOrEqual(vw + 1);
    expect(b.height).toBeGreaterThanOrEqual(44);
  }
  const sb = (await schedule.boundingBox())!;
  expect(sb.x + sb.width).toBeLessThanOrEqual(vw + 1);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);

  // A time in the past is refused in the page, before any request.
  const pad = (n: number) => String(n).padStart(2, '0');
  const local = (d: Date) => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  await at.fill(local(new Date(Date.now() - 3600_000)));
  await confirm.click();
  await expect(page.locator('#toast')).toContainText('future');
  expect(posts).toHaveLength(0);

  // Pick tomorrow 10:30 and schedule it: one request, naming the approver.
  const when = new Date(); when.setDate(when.getDate() + 1); when.setHours(10, 30, 0, 0);
  await at.fill(local(when));
  await confirm.click();
  await expect(page.locator('#toast')).toContainText('Email, Scheduled', { timeout: 10_000 });
  expect(posts).toHaveLength(1);
  expect(posts[0].body.send_at).toBe(when.getTime() / 1000);
  expect(posts[0].approver).toBe('dashboard');

  // It no longer waits for a decision: the banner is gone.
  await expect(page.locator('#email-approvals-banner')).toBeHidden();

  // The Email tab's Scheduled folder lists it, with its send time.
  await page.evaluate(() => (window as any).switchView('email'));
  const folder = page.locator('#email-folders button', { hasText: 'Scheduled' });
  await expect(folder.locator('.gm-folder-count')).toHaveText('1');
  // On a phone the folders live in a drawer behind the menu button.
  const railBtn = page.locator('.gm-rail-btn');
  if (await railBtn.isVisible()) await railBtn.click();
  await folder.click();
  const row = page.locator('.mail-sched-row', { hasText: 'Pricing follow-up' });
  await expect(row).toBeVisible();
  await expect(row).toContainText('To buyer@example.org');
  await expect(row).toContainText('sends tomorrow 10:30');
  await row.click();
  const detail = page.locator(`#sched-${ID}`);
  await expect(detail).toContainText('Hello from the schedule test.');
  await expect(detail).toContainText('Drafted by gtm-engine, scheduled by dashboard');
  for (const label of ['Send now', 'Reschedule', 'Discard']) {
    const b = (await detail.locator('button', { hasText: label }).boundingBox())!;
    expect(b.x + b.width).toBeLessThanOrEqual(vw + 1);
    expect(b.height).toBeGreaterThanOrEqual(44);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);

  // Reschedule opens on the scheduled time, under the row.
  await detail.locator('button', { hasText: 'Reschedule' }).click();
  await expect(page.locator(`#appr-sched-at-${ID}`)).toHaveValue(local(when));
  const later = new Date(when.getTime() + 3600_000);
  await page.locator(`#appr-sched-at-${ID}`).fill(local(later));
  await detail.locator('button.appr-sched-confirm').click();
  await expect(page.locator('.mail-sched-row', { hasText: 'Pricing follow-up' })).toContainText('sends tomorrow 11:30', { timeout: 10_000 });
  expect(posts).toHaveLength(2);
  expect(posts[1].body.send_at).toBe(later.getTime() / 1000);
});
