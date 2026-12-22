// Two things the Files tab got wrong on a slow page (main CI, 2026-12-19):
// opened before the server had said which folder is home, it showed "/" and stayed
// there; and a press made just after a row's menu opened did not close the menu.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { basename, join } from 'node:path';
import { tmpdir } from 'node:os';
import { cleanup } from './teardown';

async function homeAnswersLate(page: Page, dir: string) {
  let release = () => {};
  const gate = new Promise<void>(r => { release = r; });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(u => u.pathname === '/api/prefs' && u.searchParams.get('key') === 'files_cwd', async route => {
    if (route.request().method() !== 'GET') return route.continue();
    await gate;
    await route.fulfill({ json: { key: 'files_cwd', value: dir } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  return release;
}

test('Files opened before the home folder is known moves to it; a folder picked meanwhile stays', async ({ page }, info) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-home-late-')), picked = await mkdtemp(join(tmpdir(), 'amux-picked-'));
  await writeFile(join(dir, 'home.txt'), 'x');
  const crumb = page.locator('#files-breadcrumb');
  try {
    let release = await homeAnswersLate(page, dir);
    await page.evaluate(() => (window as any).switchView('files'));
    await expect(crumb).toHaveText(/^\s*\/\s*$/);
    release();
    await expect(crumb).toContainText(basename(dir));
    await expect(page.locator('#files-body .fe-row').filter({ hasText: 'home.txt' })).toBeVisible();

    await page.unrouteAll({ behavior: 'ignoreErrors' });
    await page.goto('about:blank');
    // The reload also asks for the folder this tab last showed. On CI that answer came after
    // the pick and put the old folder back, so here it always comes after it.
    let lsAnswered = () => {};
    const oldFolderAnswered = new Promise<void>(r => { lsAnswered = r; });
    await page.route(u => u.pathname === '/api/ls' && u.searchParams.get('path') === dir, async route => {
      await new Promise(r => setTimeout(r, 1500));
      await route.continue();
      lsAnswered();
    });
    release = await homeAnswersLate(page, dir);
    await page.evaluate(() => (window as any).switchView('files'));
    await page.evaluate(d => (window as any).loadFiles(d), picked);
    await expect(crumb).toContainText(basename(picked));
    await oldFolderAnswered;
    const answered = page.waitForResponse(r => r.url().includes('key=files_cwd'));
    release();
    await answered;
    await page.waitForTimeout(500);
    await expect(crumb).toContainText(basename(picked));
  } finally {
    await cleanup('remove temp folders', async () => { await rm(dir, { recursive: true, force: true }); await rm(picked, { recursive: true, force: true }); }, info);
  }
});

test('a press outside closes a row menu even straight after it opened', async ({ page }, info) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-row-menu-'));
  await writeFile(join(dir, 'a.txt'), 'x');
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    await page.evaluate(() => (window as any).switchView('files'));
    await page.evaluate(d => (window as any).loadFiles(d), dir);
    const btn = page.locator('#files-body [data-path$="/a.txt"] .fe-menu-btn');
    await expect(btn).toBeVisible();
    // The press is handled in the same turn as the click that opened the menu.
    const open = await btn.evaluate((b: HTMLElement) => {
      b.click();
      const n = document.querySelectorAll('.explore-menu-popup').length;
      document.body.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true }));
      return n;
    });
    expect(open, 'the menu opened').toBe(1);
    await expect(page.locator('.explore-menu-popup')).toHaveCount(0);
    await btn.click();
    await expect(page.locator('.explore-menu-popup'), 'the click that opens it does not close it').toBeVisible();
  } finally { await cleanup('remove temp folder', () => rm(dir, { recursive: true, force: true }), info); }
});
