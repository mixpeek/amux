// The Map tab's surface (docs/design/maps.md): one search box, one panel that
// shows one thing at a time, map controls on the map, and a sheet on a phone.
// Every outside answer is routed here, so no run asks Google, Nominatim or the
// routing server, and pins live only in the routed document.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

const place = (n: number, extra: any = {}) => ({ name: `Cafe ${n}`, display_name: `${n} Main St, New York`, lat: String(40.72 + n / 500), lon: String(-73.99 + n / 700),
  type: 'cafe', type_label: 'Coffee shop', source: 'google', place_id: `g${n}`, rating: 4 + n / 10, rating_count: 1200 + n, price_level: n, open_now: n !== 2,
  phone: '(212) 555-0100', website: 'https://www.example.com/x', maps_uri: `https://maps.google.com/?cid=${n}`, photo_name: `places/g${n}/photos/p${n}`, ...extra });
const PINS = [
  { id: 'p-ramen', name: 'Ramen House', lat: 40.731, lng: -73.992, tags: ['t1'], status: 'want', notes: 'Ask for the counter', desc: '', rev: 1, createdAt: 1 },
  { id: 'p-park', name: 'Quiet Park', lat: 40.741, lng: -73.985, tags: [], status: '', desc: '', rev: 1, createdAt: 2 },
];
const ROUTE = { ok: true, measured: true, n_considered: 2, mode: 'walking', traffic: false, attribution: '© OpenStreetMap contributors, routing by FOSSGIS', routes: [
  { summary: 'Broadway', distance_m: 900, duration_s: 660, path: [[40.731, -73.992], [40.736, -73.99], [40.741, -73.985]], steps: [{ text: 'Head north on Broadway', distance_m: 900, duration_s: 660, at: [40.731, -73.992] }, { text: 'Arrive at your destination', distance_m: 0, duration_s: 0, at: [40.741, -73.985] }] },
  { summary: '4th Ave', distance_m: 1100, duration_s: 780, path: [[40.731, -73.992], [40.741, -73.985]], steps: [] }] };

