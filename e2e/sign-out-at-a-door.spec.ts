// A server with its own sign-in door (cloud/desktop/door.py), as a person meets it: signing out leaves nothing of
// theirs in the browser, and a session that ended leads to the login page. On a customer's server on 2026-12-27 both
// led to a bare "401 Authorization Required", and the next person at that browser could not get in at all.
import { test, expect } from './fixtures';

async function atADoor(page: any) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._connectionSignOut === 'function' && !!(window as any)._AMUX_AUTH_TOKEN);
  await page.evaluate(() => { (window as any)._onDoorHost = () => true; sessionStorage.removeItem('amux_front_door_signin'); });
}

test('an ended session goes to the login page', async ({ page }) => {
  await atADoor(page);
  await page.route('**/api/identity', (r: any) => r.fulfill({ status: 401, contentType: 'text/html', body: '<title>401 Authorization Required</title>' }));
  const asked: string[] = [];
  await page.route(/_fresh=signin|cloud-logout/, (r: any) => { asked.push(new URL(r.request().url()).pathname + new URL(r.request().url()).search); return r.fulfill({ contentType: 'text/html', body: '<h1>Sign in</h1>' }); });
  await page.evaluate(() => (window as any)._initIdentity()).catch(() => {});
  await page.waitForURL(/_fresh=signin/);
  await expect(page.locator('h1')).toHaveText('Sign in');
  expect(asked).toEqual(['/?_fresh=signin']);
});

test('signing out does not wait on a copy that cannot be cleared', async ({ page }) => {
  await atADoor(page);
  await page.route('**/_door/logout', (r: any) => r.fulfill({ contentType: 'text/html', body: '<h1>Signed out</h1>' }));
  await page.evaluate(() => { (0, eval)('_readCache').clear = () => new Promise(() => {}); (window as any)._connectionSignOut(); });
  await page.waitForURL('**/_door/logout', { timeout: 15_000 });   // until then the dashboard is up, with headings of its own
  await expect(page.locator('h1')).toHaveText('Signed out');
});

test('signing out leaves nothing of theirs in the browser', async ({ page }) => {
  await atADoor(page);
  await page.route('**/_door/logout', (r: any) => r.fulfill({ contentType: 'text/html', body: '<h1>Signed out</h1>' }));
  await page.evaluate(async () => { if (window.caches) await (await caches.open('amux-theirs')).put('/', new Response('their page')); });
  await page.evaluate(() => { (window as any)._connectionSignOut(); });
  await page.waitForURL('**/_door/logout', { timeout: 15_000 });   // until then the dashboard is up, with headings of its own
  await expect(page.locator('h1')).toHaveText('Signed out');
  expect(await page.evaluate(async () => window.caches ? (await caches.keys()).filter(k => k === 'amux-theirs') : [])).toEqual([]);
  expect(await page.evaluate(async () => navigator.serviceWorker ? (await navigator.serviceWorker.getRegistrations()).length : 0)).toBe(0);
});
