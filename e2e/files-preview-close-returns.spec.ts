// amux-files-preview, owner 2026-12-05: "after opening an image from the
// explorer, pressing X takes me back to the terminal instead of the Files
// explorer". The ✕ and the X key both stayed in Files in one sitting; it broke
// after the page reloaded with the image open (a deploy, a trial rebuild, an iOS
// resume). The boot read #path=<file> as a link pasted from outside, and closing
// that clears the address and goes to the worker view. Separately, the first
// Escape over a file opened from a selected row only cleared the selection.
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==', 'base64');
const view = (page: Page) => page.evaluate(() => eval('activeView') as string);
const hash = (page: Page) => page.evaluate(() => decodeURIComponent(location.hash));
const row = (page: Page, name: string) => page.locator('#files-body .fe-row').filter({ hasText: name });
// The scroll offset of every scrolled ancestor of the list, so the test does not
// need to know which element scrolls on which width.
const scrolls = (page: Page) => page.evaluate(() => {
  const out: number[] = [];
  for (let el: HTMLElement | null = document.getElementById('files-body'); el; el = el.parentElement) out.push(el.scrollTop);
  return out;
});

async function openFromRow(page: Page, name: string) {
  const r = row(page, name);
  await r.scrollIntoViewIfNeeded();
  // A touch device opens on a tap; a pointer selects on click and opens on a double-click.
  if (test.info().project.name === 'ios-safari') await r.click(); else await r.dblclick();
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  await expect(page.locator('#file-body img').first()).toBeVisible();
}

test('closing an image opened from Files returns to its folder, with selection and scroll kept, even after a reload', async ({ page }) => {
  test.setTimeout(90_000);
  const dir = await mkdtemp(join(tmpdir(), 'amux-preview-close-'));
  const names = Array.from({ length: 40 }, (_, i) => `img-${String(i).padStart(2, '0')}.png`);
  for (const n of names) await writeFile(join(dir, n), PNG);
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    await page.locator('#tab-files').click();
    await page.evaluate(p => (window as any).loadFiles(p), dir);
    await expect(row(page, 'img-39.png')).toBeVisible();

    // 1. The ✕ button, from far down the list: back in Files on the folder, scrolled where it was.
    await openFromRow(page, 'img-35.png');
    const before = await scrolls(page);
    expect(Math.max(...before), 'the list scrolled to reach img-35').toBeGreaterThan(0);
    await page.locator('#file-overlay .file-overlay-header button[aria-label="Close"]').click();
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    expect(await view(page)).toBe('files');
    expect(await hash(page)).toBe('#path=' + dir);
    expect(await scrolls(page)).toEqual(before);

    // 2. Escape over a file opened from a selected row closes the file first and keeps the selection.
    if (test.info().project.name !== 'ios-safari') {
      await row(page, 'img-30.png').click();
      await expect(row(page, 'img-30.png')).toHaveClass(/fsel-selected/);
      await openFromRow(page, 'img-30.png');
      await page.keyboard.press('Escape');
      await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
      await expect(row(page, 'img-30.png')).toHaveClass(/fsel-selected/);
      expect(await view(page)).toBe('files');
    }

    // 3. A reload with the image open (a deploy, an iOS resume), then ✕: still Files.
    // Files is in the page's history, the image opens, and the reload comes once the image is
    // there too, a third of a second later, as any person's is: that entry used to forget the
    // file was opened from Files.
    const place = () => page.evaluate(() => { const n = (0, eval)('_nav'); return n.list[n.pos]?.k; });
    await expect.poll(place).toBe('view');
    await openFromRow(page, 'img-35.png');
    await expect.poll(place).toBe('file');
    await page.reload();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/, { timeout: 15_000 });
    await expect(page.locator('#file-body img').first()).toBeVisible();
    await page.locator('#file-overlay .file-overlay-header button[aria-label="Close"]').click();
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    expect(await view(page), 'closing went to the worker view').toBe('files');
    expect(await hash(page)).toBe('#path=' + dir);
    await expect(row(page, 'img-35.png')).toBeVisible();

    // 4. A link from outside still closes to an empty address, as before (2026-11-23).
    await page.goto('about:blank');
    await page.goto('/#path=' + join(dir, 'img-01.png').split('/').map(encodeURIComponent).join('/'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/, { timeout: 15_000 });
    await page.locator('#file-overlay .file-overlay-header button[aria-label="Close"]').click();
    await expect.poll(() => hash(page)).toBe('');
    expect(await view(page)).toBe('sessions');
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
