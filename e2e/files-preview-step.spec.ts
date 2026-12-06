// amux-files-preview, owner 2026-12-05: "after opening an image, Left and Right
// should go to the previous and next item in the folder, at least for images,
// so I can sort through them." The viewer steps through the images and videos
// of the Files list in the order shown; text files keep their arrow keys. On a
// phone a sideways swipe steps and a swipe down closes.
import { mkdtemp, writeFile, mkdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==', 'base64');
const IMAGES = ['a.png', 'b.png', 'c.png', 'd.png', 'e.png'];
const title = (page: Page) => page.locator('#file-title');
const overlayPath = (page: Page) => page.evaluate(() => document.getElementById('file-overlay')!.dataset.path || '');
const isPhone = () => test.info().project.name === 'ios-safari';

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-preview-step-'));
  for (const n of IMAGES) await writeFile(join(dir, n), PNG);
  await writeFile(join(dir, 'notes.md'), '# notes\n\nleft and right stay here\n');
  await mkdir(join(dir, 'sub'));
  await writeFile(join(dir, 'sub', 'z.png'), PNG);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(page.locator('#files-body .fe-row').filter({ hasText: 'e.png' })).toBeVisible();
  return dir;
}
async function open(page: Page, name: string) {
  const row = page.locator('#files-body .fe-row').filter({ hasText: name });
  if (isPhone()) await row.click(); else await row.dblclick();
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
}
// The list order as shown: the steps must follow it, whatever the sort.
const shownImages = (page: Page) => page.evaluate(() =>
  Array.from(document.querySelectorAll('#files-body .fe-row[data-type="file"]'))
    .map(r => (r as HTMLElement).dataset.path!.split('/').pop()!).filter(n => n.endsWith('.png')));

test('Left and Right step through the folder\'s images in list order; text keeps its keys', async ({ page }) => {
  test.skip(isPhone(), 'keys: desktop and mobile Chromium; the phone swipes (below)');
  const dir = await setup(page);
  try {
    const order = await shownImages(page);
    expect(order.sort()).toEqual([...IMAGES].sort());
    const shown = await shownImages(page);
    await open(page, shown[1]);
    await expect(page.locator('#file-nav-count')).toHaveText('2 / 5');
    await expect(page.locator('#file-nav-prev')).toBeVisible();
    await expect(page.locator('#file-nav-next')).toBeVisible();

    await page.keyboard.press('ArrowRight');
    await expect(title(page)).toHaveText(shown[2]);
    await expect(page.locator('#file-nav-count')).toHaveText('3 / 5');
    // The double-click selected the row; the selection follows the file.
    await expect(page.locator('#files-body .fe-row.fsel-selected')).toHaveCount(1);
    await expect(page.locator('#files-body .fe-row.fsel-selected')).toContainText(shown[2]);

    await page.locator('#file-nav-next').click();
    await expect(title(page)).toHaveText(shown[3]);
    await page.keyboard.press('ArrowLeft');
    await page.keyboard.press('ArrowLeft');
    await page.keyboard.press('ArrowLeft');
    await expect(title(page)).toHaveText(shown[0]);
    await expect(page.locator('#file-nav-prev')).toBeDisabled();
    // At the first image Left stays put: it does not wrap or leave the viewer.
    await page.keyboard.press('ArrowLeft');
    await page.waitForTimeout(300);
    await expect(title(page)).toHaveText(shown[0]);
    // The subfolder's image is not a sibling.
    for (let i = 0; i < 6; i++) await page.keyboard.press('ArrowRight');
    await expect(title(page)).toHaveText(shown[4]);
    await expect(page.locator('#file-nav-next')).toBeDisabled();
    expect(await overlayPath(page)).toBe(join(dir, shown[4]));

    // Closing lands on the folder with the last image viewed selected.
    await page.keyboard.press('Escape');
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    await expect(page.locator('#files-body .fe-row.fsel-selected')).toContainText(shown[4]);

    // A text file: no buttons, and the arrows do not open another file.
    await open(page, 'notes.md');
    await expect(page.locator('#file-nav-next')).toBeHidden();
    await expect(page.locator('#file-nav-count')).toBeHidden();
    await page.keyboard.press('ArrowRight');
    await page.waitForTimeout(300);
    expect(await overlayPath(page)).toBe(join(dir, 'notes.md'));
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

// A touch gesture as the phone makes it. WebKit has no Touch constructor, so
// the events carry plain touch-point objects with the fields the handler reads.
async function swipe(page: Page, dx: number, dy: number) {
  await page.evaluate(([dx, dy]) => {
    const el = document.getElementById('file-overlay')!;
    const x = innerWidth / 2, y = innerHeight / 2;
    const fire = (type: string, cx: number, cy: number, down: boolean) => {
      const p = { identifier: 1, target: el, clientX: cx, clientY: cy, pageX: cx, pageY: cy };
      const ev = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(ev, 'touches', { value: down ? [p] : [] });
      Object.defineProperty(ev, 'targetTouches', { value: down ? [p] : [] });
      Object.defineProperty(ev, 'changedTouches', { value: [p] });
      el.dispatchEvent(ev);
    };
    fire('touchstart', x, y, true);
    for (let i = 1; i <= 6; i++) fire('touchmove', x + dx * i / 6, y + dy * i / 6, true);
    fire('touchend', x + dx, y + dy, false);
  }, [dx, dy]);
}

test('on the phone a sideways swipe steps through the images and a swipe down closes', async ({ page }) => {
  test.skip(!isPhone(), 'touch gestures: the ios-safari target');
  const dir = await setup(page);
  try {
    const shown = await shownImages(page);
    await open(page, shown[0]);
    await expect(page.locator('#file-nav-count')).toHaveText('1 / 5');
    const prev = page.locator('#file-nav-prev'), next = page.locator('#file-nav-next');
    for (const b of [prev, next]) {
      const box = (await b.boundingBox())!;
      expect(box.width, 'a 44px touch target').toBeGreaterThanOrEqual(44);
      expect(box.height).toBeGreaterThanOrEqual(44);
    }
    await swipe(page, -140, 4);
    await expect(title(page)).toHaveText(shown[1]);
    await swipe(page, -140, 4);
    await expect(title(page)).toHaveText(shown[2]);
    await swipe(page, 140, -4);
    await expect(title(page)).toHaveText(shown[1]);
    // A tap on the buttons steps too.
    await next.click();
    await expect(title(page)).toHaveText(shown[2]);
    // A swipe right does not close an image in a folder of images; a swipe down does.
    await swipe(page, 160, 0);
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await swipe(page, 0, 220);
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    expect(await page.evaluate(() => eval('activeView'))).toBe('files');

    // A text file keeps swipe-right-to-close.
    await open(page, 'notes.md');
    await swipe(page, 200, 0);
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
