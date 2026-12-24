// The Social scheduler (app.js _sqRender; api/social_publish.rs,
// api/social_slots.rs). Owner, 2026-12-23: a calendar of post cards by day,
// with sections (Schedule, Needs review, History, Analytics) and channels on
// the side. These pin: cards land in their day's column with network, account,
// caption, time and the worker that queued them; a held post is decided from
// its card; the card's ⋯ cancels after a confirmation; channels and sections
// filter; New post always queues (never publishes straight out); and on a
// phone the controls stay ONE row above a week strip, with touch targets.
// The API is mocked so the rows are fixed; tests/social_api.rs covers the
// endpoints themselves.
import { test, expect, Page } from './fixtures';

const at = (dayOffset: number, h: number, m = 0) => {
  const d = new Date(); d.setHours(0, 0, 0, 0); d.setDate(d.getDate() + dayOffset); d.setHours(h, m, 0, 0);
  return Math.floor(d.getTime() / 1000);
};
const QUEUE = [
  { id: 101, group_id: 'g1', platform: 'x', account: 'amux', caption: 'Eight agents fixed 23 bugs overnight', title: null,
    scheduled_at: at(0, 23, 30), status: 'queued', attempts: 0, url: '', post_id: '', error: null, session: 'amux-gtm', file: '' },
  { id: 102, group_id: 'g1', platform: 'linkedin', account: 'mixpeek', caption: 'A worker wants to post this', title: null,
    scheduled_at: at(1, 10), status: 'held', attempts: 0, url: '', post_id: '', error: null, session: 'social-media', file: '' },
  { id: 103, group_id: 'g0', platform: 'x', account: 'amux', caption: 'Yesterday we shipped slots', title: null,
    scheduled_at: at(-1, 12), status: 'posted', attempts: 1, url: 'https://x.com/amux/status/42', post_id: '42', error: null, session: '', file: '' },
  { id: 104, group_id: 'g2', platform: 'instagram', account: 'amux', caption: 'A reel for Friday', title: null,
    scheduled_at: at(1, 9), status: 'queued', attempts: 0, url: '', post_id: '', error: null, session: 'short-form-videos', file: '' },
];
const ANALYTICS = {
  measured: true, n_considered: 1, days: 30,
  accounts: [{ platform: 'x', account: 'amux', posts: 1, measured_posts: 1,
    totals: { impressions: 1200, likes: 31, comments: 4, shares: 6, saves: null } }],
  posts: [],
};
const SLOTS = { measured: true, n_considered: 1, slots: [{ platform: 'x', account: 'amux', times: ['mon 09:00', 'tue 09:00'], tz: '', next_free: at(1, 9), next_free_local: 'Tue 09:00' }] };
const PLATFORMS = { platforms: ['x', 'linkedin', 'instagram', 'youtube'].map((p) => ({ platform: p, status: 'built', account: '' })) };

type Hooks = { cancelled?: number[]; approved?: number[]; created?: unknown[]; edited?: { id: number; body: any }[]; files?: Record<number, string> };

