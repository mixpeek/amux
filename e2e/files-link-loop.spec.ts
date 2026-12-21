// Owner, 2026-12-21 screenshot: on a Linux home where amux-GTM is a link back
// to ~, the Files breadcrumb read amux-GTM five times over and the recent row
// held three "amux-GTM" chips. A link back up the tree now opens the folder
// it really is, and the looped recent entries are dropped.
import { mkdtemp, mkdir, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a folder link back up the tree opens the real folder, once', async ({ page }, info) => {
  test.setTimeout(90_000);
  const dir = await mkdtemp(join(tmpdir(), 'amux-files-loop-'));
  await mkdir(join(dir, 'real'));
  await writeFile(join(dir, 'marker.txt'), 'home\n');
  await symlink(dir, join(dir, 'back'));
  await symlink(join(dir, 'real'), join(dir, 'elsewhere'));
  const looped = join(dir, 'back', 'back');
  await page.addInitScript(([k, v]) => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem(k, v); },
    ['amux_files_recent', JSON.stringify([{ path: join(dir, 'back', 'back', 'back'), type: 'dir', at: 1 }, { path: join(dir, 'real'), type: 'dir', at: 2 }])]);
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    await page.locator('#tab-files').click();
    await page.evaluate(p => (window as any).loadFiles(p), looped);
    const bar = page.locator('#files-breadcrumb');
    await expect(bar.locator('.fe-crumb').last()).toHaveText(dir.split('/').pop()!);
    await expect(bar).not.toContainText('back');
    await expect(page.locator('#files-body .fe-row').filter({ hasText: 'marker.txt' })).toBeVisible();
    const recent = await page.evaluate(() => JSON.parse(localStorage.getItem('amux_files_recent') || '[]').map((r: any) => r.path));
    expect(recent.some((p: string) => p.includes('/back/back')), JSON.stringify(recent)).toBe(false);
    expect(recent).toContain(join(dir, 'real'));
    // A link to somewhere else is an ordinary folder and keeps its own path.
    await page.evaluate(p => (window as any).loadFiles(p), join(dir, 'elsewhere'));
    await expect(bar.locator('.fe-crumb').last()).toHaveText('elsewhere');
    if (page.viewportSize()!.width <= 600) {
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)).toBe(true);
    }
  } finally {
    await cleanup('remove the test folders', () => rm(dir, { recursive: true, force: true }), info);
  }
});
