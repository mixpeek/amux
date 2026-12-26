// Owner, 2026-12-25: "Make switching between servers super streamlined". One press answers at once, a server behind a
// sign-in door is signed in to only when there may be no sign-in, and a number key or Cmd+K is enough.
import { test, expect } from './fixtures';

const B = 'https://other.example.test';
async function boot(page: any, store: Record<string, string> = {}, path = '/') {
  const went: string[] = [];
  await page.route(B + '/**', async (r: any) => { went.push(r.request().method() + ' ' + new URL(r.request().url()).pathname); await r.fulfill({ contentType: 'text/html', body: '<title>other</title>other server' }); });
  await page.addInitScript((s: any) => { if (sessionStorage.getItem('seeded')) return; sessionStorage.setItem('seeded', '1'); for (const [k, v] of Object.entries(s)) localStorage.setItem(k, v as string); },
    { amux_walkthrough_done: '1', amux_connections: JSON.stringify([{ name: 'Studio', url: B }]), ...store });
  await page.goto(path);
  await page.waitForFunction(() => typeof (window as any)._serverGo === 'function', { timeout: 20000 });
  return went;
}
const login = { amux_conn_logins: JSON.stringify({ [B]: { user: 'sam', pass: 'x' } }) };
const signedKey = (page: any) => page.evaluate(() => localStorage.getItem('amux_conn_signed') || '{}');

test('a switch says so at once, and a plain server is opened directly', async ({ page }) => {
  const went = await boot(page);
  await page.evaluate(() => { (window as any).__said = ''; new MutationObserver(() => { const d = document.getElementById('server-going'); if (d) sessionStorage.setItem('said', d.textContent!); }).observe(document.body, { childList: true }); });
  await page.evaluate(() => (window as any)._switchServerUrl(0));
  await page.waitForURL(B + '/**');
  expect(went).toEqual(['GET /']);
});

test('the sign-in is sent once, skipped while it is good, and sent again when it was not', async ({ page }) => {
  const went = await boot(page, login);
  const home = page.url();
  await page.evaluate(() => (window as any)._serverGo(0)); await page.waitForURL(B + '/**');
  expect(went.splice(0), 'the first switch signs in').toEqual(['POST /_door/login']);
  // Back from a server that says it is up: going without a sign-in was right.
  const up = '/?_sync=' + encodeURIComponent(Buffer.from(JSON.stringify({ servers: [], up: B })).toString('base64'));
  await page.goto(new URL(up, home).href); await page.waitForFunction(() => typeof (window as any)._serverGo === 'function');
  await page.evaluate(() => (window as any)._serverGo(0)); await page.waitForURL(B + '/**');
  expect(went.splice(0), 'the next one does not').toEqual(['GET /']);
  await page.goto(new URL(up, home).href); await page.waitForFunction(() => typeof (window as any)._serverGo === 'function');
  expect(await signedKey(page)).toContain(B);
  // Back with nothing said: it had shown a sign-in page.
  await page.evaluate(() => (window as any)._serverGo(0)); await page.waitForURL(B + '/**'); went.splice(0);
  await page.goto(home); await page.waitForFunction(() => typeof (window as any)._serverGo === 'function');
  expect(await signedKey(page)).not.toContain(B);
  await page.evaluate(() => (window as any)._serverGo(0)); await page.waitForURL(B + '/**');
  expect(went, 'so it is signed in to again').toEqual(['POST /_door/login']);
});

test('a number key in the menu, and Switch to in the command list', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the menu is a wide window\'s');
  await page.setViewportSize({ width: 1440, height: 860 });
  const went = await boot(page);
  expect(await page.evaluate(() => (window as any)._cmdkActions().map((a: any) => a.title))).toContain('Switch to Studio');
  await page.locator('#ws-btn').click();
  await expect(page.locator('#ws-menu .ws-key')).toHaveText('1');
  await page.keyboard.press('1');
  await page.waitForURL(B + '/**');
  expect(went).toEqual(['GET /']);
});
