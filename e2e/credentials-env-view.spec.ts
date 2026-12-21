// Owner, 2026-12-21: ~/.amux/server.env opened to "Error: access denied" on
// the phone ("this shouldn't be happening"). The owner opens amux's own
// credentials file read-only with its values hidden, can show them on
// request, and nothing of it is kept on the device. A worker is still refused.
//
// A seeded file whose name starts with server.env takes the same path, so
// the test server's real server.env is never touched.
import { test, expect } from './fixtures';
import * as fs from 'fs';
import * as path from 'path';

test('the owner opens server.env with values hidden; a worker cannot', async ({ page, request }, info) => {
  const home = info.project.metadata.home as string;
  const file = path.join(home, 'server.env.e2e');
  const secret = `sk-test-${Math.random().toString(36).slice(2, 10)}`;
  fs.writeFileSync(file, `# seeded by e2e\nE2E_FAKE_KEY=${secret}\nEMPTY_ONE=\n`);
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    const auth = { Authorization: `Bearer ${token}` };

    // A worker asking for it is refused, with the reason.
    const w = await request.get(`/api/file?path=${encodeURIComponent(file)}`, { headers: { ...auth, 'X-Amux-Session': 'some-worker' } });
    expect(w.status()).toBe(403);
    expect((await w.json()).error).toContain('only the owner');

    await page.waitForFunction("typeof openFilePreview === 'function'");
    await page.evaluate((p) => (window as any).openFilePreview(p), file);
    const body = page.locator('#file-body');
    await expect(body).toContainText('E2E_FAKE_KEY=');
    await expect(body).toContainText(`(${secret.length} characters)`);
    await expect(body).not.toContainText(secret);
    await expect(page.locator('#file-tab-edit')).toBeHidden();
    const toggle = page.locator('.file-env-toggle');
    await expect(toggle).toHaveText('Show values');
    if (page.viewportSize()!.width <= 600) {
      expect((await toggle.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(44);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
    }
    await page.screenshot({ path: info.outputPath('server-env-hidden.png') });
    await toggle.click();
    await expect(body).toContainText(secret);
    await expect(page.locator('.file-env-toggle')).toHaveText('Hide values');
    // Nothing of it is kept on the device.
    // _idb is a top-level const of app.js, so it is read by name, not off window.
    const kept = await page.evaluate(`_idb.getFile(${JSON.stringify(file)}).then(x => !!x).catch(() => false)`);
    expect(kept).toBe(false);
    await page.locator('.file-env-toggle').click();
    await expect(body).not.toContainText(secret);
  } finally {
    fs.rmSync(file, { force: true });
  }
});
