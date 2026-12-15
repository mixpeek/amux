// A folder in the Files tab downloads as one zip (owner, 2026-12-14: "from a
// directory, to do a zip download"). The row ⋯ menu offers "Download as zip"
// on a folder only; the download is the server's streamed /api/file/zip, and
// the saved file is a real zip holding the folder. Runs in every project, the
// 375px phone included.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import { mkdtemp, writeFile, mkdir, rm, readFile } from 'node:fs/promises';
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { tmpdir } from 'node:os';

test('a folder row downloads as a zip that holds the folder', async ({ page }, info) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-fzip-'));
  try {
    await mkdir(join(dir, 'proj', 'src'), { recursive: true });
    await writeFile(join(dir, 'proj', 'readme.md'), '# hi');
    await writeFile(join(dir, 'proj', 'src', 'main.rs'), 'fn main() {}');
    await writeFile(join(dir, 'loose.txt'), 'x');
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._downloadFolderZip === 'function');
    await page.evaluate(() => (window as any).switchView('files'));
    await page.evaluate((d) => (window as any).loadFiles(d), dir);
    const row = (n: string) => page.locator(`#files-body [data-path$="/${n}"]`);
    await row('proj').waitFor();

    // A file's menu has no zip item; a folder's has exactly one.
    await row('loose.txt').locator('.fe-menu-btn').click();
    await expect(page.locator('.explore-menu-popup')).toBeVisible();
    await expect(page.locator('.explore-menu-item', { hasText: 'Download as zip' })).toHaveCount(0);
    await page.keyboard.press('Escape');
    await page.mouse.click(1, 1);
    await expect(page.locator('.explore-menu-popup')).toHaveCount(0);

    await row('proj').locator('.fe-menu-btn').click();
    const item = page.locator('.explore-menu-item', { hasText: 'Download as zip' });
    await expect(item).toHaveCount(1);
    // The menu fits the window, the phone included.
    const box = (await page.locator('.explore-menu-popup').boundingBox())!;
    expect(box.x + box.width).toBeLessThanOrEqual(page.viewportSize()!.width + 1);
    expect(box.y + box.height).toBeLessThanOrEqual(page.viewportSize()!.height + 1);
    await page.screenshot({ path: info.outputPath('folder-menu.png') });

    const [dl] = await Promise.all([page.waitForEvent('download'), item.click()]);
    expect(dl.suggestedFilename()).toBe('proj.zip');
    const saved = info.outputPath('proj.zip');
    await dl.saveAs(saved);
    const bytes = await readFile(saved);
    expect(bytes.subarray(0, 2).toString('latin1')).toBe('PK');
    const listing = execFileSync('unzip', ['-Z1', saved]).toString().split('\n').filter(Boolean).sort();
    expect(listing).toEqual(['proj/', 'proj/readme.md', 'proj/src/', 'proj/src/main.rs']);
    expect(execFileSync('unzip', ['-p', saved, 'proj/src/main.rs']).toString()).toBe('fn main() {}');
    await expect(page.locator('#toast')).toContainText('proj.zip');
  } finally {
    await cleanup('remove temp folder', () => rm(dir, { recursive: true, force: true }), info);
  }
});

test('a folder that is gone says so instead of saving an error as a zip', async ({ page }, info) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-fzip-'));
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._downloadFolderZip === 'function');
    let downloads = 0;
    page.on('download', () => { downloads++; });
    const ok = await page.evaluate((p) => (window as any)._downloadFolderZip(p), join(dir, 'missing'));
    expect(ok).toBe(false);
    await expect(page.getByText(/Zip download failed: folder not found/).first()).toBeVisible();
    expect(downloads).toBe(0);
  } finally {
    await cleanup('remove temp folder', () => rm(dir, { recursive: true, force: true }), info);
  }
});
