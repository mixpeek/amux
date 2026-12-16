// The owner, 2026-12-14: "Add a way to enter a file path in file viewer like type
// one." The breadcrumb's pencil turns it into a path field: Enter opens a
// folder in the listing and a file in the viewer, a relative path is read from
// the folder on screen, and Escape puts the breadcrumb back.
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a path typed into the breadcrumb opens that folder or file', async ({ page }, info) => {
  test.setTimeout(90_000);
  const dir = await mkdtemp(join(tmpdir(), 'amux-files-path-'));
  await mkdir(join(dir, 'deep', 'inner'), { recursive: true });
  await writeFile(join(dir, 'deep', 'inner', 'leaf.txt'), 'typed path works\n');
  await writeFile(join(dir, 'LICENSE'), 'no extension, still a file\n');
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    await page.locator('#tab-files').click();
    await expect(page.locator('#files-body')).toBeVisible();
    await page.evaluate(p => (window as any).loadFiles(p), dir);
    const bar = page.locator('#files-breadcrumb');
    const edit = bar.locator('.fe-crumb-edit');
    await expect(edit).toBeVisible();

    // Escape gives the breadcrumb back unchanged.
    await edit.click();
    const field = bar.locator('.fe-path-input');
    await expect(field).toBeFocused();
    await expect(field).toHaveValue(dir + '/');
    await field.press('Escape');
    await expect(bar.locator('.fe-path-input')).toHaveCount(0);
    await expect(bar.locator('.fe-crumb').last()).toHaveText(dir.split('/').pop()!);

    // A relative folder path opens that folder in the listing.
    await bar.locator('.fe-crumb-edit').click();
    await bar.locator('.fe-path-input').fill('deep/inner');
    await bar.locator('.fe-path-input').press('Enter');
    await expect(bar.locator('.fe-crumb').last()).toHaveText('inner');
    await expect(page.locator('#files-body .fe-row').filter({ hasText: 'leaf.txt' })).toBeVisible();

    // An absolute file path opens the file in the viewer.
    await bar.locator('.fe-crumb-edit').click();
    await bar.locator('.fe-path-input').fill(join(dir, 'deep', 'inner', 'leaf.txt'));
    await bar.locator('.fe-path-input').press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toContainText('leaf.txt');
    await expect(page.locator('#file-body')).toContainText('typed path works');

    // A file with no extension is a file: the server says so, not the name.
    await page.evaluate(() => (window as any).closeFilePreview());
    await bar.locator('.fe-crumb-edit').click();
    await bar.locator('.fe-path-input').fill(join(dir, 'LICENSE'));
    await bar.locator('.fe-path-input').press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-body')).toContainText('no extension, still a file');
  } finally {
    await cleanup('remove temp folder', () => rm(dir, { recursive: true, force: true }), info);
  }
});
