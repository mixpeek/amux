// The Social scheduler (app.js _sqRender; api/social_publish.rs,
// api/social_slots.rs). Owner, 2026-12-23: a calendar of post cards by day,
// with sections (Schedule, Needs review, History, Analytics) and channels on
// the side. These pin: cards land in their day's column with network, account,
// caption, time and the worker responsible for them; a held post is decided from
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

const signed = at(0, 0, 5);
const ACCOUNTS = { measured: true, n_considered: 3, n_checked: 2, accounts: [
  { platform: 'threads', account: 'acme', handle: 'acmehq', profile: 'acme-th', connector: '', page: '', sources: ['Social tab'], added: true,
    signin: { state: 'signed_out', measured: true, checked_at: signed, seen: 'other', detail: 'signed in as @other, not @acmehq' } },
  { platform: 'tiktok', account: 'mixpeek', handle: 'mixpeek', profile: 'ethan', connector: '', page: '', sources: ['built in'], added: false,
    signin: { state: 'unchecked', measured: false, detail: 'never checked' } },
  { platform: 'x', account: 'amux', handle: 'amuxhq', profile: 'amux-x', connector: '', page: '', sources: ['built in'], added: false,
    signin: { state: 'signed_in', measured: true, checked_at: signed, seen: 'amuxhq', detail: 'signed in as @amuxhq' } },
] };

type Hooks = { cancelled?: number[]; approved?: number[]; created?: unknown[] };

// A stub is registered only for the test that hits it (fixtures.ts fails an
// unhit stub).
async function openSocial(page: Page, hooks: Hooks = {}) {
  const queue = structuredClone(QUEUE);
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
  await page.route(/\/api\/social\/accounts$/, (route) => route.request().method() === 'GET' ? route.fulfill({ json: ACCOUNTS }) : route.fallback());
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
  await expect(card(page, 101).locator('.sq-by')).toHaveAttribute('title', 'Responsible: amux-gtm');
  await expect(card(page, 101).locator('.sq-by')).toHaveText('amux-gtm');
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
  // Every control in the bar is whole, none scrolled off its end.
  expect(await page.locator('#sq-bar').evaluate((e) => e.scrollWidth - e.clientWidth), 'the bar is not cut').toBeLessThanOrEqual(0);
  // Next moves the calendar forward by a page of days.
  const first = await page.locator('#sq-list .sq-col').first().getAttribute('data-day');
  await page.locator('#sq-datenav .btn[aria-label="Later days"]').click();
  await expect(page.locator('#sq-list .sq-col').first()).not.toHaveAttribute('data-day', first!);
  await page.locator('.sq-today').click();
  await expect(page.locator('#sq-list .sq-col').first()).toHaveAttribute('data-day', first!);
  if (process.env.SQ_SHOT) await page.screenshot({ path: process.env.SQ_SHOT.replace('.png', '-desk.png') });
});

const section = async (page: Page, v: string) => {
  if (desktop(page)) await page.locator(`#sq-sections .sq-nav[data-v="${v}"]`).click();
  else await page.locator('#sq-sec-pick').selectOption(v);
};
const more = async (page: Page) => { if (!desktop(page)) await page.locator('#sq-more-btn').click(); };
const acct = (page: Page, p: string, a: string) => page.locator(`#sq-accounts .sq-acct[data-platform="${p}"][data-account="${a}"]`);
// A phone sheet fades in from 40% over 0.18 s: a picture taken sooner shows the
// page through the form.
const settled = (page: Page) => page.locator('#modal-backdrop .modal-box').evaluate(async (b) => { await Promise.all(b.getAnimations().map((a) => a.finished)); });
const fits = async (page: Page, sel: string) => {
  for (const el of await page.locator(sel).all()) {
    expect(await el.evaluate((b) => b.scrollWidth - b.clientWidth), 'its words fit: ' + await el.textContent()).toBeLessThanOrEqual(0);
    if (!desktop(page)) expect((await el.boundingBox())!.height, 'touch target: ' + await el.textContent()).toBeGreaterThanOrEqual(44);
  }
};

