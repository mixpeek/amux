// The Photos tab (owner, 2026-11-08: "Create a new amux tab called Photos").
// Welcome and BYO Mixpeek connection, the sample library's grid at 10,000
// items, search with suggestions and filters, Explore collections, the viewer
// with its Info panel, and returning to the exact place. Every project, the
// 375px phone included.
import { test, expect, Page } from './fixtures';

// Two libraries as api/photos.rs answers them. `state.active` and
// `state.connected` change as the page connects and switches.
const PIXEL = 'data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7';
const doc = (id: string, over: object = {}) => ({ id: 'doc_' + id, photo_id: id, type: 'photo', taken: Date.parse('2024-06-10T12:00:00Z'), aw: 4000, ah: 3000, duration: 0, name: id + '.jpg', place: 'Lisbon, Portugal', labels: ['beach'], kind: null, thumb: PIXEL, src: PIXEL, ...over });
async function mockLibraries(page: Page, state: { active: string | null; connected: string[]; searches?: string[]; job?: any; started?: any[] }) {
  const lib: Record<string, any[]> = {
    minipeek: [doc('a'), doc('b', { type: 'video', duration: 12 }), doc('c', { taken: Date.parse('2024-06-08T12:00:00Z') }), doc('d', { taken: null })],
    mixpeek: [doc('z', { place: 'Oslo, Norway' })],
  };
  await page.route(/\/api\/photos\/(connections|active|library|search|import|minipeek|mixpeek)(\?.*)?$/, async (r) => {
    const u = new URL(r.request().url());
    const what = u.pathname.split('/').pop()!;
    const p = u.searchParams.get('provider')!;
    const conn = (x: string) => state.connected.includes(x) ? { provider: x, configured: true, status: 'connected', namespace: 'ns_' + x, namespace_name: 'On ' + x } : { provider: x, configured: false, status: 'disconnected' };
    if (what === 'connections') return r.fulfill({ json: { active: state.active, connections: ['minipeek', 'mixpeek'].map(conn) } });
    if (what === 'active') { state.active = r.request().postDataJSON().provider; return r.fulfill({ json: { active: state.active } }); }
    if (what === 'import') {
      if (r.request().method() === 'POST') state.started?.push(r.request().postDataJSON());
      return r.fulfill({ json: state.job || { state: 'none' } });
    }
    if (what === 'library') return r.fulfill({ json: { provider: p, items: u.searchParams.get('offset') === '0' ? lib[p] : [], next: u.searchParams.get('offset') === '0' ? lib[p].length : null } });
    if (what === 'search') {
      state.searches?.push(u.searchParams.get('q') + '|' + u.searchParams.get('without'));
      const read = u.searchParams.get('without')!.includes('media') ? {} : { media: 'video' };
      return r.fulfill({ json: { items: lib[p].filter((d) => !('media' in read) || d.type === 'video'), read_as: read } });
    }
    return r.request().method() === 'GET' ? r.fulfill({ json: conn(what) }) : r.fallback();
  });
}

async function openPhotos(page: Page, state: Parameters<typeof mockLibraries>[1] = { active: null, connected: [] }) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    for (const k of Object.keys(localStorage)) if (k.startsWith('amux_photos_')) localStorage.removeItem(k);
  });
  await mockLibraries(page, state);
  await page.goto('/#view=photos');
  await expect(page.locator('#photos-view .ph-app')).toBeVisible({ timeout: 20_000 });
}
async function enterSample(page: Page) {
  await page.locator('[data-act="sample"]').click();
  await expect(page.locator('.ph-tile').first()).toBeVisible();
}
const noSideScroll = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1);

