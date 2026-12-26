// Managing an HTML app (apps-manage.js, api/page_admin.rs): its API, logs,
// metrics, data, users and settings, the same in the Apps tab and in its
// worker's Apps tab. Every number on the page here comes from a real request.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

const WORKER = 'apps-manage-none';   // runs nothing: no model starts
const HTML = `<!doctype html><html><head><title>Shop desk</title></head><body><h1>Shop</h1><p id="out"></p>
<script>fetch('api/items').then(r => r.json()).then(d => { document.getElementById('out').textContent = 'items: ' + d.count; })
  .catch(e => { document.getElementById('out').textContent = 'blocked: ' + e.message; });</script></body></html>`;
const ROUTES = [
  { method: 'GET', path: '/items', description: 'List items', handler: 'sql', auth_required: false, sql_template: 'SELECT id, name FROM items' },
  { method: 'GET', path: '/items/:id', handler: 'sql', auth_required: false, sql_template: 'SELECT id, name FROM items WHERE id = :id' },
  { method: 'GET', path: '/mine', handler: 'sql', auth_required: false, user_auth: true, sql_template: 'SELECT :user_email AS email' },
];

test('one app is managed from the Apps tab and from its worker', async ({ page, request, browser }, testInfo) => {
  test.setTimeout(120_000);
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `shop-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase();
  const phone = page.viewportSize()!.width < 600;
  const ok = async (r: any) => { expect(r.ok(), `${r.status()} ${await r.text()}`).toBe(true); return r.json(); };
  await ok(await request.post('/api/pages', { headers: auth, data: { name, html: HTML, worker: WORKER,
    seed_sql: "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO items (name) VALUES ('Lamp'), ('Desk');" } }));
  await ok(await request.put(`/api/page-api/${name}/routes`, { headers: auth, data: { routes: ROUTES, rate_limit_rpm: 500 } }));
  const call = (path: string, init: any = {}) => request.fetch(`/pages/${name}/api/${path}`, { headers: auth, ...init });
  const box = page.locator('#apps-detail');
  const tab = async (label: string) => {
    const t = box.getByRole('tab', { name: label, exact: true });
    await t.click();
    await expect(t).toHaveAttribute('aria-selected', 'true');
  };
  const noSideways = async (what: string) =>
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), what).toBe(true);
  const shot = async (what: string) => testInfo.attach(what, { body: await page.screenshot(), contentType: 'image/png' });
  try {
    expect((await ok(await call('items'))).count).toBe(2);
    await ok(await call('items/1'));
    await ok(await call('items/2'));
    expect((await call('mine')).status(), 'a signed-in route refuses a stranger').toBe(401);

    // The list: Pages and APIs, and the card says who can open it.
    await page.goto('/#view=apps');
    const card = page.locator(`#apps-grid .pages-card[data-page="${name}"]`);
    await expect(card).toContainText('Only you');
    await page.locator('#apps-kinds').getByRole('tab', { name: /^APIs/ }).click();
    const row = page.locator(`#apps-apis tr[data-arg="${name}"]`);
    await expect(row).toContainText(WORKER);
    await expect(page.locator('#apps-grid')).toBeHidden();
    await noSideways('APIs list');
    await shot('apis');
    await row.click();
    await expect(box.locator('[data-ax-title]')).toHaveText('Shop desk');
    await expect(box).toContainText('/items/:id');

    // Logs and metrics: the three calls above, two of them one route.
    await tab('Logs');
    await expect(box.locator('tbody tr')).toHaveCount(3);
    await box.locator('tbody tr').first().click();
    await expect(box.locator('.ax-call')).toContainText('answered by SQL');
    await noSideways('logs');
    await shot('logs');
    await tab('Metrics');
    await expect(box.locator('tr', { hasText: 'GET /items/:id' }).locator('td').nth(1)).toHaveText('2');
    await expect(box.locator('.ax-chart')).toBeVisible();
    await shot('metrics');
    await tab('Database');
    await expect(box).toContainText('Lamp');

    // Sign-in is turned on here; the app's other settings are kept.
    await tab('Users');
    await box.getByRole('button', { name: 'Turn on sign-in' }).click();
    await expect(box).toContainText('Nobody has signed up yet');
    const kept = await ok(await request.get(`/api/page-api/${name}/routes`, { headers: auth }));
    expect([kept.rate_limit_rpm, kept.routes.length], 'the other settings and routes are kept').toEqual([500, 7]);
    const user = await ok(await call('auth/signup', { method: 'POST', data: { email: 'jo@shop.test', password: 'long-enough-1' } }));

    // Public: the page calls its own API from its sandbox, and the user's token works there.
    const made = await ok(await request.post('/api/page-links', { headers: auth, data: { kind: 'page', path: name, title: 'Shop desk' } }));
    const link = made.link || made;
    // Only a person approves, so the page does it, not the token.
    if (link.pending) await page.evaluate(id => (window as any)._pubAsPerson('approve', () => (window as any)._pubFetch('/' + id + '/approve', { method: 'POST' })), link.id);
    const mine = () => request.get(`/pub/${link.id}/api/mine`, { headers: { Authorization: `Bearer ${user.token}` } });
    expect((await ok(await mine())).data).toEqual([{ email: 'jo@shop.test' }]);
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    try {
      const visitor = await context.newPage();
      await visitor.goto(new URL(`/pub/${link.id}/`, page.url()).href);
      await expect(visitor.locator('#out')).toHaveText('items: 2');
    } finally { await cleanup('close the visitor browser', () => context.close()); }
    const amux = await request.get(`/pub/${link.id}/api/auth/amux`, { maxRedirects: 0 });
    expect([amux.status(), amux.headers().location], 'amux itself knows who is signed in')
      .toEqual([303, `/app-signin/${link.id}?state=`]);
    const signin = await request.get(`/app-signin/${link.id}?state=x`, { maxRedirects: 0 });
    expect([signin.status(), signin.headers().location.split('?')[0]], 'no amux session: single sign-on first').toEqual([303, '/sso/login']);

    // Blocking applies to the token already out there.
    await tab('Overview');
    await tab('Users');
    const jo = box.locator('tr', { hasText: 'jo@shop.test' });
    await expect(jo).toContainText('user');
    await noSideways('users');
    const act = (await box.getByRole('button', { name: 'Delete jo@shop.test' }).boundingBox())!;
    expect(act.x + act.width, 'every action is on screen').toBeLessThanOrEqual(page.viewportSize()!.width);
    await box.getByRole('button', { name: 'Block jo@shop.test' }).click();
    await page.locator('#modal-btns').getByRole('button', { name: 'Block' }).click();
    await expect(jo).toContainText('Blocked');
    await shot('users');
    expect((await mine()).status(), 'blocked at once').toBe(401);

    await tab('Settings');
    await expect(box).toContainText('Anyone with the link');
    await expect(box.locator('[data-ax-cfg="rate_limit_rpm"]')).toHaveValue('500');
    await shot('settings');
    if (phone) {
      for (const b of await box.locator('.btn:visible').all())
        expect((await b.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(43);
    }

    // The worker's own Apps tab: the same card and the same view.
    await box.getByRole('button', { name: 'Back to apps' }).click();
    await expect(box).toBeHidden();
    await page.evaluate(w => (window as any).openPeek(w), WORKER);
    await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
    await page.evaluate(() => (window as any).setPeekTab('apps'));
    const list = page.locator('#peek-apps-list'), detail = page.locator('#peek-app-detail');
    await expect(list.locator('.pages-card')).toHaveCount(1);
    await expect(list.locator('.pages-card')).toContainText('Anyone with the link');
    await list.getByRole('button', { name: 'Manage Shop desk', exact: true }).click();
    await expect(detail.locator('[data-ax-title]')).toHaveText('Shop desk');
    await expect(list).toBeHidden();
    await noSideways('a worker\'s app');
    await shot('worker');
  } finally {
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  }
});

test('an app is put together from parts: sign-in, a table with its API, files', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `parts-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase();
  // One part from the start, the rest from the screen.
  const made = await request.post('/api/pages', { headers: auth, data: { name, html: '<title>Repairs</title>', worker: WORKER, parts: [{ part: 'files' }, { part: 'nonsense' }] } });
  const app = await made.json();
  expect([app.parts[0].routes, !!app.parts[1].error], 'a refused part is named and the app is still made').toEqual([['POST /files', 'GET /files/:id'], true]);
  try {
    await page.goto(`/#view=apps&app=${name}`);
    const box = page.locator('#apps-detail'), part = (t: string) => box.locator('.ax-part', { hasText: t });
    await expect(part('Files')).toContainText('On');
    await part('Sign-in').getByRole('button', { name: 'Add sign-in' }).click();
    await expect(part('Sign-in')).toContainText('On');
    await part('Database and API').getByRole('button', { name: 'Add table' }).click();
    await page.locator('#ax-t-name').fill('repairs');
    await page.locator('#ax-t-fields').fill('unit: text\ncost: number');
    await testInfo.attach('add table', { body: await page.screenshot(), contentType: 'image/png' });
    await page.locator('#modal-btns').getByRole('button', { name: 'Add table' }).click();
    await expect(part('Database and API')).toContainText('repairs');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways scroll').toBe(true);
    await testInfo.attach('parts', { body: await page.screenshot(), contentType: 'image/png' });
    const call = (path: string, init: any = {}) => request.fetch(`/pages/${name}/api/${path}`, init);
    const { token: user } = await (await call('auth/signup', { method: 'POST', headers: auth, data: { email: 'sam@x.test', password: 'long-enough-1' } })).json();
    expect(user, 'the new sign-in makes accounts').toBeTruthy();
  } finally {
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  }
});

