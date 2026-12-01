// Reopening an HTML file shows what is on disk now (owner, 2026-12-01): a
// design page regenerated four times in 70 minutes kept showing its first
// version in the file viewer for over an hour. The page sat under
// `.worktrees/`, so the site view was refused (hidden folder) and the viewer
// framed /api/file/raw-path/<file>, a URL that does not change when the file
// does, served `max-age=3600, immutable`. Both paths are driven here in one
// page, so the browser's HTTP cache is live between the two opens.
import { test, expect } from './fixtures';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

async function signIn(page: import('@playwright/test').Page) {
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  await page.goto('/?_token=' + encodeURIComponent(token));
  await page.waitForURL(/_fresh=1/, { timeout: 20000 });
}

const page1 = (h: string) => `<!doctype html><html><head><title>t</title></head><body><h1>${h}</h1></body></html>`;

for (const [name, sub] of [
  ['a folder amux serves as a site', ['design']],
  ['a hidden folder (no site view, the raw-path fallback)', ['.worktrees', 'feature', 'design']],
] as const) {
  test(`reopening an HTML file after it changed on disk shows the new version: ${name}`, async ({ page }) => {
    const dir = fs.mkdtempSync(path.join(os.homedir(), 'viewer-fresh-'));
    const folder = path.join(dir, ...sub);
    fs.mkdirSync(folder, { recursive: true });
    const file = path.join(folder, 'index.html');
    try {
      await signIn(page);
      fs.writeFileSync(file, page1('Members only'));
      await page.evaluate(f => (window as any).openFilePreview(f), file);
      const frame = page.frameLocator('.file-html-preview iframe');
      await expect(frame.locator('h1')).toHaveText('Members only', { timeout: 20000 });
      const first = await page.locator('.file-html-preview iframe').getAttribute('src');

      // Regenerated on disk, same length, within the same second.
      fs.writeFileSync(file, page1('Everyone ok!'));
      await page.evaluate(() => (window as any).closeFilePreview());
      await page.evaluate(f => (window as any).openFilePreview(f), file);
      await expect(frame.locator('h1')).toHaveText('Everyone ok!', { timeout: 20000 });
      // Pin which path ran, so a green test names the path it covered.
      const src = await page.locator('.file-html-preview iframe').getAttribute('src');
      if (sub[0] === '.worktrees') expect(new URL(src!, page.url()).pathname).toContain('/api/file/raw-path/');
      else expect(new URL(src!, page.url()).pathname).toMatch(/^\/app\/[0-9a-f]{32}\//);
      expect(first).not.toBe(src);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
}