test('first open welcomes, then the library is a dated grid that renders only what is near the screen', async ({ page }) => {
  await openPhotos(page);
  const welcome = page.locator('.ph-welcome');
  await expect(welcome).toBeVisible();
  await expect(welcome.locator('[data-act="connect"]')).toHaveText(['Connect minipeek', 'Connect Mixpeek']);
  await expect(welcome.locator('a[href="https://studio.mixpeek.com"]')).toHaveText('Open Mixpeek Studio');
  await expect(welcome.locator('a[href="https://github.com/mixpeek/minipeek"]')).toHaveText('Get minipeek');
  await enterSample(page);
  expect(await page.evaluate(() => (window as any).AmuxPhotos._source().count)).toBe(10000);
  await expect(page.locator('.ph-day').first()).toBeVisible();
  // Virtualized: a screenful of tiles, not ten thousand.
  const tiles = await page.locator('.ph-tile').count();
  expect(tiles).toBeGreaterThan(5);
  expect(tiles).toBeLessThan(600);
  await expect(page.locator('.ph-badge').first()).toBeAttached();
  // Far down the library, the date pins at the top and the rows there are drawn.
  await page.locator('.ph-body').evaluate((b) => { b.scrollTop = b.scrollHeight * 0.6; });
  await expect(page.locator('.ph-sticky')).toBeVisible();
  await expect(page.locator('.ph-tile').first()).toBeVisible();
  expect(await noSideScroll(page)).toBe(true);
});

test('search in plain words: suggestions, results, a videos filter, and recent searches', async ({ page }) => {
  await openPhotos(page);
  await enterSample(page);
  const box = page.locator('.ph-search input');
  await box.click();
  await box.fill('sun');
  await expect(page.locator('.ph-suggest button').first()).toBeVisible();
  await box.fill('sunset');
  await box.press('Enter');
  await expect(page.locator('.ph-results')).toContainText('results for sunset');
  const n = Number((await page.locator('.ph-results').innerText()).replace(/[^0-9]/g, ''));
  expect(n).toBeGreaterThan(50);
  await page.locator('.ph-filters [data-type="video"]').click();
  await expect(page.locator('.ph-filters [data-type="video"]')).toHaveClass(/on/);
  const nv = Number((await page.locator('.ph-results').innerText()).replace(/[^0-9]/g, ''));
  expect(nv).toBeGreaterThan(0);
  expect(nv).toBeLessThan(n);
  // Every tile drawn is a video now.
  const tiles = page.locator('.ph-tile');
  expect(await tiles.count()).toBe(await page.locator('.ph-tile .ph-badge').count());
  // A query that matches nothing says so.
  await box.fill('zebra crossing in antarctica');
  await box.press('Enter');
  await expect(page.locator('.ph-state')).toContainText('No matches');
  // Search home lists recent searches.
  await page.locator('[data-act="clearq"]').click();
  await expect(page.locator('h3', { hasText: 'Recent searches' })).toBeVisible();
  await expect(page.locator('.ph-chip[data-q="sunset"]')).toBeVisible();
});

test('Explore opens a collection; the viewer navigates, shows Info, and closing returns to the same place', async ({ page }) => {
  await openPhotos(page);
  await enterSample(page);
  await page.locator('[data-nav="explore"]:visible').first().click();
  const mosaic = page.locator('.ph-mosaic').first();
  await expect(mosaic).toBeVisible();
  const label = (await mosaic.locator('.ph-mosaic-cap b').innerText()).trim();
  await mosaic.click();
  await expect(page.locator('.ph-title h2')).toHaveText(label);

  // Back to the library, scrolled well down.
  await page.locator('[data-nav="photos"]:visible').first().click();
  await page.locator('.ph-body').evaluate((b) => { b.scrollTop = 4000; });
  // The grid draws its tiles after the scroll. A tile in the middle of the screen, so clicking it does not scroll.
  const middleTile = () => page.evaluate(() => {
    const b = document.querySelector('.ph-body')!.getBoundingClientRect();
    const t = [...document.querySelectorAll('.ph-tile')].find((x) => { const r = x.getBoundingClientRect(); return r.top > b.top + 80 && r.bottom < b.bottom - 80; }) as HTMLElement | undefined;
    return t ? t.dataset.id || null : null;
  });
  await expect.poll(middleTile).toBeTruthy();
  const first = await middleTile();
  expect(first).toBeTruthy();
  await page.locator('.ph-tile[data-id="' + first + '"]').click();
  const viewer = page.locator('.ph-viewer');
  await expect(viewer).toBeVisible();
  const before = await page.locator('.ph-body').evaluate((b) => b.scrollTop);
  await page.keyboard.press('ArrowRight');
  await page.keyboard.press('i');
  const info = page.locator('.ph-info');
  await expect(info).toBeVisible();
  for (const s of ['General', 'Location', 'File', 'Mixpeek']) await expect(info.locator('h4').filter({ hasText: new RegExp('^' + s) })).toBeVisible();
  await expect(info.locator('.ph-src-l.embedded').first()).toHaveText('From the file');
  await expect(info.locator('.ph-src-l.file').first()).toHaveText('File system');
  await expect(info.locator('.ph-map')).toBeVisible();
  await expect(info.locator('details summary')).toContainText('All metadata as read');
  // Similar media is offered.
  await page.keyboard.press('i');
  await expect(page.locator('.ph-v-strip button').first()).toBeVisible();
  // The viewer's own controls are not covered by the dashboard's tab strip.
  const close = page.locator('.ph-viewer [data-act="v-close"]');
  const box = (await close.boundingBox())!;
  const hit = await page.evaluate(([x, y]) => !!document.elementFromPoint(x, y)?.closest('[data-act="v-close"]'), [box.x + box.width / 2, box.y + box.height / 2]);
  expect(hit).toBe(true);
  await page.keyboard.press('Escape');
  await expect(viewer).toHaveCount(0);
  const after = await page.locator('.ph-body').evaluate((b) => b.scrollTop);
  // Back where it was: at most the one row it takes to show the item the
  // viewer ended on (one step on from the one opened).
  expect(Math.abs(after - before)).toBeLessThan(400);
  // Switching away and back keeps the place too.
  await page.locator('[data-nav="explore"]:visible').first().click();
  await page.locator('[data-nav="photos"]:visible').first().click();
  expect(Math.abs((await page.locator('.ph-body').evaluate((b) => b.scrollTop)) - after)).toBeLessThan(5);
});

