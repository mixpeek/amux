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
  await expect(page.locator('.craft-app')).toHaveCount((d.tools as any[]).filter(t => t.registered !== false).length + 2);   // and the two that are part of amux
  await expect(page.locator('.craft-app[data-app="signatures"]')).toContainText('Part of amux');
});
