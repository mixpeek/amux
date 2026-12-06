// The worker that queued a held email can edit it before it is approved
// (Ethan, 2026-12-02). The banner says the worker edited the draft, and Approve
// sends back the revision it is showing, so a draft edited after the banner
// painted is refused (409) rather than sent unseen, and the banner repaints
// with the new words.
import { test, expect } from './fixtures';

const ID = 'apr_workeredit00001';

test('a worker-edited draft says so, and Approve carries the revision on screen', async ({ page }) => {
  let rev = 1;
  let body = 'Friday works.';
  const posts: any[] = [];
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amuxApprCollapsed', '0'); });
  await page.route(/\/api\/email\/approvals(?:\?.*)?$/, (r: any) => r.fulfill({ json: { pending: [{
    id: ID, session: 'gtm-engine', age_s: 120, expires: false, expires_in_s: null, requests: 1, rev,
    edits: Array.from({ length: rev }, (_, i) => ({ at: Date.now() / 1000 - 300, by: 'gtm-engine', rev: i + 1 })),
    review: { body, body_complete: true, attachment_count: 0, attachments: [], complete: true },
    preview: { endpoint: 'send', from: '', to: 'buyer@example.org', subject: 'Pilot', body,
      external_recipients: ['buyer@example.org'] },
  }], scheduled: [] } }));
  await page.route(/\/api\/email\/approve\//, (r: any) => {
    const sent = r.request().postDataJSON();
    posts.push(sent);
    if (sent.rev !== rev) {
      return r.fulfill({ status: 409, json: { code: 'draft_edited_since_viewed', rev,
        error: 'the worker edited this draft after you opened it. Nothing was sent; reload to see the new words.' } });
    }
    return r.fulfill({ json: { ok: true, approved: true, sent_for_session: 'gtm-engine' } });
  });
  await page.route(/\/api\/grants(?:\?.*)?$/, (r: any) => r.fulfill({ json: { grants: [] } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._approvalsRefresh === 'function');
  await page.evaluate(() => (window as any)._approvalsRefresh());

  const banner = page.locator('#email-approvals-banner');
  await expect(banner.locator('.appr-worker-edited')).toHaveText(/gtm-engine edited this draft, last 5m ago/);
  await expect(page.locator(`#appr-body-${ID}`)).toHaveText('Friday works.');

  // The worker edits again after the banner painted: Approve is refused.
  rev = 2;
  body = 'Friday at 10 works.';
  await page.evaluate((id) => (window as any)._apprApprove(id, null), ID);
  await expect(page.locator('#toast')).toContainText('the worker edited this draft after you opened it');
  expect(posts[0].rev).toBe(1);

  // The banner repainted with the new words and revision; Approve now sends.
  await expect(page.locator(`#appr-body-${ID}`)).toHaveText('Friday at 10 works.');
  await expect(banner.locator('.appr-worker-edited')).toContainText('edited this draft 2 times');
  await page.evaluate((id) => (window as any)._apprApprove(id, null), ID);
  await expect(page.locator('#toast')).toContainText('sent for gtm-engine');
  expect(posts[1].rev).toBe(2);
  expect(posts[1].body).toBeUndefined();
});