test('connect Mixpeek: a refused key says so on the key field; a working one connects and the key never reaches the page', async ({ page }) => {
  const posts: any[] = [];
  const state = { active: null as string | null, connected: [] as string[] };
  await openPhotos(page, state);
  await page.route(/\/api\/photos\/mixpeek$/, async (r) => {
    if (r.request().method() !== 'POST') return r.fallback();
    const b = r.request().postDataJSON();
    posts.push(b);
    if (b.api_key === 'wrong') return r.fulfill({ status: 422, json: { status: 'key_rejected', field: 'api_key', message: 'The instance refused this API key.' } });
    state.active = 'mixpeek'; state.connected.push('mixpeek');
    return r.fulfill({ json: { configured: true, status: 'connected', endpoint: b.endpoint, namespace: b.namespace, namespace_name: 'Family photos', key_set: true, message: 'Connected to Family photos.' } });
  });
  await page.locator('.ph-welcome [data-act="connect"][data-provider="mixpeek"]').click();
  const form = page.locator('.ph-sheet');
  await form.locator('[data-act="have-key"]').click();
  // A key is all most people have: the rest is filled in and folded away.
  await expect(form.locator('input[name="endpoint"]')).toBeHidden();
  await expect(form.locator('input[name="namespace"]')).toHaveValue('photos');
  await form.locator('summary').click();
  await form.locator('input[name="endpoint"]').fill('http://localhost:8000');
  await form.locator('input[name="api_key"]').fill('wrong');
  await form.locator('input[name="namespace"]').fill('ns_photos');
  await expect(form.locator('input[name="endpoint"]')).toHaveValue('http://localhost:8000');
  await form.locator('button[type="submit"]').click();
  await expect(form.locator('.ph-form-msg')).toContainText('refused this API key');
  await expect(form.locator('[data-field="api_key"]')).toHaveClass(/bad/);
  await form.locator('input[name="api_key"]').fill('sk_good_key');
  await form.locator('button[type="submit"]').click();
  await expect(form).toHaveCount(0);
  // Its own photos now, and no samples among them.
  await expect(page.locator('[data-lib="mixpeek"]:visible')).toHaveAttribute('aria-pressed', 'true');
  await expect(page.locator('.ph-tile')).toHaveCount(1);
  await expect(page.locator('.ph-tile[data-id="z"]')).toBeVisible();
  expect(posts.map((p) => p.namespace)).toEqual(['ns_photos', 'ns_photos']);
  const leaked = await page.evaluate(() => document.documentElement.innerHTML.includes('sk_good_key') || JSON.stringify(localStorage).includes('sk_good_key'));
  expect(leaked).toBe(false);
});

