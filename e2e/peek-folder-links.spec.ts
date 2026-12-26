// Owner, 2026-12-05: a worker answered with a folder,
// "/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots/", and it
// was plain text: "when an agent provides a path, it should open directly ...
// I should be able to open this and have it directly bring me into the file
// explorer." Output linked only paths with an extension. A folder now links and
// opens the worker's Files tab at it; an extensionless path that turns out to be a file
// opens in the viewer instead.
//
// Rendered through the shipped pipeline (_peekHtml) and clicked in the same
// evaluate, because the peek body repaints on a poll (see peek-path-links.spec.ts).
import { mkdtemp, mkdir, writeFile, rm, realpath } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==', 'base64');
// The worker's own Files tab, under its tab row: the global Files page is not
// entered (owner, 2026-12-24).
const inWorkerFiles = (page: Page) => page.evaluate(() => (0, eval)('_peekTab') === 'files' && (0, eval)('activeView') !== 'files'
  && document.getElementById('files-view')!.parentElement!.id === 'peek-files-panel');

async function renderAndClick(page: Page, raw: string) {
  return page.evaluate((text) => {
    const w = window as any;
    if (!document.getElementById('peek-overlay')!.classList.contains('active')) w.openPeek('e2e-probe');
    const body = document.getElementById('peek-body')!;
    body.innerHTML = w._peekHtml(text);
    const a = body.querySelector('.file-link') as HTMLElement | null;
    const out = { text: a?.textContent || '', dir: a?.dataset.dir || '', href: a?.getAttribute('href') || '' };
    a?.click();
    return out;
  }, raw);
}

test('a folder in worker output opens the worker\'s Files tab at that folder', async ({ page }, info) => {
  // /private/var/... on a Mac: a home-like root, so the slashless form links too.
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'amux-folder-link-')));
  const shots = join(dir, 'screenshots');
  await mkdir(shots);
  await writeFile(join(shots, 'home.png'), PNG);
  await writeFile(join(dir, 'Makefile'), 'all:\n\techo hi\n');
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._peekHtml === 'function');
    await page.evaluate(() => (window as any).openPeek('e2e-probe'));
    await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });

    // 1. With the trailing slash, quoted, as the worker wrote it.
    const one = await renderAndClick(page, `The screenshots are in "${shots}/".`);
    expect(one.text).toBe(shots + '/');
    expect(one.dir).toBe('1');
    expect(decodeURIComponent(one.href.split('#')[1] || '')).toBe('path=' + shots);
    await expect.poll(() => inWorkerFiles(page)).toBe(true);
    await expect(page.locator('#files-body .fe-row').filter({ hasText: 'home.png' })).toBeVisible();
    expect(await page.evaluate(() => eval('_filesPath'))).toBe(shots);
    await expect(page.locator('#peek-overlay')).toHaveClass(/active/);
    await page.screenshot({ path: info.outputPath('folder-link-files.png') });

    // 2. No slash, under a home-like root: still the folder.
    const two = await renderAndClick(page, `cd ${shots} and look`);
    expect(two.dir).toBe('1');
    await expect.poll(() => page.evaluate(() => eval('_filesPath'))).toBe(shots);
    expect(await inWorkerFiles(page)).toBe(true);

    // 3. No slash and no extension, but a file: the viewer opens it.
    const three = await renderAndClick(page, `edit ${join(dir, 'Makefile')} next`);
    expect(three.text).toBe(join(dir, 'Makefile'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toHaveText('Makefile');
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