type Seen = { search: string[]; puts: any[]; directions: string[] };
async function open(page: Page, hash = ''): Promise<Seen> {
  const seen: Seen = { search: [], puts: [], directions: [] };
  const pins = PINS.map(p => ({ ...p }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_map_viewport', '{"lat":40.735,"lng":-73.989,"z":14}'); });
  await page.route(/\/api\/map$/, r => r.fulfill({ json: { pins, tags: [{ id: 't1', name: 'Noodles', color: '#cc5533' }], settings: { sidebarOpen: true, sortBy: 'name' }, places: { google: true } } }));
  await page.route(/\/api\/map\/meta$/, r => r.fulfill({ json: { ok: true } }));
  await page.route(/\/api\/map\/pins\/[^/]+$/, async r => {
    const b = r.request().postDataJSON(), i = pins.findIndex(p => p.id === b.id);
    seen.puts.push(b);
    // A stale rev is refused, as the server refuses it.
    if (i >= 0 && b.rev !== pins[i].rev) return r.fulfill({ status: 409, json: { error: 'this pin changed', pin: pins[i] } });
    const saved = { ...b, rev: i >= 0 ? pins[i].rev + 1 : 1 };
    if (i >= 0) pins[i] = saved; else pins.push(saved);
    return r.fulfill({ json: { ok: true, pin: saved } });
  });
  await page.route(/\/api\/map\/search\?/, r => { seen.search.push(r.request().url()); return r.fulfill({ json: [1, 2, 3].map(n => place(n)) }); });
  await page.route(/\/api\/map\/directions\?/, r => { seen.directions.push(r.request().url()); return r.fulfill({ json: ROUTE }); });
  await page.route(/\/api\/map\/reverse\?/, r => r.fulfill({ json: { ok: true, place: { name: '5 Elm St', display_name: '5 Elm St, New York', lat: '40.7', lon: '-73.9', type: 'house', source: 'osm' } } }));
  await page.route(/\/api\/map\/photo\?/, r => r.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4"><rect width="8" height="4" fill="#789"/></svg>' }));
  for (const u of [/\/api\/map\/meta$/, /\/api\/map\/pins\/[^/]+$/, /\/api\/map\/search\?/, /\/api\/map\/directions\?/, /\/api\/map\/reverse\?/, /\/api\/map\/photo\?/]) allowUnusedRoute(page, u);
  await page.goto('/' + (hash || '#view=map'));
  await expect(page.locator('#map-container.leaflet-container')).toBeVisible({ timeout: 30_000 });
  return seen;
}
const phone = (page: Page) => (page.viewportSize()?.width || 1200) <= 600;
const box = (page: Page) => page.locator('#map-search');
const shot = (page: Page, info: any, name: string) => page.screenshot({ path: info.outputPath(name + '.png') });

test('one box: typing filters what you saved for free, Enter searches the map', async ({ page }, info) => {
  const seen = await open(page);
  await box(page).click();
  await expect(page.locator('.map-pin-item')).toHaveCount(2);
  await box(page).fill('ramen');
  await expect(page.locator('.map-pin-item')).toHaveCount(1);
  await page.waitForTimeout(900);
  expect(seen.search, 'typing something you saved buys no search').toHaveLength(0);
  await box(page).fill('coffee');
  await box(page).press('Enter');
  await expect(page.locator('.map-row-place')).toHaveCount(3);
  expect(seen.search).toHaveLength(1);
  await expect(page.locator('.map-found')).toHaveCount(3);
  // Typing had armed a lookup of its own: Enter replaces it, so one search is one request.
  await page.waitForTimeout(900);
  expect(seen.search).toHaveLength(1);
  await expect(page.locator('.map-row-place')).toHaveCount(3);
  await shot(page, info, 'results');
  // Filters work on what came back, with no new request, and match the markers.
  await page.getByRole('button', { name: 'Open now', exact: true }).click();
  await expect(page.locator('.map-row-place')).toHaveCount(2);
  await expect(page.locator('.map-found')).toHaveCount(2);
  expect(seen.search).toHaveLength(1);
  // × closes the search and the saved places are back.
  await page.locator('#map-search-clear').click();
  await expect(box(page)).toHaveValue('');
  await expect(page.locator('.map-found')).toHaveCount(0);
  if (phone(page)) await box(page).click();
  await expect(page.locator('.map-pin-item')).toHaveCount(2);
});

test('a place opens in the panel, saves with what the search returned, and edits in place', async ({ page }, info) => {
  const seen = await open(page);
  await box(page).fill('coffee'); await box(page).press('Enter');
  await page.locator('.map-row-place', { hasText: 'Cafe 1' }).locator('.map-row-open').click();
  const pane = page.locator('#map-place-pane');
  await expect(pane.locator('h2')).toHaveText('Cafe 1');
  await expect(pane).toContainText('4.1');
  await expect(pane.getByRole('link', { name: 'example.com' })).toHaveAttribute('href', 'https://www.example.com/x');
  await expect(pane.locator('.map-hero')).toHaveAttribute('src', /\/api\/map\/photo\?w=800&name=places%2Fg1%2Fphotos%2Fp1/);
  await expect(page.locator('.map-chosen')).toHaveCount(1);
  await shot(page, info, 'place');
  await pane.getByRole('button', { name: 'Save', exact: true }).click();
  await page.locator('#file-ctx-menu [data-act="save-want"]').click();
  await expect(pane.getByRole('button', { name: 'Want to go' })).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(() => seen.puts.length).toBe(1);
  expect(seen.puts[0]).toMatchObject({ name: 'Cafe 1', status: 'want', placeId: 'g1', place: { phone: '(212) 555-0100', id: 'g1' } });
  expect(seen.puts[0].openNow, 'open right now is not a fact to keep').toBeUndefined();
  // Two taps in a row: both land, neither refuses the other as stale.
  await pane.getByRole('button', { name: 'Favorite' }).click();
  await pane.getByRole('button', { name: '4 stars' }).click();
  await expect.poll(() => seen.puts.length).toBe(3);
  await expect(pane.getByRole('button', { name: 'Favorite' })).toHaveAttribute('aria-pressed', 'true');
  await expect(pane.getByRole('button', { name: '4 stars' })).toHaveAttribute('aria-pressed', 'true');
  expect(seen.puts[2]).toMatchObject({ status: 'favorite', myRating: 4 });
  await shot(page, info, 'saved');
});

test('directions: ends from saved places, the other mode asks again, steps read out', async ({ page }, info) => {
  const seen = await open(page);
  await box(page).click();
  await page.locator('.map-pin-item', { hasText: 'Quiet Park' }).click();
  await page.locator('#map-place-pane').getByRole('button', { name: 'Directions' }).click();
  await expect(page.locator('#map-dir-to')).toHaveValue('Quiet Park');
  await page.locator('#map-dir-from').fill('ram');
  await page.locator('#map-dir-body [data-map="dir-pick"]', { hasText: 'Ramen House' }).click();
  await expect(page.locator('.map-route')).toHaveCount(2);
  expect(seen.directions).toHaveLength(1);
  expect(seen.directions[0]).toContain('from=40.731,-73.992&to=40.741,-73.985');
  await expect(page.locator('.map-route.on')).toContainText('11 min');
  await expect(page.locator('path.map-line')).toHaveCount(2);
  await page.locator('.map-steps summary').click();
  await expect(page.locator('.map-steps li').first()).toContainText('Head north on Broadway');
  await shot(page, info, 'directions');
  await page.getByRole('button', { name: 'Bike' }).click();
  await expect.poll(() => seen.directions.length).toBe(2);
  await page.getByRole('button', { name: 'Walk' }).click();
  await expect(page.locator('.map-route')).toHaveCount(2);
  expect(seen.directions, 'an answer already here is not asked for again').toHaveLength(2);
});

test('Back steps through what the panel showed, and a link opens the same place', async ({ page }) => {
  await open(page);
  await box(page).fill('coffee'); await box(page).press('Enter');
  await expect(page.locator('.map-row-place')).toHaveCount(3);
  await expect.poll(() => page.url()).toContain('find');
  await page.locator('.map-row-place', { hasText: 'Cafe 3' }).locator('.map-row-open').click();
  await expect(page.locator('#map-place-pane h2')).toHaveText('Cafe 3');
  await expect.poll(() => decodeURIComponent(page.url())).toContain('at:40.726');
  await page.goBack();
  await expect(page.locator('.map-row-place')).toHaveCount(3);
  await expect(page.locator('#map-place-pane')).toBeHidden();
});

test('a link to a saved place opens it on a fresh load', async ({ page }) => {
  await open(page, '#view=map&at=pin%3Ap-ramen');
  await expect(page.locator('#map-place-pane h2')).toHaveText('Ramen House');
  await expect(page.locator('#map-place-pane')).toContainText('Ask for the counter');
});

test('the Google key never reaches the page', async ({ page }) => {
  const asked: string[] = [];
  page.on('request', r => asked.push(r.url()));
  await open(page);
  await box(page).fill('coffee'); await box(page).press('Enter');
  await page.locator('.map-row-place .map-row-open').first().click();
  await expect(page.locator('#map-place-pane .map-hero')).toBeVisible();
  expect(asked.filter(u => /(maps|places)\.googleapis\.com/.test(u))).toEqual([]);
});

test('layers and the point menu', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'a right-click needs a mouse; the layers half is covered at every width below');
  await open(page);
  await page.locator('#map-container').click({ button: 'right', position: { x: 300, y: 300 } });
  const menu = page.locator('#file-ctx-menu');
  for (const n of ['Directions from here', 'Directions to here', "What's here?", 'Search nearby', 'Save a pin here', 'Measure distance']) await expect(menu).toContainText(n);
  await menu.locator('[data-act="map-here"]').click();
  await expect(page.locator('#map-place-pane h2')).toHaveText('5 Elm St');
  await page.locator('#map-container').click({ button: 'right', position: { x: 300, y: 300 } });
  await menu.locator('[data-act="map-measure"]').click();
  await page.locator('#map-container').click({ position: { x: 420, y: 420 } });
  await expect(page.locator('#map-drop-hint')).toContainText(/(ft|mi)/);
  await page.keyboard.press('Escape');
  await expect(page.locator('#map-drop-hint')).toBeHidden();
});

test('the map keeps the screen: layout at this width', async ({ page }, info) => {
  await open(page);
  await shot(page, info, 'home');
  const view = (await page.locator('#map-view').boundingBox())!, side = (await page.locator('#map-sidebar').boundingBox())!;
  if (phone(page)) {
    // One row above, one below, and the map between them.
    expect(side.height, 'the closed sheet is one row').toBeLessThanOrEqual(84);
    expect(side.y + side.height).toBeLessThanOrEqual(view.y + view.height + 1);
    const omni = (await page.locator('.map-omni').boundingBox())!;
    expect((side.y - omni.y - omni.height) / view.height, 'the map has most of the tab').toBeGreaterThan(0.6);
    await page.locator('#map-grab').click();
    await expect.poll(async () => (await page.locator('#map-sidebar').boundingBox())!.height / view.height).toBeGreaterThan(0.45);
    await shot(page, info, 'half');
    await page.locator('#map-grab').click();
    await page.waitForTimeout(350);
    await shot(page, info, 'full');
    const full = (await page.locator('#map-sidebar').boundingBox())!;
    expect(full.y, 'the open sheet stops below the search box').toBeGreaterThanOrEqual(omni.y + omni.height);
  } else {
    expect(side.width).toBeLessThanOrEqual(400);
    expect(side.width / view.width, 'the map has more than half the tab').toBeLessThan(0.5);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'nothing pushes the page sideways').toBe(true);
  if (phone(page)) await page.locator('#map-grab').click();
  await page.locator('#map-layers-btn').click();
  await page.getByRole('radio', { name: 'Satellite' }).click();
  await expect(page.getByRole('radio', { name: 'Satellite' })).toHaveAttribute('aria-checked', 'true');
  await expect(page.locator('#map-container .leaflet-control-attribution')).toContainText('Esri');
  await page.locator('#map-pins-btn').uncheck();
  await expect(page.locator('.leaflet-marker-icon.marker-cluster, #map-container .leaflet-marker-icon svg path')).toHaveCount(0);
});

test('opening hours: today, past midnight, another time zone', async ({ page }) => {
  await open(page);
  const state = (hours: string[], when: string, lng?: number) => page.evaluate(([h, w, l]) => {
    const now = new Date(w as string);
    return (0, eval)('_mapOpenState')({ hours: h, lng: l == null ? -now.getTimezoneOffset() / 4 : l }, now);
  }, [hours, when, lng ?? null] as const);
  // 2026-12-28 is a Monday.
  const week = ['Monday: 9:00\u202fAM – 5:00\u202fPM', 'Tuesday: 6:00 PM – 2:00 AM', 'Wednesday: 11:00 AM – 2:30 PM, 5:00 – 10:00 PM', 'Thursday: Closed', 'Friday: Open 24 hours'];
  expect(await state(week, '2026-12-28T10:00')).toEqual({ open: true, text: 'Open', more: 'Closes 5 PM' });
  expect(await state(week, '2026-12-28T20:00')).toEqual({ open: false, text: 'Closed', more: 'Opens 6 PM tomorrow' });
  expect(await state(week, '2026-12-30T01:00')).toEqual({ open: true, text: 'Open', more: 'Closes 2 AM' });
  expect(await state(week, '2026-12-30T15:00')).toEqual({ open: false, text: 'Closed', more: 'Opens 5 PM' });
  expect(await state(week, '2027-01-01T03:00')).toEqual({ open: true, text: 'Open', more: '24 hours' });
  const far = await page.evaluate(() => { const o = -new Date().getTimezoneOffset() / 4; return o > 0 ? o - 120 : o + 120; });
  expect(await state(week, '2026-12-28T10:00', far), 'no claim about a place in another time zone').toBeNull();
});