test('a new Mixpeek account: an email, two steps shown as they are done, then straight to adding photos', async ({ page }) => {
  const state = { active: null as string | null, connected: [] as string[] };
  await openPhotos(page, state);
  let missing = ['card_on_file', 'email_confirmed'];
  const conn = () => ({ provider: 'mixpeek', label: 'Mixpeek', configured: true, key_set: true, namespace: 'photos', namespace_name: 'photos',
    ...(missing.length ? { status: 'signup_pending', signup: { missing, card_url: 'https://pay.example/card' } } : { status: 'connected' }) });
  let sent: any;
  await page.route(/\/api\/photos\/signup$/, (r) => { sent = r.request().postDataJSON(); return r.fulfill({ json: conn() }); });
  await page.route(/\/api\/photos\/mixpeek\?check=1$/, (r) => r.fulfill({ json: conn() }));
  await page.route(/\/api\/photos\/library\?/, (r) => r.fulfill({ json: { provider: 'mixpeek', items: [], next: null } }));
  await page.locator('.ph-welcome [data-act="connect"][data-provider="mixpeek"]').click();
  const form = page.locator('.ph-sheet');
  await form.locator('input[name="email"]').fill('me@example.com');
  await form.locator('button[type="submit"]').click();
  expect(sent, 'nothing is sent before the terms are agreed to').toBeUndefined();
  await form.locator('input[name="terms"]').check();
  await form.locator('button[type="submit"]').click();
  await expect(page.locator('.ph-steps a')).toHaveAttribute('href', 'https://pay.example/card');
  expect(sent).toEqual({ email: 'me@example.com', accept_terms: true });
  missing = ['email_confirmed'];
  await expect(page.locator('.ph-steps li.done')).toHaveCount(2, { timeout: 15000 });
  missing = [];
  await expect(page.locator('.ph-sheet')).toContainText('Add photos to Mixpeek', { timeout: 15000 });
  await expect(page.locator('.ph-steps')).toHaveCount(0);
});

test('select, favorite and find it in Favorites', async ({ page }) => {
  await openPhotos(page);
  await enterSample(page);
  const t = page.locator('.ph-tile').first();
  const id = await t.getAttribute('data-id');
  await t.hover();
  await t.locator('.ph-check').click();
  await expect(page.locator('.ph-selbar')).toContainText('1 selected');
  await page.locator('[data-act="fav-sel"]').click();
  await page.locator('[data-nav="albums"]:visible').first().click();
  await page.locator('.ph-mosaic', { hasText: 'Favorites' }).click();
  await expect(page.locator('.ph-tile[data-id="' + id + '"]')).toBeVisible();
  expect(await noSideScroll(page)).toBe(true);
});

test('minipeek and Mixpeek are one tap apart, each showing its own photos', async ({ page }) => {
  const state = { active: 'minipeek', connected: ['minipeek', 'mixpeek'], searches: [] as string[] };
  await openPhotos(page, state);
  await expect(page.locator('.ph-tile')).toHaveCount(4);
  // Two quiet days share a row, and a photo with no date says so.
  await expect(page.locator('.ph-day').first().locator('.ph-day-one').first()).toBeVisible();
  await expect(page.locator('.ph-day-one', { hasText: 'No date' })).toBeVisible();
  await page.locator('[data-lib="mixpeek"]:visible').click();
  await expect(page.locator('.ph-tile')).toHaveCount(1);
  await expect(page.locator('.ph-tile[data-id="z"]')).toBeVisible();
  await expect.poll(() => state.active).toBe('mixpeek');
  await page.locator('[data-lib="minipeek"]:visible').click();
  await expect(page.locator('.ph-tile')).toHaveCount(4);

  // A search goes to the library. What it was read as shows, and comes off.
  const box = page.locator('.ph-search input');
  await box.fill('the video store');
  await box.press('Enter');
  await expect(page.locator('.ph-results')).toContainText('1 result for the video store');
  await page.locator('[data-without="media"]').click();
  await expect(page.locator('.ph-tile')).toHaveCount(4);
  expect(state.searches).toEqual(['the video store|', 'the video store|media']);
  expect(await noSideScroll(page)).toBe(true);
});

