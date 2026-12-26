// Craft > Apps (owner, 2026-12-23: "a view so that I can see all of the
// applications ... Make sure that it has Blender as an example and these
// should all be opt-in installs"). Every registry app is listed, installed or
// not; nothing installs until it is chosen; a worker cannot choose.
import { test, expect } from './fixtures';
import { seedCraftFixture } from './craft-fixture';

// The other Craft specs share this home, so they all write the same app list.
const seed = (info: any) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  seedCraftFixture(home);
};

const signIn = async (p: import('@playwright/test').Page) => {
  await p.goto('/');
  await p.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await p.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  await p.goto('/?_token=' + encodeURIComponent(token));
  return token;
};

test('the apps list has Blender, not chosen, and a worker cannot install it', async ({ page }, info) => {
  seed(info);
  const token = await signIn(page);
  const h = { Authorization: 'Bearer ' + token };
  const d = await (await page.request.get('/api/tools', { headers: h })).json();
  expect(d.registry, 'the app list is readable').toBe(true);
  const blender = (d.tools as any[]).find(t => t.id === 'blender');
  expect(blender, 'Blender is in the registry').toBeTruthy();
  expect(blender).toMatchObject({ source: 'download', chosen: false, installed: false, files: false });
  const refused = await page.request.post('/api/tools/blender/install', { headers: { ...h, 'X-Amux-Session': 'some-worker' } });
  expect(refused.status()).toBe(403);
  expect((await refused.json()).code).toBe('tools_owner_choice');
  expect((await page.request.post('/api/tools/no-such-app/install', { headers: h })).status()).toBe(404);
});

test('the Apps view lists every app with Install, and Blender with the other 3D things', async ({ page }, info) => {
  seed(info);
  // The page signs itself in; signIn's ?_token= visit redirects, and a call made
  // during that redirect lost its page.
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any).switchView === 'function');
  await page.evaluate(() => { (window as any).eval("_craft.tab = 'apps'"); (window as any).switchView('craft'); });
  const d = await page.evaluate(async () => (await (await fetch('/api/tools', { headers: (window as any)._authHeaders() })).json()));
  expect(d.registry, 'the app list is readable').toBe(true);
  await expect(page.locator('#craft-bar .art-seg button[data-v="apps"]')).toHaveAttribute('aria-pressed', 'true');
  const card = page.locator('.craft-app[data-app="blender"]');
  await expect(card).toBeVisible({ timeout: 15000 });
  await expect(card.locator('.craft-app-state')).toHaveText('Not installed');
  await expect(card.locator('.btn.primary')).toContainText('Install');
  await expect(page.locator('.craft-apps .craft-group', { has: card }).locator('h2')).toHaveText('3D and technical');
  await expect(card).toContainText('desktop app');
  // Every registry app, and the ones that are part of amux; by name, so a miss says which.
  const listed = [...(d.tools as any[]).filter(t => t.registered !== false).map(t => t.id), 'signatures', 'draw', 'scheduling'].sort();
  await expect.poll(() => page.locator('.craft-app').evaluateAll(els => els.map(e => (e as HTMLElement).dataset.app).sort())).toEqual(listed);
  await expect(page.locator('.craft-app[data-app="signatures"]')).toContainText('Part of amux');
});

// Owner, 2026-12-25: "A status indicator on when somebody installs a Craft app
// should show the progress."
test('an install shows its progress as it moves, in Apps and in Make', async ({ page }, info) => {
  seed(info);
  let progress: any = null, installing = false, list: any = null;
  // The server's own list, read once; only Blender's install is played here.
  await page.route('**/api/tools', async route => {
    list = list || await (await route.fetch()).json();
    const d = structuredClone(list);
    for (const t of d.tools) if (t.id === 'blender') Object.assign(t, { installing, progress, chosen: installing, files: true });
    await route.fulfill({ json: d });
  });
  await page.route('**/api/tools/blender/install', route => { installing = true; return route.fulfill({ status: 202, json: { ok: true, installing: true } }); });
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any).switchView === 'function');
  await page.evaluate(() => { (window as any).eval("_craft.tab = 'apps'"); (window as any).switchView('craft'); });
  const card = page.locator('.craft-app[data-app="blender"]'), bar = card.getByRole('progressbar', { name: 'Installing Blender' });
  await card.locator('.btn.primary').click();
  await expect(bar).toBeVisible();
  await expect(bar).not.toHaveAttribute('aria-valuenow', /./);

  const MB = 1048576;
  progress = { step: 'downloading', part: 1, parts: 1, bytes: 90 * MB, total: 360 * MB };
  await expect(bar).toHaveAttribute('aria-valuenow', '25');
  await expect(card.locator('.craft-prog-text')).toContainText('Downloading · 90.0 MB of 360.0 MB');
  // The next step moves the bar and leaves the card itself in place.
  await card.evaluate(el => { (el as any)._same = true; });
  progress = { ...progress, bytes: 270 * MB };
  await expect(bar).toHaveAttribute('aria-valuenow', '75');
  await expect(card.locator('.craft-prog-bar')).toHaveJSProperty('value', 75);
  expect(await card.evaluate(el => (el as any)._same), 'the card was not drawn again').toBe(true);
  if (process.env.CRAFT_SHOT) await card.screenshot({ path: process.env.CRAFT_SHOT + '-' + info.project.name + '.png' });

  // A second build, and a host that does not say how big the file is.
  progress = { step: 'downloading', part: 2, parts: 2, bytes: 5 * MB, total: null };
  await expect(card.locator('.craft-prog-text')).toHaveText('Downloading · part 2 of 2 · 5.0 MB');
  await expect(card.locator('.craft-prog-bar')).toHaveCount(2);
  progress = { step: 'unpacking', part: 2, parts: 2 };
  await expect(card.locator('.craft-prog-text')).toHaveText('Unpacking · part 2 of 2');

  installing = false; progress = null;
  await expect(bar).toHaveCount(0);
  await expect(card.locator('.craft-app-state')).toHaveText('Not installed');

  // Started from Make, its tile counts too.
  await page.evaluate(() => (window as any).eval("_craft.tab = 'make'; _craftAppsRefresh()"));
  const tile = page.locator('.craft-kind[data-kind="blender"] .craft-kind-n');
  progress = { step: 'downloading', part: 1, parts: 1, bytes: 40 * MB, total: 100 * MB };
  await page.locator('.craft-add-btn[data-app="blender"]').click();
  await expect(tile).toHaveText('Installing 40%');
  progress = { ...progress, bytes: 60 * MB };
  await expect(tile).toHaveText('Installing 60%');
});
