// amux-files-preview, owner 2026-12-05 (via amux-file-ux): "intuitive zoom" in
// the image viewer. A click zoomed to one fixed level and the only other way was
// Ctrl+scroll, whose ~2.7x jump per mouse notch felt like the browser zooming.
// Now the wheel (and Ctrl+wheel, a pinch, anywhere over the viewer) zooms the
// image around the cursor, a mouse drags to pan, double-click toggles, + − 0
// are keys, 1x (fit) to 8x, and a "150%" label shows for a second while it
// changes. No controls sit on the image (owner's call). The same holds in the
// Files drawer. Changing image starts at fit, and the neighbours load ahead.
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { deflateSync } from 'node:zlib';
import { test, expect, type Page, type Locator } from './fixtures';
import { cleanup } from './teardown';

// A real-sized PNG (a gradient), so fit is well below the natural size and pan has room.
function crc32(buf: Buffer) { let crc = 0xffffffff; for (const b of buf) { let c = (crc ^ b) & 0xff; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; crc = (crc >>> 8) ^ c; } return (crc ^ 0xffffffff) >>> 0; }
function chunk(type: string, data: Buffer) { const len = Buffer.alloc(4); len.writeUInt32BE(data.length); const td = Buffer.concat([Buffer.from(type), data]); const crc = Buffer.alloc(4); crc.writeUInt32BE(crc32(td)); return Buffer.concat([len, td, crc]); }
function png(w: number, h: number) {
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) { const o = y * (w * 3 + 1) + 1 + x * 3; raw[o] = (x * 255) / w; raw[o + 1] = (y * 255) / h; raw[o + 2] = 128; }
  const ihdr = Buffer.alloc(13); ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', ihdr), chunk('IDAT', deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}

const isPhone = () => test.info().project.name === 'ios-safari';
const scale = (wrap: Locator) => wrap.evaluate(w => (w as any)._zoom.scale() as number);
const rect = (img: Locator) => img.evaluate(i => { const r = i.getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height }; });

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-image-zoom-'));
  const big = png(1600, 1000);
  for (const n of ['a.png', 'b.png', 'c.png']) await writeFile(join(dir, n), big);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(page.locator('#files-body .fe-row').filter({ hasText: 'c.png' })).toBeVisible();
  return dir;
}

// Wheel, label, keys, drag and double-click on the zoomable image in `root`;
// `outside` is a point over the same host but off the image's frame.
async function exercise(page: Page, root: string, outside: string) {
  const wrap = page.locator(root + ' .img-zoom-wrap');
  const img = wrap.locator('img');
  const label = wrap.locator('.img-zoom-level');
  await expect.poll(() => img.evaluate(i => (i as HTMLImageElement).naturalWidth)).toBe(1600);
  // No controls over the preview, and no level shown at rest.
  await expect(wrap.locator('button')).toHaveCount(0);
  await expect(label).not.toHaveClass(/show/);

  // A plain wheel notch is one ~20% step, not a 2.7x jump.
  const r0 = await rect(img);
  const cx = r0.x + r0.w * 0.25, cy = r0.y + r0.h * 0.3;
  await page.mouse.move(cx, cy);
  await page.mouse.wheel(0, -100);
  await expect.poll(() => scale(wrap)).toBeGreaterThan(1.1);
  const s1 = await scale(wrap);
  expect(s1).toBeLessThan(1.4);
  // The level shows while it changes, then goes.
  await expect(label).toHaveClass(/show/);
  await expect(label).toHaveText(Math.round(s1 * 100) + '%');
  await expect(label).not.toHaveClass(/show/, { timeout: 2500 });
  // Once the image overflows the frame both ways, the point under the cursor
  // stays under it. (Smaller than the frame, it stays centred instead.)
  for (let i = 0; i < 5; i++) await page.mouse.wheel(0, -100);
  await expect.poll(() => scale(wrap)).toBeGreaterThan(2.5);
  const ra = await rect(img);
  const u = (cx - ra.x) / ra.w, v = (cy - ra.y) / ra.h;
  await page.mouse.wheel(0, -100);
  await expect.poll(() => scale(wrap)).toBeGreaterThan(3);
  const rb = await rect(img);
  expect(Math.abs((cx - rb.x) / rb.w - u)).toBeLessThan(0.005);
  expect(Math.abs((cy - rb.y) / rb.h - v)).toBeLessThan(0.005);
  // Clamped at 8x, and back down to fit, not below.
  for (let i = 0; i < 20; i++) await page.mouse.wheel(0, -100);
  await expect.poll(() => scale(wrap)).toBe(8);
  for (let i = 0; i < 20; i++) await page.mouse.wheel(0, 100);
  await expect.poll(() => scale(wrap)).toBe(1);

  // Ctrl+wheel (what a trackpad pinch sends) over the header zooms the image, not the page.
  const o = (await page.locator(outside).boundingBox())!;
  await page.mouse.move(o.x + o.width / 2, o.y + o.height / 2);
  await page.keyboard.down('Control');
  await page.mouse.wheel(0, -20);
  await page.keyboard.up('Control');
  await expect.poll(() => scale(wrap)).toBeGreaterThan(1.1);

  // Keys: 0 fits, + and − zoom.
  await page.keyboard.press('0');
  await expect.poll(() => scale(wrap)).toBe(1);
  await page.keyboard.press('+');
  await expect.poll(() => scale(wrap)).toBeCloseTo(1.5, 2);
  await page.keyboard.press('-');
  await expect.poll(() => scale(wrap)).toBe(1);
  for (let i = 0; i < 3; i++) await page.keyboard.press('+');
  await expect.poll(() => scale(wrap)).toBeCloseTo(3.375, 2);

  // A mouse drag pans the zoomed image.
  const before = await rect(img);
  const box = (await wrap.boundingBox())!;
  const mx = box.x + box.width / 2, my = box.y + box.height / 2;
  await page.mouse.move(mx, my);
  await page.mouse.down();
  await page.mouse.move(mx - 80, my - 40, { steps: 6 });
  await page.mouse.up();
  const after = await rect(img);
  expect(Math.abs(after.x - (before.x - 80))).toBeLessThan(3);
  expect(Math.abs(after.y - (before.y - 40))).toBeLessThan(3);

  // Double-click toggles between fit and zoomed in.
  await page.mouse.dblclick(mx, my);
  await expect.poll(() => scale(wrap)).toBe(1);
  await page.mouse.dblclick(mx, my);
  await expect.poll(() => scale(wrap)).toBeGreaterThan(2);

  // Zoomed in, Right still steps, and the next image opens at fit.
  await page.keyboard.press('ArrowRight');
  await expect.poll(() => scale(page.locator(root + ' .img-zoom-wrap'))).toBe(1);
}

