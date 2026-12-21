// Follow and Take Over on the worker's Computer tab (research/athena-vs-amux-
// 2026-12-20.md item 14): the same two switches the Mac app's preview panel
// has, kept on the server (POST /api/computer/mac/control). The switches are
// one per server, so the spec that flips them runs in the desktop project
// only; the phone check renders a stubbed status and changes nothing.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

let NAME = '';

async function seedWorker(page: Page, request: any, project: string) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}`, 'Content-Type': 'application/json' };
  NAME = `cto-${project}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-');
  expect((await request.post('/api/sessions', { headers: auth, data: { name: NAME, dir: '/tmp', start: false } })).status()).toBe(201);
  const ui = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  await expect.poll(() => page.evaluate(async (n) => {
    await (window as any).fetchSessions();
    return (0, eval)('sessions').some((x: any) => x.name === n);
  }, NAME), { timeout: 30_000 }).toBe(true);
  return { auth, drop: () => request.post(`/api/sessions/${encodeURIComponent(NAME)}/delete`, { headers: { ...auth, 'X-Amux-UI-Token': ui }, data: {} }) };
}

async function openComputerTab(page: Page) {
  await page.evaluate((n) => { (window as any).openPeek(n); }, NAME);
  const tab = page.locator('#peek-tab-computer');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#peek-computer-panel')).toBeVisible();
}

test('Take over and Hand back from the Computer tab reach the server', async ({ page, request }, info) => {
  test.skip(info.project.name !== 'desktop', 'the switches are one per server; one project flips them');
  const { auth, drop } = await seedWorker(page, request, info.project.name);
  try {
    // The owner took over from the Mac app: the tab shows it, with Hand back.
    const set = await request.post('/api/computer/mac/control', { headers: auth, data: { taken_over: true, by: 'mac' } });
    expect(set.status(), await set.text()).toBe(200);
    await openComputerTab(page);
    const btn = page.locator('#pcu-take-over');
    await expect(btn).toHaveText('Hand back');
    await expect(page.locator('#peek-computer-head .pcu-control')).toContainText('You have the Mac');
    await expect(page.locator('#pcu-follow')).toBeDisabled();
    await btn.click();
    await expect.poll(async () => (await (await request.get('/api/computer/mac/control', { headers: auth })).json()).control.taken_over)
      .toBe(false);
    const ctl = (await (await request.get('/api/computer/mac/control', { headers: auth })).json()).control;
    expect(ctl.changed_by).toBe('dashboard');
  } finally {
    await cleanup('reset the computer-use controls', () => request.post('/api/computer/mac/control', { headers: auth, data: { taken_over: false, follow: false, by: 'e2e' } }), info);
    await cleanup('delete fixture worker', drop, info);
  }
});

test('Follow from the Computer tab is saved on the server', async ({ page, request }, info) => {
  test.skip(info.project.name !== 'desktop', 'the switches are one per server; one project flips them');
  const { auth, drop } = await seedWorker(page, request, info.project.name);
  // The tab offers Follow while the Mac app runs computer use; no Mac app
  // runs under e2e, so the status says it is up. /control stays real.
  await page.route('**/api/computer/mac/status?**', async (route) => {
    const r = await route.fetch();
    const d = await r.json();
    await route.fulfill({ json: { ...d, up: true, permissions: { accessibility: true, screen_recording: true } } });
  });
  try {
    await openComputerTab(page);
    const follow = page.locator('#pcu-follow');
    await expect(follow).toBeEnabled();
    await expect(follow).not.toBeChecked();
    await follow.check();
    await expect.poll(async () => (await (await request.get('/api/computer/mac/control', { headers: auth })).json()).control.follow)
      .toBe(true);
    await expect(page.locator('#pcu-take-over')).toHaveText('Take over');
  } finally {
    await cleanup('reset the computer-use controls', () => request.post('/api/computer/mac/control', { headers: auth, data: { taken_over: false, follow: false, by: 'e2e' } }), info);
    await cleanup('delete fixture worker', drop, info);
  }
});

test('at 375px the controls are one row of 44px targets', async ({ page, request }, info) => {
  await page.setViewportSize({ width: 375, height: 760 });
  const { drop } = await seedWorker(page, request, info.project.name + '-375');
  await page.route('**/api/computer/mac/status?**', async (route) => {
    const r = await route.fetch();
    const d = await r.json();
    await route.fulfill({ json: { ...d, up: true, permissions: { accessibility: true, screen_recording: true }, control: { taken_over: false, follow: false } } });
  });
  try {
    await openComputerTab(page);
    const row = page.locator('#peek-computer-head .pcu-control');
    await expect(row).toBeVisible();
    const box = (await row.boundingBox())!;
    expect(box.height).toBeLessThanOrEqual(56);
    for (const sel of ['#pcu-take-over', '#peek-computer-head .pcu-follow']) {
      const b = (await page.locator(sel).boundingBox())!;
      expect(b.height, sel).toBeGreaterThanOrEqual(44);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
  } finally {
    await cleanup('delete fixture worker', drop, info);
  }
});