test('Settings lists who is signed in and sets up single sign-on', async ({ page }, testInfo) => {
  let ended = '';
  const session = { id: 'abc', email: 'dev@x.test', name: 'Dev', via: 'sso', signed_in_at: Math.floor(Date.now() / 1000) - 60, expires_at: null, second_factor: true };
  await page.route('**/api/org/sessions', r => r.fulfill({ json: { sessions: ended ? [] : [session], measured: true, n_considered: 1 } }));
  await page.route('**/api/org/sessions/*', r => {
    ended = r.request().method() + ' ' + new URL(r.request().url()).pathname.split('/').pop();
    return r.fulfill({ json: { ok: true } });
  });
  await page.goto('/');
  await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('account'); (window as any).loadTeamSection(); });
  const box = page.locator('#settings-signin');
  await expect(box).toContainText('Single sign-on is off');
  await expect(box).toContainText('dev@x.test');
  await box.scrollIntoViewIfNeeded();
  await testInfo.attach('sign-in', { body: await page.screenshot(), contentType: 'image/png' });
  await box.getByRole('button', { name: 'Sign out' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'Sign out' }).click();
  await expect(box).toContainText('No member is signed in');
  expect(ended).toBe('DELETE abc');
  // The real endpoint refuses a provider it cannot trust, and saves nothing.
  await box.getByRole('button', { name: 'Set up' }).click();
  await page.locator('#sso-issuer').fill('http://evil.test');
  await page.locator('#sso-client').fill('c');
  await testInfo.attach('sso', { body: await page.screenshot(), contentType: 'image/png' });
  await page.locator('#modal-btns').getByRole('button', { name: 'Save' }).click();
  await expect(page.getByText('Not saved: the issuer must be an https address')).toBeVisible();
  await expect(box).toContainText('Single sign-on is off');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
});