test('the viewer: wheel and pinch zoom the image around the cursor, drag pans, keys, a brief level, no controls', async ({ page }, info) => {
  test.skip(isPhone(), 'the phone keeps pinch, double-tap and swipe (below)');
  test.setTimeout(90_000);
  const dir = await setup(page);
  try {
    await page.locator('#files-body .fe-row').filter({ hasText: 'a.png' }).dblclick();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    // The next image is loaded ahead, into the store the viewer opens from first.
    await expect.poll(() => page.evaluate(p => eval('_idb').getFile(p).then((c: any) => !!(c && c.data && c.data.data_url)), join(dir, 'b.png')), { timeout: 10_000 }).toBe(true);
    await exercise(page, '#file-body', '#file-title');
    await expect(page.locator('#file-title')).toHaveText('b.png');
    await page.keyboard.press('+');
    await page.keyboard.press('+');
    await page.screenshot({ path: info.outputPath('zoom-viewer.png') });
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('the drawer zooms the same way', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only');
  test.setTimeout(90_000);
  const dir = await setup(page);
  try {
    await page.locator('#files-body .fe-row').filter({ hasText: 'a.png' }).click();
    await expect(page.locator('#fe-drawer')).toBeVisible();
    await exercise(page, '#fe-drawer-body', '#fe-drawer-name');
    await expect(page.locator('#fe-drawer-name')).toHaveText('b.png');
    // Enter still opens the full viewer.
    await page.keyboard.press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('on the phone nothing covers the image and double-tap still zooms', async ({ page }) => {
  test.skip(!isPhone(), 'the ios-safari target');
  const dir = await setup(page);
  try {
    await page.locator('#files-body .fe-row').filter({ hasText: 'a.png' }).click();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    const wrap = page.locator('#file-body .img-zoom-wrap');
    await expect(wrap.locator('button')).toHaveCount(0);
    await expect(wrap.locator('.img-zoom-level')).not.toHaveClass(/show/);
    // Double-tap: two real touches inside 300ms on the image. Both are sent at once: a
    // locator's tap checks the element first, which on a loaded host put the second
    // touch past the 300ms (ios-safari CI, 2026-12-23).
    const img = wrap.locator('img');
    await expect.poll(() => img.evaluate(i => (i as HTMLImageElement).naturalWidth)).toBe(1600);
    const b = (await img.boundingBox())!;
    const at = [b.x + b.width / 2, b.y + b.height / 2] as const;
    await Promise.all([page.touchscreen.tap(...at), page.touchscreen.tap(...at)]);
    await expect.poll(() => scale(wrap)).toBeGreaterThan(2);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
