// Owner, 2026-12-06: "We should fix the preview dialog so there isn't a double
// scroll with the outer container and then the preview container. I think we
// should make the file explorer table take up the full view height and then the
// preview should also follow." The page scrolled the list while the drawer's
// text scrolled inside it. On desktop the Files view now ends at the bottom of
// the window: the list scrolls inside it, the page does not scroll, and the
// drawer is the list's full height. A phone keeps the page scroll (no drawer).
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const N = 80;
const fname = (i: number) => `f${String(i).padStart(2, '0')}.txt`;

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-one-scroll-'));
  for (let i = 0; i < N; i++) await writeFile(join(dir, fname(i)), 'line\n'.repeat(400));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(page.locator('#files-body .fe-row[data-type="file"]')).toHaveCount(N);
  return dir;
}
const boxes = (page: Page) => page.evaluate(() => {
  const r = (id: string) => { const b = document.getElementById(id)!.getBoundingClientRect(); return { top: Math.round(b.top), bottom: Math.round(b.bottom), h: Math.round(b.height) }; };
  const se = document.scrollingElement!, sc = document.getElementById('fe-scroll')!;
  return {
    inner: innerHeight, pad: parseFloat(getComputedStyle(document.body).paddingBottom) || 0,
    page: { sh: se.scrollHeight, ch: se.clientHeight }, list: { sh: sc.scrollHeight, ch: sc.clientHeight },
    view: r('files-view'), split: r('fe-split'), drawer: r('fe-drawer'), header: r('fe-col-headers'), scroll: r('fe-scroll'),
  };
});
// Where a file's row sits against the list's visible part, below the sticky header.
// Every file in the list, in the order shown. The default sort is newest first,
// and 80 files written in one loop can share a timestamp, so the order is read
// from the list rather than assumed from the names (a CI run stepped to the
// "last" file by name while f18 was last on screen).
const shownFiles = (page: Page) => page.evaluate(() =>
  Array.from(document.querySelectorAll('#files-body .fe-row[data-type="file"]')).map(r => (r as HTMLElement).dataset.path!.split('/').pop()!));
const rowPlace = (page: Page, n: string) => page.evaluate((n) => {
  const row = Array.from(document.querySelectorAll('#files-body .fe-row[data-type="file"]')).find(r => (r as HTMLElement).dataset.path!.endsWith('/' + n))!;
  const b = row.getBoundingClientRect(), hd = document.getElementById('fe-col-headers')!.getBoundingClientRect(), sc = document.getElementById('fe-scroll')!.getBoundingClientRect();
  return { clearOfHeader: b.top >= hd.bottom - 1, aboveBottom: b.bottom <= sc.bottom + 1 };
}, n);

