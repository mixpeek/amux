import { test, expect } from './fixtures';

// The browser after Athena's: tabs, one address row, the page, and a panel to
// ask a worker or read its steps. docs/design/browser-tab.md.
const open = () => [
  { session: 'amux', profile: 'work', title: 'Orders', url: 'https://shop.test/orders', worker_active: false, taken_over: false },
  { session: 'seller', profile: 'shop', title: 'Listing editor', url: 'https://sell.test/', worker_active: true, taken_over: false }];

async function stub(page: any, state: any) {
  state.verbs = [];
  await page.route('**/api/browser/control*', (r: any) => {
    const s = new URL(r.request().url()).searchParams.get('session');
    return r.fulfill({ json: { open: state.open, control: { session: s, taken_over: false, worker_active: s === 'seller', refused: 0 } } });
  });
  await page.route('**/api/browser/profiles', (r: any) => r.fulfill({ json: { chrome_profiles: [], profiles: [
    { name: 'work', label: 'Work', registered: true, on_disk: true, domains: [], signed_in_to: ['github.com'] },
    { name: 'gone', label: 'Gone', registered: true, on_disk: false, domains: [], signed_in_to: [] }] } }));
  await page.route('**/api/browser/routing/request', (r: any) => {
    const b = r.request().postDataJSON();
    state.verbs.push(b);
    if (b.verb === 'start') { state.open = [{ session: b.session, profile: b.body.profile || 'work', title: 'Started', url: b.body.url }]; return r.fulfill({ json: { ok: true, url: b.body.url, profile: b.body.profile || 'work', route: { backend: 'amux', profile: 'work' } } }); }
    if (b.body?.action === 'eval' && /elementFromPoint/.test(b.body.script)) return r.fulfill({ json: { ok: true, data: { result: 'button#buy "Buy now"' } } });
    return r.fulfill({ json: { ok: true, running: true, route: { backend: 'amux', profile: 'work' } } });
  });
}
async function live(page: any, state: any) {
  await page.routeWebSocket(/\/api\/browser\/live/, (ws: any) => { state.sockets = (state.sockets || 0) + 1; state.ws = ws; ws.onMessage(() => {}); });
}
async function draw(page: any, state: any) {
  const b = await page.evaluate(() => { const k = document.createElement('canvas'); k.width = 1280; k.height = 800; k.getContext('2d')!.fillRect(0, 0, 1280, 800); return k.toDataURL('image/jpeg').split(',')[1]; });
  state.ws.send(JSON.stringify({ t: 'size', w: 1280, h: 800 }));
  state.ws.send(Buffer.from(b, 'base64'));
  await expect(page.locator('#bw-viewport')).toHaveAttribute('data-live', '');
}
async function go(page: any) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._bwTabs === 'function');
  await page.evaluate(() => (window as any).switchView('browser'));
}

test('with nothing open: profiles to open a page as, and an address that searches', async ({ page }, info) => {
  const state: any = { open: [] };
  await stub(page, state);
  await go(page);
  const start = page.locator('#bw-placeholder');
  await expect(start.locator('.bw-prof')).toHaveText([/Work.*Signed in to github.com/, /New profile/]);
  await expect(start).toContainText('Stay signed in to your sites');
  await page.screenshot({ path: info.outputPath('start.png') });
  await start.getByRole('button', { name: /Work/ }).click();
  await expect(page.locator('#bw-profile')).toHaveValue('work');
  await page.locator('#bw-url').fill('red shoes');
  await page.locator('#bw-url').press('Enter');
  await expect.poll(() => state.verbs.find((v: any) => v.verb === 'start')?.body).toMatchObject({ url: 'https://www.google.com/search?q=red%20shoes', profile: 'work' });
  const url = (t: string) => page.evaluate(x => (window as any)._bwAddressUrl(x), t);
  expect(await url('github.com/x')).toBe('https://github.com/x');
  expect(await url('localhost:3000')).toBe('http://localhost:3000');
  expect(await url('about:blank')).toBe('about:blank');
  expect(await url('javascript:alert(1)')).toContain('google.com/search');
});

test('the picker names the saved profile before the profile list has loaded', async ({ page }) => {
  await page.route('**/api/browser/control*', (r: any) => r.fulfill({ json: { open: [], control: null } }));
  await page.route('**/api/browser/profiles', (r: any) => r.fulfill({ json: { chrome_profiles: [], profiles: [] } }));
  await page.route('**/api/browser/routing/config', (r: any) => r.fulfill({ json: { config: { native_profile: 'late' }, ladder: ['amux', 'cua'], chrome_profiles: [] } }));
  await go(page);
  await expect(page.locator('#bw-profile')).toHaveValue('late');
});