test('Accounts: sign-in state per account, Check, and adding one', async ({ page }) => {
  const added: any[] = [], checks: any[] = [];
  await page.route(/\/api\/social\/accounts$/, async (route) => {
    const b = route.request().postDataJSON();
    added.push(b);
    if (!b.profile) return route.fulfill({ status: 400, json: { ok: false, error: 'pick a profile' } });
    return route.fulfill({ status: 201, json: { ok: true } });
  });
  await page.route(/\/api\/browser\/profiles/, (route) => route.fulfill({ json: { profiles: [{ name: 'acme-x' }, { name: 'ethan' }] } }));
  await page.route(/\/api\/social\/accounts\/check$/, (route) => { checks.push(route.request().postDataJSON()); return route.fulfill({ json: { ok: true, signin: { state: 'signed_in', detail: 'signed in as @mixpeek' } } }); });
  await openSocial(page);
  // One account is signed out, and the side list says so before it is opened.
  if (desktop(page)) await expect(page.locator('#sq-sections .sq-nav[data-v="accounts"] .sq-badge')).toHaveText('1');
  await section(page, 'accounts');
  await expect(acct(page, 'x', 'amux').locator('.cx-pill')).toHaveText('signed in');
  await expect(acct(page, 'threads', 'acme').locator('.cx-pill')).toHaveText('signed out');
  await expect(acct(page, 'threads', 'acme')).toContainText('signed in as @other, not @acmehq');
  await expect(acct(page, 'tiktok', 'mixpeek').locator('.cx-pill')).toHaveText('not checked');
  // Only an account added here can be removed here.
  await expect(acct(page, 'threads', 'acme').locator('.sq-acct-remove')).toHaveCount(1);
  await expect(acct(page, 'x', 'amux').locator('.sq-acct-remove')).toHaveCount(0);
  await fits(page, '#sq-accounts .btn');
  if (process.env.SQ_SHOT_ACCT) await page.screenshot({ path: process.env.SQ_SHOT_ACCT });
  await acct(page, 'tiktok', 'mixpeek').locator('.sq-check').click();
  await expect.poll(() => checks).toEqual([{ platform: 'tiktok', account: 'mixpeek' }]);

  await page.locator('#sq-acct-add').click();
  // The fields follow the network.
  await page.locator('#sq-ac-platform').selectOption('linkedin');
  await expect(page.locator('#sq-ac-page')).toBeVisible();
  await expect(page.locator('#sq-ac-profile')).toBeHidden();
  await page.locator('#sq-ac-platform').selectOption('x');
  await expect(page.locator('#sq-ac-page')).toBeHidden();
  await page.locator('#sq-ac-account').fill('acme');
  await page.locator('#sq-ac-handle').fill('@acme');
  await settled(page);
  if (process.env.SQ_SHOT_ADD) await page.screenshot({ path: process.env.SQ_SHOT_ADD });
  await page.locator('#modal-btns .btn.primary').click();
  // A refusal keeps what was typed.
  await expect(page.locator('.sq-form-err')).toContainText('pick a profile');
  await expect(page.locator('#sq-ac-account')).toHaveValue('acme');
  await page.locator('#sq-ac-profile').selectOption('acme-x');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => added.length).toBe(2);
  expect(added[1]).toEqual({ platform: 'x', account: 'acme', handle: '@acme', profile: 'acme-x' });
  await expect(page.locator('#modal-backdrop.open')).toHaveCount(0);
});

test('An account list that did not load says so', async ({ page }) => {
  await openSocial(page);
  await page.route(/\/api\/social\/accounts$/, (route) => route.fulfill({ status: 404, json: { error: 'not found' } }));
  await page.evaluate('_sqLoad()');
  await expect(page.locator('#sq-note')).toContainText('Could not load accounts');
  await section(page, 'accounts');
  await expect(page.locator('#sq-list')).toContainText('The account list did not load');
  await expect(page.locator('#sq-list .sq-acct')).toHaveCount(0);
});