// A stub is registered only for the test that hits it (fixtures.ts fails an
// unhit stub).
async function openSocial(page: Page, hooks: Hooks = {}) {
  const queue = structuredClone(QUEUE);
  for (const [id, f] of Object.entries(hooks.files || {})) queue.find((r) => r.id === Number(id))!.file = f;
  if (hooks.edited) {
    await page.route(/\/api\/social\/queue\/\d+\/edit$/, async (route) => {
      const id = Number(route.request().url().match(/queue\/(\d+)\/edit/)![1]);
      const body = route.request().postDataJSON();
      hooks.edited!.push({ id, body });
      const row = queue.find((r) => r.id === id)!;
      Object.assign(row, { caption: body.caption, file: body.file });
      await route.fulfill({ json: { ok: true, row } });
    });
  }
  if (hooks.files) {
    // The card's still comes from the file viewer's preview endpoint; a 1x1 PNG stands in.
    const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64');
    await page.route(/\/api\/file\/preview-image\?/, (route) => route.fulfill({ body: png, contentType: 'image/png' }));
  }
  if (hooks.cancelled) {
    await page.route(/\/api\/social\/queue\/\d+\/cancel$/, async (route) => {
      const id = Number(route.request().url().match(/queue\/(\d+)\/cancel/)![1]);
      hooks.cancelled!.push(id);
      const row = queue.find((r) => r.id === id)!;
      row.status = 'cancelled';
      await route.fulfill({ json: { ok: true, row } });
    });
  }
  if (hooks.approved) {
    await page.route(/\/api\/social\/queue\/\d+\/approve$/, async (route) => {
      const id = Number(route.request().url().match(/queue\/(\d+)\/approve/)![1]);
      hooks.approved!.push(id);
      queue.find((r) => r.id === id)!.status = 'queued';
      await route.fulfill({ json: { ok: true } });
    });
  }
  if (hooks.created) {
    await page.route(/\/api\/social\/posts$/, async (route) => {
      hooks.created!.push(route.request().postDataJSON());
      await route.fulfill({ json: { ok: true, queued: [] } });
    });
  }
  await page.route(/\/api\/social\/queue\?/, (route) => route.fulfill({ json: { measured: true, n_considered: queue.length, queue } }));
  await page.route(/\/api\/social\/analytics\?/, (route) => route.fulfill({ json: ANALYTICS }));
  await page.route(/\/api\/social\/slots$/, (route) => route.fulfill({ json: SLOTS }));
  await page.route(/\/api\/social$/, (route) => route.fulfill({ json: PLATFORMS }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof switchView === 'function' && typeof _sqLoad === 'function'");
  await page.evaluate("switchView('social')");
  await expect(page.locator('#sq-list .sq-card').first()).toBeVisible();
}

const card = (page: Page, id: number) => page.locator(`#sq-list .sq-card[data-id="${id}"]`);
const desktop = (page: Page) => page.viewportSize()!.width > 700;

test('Social scheduler: cards by day, held posts decided on the card, ⋯ cancels, sections and channels filter', async ({ page }) => {
  test.skip(!desktop(page), 'desktop layout');
  const cancelled: number[] = [], approved: number[] = [];
  await openSocial(page, { cancelled, approved });
  // Day columns, today first; each card sits in its own day.
  const cols = page.locator('#sq-list .sq-cal .sq-col');
  expect(await cols.count()).toBeGreaterThanOrEqual(2);
  await expect(cols.nth(0)).toHaveClass(/today/);
  await expect(cols.nth(0).locator('.sq-card[data-id="101"]')).toHaveCount(1);
  await expect(cols.nth(1).locator('.sq-card')).toHaveCount(2);
  // Within a day, by time: 104 (9:00) before 102 (10:00).
  expect(await cols.nth(1).locator('.sq-card').evaluateAll((els) => els.map((e) => Number((e as HTMLElement).dataset.id)))).toEqual([104, 102]);
  // A published post from yesterday is not on a calendar that starts today.
  await expect(card(page, 103)).toHaveCount(0);
  await expect(card(page, 101)).toContainText('Eight agents fixed 23 bugs overnight');
  await expect(card(page, 101).locator('.sq-acct-n')).toHaveText('amux');
  await expect(card(page, 101).locator('.sq-logo')).toHaveCount(1);
  await expect(card(page, 101).locator('.sq-by')).toHaveAttribute('title', 'Queued by amux-gtm');
  await expect(card(page, 102).locator('.cx-pill')).toHaveText('awaiting approval');

  // Needs review shows the count and only held posts; approving asks first.
  await expect(page.locator('#sq-sections .sq-nav[data-v="review"] .sq-badge')).toHaveText('1');
  await page.locator('#sq-sections .sq-nav[data-v="review"]').click();
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  await card(page, 102).locator('.sq-approve').click();
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => approved).toEqual([102]);
  await expect(page.locator('#sq-list .sq-empty')).toContainText('Nothing waits for your approval');

  // History holds the published post with its link.
  await page.locator('#sq-sections .sq-nav[data-v="history"]').click();
  await expect(card(page, 103).locator('a.sq-open')).toHaveAttribute('href', 'https://x.com/amux/status/42');
  await expect(card(page, 101)).toHaveCount(0);

  // Analytics: 30 days per account, with its slots.
  await page.locator('#sq-sections .sq-nav[data-v="analytics"]').click();
  const acct = page.locator('#sq-summary .sq-acct[data-platform="x"][data-account="amux"]');
  await expect(acct).toContainText('1,200');
  await expect(acct).toContainText('Slots: 2');

  // A channel narrows the calendar.
  await page.locator('#sq-sections .sq-nav[data-v="schedule"]').click();
  await page.locator('#sq-channels .sq-nav[data-v="instagram"]').click();
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  await expect(card(page, 104)).toHaveCount(1);
  await page.locator('#sq-channels .sq-nav[data-v="all"]').click();

  // The ⋯ on a card: Cancel asks, then calls the endpoint and the card leaves the calendar.
  await card(page, 101).locator('.sq-card-more').click();
  await page.locator('#sq-menu .btn', { hasText: 'Cancel post' }).click();
  await expect(page.locator('#modal-backdrop.open')).toBeVisible();
  await page.locator('#modal-btns .btn.danger').click();
  await expect.poll(() => cancelled).toEqual([101]);
  await expect(card(page, 101)).toHaveCount(0);
});

test('Social scheduler: New post queues for the chosen time on the chosen networks', async ({ page }) => {
  const created: any[] = [];
  await openSocial(page, { created });
  if (desktop(page)) await page.locator('#sq-list .sq-col').nth(1).locator('.sq-add').click();
  else await page.locator('#sq-new-btn').click();
  await expect(page.locator('#modal-backdrop.open')).toBeVisible();
  await page.locator('.sq-net', { hasText: 'LinkedIn' }).click();
  await page.locator('.sq-net', { hasText: 'X' }).first().click();
  await page.locator('#sq-new-cap').fill('Agents shipped a scheduler');
  const w = new Date(at(2, 14) * 1000), p2 = (n: number) => String(n).padStart(2, '0');
  await page.locator('#sq-new-when').fill(`${w.getFullYear()}-${p2(w.getMonth() + 1)}-${p2(w.getDate())}T14:00`);
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => created.length).toBe(1);
  expect(created[0].platforms.sort()).toEqual(['linkedin', 'x']);
  expect(created[0].caption).toBe('Agents shipped a scheduler');
  // Always through the queue: a time, never "publish now".
  expect(created[0].scheduled_at).toBe(at(2, 14));
});