test('desktop: the list scrolls inside the Files view, the page does not, and the drawer is the list\'s height', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'one scroll is the desktop layout; phones are below');
  await page.setViewportSize({ width: 1280, height: 800 });
  const dir = await setup(page);
  try {
    let b = await boxes(page);
    // The view ends at the bottom of the window, less the page's own padding.
    expect(Math.abs(b.view.bottom - (b.inner - b.pad))).toBeLessThanOrEqual(1);
    expect(b.page.sh).toBeLessThanOrEqual(b.page.ch);
    expect(b.list.sh).toBeGreaterThan(b.list.ch + 500);

    const shown = await shownFiles(page);
    expect(shown).toHaveLength(N);
    await page.locator('#files-body .fe-row').filter({ hasText: shown[3] }).click();
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[3]);
    await page.waitForTimeout(300);   // the drawer's slide-in
    b = await boxes(page);
    expect(b.page.sh).toBeLessThanOrEqual(b.page.ch);
    // The drawer runs from the top of the list to its bottom.
    expect(Math.abs(b.drawer.top - b.split.top)).toBeLessThanOrEqual(1);
    expect(Math.abs(b.drawer.bottom - b.split.bottom)).toBeLessThanOrEqual(1);
    expect(Math.abs(b.view.bottom - (b.inner - b.pad))).toBeLessThanOrEqual(1);
    await page.screenshot({ path: info.outputPath('one-scroll-desktop.png') });

    // The wheel over the list scrolls the list; the page stays put.
    await page.locator('#fe-scroll').hover();
    await page.mouse.wheel(0, 600);
    await expect.poll(() => page.evaluate(() => document.getElementById('fe-scroll')!.scrollTop)).toBeGreaterThan(0);
    expect(await page.evaluate(() => scrollY)).toBe(0);

    // Stepping to the last file brings its row into the list; stepping back to
    // the first brings it out from under the sticky header.
    await page.evaluate(() => document.getElementById('fe-scroll')!.scrollTop = 0);
    for (let i = 4; i < N; i++) await page.keyboard.press('ArrowDown');
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[N - 1]);
    expect(await rowPlace(page, shown[N - 1])).toEqual({ clearOfHeader: true, aboveBottom: true });
    for (let i = N - 1; i > 0; i--) await page.keyboard.press('ArrowUp');
    await expect(page.locator('#fe-drawer-name')).toHaveText(shown[0]);
    expect(await rowPlace(page, shown[0])).toEqual({ clearOfHeader: true, aboveBottom: true });
    expect(await page.evaluate(() => scrollY)).toBe(0);

    // A shorter window, then a narrower one (where the chrome above the view
    // gets shorter, so the view starts higher): the view and the drawer follow.
    const fits = async () => { const x = await boxes(page); return { bottom: Math.abs(x.view.bottom - (x.inner - x.pad)) <= 1, drawer: x.drawer.bottom === x.split.bottom, pageStill: x.page.sh <= x.page.ch }; };
    const fit = { bottom: true, drawer: true, pageStill: true };
    await page.setViewportSize({ width: 1280, height: 600 });
    await expect.poll(fits).toEqual(fit);
    const top = (await boxes(page)).view.top;
    await page.setViewportSize({ width: 640, height: 600 });
    await expect.poll(async () => (await boxes(page)).view.top, 'the chrome above the view is shorter at 640px').toBeLessThan(top);
    await expect.poll(fits).toEqual(fit);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('desktop: opened first at a narrow width, from a short page, the view still ends at the bottom', async ({ page }, info) => {
  // The chrome above the view is shorter at 640px than the 160px the CSS falls
  // back to, and the page it comes from is no taller than the window, so the
  // body does not change size: only measuring on entry gets the view right.
  test.skip(info.project.name !== 'desktop', 'one scroll is the desktop layout');
  await page.setViewportSize({ width: 640, height: 700 });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.locator('#tab-files').click();
  await expect.poll(async () => { const b = await boxes(page); return Math.abs(b.view.bottom - (b.inner - b.pad)); }).toBeLessThanOrEqual(1);
  const b = await boxes(page);
  expect(b.view.top, 'the case needs a view that starts above the 160px fallback').toBeLessThan(155);
});

test('phone: the page scrolls the list as before, with no drawer', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'the phone layout');
  const dir = await setup(page);
  try {
    const b = await boxes(page);
    // The view is as tall as its rows, so the page is what scrolls.
    expect(b.page.sh).toBeGreaterThan(b.page.ch + 500);
    expect(b.list.sh).toBeLessThanOrEqual(b.list.ch + 1);
    // Scrolled down the list, a resize leaves the page where it was. A narrower
    // phone, so the body changes size and the view is measured again.
    await page.evaluate(() => window.scrollTo(0, 400));
    const vp = page.viewportSize()!;
    await page.setViewportSize({ width: vp.width - 20, height: vp.height });
    await page.waitForTimeout(200);
    expect(await page.evaluate(() => scrollY)).toBeGreaterThan(300);
    await page.setViewportSize(vp);
    await page.locator('#files-body .fe-row').filter({ hasText: fname(3) }).click();
    if (info.project.name === 'ios-safari') await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await page.waitForTimeout(300);
    await expect(page.locator('#fe-drawer')).toBeHidden();
    if (info.project.name === 'ios-safari') await page.locator('#file-overlay button[aria-label="Close"]').click();
    await page.screenshot({ path: info.outputPath('one-scroll-phone.png') });
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