test('Responsible worker: on each card, filtered by, reassigned, and named on a new post', async ({ page }) => {
  const assigned: any[] = [], created: any[] = [];
  await page.route(/\/api\/social\/queue\/101\/assign$/, (route) => { assigned.push(route.request().postDataJSON()); return route.fulfill({ json: { ok: true } }); });
  await openSocial(page, { created });
  // The list is set in the same step as the click: a live update replaces it.
  const clickWithWorkers = (sel: string, text: string) => page.evaluate(([css, t]) => {
    (0, eval)("sessions = [{ name: 'amux-gtm' }, { name: 'amux-social-media' }]");
    [...document.querySelectorAll<HTMLElement>(css)].find((b) => (b.textContent || '').includes(t))!.click();
  }, [sel, text]);
  await expect(card(page, 101).locator('.sq-by')).toHaveText('amux-gtm');
  await expect(card(page, 101).locator('.sq-by span')).toBeVisible();
  if (process.env.SQ_SHOT_CARD) await page.screenshot({ path: process.env.SQ_SHOT_CARD });
  // The ⋯ on a card reassigns it.
  await card(page, 101).locator('.sq-card-more').click();
  await expect(page.locator('#sq-menu .btn', { hasText: 'Responsible worker' })).toBeVisible();
  await clickWithWorkers('#sq-menu .btn', 'Responsible worker');
  await page.locator('#sq-assign-to').selectOption('amux-social-media');
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => assigned).toEqual([{ session: 'amux-social-media' }]);
  // A post nobody answers for says so.
  await section(page, 'history');
  await expect(card(page, 103).locator('.sq-by')).toHaveText('nobody');
  // The filter narrows the posts, and on a phone the ⋯ shows that it is on.
  await section(page, 'review');
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  await more(page);
  const filter = page.locator(desktop(page) ? '#sq-worker' : '#sq-worker-more');
  if (!desktop(page)) expect((await filter.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await filter.selectOption('amux-gtm');
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(0);
  await expect(page.locator('#social-view')).toHaveAttribute('data-worker', 'amux-gtm');
  await more(page);
  await filter.selectOption('');
  await expect(page.locator('#sq-list .sq-card')).toHaveCount(1);
  // New post names one.
  await section(page, 'schedule');
  await expect(page.locator('#sq-new-btn')).toBeVisible();
  await clickWithWorkers('#sq-new-btn', '');
  await page.locator('.sq-net', { hasText: 'LinkedIn' }).click();
  await page.locator('#sq-new-cap').fill('Hello');
  await page.locator('#sq-new-worker').selectOption('amux-social-media');
  await settled(page);
  if (process.env.SQ_SHOT_NEW) { await page.locator('#sq-new-worker').scrollIntoViewIfNeeded(); await page.screenshot({ path: process.env.SQ_SHOT_NEW }); }
  await page.locator('#modal-btns .btn.primary').click();
  await expect.poll(() => created.length).toBe(1);
  expect(created[0].responsible).toBe('amux-social-media');
});

test('New post on a phone: an opaque sheet, whole form in reach with the keyboard open', async ({ page }) => {
  test.skip(desktop(page), 'phone layout');
  await openSocial(page);
  await page.locator('#sq-new-btn').click();
  await settled(page);
  const box = page.locator('#modal-backdrop .modal-box');
  const look = await box.evaluate((b) => { const c = getComputedStyle(b); return { opacity: c.opacity, bg: c.backgroundColor }; });
  expect(look.opacity).toBe('1');
  expect(look.bg, 'a solid colour').toMatch(/^rgb\(/);
  // An iPhone keyboard shrinks only the visual viewport; the page stays tall.
  await page.locator('#sq-new-cap').focus();
  await page.evaluate(() => {
    const vv = window.visualViewport!;
    Object.defineProperty(vv, 'height', { configurable: true, get: () => 380 });
    vv.dispatchEvent(new Event('resize'));
  });
  await expect.poll(async () => { const r = (await box.boundingBox())!; return r.y + r.height; }).toBeLessThanOrEqual(380);
  const inReach = (sel: string) => page.locator(sel).evaluate((el) => {
    const r = el.getBoundingClientRect(), hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
    return r.top >= 0 && r.bottom <= 380 && !!hit && el.contains(hit);
  });
  await box.evaluate((b) => { b.scrollTop = 0; });
  expect(await inReach('.sq-nets legend'), 'the first label').toBe(true);
  await box.evaluate((b) => { b.scrollTop = b.scrollHeight; });
  expect(await inReach('#modal-btns .btn.primary'), 'Schedule').toBe(true);
  expect(await inReach('#modal-btns .btn:not(.primary)'), 'Cancel').toBe(true);
});
