// The Social tab's post queue (api/social_publish.rs, api/social_slots.rs):
// queued, held and published rows render grouped by day with their status and
// the published post's URL, the per-account 30-day summary shows, Cancel calls
// the cancel endpoint after a confirmation, and on a phone the controls stay ONE
// row above the list (css-mobile rule) with the extra actions behind the ⋯.
// The API is mocked so the rows are fixed; the Rust tests in
// tests/social_api.rs cover the endpoints themselves.
import { test, expect, Page } from './fixtures';

const now = Math.floor(Date.now() / 1000);
const QUEUE = [
  { id: 101, group_id: 'g1', platform: 'x', account: 'amux', caption: 'Eight agents fixed 23 bugs overnight', title: null,
    scheduled_at: now + 3600, status: 'queued', attempts: 0, url: '', post_id: '', error: null, session: 'amux-gtm' },
  { id: 102, group_id: 'g1', platform: 'linkedin', account: 'amux', caption: 'A worker wants to post this', title: null,
    scheduled_at: now + 86400 + 600, status: 'held', attempts: 0, url: '', post_id: '', error: null, session: 'amux-gtm' },
  { id: 103, group_id: 'g0', platform: 'x', account: 'amux', caption: 'Yesterday we shipped slots', title: null,
    scheduled_at: now - 86400, status: 'posted', attempts: 1, url: 'https://x.com/amux/status/42', post_id: '42', error: null, session: '' },
];
const ANALYTICS = {
  measured: true, n_considered: 1, days: 30,
  accounts: [{ platform: 'x', account: 'amux', posts: 1, measured_posts: 1,
    totals: { impressions: 1200, likes: 31, comments: 4, shares: 6, saves: null } }],
  posts: [],
};
const SLOTS = { measured: true, n_considered: 1, slots: [{ platform: 'x', account: 'amux', times: ['mon 09:00', 'tue 09:00'], tz: '', next_free: now + 7200, next_free_local: 'Tue 09:00' }] };

