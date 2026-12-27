// Owner, 2026-12-25: a workspace switcher at the top of the side nav, left of the collapse button: the amux mark with
// a connection dot, the name of the server this window is on, and one menu for workspaces, servers, who is signed in,
// settings, billing and signing out. "it should just be workspace switcher/user thing": no search in it.
import { test, expect } from './fixtures';

async function boot(page: any, width = 1440, servers: any[] = [{ name: 'Studio', url: 'https://studio.example.test' }]) {
  await page.addInitScript((s: any) => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_connections', JSON.stringify(s)); }, servers);
  await page.setViewportSize({ width, height: 860 });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._wsMenu === 'function', { timeout: 20000 });
}

test('it names this server, its dot follows the connection, and one menu holds the servers, the person and signing out', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the side nav is a wide window\'s');
  await boot(page);
  const btn = page.locator('#ws-btn'), nav = page.locator('.tab-bar-outer'), fold = page.locator('#nav-rail-btn');
  await expect(btn).toBeVisible();
  const [b, f, first] = [await btn.boundingBox(), await fold.boundingBox(), await page.locator('.tab-bar > button:visible').first().boundingBox()];
  expect(b!.x + b!.width, 'left of the collapse button').toBeLessThanOrEqual(f!.x);
  expect(b!.y + b!.height, 'above the first tab').toBeLessThanOrEqual(first!.y);
  expect((await page.locator('#ws-name').textContent())!.length).toBeGreaterThan(0);
  await expect(page.locator('.ws-dot')).toHaveClass(/online/, { timeout: 20000 });
  // The dot is the connection's own state.
  await page.context().setOffline(true);
  await page.evaluate(() => { dispatchEvent(new Event('offline')); });
  await expect(page.locator('.ws-dot')).toHaveClass(/offline|polling/, { timeout: 20000 });
  await page.context().setOffline(false);
  await page.evaluate(() => { dispatchEvent(new Event('online')); });
  await expect(page.locator('.ws-dot')).toHaveClass(/online/, { timeout: 30000 });

  await btn.click();
  const menu = page.locator('#ws-menu');
  await expect(menu).toBeVisible();
  await expect(menu).toContainText('Owner');
  await expect(menu.getByRole('menuitemradio', { name: 'Studio' })).toHaveAttribute('aria-checked', 'false');
  await expect(menu.locator('[aria-checked="true"]')).toHaveCount(1);
  await expect(menu.locator('input')).toHaveCount(0);
  await expect(menu.getByRole('menuitem', { name: 'Account and billing' }), 'nothing to bill on this server').toHaveCount(0);
  const box = await menu.boundingBox();
  expect(box!.x).toBeGreaterThanOrEqual(0); expect(box!.y + box!.height).toBeLessThanOrEqual(860);
  await page.screenshot({ path: info.outputPath('switcher-open.png') });

  // By keyboard, and Escape gives the focus back.
  await page.keyboard.press('ArrowDown'); await page.keyboard.press('Escape');
  await expect(menu).toHaveCount(0); await expect(btn).toBeFocused(); await expect(btn).toHaveAttribute('aria-expanded', 'false');
  await btn.click(); await page.mouse.click(900, 500); await expect(menu).toHaveCount(0);

  // Another server opens there, and signing out ends this device's session.
  let left = ''; await page.route('https://studio.example.test/**', (r: any) => { left = r.request().url(); return r.fulfill({ body: 'studio' }); });
  await btn.click(); await menu.getByRole('menuitemradio', { name: 'Studio' }).click();
  await expect.poll(() => left).toContain('https://studio.example.test/?_sync=');
  await page.waitForURL(/studio\.example\.test/);
  await boot(page);
  let ended = 0; await page.route('**/api/connection/session', (r: any) => r.request().method() === 'DELETE' ? (ended++, r.fulfill({ json: { ok: true } })) : r.continue());
  await page.route('**/api/_clear_sw', (r: any) => r.fulfill({ body: 'signed out' }));
  await btn.click(); await menu.getByRole('menuitem', { name: 'Sign out' }).click();
  await expect.poll(() => ended).toBe(1);
  await page.waitForURL(/_clear_sw/);

  // Folded to icons it is the mark alone, still with its name for a screen reader.
  await page.unroute('**/api/_clear_sw'); await boot(page);
  await fold.click();
  await expect(page.locator('#ws-name')).toBeHidden(); await expect(btn).toBeVisible();
  expect((await nav.boundingBox())!.width).toBeLessThan(64);
  expect(await btn.getAttribute('aria-label')).toContain('Switch workspace or server');
  await page.screenshot({ path: info.outputPath('switcher-rail.png') });
});

test('workspaces are listed when there is more than one, and a limited member is not offered what is not theirs', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the side nav is a wide window\'s');
  await page.route('**/api/identity', (r: any) => r.fulfill({ json: { is_cloud: true, email: 'pat@example.com', account_url: 'https://billing.example.test/a', has_any_model: true, has_api_key: true } }));
  await page.route('**/api/gateway/orgs', (r: any) => r.fulfill({ json: [{ id: 'me', is_personal: true }, { id: 'o1', name: 'Acme', active: true }] }));
  await boot(page);
  await expect(page.locator('#ws-name')).toHaveText('Acme');
  await page.locator('#ws-btn').click();
  const menu = page.locator('#ws-menu');
  await expect(menu).toContainText('pat@example.com');
  await expect(menu.getByRole('menuitemradio', { name: 'Acme' })).toHaveAttribute('aria-checked', 'true');
  await expect(menu.getByRole('menuitemradio', { name: 'My workspace' })).toBeVisible();
  await expect(menu.getByRole('menuitem', { name: 'Account and billing' })).toBeVisible();
  await page.unroute('**/api/identity'); await page.unroute('**/api/gateway/orgs');
  await page.route('**/api/identity', (r: any) => r.fulfill({ json: { is_local_member: true, email: 'sam@example.com', access_scope: { level: 'group', name: 'acme' }, has_any_model: true, has_api_key: true } }));
  await boot(page);
  await page.locator('#ws-btn').click();
  await expect(menu).toContainText('limited to acme');
  await expect(menu.getByRole('menuitem', { name: 'Add a server' })).toHaveCount(0);
});

test('a phone keeps its header as it was', async ({ page }, info) => {
  await boot(page, 390);
  await expect(page.locator('#ws-btn')).toBeHidden();
  if (info.project.name !== 'desktop') expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
});

// Owner, 2026-12-27: "make sure I can switch between workspaces". A customer's server opens in the simple view, which has
// no side nav: he could get there and not back.
test('the simple view has the switcher when there is another server, and only then', async ({ page }) => {
  const width = page.viewportSize()!.width;
  await boot(page, width);
  await page.evaluate(() => document.body.classList.add('intent-simple'));
  const btn = page.locator('#ws-btn');
  await expect(btn).toBeVisible();
  const [b, tab] = [await btn.boundingBox(), await page.locator('.tab-bar > button:visible').first().boundingBox()];
  expect(b!.x + b!.width, 'before the first tab').toBeLessThanOrEqual(tab!.x + 1);
  await btn.click();
  await expect(page.locator('#ws-menu [data-act="srv:0"]')).toContainText('Studio');
  await page.keyboard.press('Escape');
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
  await page.evaluate(() => (window as any)._saveConnections([]));
  await expect(btn).toBeHidden();
});