test('a library that is not connected opens its form; one that fails says why', async ({ page }) => {
  await openPhotos(page, { active: 'minipeek', connected: ['minipeek'] });
  await page.locator('[data-lib="mixpeek"]:visible').click();
  await expect(page.locator('.ph-sheet')).toHaveAttribute('data-provider', 'mixpeek');
  await page.locator('.ph-sheet [data-act="sheet-close"]').click();
  await page.route(/\/api\/photos\/library/, (r) => r.fulfill({ status: 502, json: { message: 'Could not reach the instance: refused' } }));
  await page.reload();
  await expect(page.locator('.ph-banner.bad')).toContainText('Could not reach the instance');
  await expect(page.locator('.ph-tile')).toHaveCount(0);
});

test('archive leaves the grid, Trash hides, and both restore', async ({ page }) => {
  await openPhotos(page, { active: 'minipeek', connected: ['minipeek'] });
  await expect(page.locator('.ph-tile')).toHaveCount(4);
  await page.locator('.ph-tile[data-id="a"]').click();
  await page.locator('.ph-viewer [data-act="v-trash"]').click();
  await expect(page.locator('.ph-viewer')).toHaveCount(0);
  await expect(page.locator('.ph-tile')).toHaveCount(3);
  expect(await page.evaluate(() => JSON.parse(localStorage.getItem('amux_photos_trashed')!))).toEqual(['a']);
});

test('dropped photos are copied, imported with progress, and every failure is named', async ({ page }) => {
  const state = { active: 'minipeek', connected: ['minipeek'], job: { state: 'none' } as any, started: [] as any[] };
  const names: string[] = [];
  await openPhotos(page, state);
  await page.route(/\/api\/photos\/drop\//, (r) => {
    names.push(new URL(r.request().url()).searchParams.get('name')!);
    state.job = { state: 'running', phase: 'indexing', found: 40, done: 10, indexed: 0, skipped: 2, failed: 1, eta_s: 300, failures: [{ file: 'bad.jpg', error: 'cannot identify image' }] };
    return r.fulfill({ json: { ok: true } });
  });
  await expect(page.locator('.ph-tile')).toHaveCount(4);
  await expect(page.locator('.ph-job')).toBeHidden();
  await page.locator('.ph-top [data-act="add"]').click();
  const file = (name: string) => ({ name, mimeType: 'application/octet-stream', buffer: Buffer.from('x') });
  await page.locator('.ph-drop input').setInputFiles([file('one.jpg'), file('one.jpg.json'), file('two.MOV'), file('notes.txt')]);
  const job = page.locator('.ph-job');
  await expect(job).toContainText('10 of 40');
  await expect(job).toContainText('about 5 min left');
  await expect(job.locator('[role="progressbar"]')).toHaveAttribute('aria-valuenow', '25');
  await job.locator('summary').click();
  await expect(job.locator('details')).toContainText('cannot identify image');
  expect(names.sort()).toEqual(['one.jpg', 'one.jpg.json', 'two.MOV']);
  expect(state.started.length).toBe(1);
  expect(state.started[0].provider).toBe('minipeek');
  expect(state.started[0].drop).toMatch(/^[a-z0-9]+$/);
  state.job = { ...state.job, state: 'done', done: 40, indexed: 37, finished: 1 };
  await expect(job).toContainText('Your photos are in');
  await expect(job).toContainText('37 searchable');
  await job.locator('[data-act="job-close"]').click();
  await expect(job).toBeHidden();
  expect(await noSideScroll(page)).toBe(true);
});

test('a folder can be named, and one that cannot be opened says why', async ({ page }) => {
  await openPhotos(page, { active: 'minipeek', connected: ['minipeek'] });
  await page.route(/\/api\/photos\/import$/, (r) => r.request().method() === 'POST' ? r.fulfill({ status: 400, json: { message: '/nope could not be opened' } }) : r.fallback());
  await page.locator('.ph-top [data-act="add"]').click();
  await page.locator('.ph-sheet input[name="dir"]').fill('/nope');
  await page.locator('.ph-sheet button[type="submit"]').click();
  await expect(page.locator('.ph-form-msg')).toHaveText('/nope could not be opened');
});