// `cancelled` is passed only by the test that cancels, so every stub a test
// registers is one it hits (fixtures.ts fails an unhit stub).
async function openQueue(page: Page, cancelled?: number[]) {
  const queue = structuredClone(QUEUE);
  if (cancelled) {
    await page.route(/\/api\/social\/queue\/\d+\/cancel$/, async (route) => {
      const id = Number(route.request().url().match(/queue\/(\d+)\/cancel/)![1]);
      cancelled.push(id);
      const row = queue.find((r) => r.id === id)!;
      row.status = 'cancelled';
      await route.fulfill({ json: { ok: true, row } });
    });
  }
  await page.route(/\/api\/social\/queue\?/, (route) => route.fulfill({ json: { measured: true, n_considered: queue.length, queue } }));
  await page.route(/\/api\/social\/analytics\?/, (route) => route.fulfill({ json: ANALYTICS }));
  await page.route(/\/api\/social\/slots$/, (route) => route.fulfill({ json: SLOTS }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof switchView === 'function' && typeof _sqLoad === 'function'");
  await page.evaluate("switchView('social')");
  await expect(page.locator('#sq-list .sq-row').first()).toBeVisible();
}

const row = (page: Page, id: number) => page.locator(`#sq-list .sq-row[data-id="${id}"]`);

test('Social queue: rows by day with status and URL, account summary, Cancel calls the endpoint', async ({ page }) => {
  const cancelled: number[] = [];
  await openQueue(page, cancelled);
  await expect(page.locator('#sq-list .sq-row')).toHaveCount(3);
  await expect(row(page, 101).locator('.cx-pill')).toHaveText('queued');
  await expect(row(page, 102).locator('.cx-pill')).toHaveText('awaiting approval');
  await expect(row(page, 103).locator('.cx-pill')).toHaveText('published');
  await expect(row(page, 103).locator('a')).toHaveAttribute('href', 'https://x.com/amux/status/42');
  await expect(row(page, 101)).toContainText('Eight agents fixed 23 bugs overnight');
  await expect(row(page, 101)).toContainText('X · amux');
  // Grouped by day: upcoming in time order, then recent.
  const days = await page.locator('#sq-list .sq-day').allTextContents();
  expect(days.length).toBeGreaterThanOrEqual(2);
  const ids = await page.locator('#sq-list .sq-row').evaluateAll((els) => els.map((e) => Number((e as HTMLElement).dataset.id)));
  expect(ids).toEqual([101, 102, 103]);
  // A published row has nothing to cancel; a held one can be cancelled but not moved.
  await expect(row(page, 103).locator('button')).toHaveCount(0);
  await expect(row(page, 102).locator('.sq-reschedule')).toHaveCount(0);
  await expect(row(page, 102).locator('.sq-cancel')).toHaveCount(1);
  // The 30-day summary per account, with its slots.
  const card = page.locator('#sq-summary .sq-acct[data-platform="x"][data-account="amux"]');
  await expect(card).toContainText('1,200');
  await expect(card).toContainText('Slots: 2');
  // Filters are client-side.
  await page.locator('#sq-filters .sq-chip[data-v="held"]').click();
  await expect(page.locator('#sq-list .sq-row')).toHaveCount(1);
  await page.locator('#sq-filters .sq-chip[data-v="all"]').click();

  // Cancel asks first, then calls the endpoint and repaints the row.
  await row(page, 101).locator('.sq-cancel').click();
  await expect(page.locator('#modal-backdrop.open')).toBeVisible();
  await page.locator('#modal-btns .btn.danger').click();
  await expect.poll(() => cancelled).toEqual([101]);
  await expect(row(page, 101).locator('.cx-pill')).toHaveText('cancelled');
  await expect(row(page, 101).locator('.sq-cancel')).toHaveCount(0);
});

test('Social queue on a phone: one row of controls above the list, extras behind the ⋯', async ({ page }) => {
  const vp = page.viewportSize()!;
  test.skip(vp.width > 600, 'phone layout');
  await openQueue(page);
  const bar = (await page.locator('.sq-top').boundingBox())!;
  expect(bar.height, 'the control bar is one row').toBeLessThanOrEqual(64);
  for (const sel of ['#sq-filters .sq-chip', '#sq-refresh', '#sq-more-btn']) {
    for (const el of await page.locator(sel).all()) {
      const b = await el.boundingBox();
      if (!b) continue;
      const mid = b.y + b.height / 2;
      expect(mid, sel + ' sits in the one row').toBeGreaterThanOrEqual(bar.y);
      expect(mid, sel + ' sits in the one row').toBeLessThanOrEqual(bar.y + bar.height);
      expect(b.height, sel + ' is a touch target').toBeGreaterThanOrEqual(44);
    }
  }
  expect(await page.locator('#sq-bar').evaluate((e) => getComputedStyle(e).flexWrap)).toBe('nowrap');
  // Posting slots is behind the ⋯ until it opens.
  await expect(page.locator('#sq-slots-btn')).toBeHidden();
  await page.locator('#sq-more-btn').click();
  await expect(page.locator('#sq-slots-btn')).toBeVisible();
  expect((await page.locator('#sq-slots-btn').boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await page.locator('#sq-more-btn').click();
  await expect(page.locator('#sq-slots-btn')).toBeHidden();
  // The list gets most of the screen, and row buttons are touch targets.
  const list = (await page.locator('#sq-list').boundingBox())!;
  expect(list.height, 'the list is not squeezed').toBeGreaterThan(vp.height * 0.5);
  expect((await row(page, 101).locator('.sq-cancel').boundingBox())!.height).toBeGreaterThanOrEqual(44);
  if (process.env.SQ_SHOT) await page.screenshot({ path: process.env.SQ_SHOT });
});

test('Social queue on desktop: Posting slots sits in the bar', async ({ page }) => {
  test.skip(page.viewportSize()!.width <= 600, 'desktop layout');
  await openQueue(page);
  await expect(page.locator('#sq-slots-btn')).toBeVisible();
  await expect(page.locator('#sq-more-btn')).toBeHidden();
});
