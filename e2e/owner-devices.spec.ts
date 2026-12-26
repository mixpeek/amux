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

  // Each row has a checkbox for selection.
  const cbs = page.locator('.owner-device-cb');
  await expect(cbs).toHaveCount(3);
  const selectAll = page.locator('#owner-devices-select-all');
  await expect(selectAll).toBeVisible();

  // Select all checks every box and shows the bulk bar.
  await selectAll.check();
  for (let i = 0; i < 3; i++) await expect(cbs.nth(i)).toBeChecked();
  await expect(page.locator('#owner-devices-bulk')).toBeVisible();
  await expect(page.locator('#owner-devices-count')).toContainText('3 of 3 selected');

  // Uncheck one: select-all becomes indeterminate, count updates.
  await cbs.nth(0).uncheck();
  await expect(page.locator('#owner-devices-count')).toContainText('2 of 3 selected');
  expect(await selectAll.evaluate((el: HTMLInputElement) => el.indeterminate)).toBe(true);

  // Uncheck all: bulk bar hides. A half-selected box already reads unchecked, so
  // it is filled first; uncheck() on it would press nothing.
  await selectAll.check();
  await selectAll.uncheck();
  await expect(page.locator('#owner-devices-bulk')).not.toBeVisible();

  await page.screenshot({ path: info.outputPath('devices.png') });
  await page.evaluate(() => { (window as any).showConfirm = async () => true; });

  // Per-row sign out still works.
  await rows.nth(1).getByRole('button', { name: 'Sign out' }).click();
  await expect(rows).toHaveCount(2);
  expect(ended).toEqual(['phone']);
});
