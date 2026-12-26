// amux-files-preview, owner 2026-12-05: "when an image is clicked, keep the
// checkbox selection, but also open a preview in a drawer that slides in from
// the side, inside the page; resizable, especially on desktop." Desktop shows
// the drawer beside the list; a phone has no room for it and opens the viewer.
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==', 'base64');
const row = (page: Page, name: string) => page.locator('#files-body .fe-row').filter({ hasText: name });
const drawer = (page: Page) => page.locator('#fe-drawer');
const selected = (page: Page) => page.locator('#files-body .fe-row.fsel-selected');
const width = async (page: Page) => (await drawer(page).boundingBox())!.width;

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-preview-drawer-'));
  for (const n of ['a.png', 'b.png', 'c.png', 'd.png']) await writeFile(join(dir, n), PNG);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.evaluate(() => localStorage.removeItem('amux_files_drawer_w'));
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(row(page, 'd.png')).toBeVisible();
  return dir;
}
const shownImages = (page: Page) => page.evaluate(() =>
  Array.from(document.querySelectorAll('#files-body .fe-row[data-type="file"]'))
    .map(r => (r as HTMLElement).dataset.path!.split('/').pop()!).filter(n => n.endsWith('.png')));

test('desktop: a click on an image selects it and shows it in a resizable drawer beside the list', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only; the phone case is below');
  test.setTimeout(60_000);
  const dir = await setup(page);
  try {
    const shown = await shownImages(page);
    await row(page, shown[0]).click();
    await expect(selected(page)).toHaveCount(1);
    await expect(drawer(page)).toBeVisible();
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[0]);
    await expect(page.locator('#fe-drawer-count')).toHaveText('1 / 4');
    await expect.poll(() => page.locator('#fe-drawer-body img').evaluate(i => (i as HTMLImageElement).naturalWidth)).toBeGreaterThan(0);
    // Inside the page, beside the list: the list stays visible and is not covered.
    const list = (await page.locator('#fe-scroll').boundingBox())!, box = (await drawer(page).boundingBox())!;
    expect(list.width).toBeGreaterThan(300);
    expect(list.x + list.width).toBeLessThanOrEqual(box.x + 1);
    // Tall enough to see the picture: from where it sits to the window's bottom.
    expect(box.y + box.height).toBeGreaterThanOrEqual(page.viewportSize()!.height - 40);
    expect(await page.locator('#file-overlay').evaluate(e => e.classList.contains('active'))).toBe(false);
    await page.screenshot({ path: info.outputPath('drawer-desktop.png') });

    // Arrows step through the images; the single selection follows.
    await page.keyboard.press('ArrowRight');
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[1]);
    await expect(selected(page)).toHaveCount(1);
    await expect(selected(page)).toContainText(shown[1]);
    await page.locator('#fe-drawer-next').click();
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[2]);

    // (Text files and other kinds in the drawer: files-preview-text.spec.ts.)
    await row(page, shown[1]).click();
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[1]);

    // Multi-select (Cmd/Ctrl-click) keeps the drawer where it is; arrows leave the selection alone.
    await row(page, shown[3]).click({ modifiers: ['ControlOrMeta'] });
    await expect(selected(page)).toHaveCount(2);
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[1]);
    await page.keyboard.press('ArrowRight');
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[2]);
    await expect(selected(page)).toHaveCount(2);
    // Escape closes the drawer first, then clears the selection.
    await page.keyboard.press('Escape');
    await expect(drawer(page)).toBeHidden();
    await expect(selected(page)).toHaveCount(2);
    await page.keyboard.press('Escape');
    await expect(selected(page)).toHaveCount(0);

    // Resize by the left edge; the width is kept for the next visit on this device.
    await row(page, shown[0]).click();
    // The drawer reopened (Esc closed it above) and slides in; measure the grip
    // once it stops, or the drag starts beside it (seen once in a land gate run).
    await expect.poll(() => drawer(page).evaluate(el => el.getAnimations().length)).toBe(0);
    const w0 = await width(page);
    const grip = (await page.locator('#fe-drawer-grip').boundingBox())!;
    const gy = grip.y + grip.height / 2;
    await page.mouse.move(grip.x + grip.width / 2, gy);
    await page.mouse.down();
    await page.mouse.move(grip.x + grip.width / 2 - 150, gy, { steps: 8 });
    await page.mouse.up();
    const w1 = await width(page);
    expect(w1).toBeGreaterThan(w0 + 120);
    expect(Number(await page.evaluate(() => localStorage.getItem('amux_files_drawer_w')))).toBe(Math.round(w1));
    // Never past 70% of the view, so the list keeps a usable width.
    await page.mouse.move(grip.x + grip.width / 2 - 150, gy);
    await page.mouse.down();
    await page.mouse.move(5, gy, { steps: 8 });
    await page.mouse.up();
    const split = (await page.locator('#fe-split').boundingBox())!;
    expect(await width(page)).toBeLessThanOrEqual(Math.round(split.width * 0.7) + 1);
    await page.reload();
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    await page.locator('#tab-files').click();
    await page.evaluate(p => (window as any).loadFiles(p), dir);
    await row(page, shown[0]).click();
    const kept = Number(await page.evaluate(() => localStorage.getItem('amux_files_drawer_w')));
    expect(Math.abs((await width(page)) - kept)).toBeLessThanOrEqual(1);
    // Double-click on the edge resets it.
    await page.locator('#fe-drawer-grip').dblclick();
    expect(await page.evaluate(() => localStorage.getItem('amux_files_drawer_w'))).toBeNull();

    // Enter opens the full viewer; stepping there and closing leaves the drawer on the last image viewed.
    await page.keyboard.press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toHaveText(shown[0]);
    await page.keyboard.press('ArrowRight');
    await page.keyboard.press('ArrowRight');
    await expect(page.locator('#file-title')).toHaveText(shown[2]);
    await page.keyboard.press('Escape');
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    await expect(drawer(page)).toBeVisible();
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[2]);
    await expect(selected(page)).toContainText(shown[2]);

    // Going to another folder closes it.
    await page.evaluate(() => (window as any).loadFiles('/tmp'));
    await expect(drawer(page)).toBeHidden();
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('phone: no drawer; the list keeps the screen and a tap opens the viewer', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'desktop is above');
  const dir = await setup(page);
  try {
    const r = row(page, 'b.png');
    await r.click();
    if (info.project.name === 'ios-safari') {
      await expect(page.locator('#file-overlay')).toHaveClass(/active/);
      await page.locator('#file-overlay .file-overlay-header button[aria-label="Close"]').click();
    }
    await page.waitForTimeout(300);
    await expect(drawer(page)).toBeHidden();
    // The script's own gate, not only the stylesheet's: no drawer was opened at all.
    expect(await page.evaluate(() => eval('_fd.path')), 'the drawer opened on a phone').toBe('');
    const list = (await page.locator('#fe-scroll').boundingBox())!;
    const view = (await page.locator('#files-view').boundingBox())!;
    expect(list.width, 'the list keeps the whole width of the view').toBeGreaterThanOrEqual(view.width - 1);
    await page.screenshot({ path: info.outputPath('no-drawer-phone.png') });
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