// The domain service is faked here (no test may add a name to a real Cloudflare zone); the
// server, the link and everything the screen does with them are real. cloud/domains/test-worker.mjs
// covers the service, and static_files/domains/tests.rs what a domain then serves.
test('an app gets a domain of its own from its Manage view', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `site-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase(), own = `${name}.box.test`, theirs = `www.${name}.test`;
  const made = await request.post('/api/pages', { headers: auth, data: { name, html: '<h1>Site</h1>', worker: WORKER } });
  expect(made.ok(), await made.text()).toBe(true);
  const state: Record<string, any> = {}, sent: string[] = [];
  const row = (host: string) => ({ host, url: `https://${host}/`, primary: host === state.main, status: state[host], detail: '',
    records: host === theirs ? [{ type: 'CNAME', name: theirs, value: 'box.test' }] : [] });
  const shot = async (what: string) => testInfo.attach(what, { body: await page.screenshot(), contentType: 'image/png' });
  const box = page.locator('#apps-detail'), domain = (h: string) => box.locator('.ax-domain', { hasText: h });
  let id = '';
  try {
    await page.goto(`/#view=apps&app=${name}&tab=settings`);
    await expect(box).toContainText('Make the app public first');
    await box.getByRole('button', { name: 'Make public' }).click();
    await page.locator('#modal-btns').getByRole('button', { name: 'Make public' }).click();
    await expect(box.getByPlaceholder('app.example.com')).toBeVisible();
    // Real from here to the mock: this server has no service, so a name is the owner's own proxy's.
    await box.getByLabel('Domain', { exact: true }).fill('not a domain');
    await box.getByRole('button', { name: 'Add domain' }).click();
    await expect(page.locator('#toast')).toContainText('that is not a hostname');
    await box.getByLabel('Domain', { exact: true }).fill(own.toUpperCase());
    await box.getByRole('button', { name: 'Add domain' }).click();
    await expect(domain(own)).toContainText('Your own proxy');
    const link = (await (await request.get('/api/page-links', { headers: auth })).json()).links.find((l: any) => l.kind === 'page' && l.file === name);
    id = link.id;
    expect(link.domains.map((d: any) => [d.host, d.primary])).toEqual([[own, true]]);
    expect((await request.post(`/api/page-links/${id}/domains`, { headers: { ...auth, 'X-Amux-Session': WORKER }, data: { host: 'evil.test' } })).status(),
      'a worker cannot add one').toBe(403);

    Object.assign(state, { main: own, [own]: 'active', [theirs]: 'dns' });
    await page.route(`**/api/page-links/${id}/domains**`, r => {
      const m = r.request().method(), h = decodeURIComponent(new URL(r.request().url()).pathname.split('/domains/')[1] || ''), b = r.request().postDataJSON?.() || {};
      if (m !== 'GET') sent.push(`${m} ${h} ${JSON.stringify(b)}`);
      if (b.primary) state.main = h;
      if (b.verify) state[h] = 'active';
      if (m === 'DELETE') delete state[h];
      if (h) return r.fulfill({ json: m === 'DELETE' ? { ok: true } : row(h) });
      return r.fulfill({ json: { domains: [own, theirs].filter(x => state[x]).map(row), requested: [], domains_only: false, service: true, suffix: 'box.test' } });
    });
    await box.getByRole('button', { name: `Remove ${own}` }).waitFor();
    // A reload comes back to this app and this tab.
    expect(new URL(page.url()).hash).toBe(`#view=apps&app=${name}&tab=settings`);
    await page.reload();
    await expect(domain(own)).toContainText('Live');
    await expect(domain(theirs)).toContainText('Add the DNS record');
    await expect(domain(theirs).locator('.ax-record')).toContainText('box.test');
    await domain(theirs).scrollIntoViewIfNeeded();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways scroll').toBe(true);
    await shot('domains');
    if (page.viewportSize()!.width < 600) for (const b of await domain(theirs).getByRole('button').all()) expect((await b.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    await domain(theirs).getByRole('button', { name: 'Check' }).click();
    await expect(domain(theirs)).toContainText('Live');
    await domain(theirs).getByRole('button', { name: 'Make' }).click();
    await expect(domain(theirs)).toContainText('Main domain');
    await domain(own).getByRole('button', { name: 'Remove' }).click();
    await page.locator('#modal-btns').getByRole('button', { name: 'Remove' }).click();
    await expect(domain(own)).toHaveCount(0);
    expect(sent).toEqual([`POST ${theirs} {"verify":true}`, `POST ${theirs} {"primary":true}`, `DELETE ${own} {}`]);
  } finally {
    if (id) await cleanup('turn off fixture link', () => request.delete(`/api/page-links/${id}`, { headers: auth }));
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  }
});
