// Settings lists each device signed in as the owner and signs one out (GitHub
// #558). Issuing, expiry and revocation are tested on the server in
// api/owner_sessions.rs and api/connection.rs; the routes are answered here.
import { test, expect } from './fixtures';

test('the device list names each device and signs out only the chosen one', async ({ page }, info) => {
  const now = Date.now() / 1000;
  let list: any[] = [
    { id: 'me', current: true, shared: false, via: 'bearer', last_seen: now - 30, user_agent: 'Mozilla/5.0 (Macintosh) Chrome/143.0 Safari/537.36' },
    { id: 'phone', current: false, shared: false, via: 'cloudflare_access', last_seen: now - 7200, user_agent: 'Mozilla/5.0 (iPhone) Version/26 Safari/604.1' },
    { id: 'shared', current: false, shared: true, via: 'shared', last_seen: now, user_agent: '' },
  ];
  const ended: string[] = [];
  await page.route('**/api/connection/sessions**', async r => {
    if (r.request().method() === 'DELETE') {
      const id = new URL(r.request().url()).pathname.split('/').pop()!;
      ended.push(id); list = list.filter(s => s.id !== id);
      return r.fulfill({ json: { ok: true, ended: 1 } });
    }
    return r.fulfill({ json: { ok: true, measured: true, n_considered: list.length, sessions: list } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._ownerDevicesLoad === 'function');
  // Open the panel's section where it is, without depending on the menu path to it.
  await page.evaluate(() => {
    const fold = document.getElementById('owner-devices-fold') as HTMLDetailsElement;
    document.body.appendChild(fold);
    fold.style.cssText = 'position:fixed;inset:0;z-index:99999;background:var(--bg);overflow:auto';
    fold.open = true;
  });
  const rows = page.locator('.owner-device');
  await expect(rows).toHaveCount(3);
  await expect(rows.nth(0)).toContainText('Mac · Chrome (this device)');
  await expect(rows.nth(1)).toContainText('iPhone · Safari');
  await expect(rows.nth(1)).toContainText('Cloudflare Access');
  await expect(rows.nth(2)).toContainText('Devices signed in before this update');
  expect((await rows.nth(1).getByRole('button').boundingBox())!.height).toBeGreaterThanOrEqual(44);
  expect(await page.evaluate(() => document.getElementById('owner-devices')!.scrollWidth <= window.innerWidth)).toBe(true);
  await page.screenshot({ path: info.outputPath('devices.png') });
  await page.evaluate(() => { (window as any).showConfirm = async () => true; });
  await rows.nth(1).getByRole('button').click();
  await expect(rows).toHaveCount(2);
  expect(ended).toEqual(['phone']);
});