test('Social scheduler on a phone: one row of controls, a week strip, extras behind the ⋯', async ({ page }) => {
  const vp = page.viewportSize()!;
  test.skip(vp.width > 700, 'phone layout');
  await openSocial(page);
  const bar = (await page.locator('.sq-top').boundingBox())!;
  expect(bar.height, 'the control bar is one row').toBeLessThanOrEqual(64);
  for (const sel of ['#sq-sec-pick', '#sq-ch-pick', '#sq-refresh', '#sq-more-btn', '#sq-new-btn']) {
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
  // Every control in the row is on screen, none scrolled or clipped off the right.
  for (const sel of ['#sq-sec-pick', '#sq-ch-pick', '#sq-more-btn', '#sq-new-btn']) {
    const b = (await page.locator(sel).boundingBox())!;
    expect(b.x + b.width, sel + ' is on screen').toBeLessThanOrEqual(vp.width);
  }
  await expect(page.locator('.sq-side')).toBeHidden();
  // The selects are wide enough to read.
  // Each select's chosen label fits inside it, arrow included.
  for (const sel of ['#sq-sec-pick', '#sq-ch-pick']) {
    const fit = await page.locator(sel).evaluate((e) => {
      const el = e as HTMLSelectElement, cs = getComputedStyle(el);
      const ctx = document.createElement('canvas').getContext('2d')!;
      ctx.font = cs.fontWeight + ' ' + cs.fontSize + ' ' + cs.fontFamily;
      const text = ctx.measureText(el.options[el.selectedIndex].text).width;
      return { text, room: el.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight) };
    });
    expect(fit.text, sel + ' label fits').toBeLessThanOrEqual(fit.room);
  }
  for (const el of await page.locator('.sq-dayhead .sq-ic, .sq-dayhead .sq-add').all()) expect((await el.boundingBox())!.height, 'day header buttons are touch targets').toBeGreaterThanOrEqual(44);
  // The week strip: today is picked and shows today's post; tomorrow shows its two.
  await expect(page.locator('#sq-week .sq-wday')).toHaveCount(7);
  await expect(page.locator('#sq-week .sq-wday.on')).toHaveClass(/today/);
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  const t1 = new Date(); t1.setHours(0, 0, 0, 0); t1.setDate(t1.getDate() + 1);
  const tomorrow = page.locator(`#sq-week .sq-wday[data-t="${t1.getTime()}"]`);
  // Today is the week's last day: tomorrow is in next week's strip.
  if (!(await tomorrow.count())) await page.locator('.sq-dayhead .btn[aria-label="Later days"]').click();
  await tomorrow.click();
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(2);
  // The section select reaches review.
  await page.locator('#sq-sec-pick').selectOption('review');
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  expect((await card(page, 102).locator('.sq-approve').boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await page.locator('#sq-sec-pick').selectOption('schedule');
  // Posting slots is behind the ⋯ until it opens.
  await expect(page.locator('#sq-slots-btn')).toBeHidden();
  await page.locator('#sq-more-btn').click();
  await expect(page.locator('#sq-slots-btn')).toBeVisible();
  await page.locator('#sq-more-btn').click();
  await expect(page.locator('#sq-slots-btn')).toBeHidden();
  const list = (await page.locator('#sq-list').boundingBox())!;
  expect(list.height, 'the list is not squeezed').toBeGreaterThan(vp.height * 0.5);
  if (process.env.SQ_SHOT) await page.screenshot({ path: process.env.SQ_SHOT });
});

test('Social scheduler on desktop: sections and channels on the side, Posting slots in the bar', async ({ page }) => {
  test.skip(!desktop(page), 'desktop layout');
  await openSocial(page);
  await expect(page.locator('.sq-side')).toBeVisible();
  await expect(page.locator('#sq-slots-btn')).toBeVisible();
  await expect(page.locator('#sq-more-btn')).toBeHidden();
  await expect(page.locator('#sq-range')).not.toBeEmpty();
  // Next moves the calendar forward by a page of days.
  const first = await page.locator('#sq-list .sq-col').first().getAttribute('data-day');
  await page.locator('#sq-datenav .btn[aria-label="Later days"]').click();
  await expect(page.locator('#sq-list .sq-col').first()).not.toHaveAttribute('data-day', first!);
  await page.locator('.sq-today').click();
  await expect(page.locator('#sq-list .sq-col').first()).toHaveAttribute('data-day', first!);
  if (process.env.SQ_SHOT) await page.screenshot({ path: process.env.SQ_SHOT.replace('.png', '-desk.png') });
});

// Owner, 2026-12-24: "Each of these should be clickable to view", "I should be
// able to edit them too and make sure the previews work". A video card shows a
// still from /api/file/preview-image (the Mac app's WebKit drew no frame from a
// preload=metadata <video>, so every card was grey); clicking the card opens the
// post, and a queued post saves through POST /api/social/queue/<id>/edit.
test('Social card: a video shows a still, the card opens the post, and a queued post edits in place', async ({ page }) => {
  const edited: { id: number; body: any }[] = [];
  await openSocial(page, { edited, files: { 101: '/tmp/clip.mp4' } });
  const still = card(page, 101).locator('.sq-media.sq-vid img');
  await expect(still).toHaveAttribute('src', /\/api\/file\/preview-image\?path=%2Ftmp%2Fclip\.mp4/);
  await expect.poll(() => still.evaluate((i) => (i as HTMLImageElement).naturalWidth)).toBeGreaterThan(0);
  await expect(card(page, 101).locator('video')).toHaveCount(0);
  // Clicking the caption opens the post with a playable video and its words.
  await card(page, 101).locator('.sq-cap').click();
  const modal = page.locator('#modal-backdrop.open');
  await expect(modal.locator('video.sq-view-media')).toHaveAttribute('src', /\/api\/file\/raw\?path=%2Ftmp%2Fclip\.mp4/);
  await expect(modal.locator('#sq-ed-cap')).toHaveValue('Eight agents fixed 23 bugs overnight');
  await modal.locator('#sq-ed-cap').fill('Eight agents fixed 24 bugs overnight');
  await modal.getByRole('button', { name: 'Save' }).click();
  await expect.poll(() => edited.length).toBe(1);
  expect(edited[0]).toEqual({ id: 101, body: { caption: 'Eight agents fixed 24 bugs overnight', file: '/tmp/clip.mp4' } });
  await expect(card(page, 101).locator('.sq-cap')).toHaveText('Eight agents fixed 24 bugs overnight');
  // The keyboard opens it too.
  await card(page, 101).focus();
  await page.keyboard.press('Enter');
  await expect(modal.locator('#sq-ed-cap')).toBeVisible();
  await modal.getByRole('button', { name: 'Cancel' }).click();
});

test('Social card: a held post opens read-only, since its approval shows the words as written', async ({ page }) => {
  test.skip(!desktop(page), 'the held post sits in tomorrow\'s column, which a phone shows after picking the day');
  await openSocial(page);
  await card(page, 102).locator('.sq-cap').click();
  const modal = page.locator('#modal-backdrop.open');
  await expect(modal.locator('.sq-view-cap')).toHaveText('A worker wants to post this');
  await expect(modal.locator('#sq-ed-cap')).toHaveCount(0);
  await expect(modal).toContainText('Awaiting your approval');
  await modal.getByRole('button', { name: 'Close' }).click();
});

// Owner, 2026-12-24: "Make sure that the social scheduler in amux has Instagram
// Reels as well." Reels were going out and the tab never said the word.
test('Social scheduler: an Instagram video is offered and shown as a Reel or a Trial Reel', async ({ page }) => {
  const created: any[] = [];
  await openSocial(page, { created });
  const formats = await page.evaluate(() => {
    const f = (window as any)._sqFormat;
    const ig = (x: object) => f({ platform: 'instagram', ...x });
    return [ig({ file: '/m/a.mp4' }), ig({ file: '/m/a.MOV', trial: 'MANUAL' }), ig({ file: '/m/a.jpg' }), ig({ file: '/m/a.mp4', files: 3 }), f({ platform: 'x', file: '/m/a.mp4' })];
  });
  expect(formats).toEqual(['Reel', 'Trial Reel', 'Image', 'Carousel', '']);
  await page.evaluate(() => { const w = window as any; const c = w._sqCardHtml({ id: 9, platform: 'instagram', account: 'mixpeek', caption: 'c', scheduled_at: 1, status: 'queued', file: '/m/a.mp4' }); const d = document.createElement('div'); d.id = 'one'; d.innerHTML = c; document.body.append(d); });
  await expect(page.locator('#one .sq-fmt')).toHaveText('Reel');

  await page.evaluate('void _sqNew()');   // it settles when the form closes
  await expect(page.locator('#modal-backdrop.open')).toBeVisible();
  const reel = page.locator('#sq-new-reel');
  await expect(reel, 'only while Instagram is picked').toBeHidden();
  await page.locator('.sq-net', { hasText: 'Instagram' }).click();
  await expect(reel).toBeVisible();
  await expect(reel.locator('option:checked')).toHaveText('Reel');
  const box = (await reel.boundingBox())!;
  expect(box.x + box.width, 'it fits the screen').toBeLessThanOrEqual(page.viewportSize()!.width);
  await page.locator('#sq-new-cap').fill('A trial reel');
  await page.locator('#sq-new-path').fill('/Users/me/clip.mp4');
  await reel.selectOption('MANUAL');
  await page.locator('#sq-new-slot').check();
  if (process.env.SQ_REEL_SHOT) await page.screenshot({ path: process.env.SQ_REEL_SHOT + test.info().project.name + '.png' });
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => created.length).toBe(1);
  expect(created[0]).toMatchObject({ platforms: ['instagram'], trial: 'MANUAL', file: '/Users/me/clip.mp4', scheduled_at: 'next' });

  // Text alone is refused here, before anything is queued.
  await page.evaluate('void _sqNew()');   // it settles when the form closes
  await page.locator('.sq-net', { hasText: 'Instagram' }).click();
  await page.locator('#sq-new-cap').fill('words only');
  await page.locator('#modal-btns .btn.primary').click();
  await expect(page.getByText('Instagram needs a video (mp4 or mov) or a JPEG')).toBeVisible();
  expect(created.length).toBe(1);
});
