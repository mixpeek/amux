// Live views (docs/design/live-views.md). Owner, 2026-12-08 (MSG-133820), on
// the Outbound tab: "Make it so all screens real time update. For example this
// should update without me refreshing."
//
// REAL PATH, no mocks. Each change is made through the API from outside the
// page, as a worker or another device makes it. The page is never reloaded and
// nothing in it is clicked to refresh: the server publishes the view's key over
// the stream (api/live.rs) and the open view reloads in place. A marker set on
// `window` before the change proves the page was not reloaded, and the
// registry's own counter proves the stream did it rather than a timer.
import type { Page, APIRequestContext } from '@playwright/test';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

const LIVE = 3_000; // "within about 3 s"

async function open(page: Page, request: APIRequestContext) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  await page.waitForFunction("typeof _liveViewOnKey === 'function' && _liveSSE === true", null, { timeout: 20_000 });
  await page.evaluate(() => { (window as any).__liveViewsNoReload = 1; });
  return auth;
}

async function stillTheSamePage(page: Page) {
  expect(await page.evaluate(() => (window as any).__liveViewsNoReload), 'the page was not reloaded').toBe(1);
}

async function refreshed(page: Page, key: string) {
  // A top-level const in app.js, so read by name rather than off `window`.
  return page.evaluate(`_liveViewStats[${JSON.stringify(key)}] || 0`) as Promise<number>;
}

test('Outbound updates live: a held message appears, its approval removes it, an open edit survives', async ({ page, request }, info) => {
  test.setTimeout(90_000);
  const auth = await open(page, request);
  const run = `${info.project.name}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `live-ob-${run}`;
  const asWorker = { ...auth, 'X-Amux-Session': worker };
  const ids: string[] = [];
  const file = async (text: string) => {
    const r = await request.post('/api/outbound', { headers: asWorker, data: {
      // A second message to one person just messaged is refused, so each goes to its own.
      channel: 'x', action: 'dm', to: `@live${ids.length}`, target_url: `https://x.com/messages/compose?recipient_id=${ids.length}`, text, reason: 'live view probe' } });
    expect(r.status(), await r.text()).toBe(202);
    const id = (await r.json()).id as string;
    ids.push(id);
    return id;
  };
  try {
    await page.evaluate("switchView('outbound')");
    await expect(page.locator('#ob-views .ob-view[data-v="needs"]')).toBeVisible();
    const row = (id: string) => page.locator(`#ob-list .ob-row[data-ref="outbound:${id}"]`);
    const before = await refreshed(page, 'outbound outbound');

    // Filed from outside: it shows up in Needs approval on its own.
    const first = await file(`First live message ${run}`);
    await expect(row(first)).toBeVisible({ timeout: LIVE });
    expect(await refreshed(page, 'outbound outbound'), 'the stream refreshed it, not a timer').toBeGreaterThan(before);

    // Approved from outside: it leaves Needs approval on its own.
    const ok = await request.post(`/api/outbound/${first}/approve`, { headers: auth, data: {} });
    expect(ok.status(), await ok.text()).toBe(200);
    await expect(row(first)).toHaveCount(0, { timeout: LIVE });

    // An open item with text in its edit box survives a live refresh.
    const second = await file(`Second live message ${run}`);
    await expect(row(second)).toBeVisible({ timeout: LIVE });
    await row(second).click();
    const detail = page.locator('#ob-detail');
    await detail.locator('.ob-edit-btn').click();
    const mine = `The owner's own words ${run}`;
    await page.locator('#ob-edit-box').fill(mine);
    // Focus in the box: the refresh waits. Then out of the box, it runs, and
    // the open item and the words in the box are still there.
    const third = await file(`Third live message ${run}`);
    await page.waitForTimeout(1_500);
    await expect(page.locator('#ob-edit-box')).toHaveValue(mine);
    await page.locator('#ob-edit-box').evaluate((e: HTMLElement) => e.blur());
    await expect.poll(() => page.evaluate(`((_ob.main.data && _ob.main.data.items) || []).some(i => i.ref === ${JSON.stringify('outbound:' + third)})`),
      { timeout: LIVE + 2_000 }).toBe(true);
    await expect(page.locator('#ob-edit-box')).toHaveValue(mine);
    expect(await page.evaluate('_ob.main.open')).toBe('outbound:' + second);
    await stillTheSamePage(page);
  } finally {
    for (const id of ids) {
      await cleanup('reject a live-view outbound request', () => request.post(`/api/outbound/${id}/reject`, { headers: auth, data: {} }), info);
    }
  }
});

test('Calls updates live: a requested call appears and its decline shows', async ({ page, request }, info) => {
  const auth = await open(page, request);
  const worker = `live-calls-${info.project.name}-${Date.now() % 100000}`;
  let id = '';
  try {
    await page.evaluate("switchView('calls')");
    await expect(page.locator('#calls-list')).toBeVisible();
    const r = await request.post('/api/calls', { headers: { ...auth, 'X-Amux-Session': worker },
      data: { to: '+1 555 010 4242', goal: `Live view probe ${worker}`, context: 'none' } });
    expect(r.status(), await r.text()).toBe(202);
    id = (await r.json()).id;
    const row = page.locator(`#calls-list .calls-row[data-id="${id}"]`);
    await expect(row).toBeVisible({ timeout: LIVE });
    const d = await request.post(`/api/calls/${id}/decline`, { headers: auth });
    expect(d.ok(), await d.text()).toBeTruthy();
    await expect(row.locator('.cx-pill')).toHaveText(/declined/, { timeout: LIVE });
    expect(await refreshed(page, 'calls calls')).toBeGreaterThan(0);
    await stillTheSamePage(page);
  } finally {
    if (id) await cleanup('decline a live-view call', () => request.post(`/api/calls/${id}/decline`, { headers: auth }), info);
  }
});

test('Scheduler updates live: a schedule made elsewhere appears and its delete removes it', async ({ page, request }, info) => {
  const auth = await open(page, request);
  const title = `live-sched-${info.project.name}-${Math.random().toString(36).slice(2, 8)}`;
  let id = '';
  try {
    await page.evaluate("switchView('scheduler')");
    await expect(page.locator('#scheduler-list')).toBeVisible();
    const r = await request.post('/api/schedules', { headers: auth,
      data: { title, command: 'true', schedule_expr: 'daily at 3am', kind: 'shell', enabled: 0 } });
    expect(r.ok(), await r.text()).toBeTruthy();
    id = (await r.json()).id;
    await expect(page.locator('#scheduler-list')).toContainText(title, { timeout: LIVE });
    const del = await request.delete(`/api/schedules/${id}`, { headers: auth });
    expect(del.ok(), await del.text()).toBeTruthy();
    id = '';
    await expect(page.locator('#scheduler-list')).not.toContainText(title, { timeout: LIVE + 2_000 });
    expect(await refreshed(page, 'scheduler schedules')).toBeGreaterThan(0);
    await stillTheSamePage(page);
  } finally {
    if (id) await cleanup('delete a live-view schedule', () => request.delete(`/api/schedules/${id}`, { headers: auth }), info);
  }
});