test('an open page is live at once, every open page is a tab, and only your own close', async ({ page }, info) => {
  const phone = info.project.name !== 'desktop';
  const state: any = { open: open() };
  await stub(page, state); await live(page, state);
  await go(page);
  await expect.poll(() => state.sockets, 'no click and no screenshot first').toBe(1);
  await draw(page, state);
  const address = page.locator('#bw-url');
  if (phone) {
    // Room for the site's name; the whole address while it is being edited.
    await expect(address).toHaveValue('shop.test');
    expect(await page.evaluate(() => (0, eval)('_bwAddressText()')), 'the bar still stands for the page').toBe('https://shop.test/orders');
    await address.focus();
    await expect(address).toHaveValue('https://shop.test/orders');
    await address.blur();
    await expect(address).toHaveValue('shop.test');
  } else await expect(address).toHaveValue('https://shop.test/orders');
  if (phone) await expect(page.locator('#bw-watch option')).toHaveCount(2);
  else {
    await expect(page.locator('#bw-tabs [role="tab"]')).toHaveText(['Orders', /seller\s*Listing editor/]);
    await expect(page.locator('#bw-tabs [data-session="seller"] .bw-dot')).toBeVisible();
    await expect(page.locator('#bw-tabs [aria-label="Close Orders"]')).toBeVisible();
    await expect(page.locator('#bw-tabs [aria-label="Close Listing editor"]')).toHaveCount(0);
    await page.locator('#bw-tabs [aria-label="New tab"]').click();
    expect(await page.evaluate(() => (0, eval)('_bwSession'))).toBe('owner-tab-2');
    await expect(page.locator('#bw-url')).toBeFocused();
  }
  const bar = (await page.locator('#bw-bar').boundingBox())!, win = page.viewportSize()!;
  expect(bar.x + bar.width).toBeLessThanOrEqual(win.width + 1);
  expect(bar.height, 'one row').toBeLessThan(60);
  expect((await page.locator('#bw-url').boundingBox())!.width, 'room to read an address').toBeGreaterThan(90);
  const last = (await page.locator('#bw-side-btn').boundingBox())!;
  expect(last.x + last.width, 'the last button is on the screen').toBeLessThanOrEqual(win.width);
  const view = (await page.locator('#bw-viewport').boundingBox())!;
  expect(view.height, 'the page has most of the window').toBeGreaterThan(win.height / 2);
  expect(view.y + view.height, 'and nothing runs off it').toBeLessThanOrEqual(win.height + 1);
});

test('a comment names its element and goes to the worker with the page', async ({ page }, info) => {
  const state: any = { open: open() }, sent: any[] = [];
  await stub(page, state); await live(page, state);
  await page.route('**/api/sessions/seller/send', (r: any) => { sent.push(r.request().postDataJSON()); return r.fulfill({ json: { ok: true } }); });
  await go(page);
  await page.evaluate(() => (window as any)._bwWatch('seller'));
  await expect.poll(() => state.verbs !== undefined && state.sockets).toBeGreaterThan(0);
  await expect.poll(async () => page.evaluate(() => (0, eval)('!!_bwStream && _bwSession'))).toBe('seller');
  await draw(page, state);
  // A phone keeps its row for the address, so Comment is under More there.
  if (info.project.name === 'desktop') await page.locator('#bw-comment-btn').click();
  else {
    await expect(page.locator('#bw-comment-btn')).toBeHidden();
    await page.locator('#bw-more').click();
    await page.getByText('Comment on the page', { exact: true }).click();
  }
  await expect(page.locator('#bw-shell')).toHaveAttribute('data-commenting', '');
  await page.locator('#bw-pins').click({ position: { x: 40, y: 40 } });
  await expect(page.locator('#bw-comments .el')).toHaveText('button#buy "Buy now"');
  await page.locator('#bw-comments textarea').fill('Make this green');
  await page.locator('#bw-ask-text').fill('Fix the listing');
  await page.screenshot({ path: info.outputPath('ask.png') });
  await page.locator('#bw-ask-send').click();
  await expect.poll(() => sent.length).toBe(1);
  expect(sent[0].text).toContain('Fix the listing');
  expect(sent[0].text).toContain('https://sell.test/');
  expect(sent[0].text).toContain('1. On button#buy "Buy now": Make this green');
  await expect(page.locator('#bw-ask-log')).toContainText(/(Sent to|On its way to) seller/);
  await expect(page.locator('#bw-comments li')).toHaveCount(0);
});

test('a worker has the same browser in its own tab, with its steps, and gives it back', async ({ page }) => {
  const state: any = { open: [open()[0]] };
  await stub(page, state); await live(page, state);
  await page.route('**/api/browser/trace*', (r: any) => r.fulfill({ json: { measured: true, n_considered: 1, rows: [{ id: 1, ts: Date.now() / 1000 - 60, event: 'browser.action', data: { action: 'click', url: 'https://sell.test/', target: { kind: 'selector' }, http_success: true } }] } }));
  await go(page);
  await expect(page.locator('#browser-view > #bw-shell')).toBeVisible();
  // The panel's two hooks, without a running worker to open.
  await page.evaluate(() => { (0, eval)("peekSession='seller';_peekTab='browser'"); document.getElementById('peek-browser-panel')!.classList.add('active'); (window as any)._peekBrowserStart(); });
  expect(await page.evaluate(() => [document.getElementById('bw-shell')!.parentElement!.id, (0, eval)('_bwSession')])).toEqual(['peek-browser-panel', 'seller']);
  await expect.poll(() => page.locator('#bw-placeholder').textContent()).toContain('seller has no page open');
  await page.evaluate(() => (window as any)._bwSide('steps'));
  await expect.poll(() => page.locator('#peek-browser-list').textContent()).toContain('click');
  await page.evaluate(() => { (window as any)._peekBrowserStop(); (0, eval)("peekSession=null;_peekTab='terminal'"); });
  expect(await page.evaluate(() => [document.getElementById('bw-shell')!.parentElement!.id, (0, eval)('_bwSession')])).toEqual(['browser-view', 'amux']);
});
