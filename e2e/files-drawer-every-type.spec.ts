// amux-files-preview, owner 2026-12-08, on a screenshot of the Files drawer
// showing an .mp4 as an icon card: "Update so the preview always shows a
// preview for every file type." The drawer now draws every kind the full
// viewer can, through the viewer's own renderers: a video and an audio file
// play inline (paused, never in the bottom player), a PDF and an HTML page are
// frames, Word and Excel files are drawn, any other binary shows what it is
// (an archive's entries, its bytes). Only a file nothing can draw keeps the
// card, and the card says why. Stepping off a video stops and releases it.
// The drawer is desktop only (a phone opens the full viewer), so this runs on
// the desktop project.
import { mkdtemp, writeFile, copyFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';
declare const _mediaKeepers: Set<{ label: string }>;

const FIX = join(__dirname, 'fixtures');
// A one-page PDF, written by hand (offsets need not be exact for a reader).
const PDF = '%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n'
  + '3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 200]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n'
  + '4 0 obj<</Length 44>>stream\nBT /F1 24 Tf 40 100 Td (Drawer PDF) Tj ET\nendstream endobj\n'
  + '5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n';
const FILES: Record<string, string | Buffer> = {
  'a-page.html': '<!doctype html><title>x</title><h1>Hello drawer</h1>',
  'c-doc.pdf': PDF,
  'f-blob.dat': Buffer.from([1, 2, 0, 0, 3, 4, 0, 5, 0x41, 0x42]),
  'g-book.djvu': Buffer.concat([Buffer.from('AT&TFORM'), Buffer.alloc(32)]),
};
const COPIES: Record<string, string> = {
  'b-clip.mp4': join(FIX, 'file-view-tiny.mp4'),
  'd-review.docx': join(FIX, 'office', 'review.docx'),
  'e-budget.xlsx': join(FIX, 'office', 'budget.xlsx'),
  'h-tone.m4a': join(FIX, 'media-fragmented.m4a'),
};
const body = (page: Page) => page.locator('#fe-drawer-body');
const keys = (page: Page) => page.locator('#fe-drawer-meta .fe-drawer-keys');
const row = (page: Page, n: string) => page.locator('#files-body .fe-row').filter({ has: page.locator('.fe-cell-name', { hasText: new RegExp('^' + n.replace(/[.]/g, '\\.') + '$') }) });

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-drawer-types-'));
  for (const [n, c] of Object.entries(FILES)) await writeFile(join(dir, n), c);
  for (const [n, src] of Object.entries(COPIES)) await copyFile(src, join(dir, n));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.evaluate(() => localStorage.removeItem('amux_files_drawer_w'));
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(page.locator('#files-body .fe-row[data-type="file"]')).toHaveCount(Object.keys(FILES).length + Object.keys(COPIES).length);
  return dir;
}
async function show(page: Page, n: string) {
  await row(page, n).click();
  await expect(page.locator('#fe-drawer-name')).toHaveText(n);
}

test('desktop: the drawer previews every type the viewer can draw; the rest is a card that says why', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only');
  test.setTimeout(120_000);
  const dir = await setup(page);
  try {
    // A video plays inline, paused, from the authed raw stream.
    await show(page, 'b-clip.mp4');
    const video = body(page).locator('video.file-video');
    await expect(video).toHaveCount(1);
    await expect(video).toHaveAttribute('src', /\/api\/file\/raw\?path=.*b-clip\.mp4/);
    await expect(video).toHaveAttribute('controls', '');
    expect(await video.evaluate(v => (v as HTMLVideoElement).paused && !(v as HTMLVideoElement).autoplay)).toBe(true);
    await expect(keys(page)).toContainText('Space plays/pauses');
    await expect.poll(() => video.evaluate(v => (v as HTMLVideoElement).readyState), { timeout: 15000 }).toBeGreaterThan(0);
    // Inside the drawer: nothing wider than it.
    const d = (await page.locator('#fe-drawer').boundingBox())!, vb = (await video.boundingBox())!;
    expect(vb.x).toBeGreaterThanOrEqual(d.x - 1);
    expect(vb.x + vb.width).toBeLessThanOrEqual(d.x + d.width + 1);
    expect(vb.y + vb.height).toBeLessThanOrEqual(d.y + d.height + 1);
    await page.waitForTimeout(300);
    await page.screenshot({ path: info.outputPath('drawer-video-desktop.png') });
    // Space plays it; Space again pauses it. The bottom player is untouched.
    await page.locator('#fe-drawer-name').click();
    await page.keyboard.press(' ');
    await expect.poll(() => video.evaluate(v => !(v as HTMLVideoElement).paused)).toBe(true);
    await page.keyboard.press(' ');
    await expect.poll(() => video.evaluate(v => (v as HTMLVideoElement).paused)).toBe(true);
    expect(await page.evaluate(() => { const a = document.getElementById('amux-audio') as HTMLAudioElement | null; return !a || a.paused; })).toBe(true);

    // Stepping off a playing video stops it and releases its source.
    const old = await video.elementHandle();
    await page.keyboard.press(' ');
    await expect.poll(() => video.evaluate(v => !(v as HTMLVideoElement).paused)).toBe(true);
    await page.keyboard.press('ArrowDown');
    await expect(page.locator('#fe-drawer-name')).toHaveText('c-doc.pdf');
    await expect(body(page).locator('video')).toHaveCount(0);
    expect(await old!.evaluate(v => (v as HTMLVideoElement).paused && !(v as HTMLVideoElement).getAttribute('src'))).toBe(true);
    expect(await page.evaluate(() => [..._mediaKeepers].filter(k => k.label === 'fe-drawer-video').length)).toBe(0);

    // A PDF is a frame on the raw stream.
    const pdf = body(page).locator('iframe.pdf-native');
    await expect(pdf).toHaveCount(1);
    await expect(pdf).toHaveAttribute('src', /\/api\/file\/raw-path\/.*c-doc\.pdf/);
    await expect(keys(page)).not.toContainText('Space');
    await page.waitForTimeout(800);
    await page.screenshot({ path: info.outputPath('drawer-pdf-desktop.png') });

    // An HTML page is a sandboxed frame, as in the viewer.
    await show(page, 'a-page.html');
    const html = body(page).locator('iframe');
    await expect(html).toHaveCount(1);
    await expect(html).toHaveAttribute('sandbox', /allow-scripts/);
    expect(await html.getAttribute('sandbox')).not.toContain('allow-same-origin');
    await expect.poll(() => html.getAttribute('src'), { timeout: 15000 }).toBeTruthy();

    // A Word document is drawn.
    await show(page, 'd-review.docx');
    await expect(body(page).locator('.office-doc')).toContainText('Quarterly review', { timeout: 30000 });

    // A spreadsheet is a table.
    await show(page, 'e-budget.xlsx');
    await expect(body(page).locator('table').first()).toBeVisible({ timeout: 30000 });

    // An unknown binary shows its bytes, as the viewer does.
    await show(page, 'f-blob.dat');
    await expect(body(page).locator('.binprev-hex')).toContainText('00000000', { timeout: 15000 });

    // A file nothing can draw is a card, and the card says why.
    await show(page, 'g-book.djvu');
    const card = body(page).locator('.fe-drawer-card');
    await expect(card).toContainText('No preview for this type');
    await expect(card.locator('.fe-drawer-card-why')).toContainText('cannot be shown in a browser');
    await expect(card.getByRole('button', { name: 'Open' })).toBeVisible();

    // Audio plays in the drawer, paused, never in the bottom player.
    await show(page, 'h-tone.m4a');
    const audio = body(page).locator('audio');
    await expect(audio).toHaveCount(1);
    await expect(audio).toHaveAttribute('src', /\/api\/file\/(raw|hls)\?path=.*h-tone\.m4a/);
    expect(await audio.evaluate(a => (a as HTMLAudioElement).paused)).toBe(true);
    await expect(page.locator('#amux-audio-bar')).not.toBeVisible();
    await expect(keys(page)).toContainText('Space plays/pauses');

    // Closing the drawer releases the audio.
    const oldAudio = await audio.elementHandle();
    await page.keyboard.press('Escape');
    await expect(page.locator('#fe-drawer')).toBeHidden();
    expect(await oldAudio!.evaluate(a => (a as HTMLAudioElement).paused && !(a as HTMLAudioElement).getAttribute('src'))).toBe(true);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('desktop: a narrow drawer keeps a video and a PDF inside it', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only');
  test.setTimeout(60_000);
  await page.setViewportSize({ width: 820, height: 700 });
  const dir = await setup(page);
  try {
    await page.evaluate(() => localStorage.setItem('amux_files_drawer_w', '280'));
    await show(page, 'b-clip.mp4');
    const d = (await page.locator('#fe-drawer').boundingBox())!;
    for (const sel of ['video.file-video']) {
      const b = (await body(page).locator(sel).boundingBox())!;
      expect(b.x + b.width).toBeLessThanOrEqual(d.x + d.width + 1);
      expect(b.y + b.height).toBeLessThanOrEqual(d.y + d.height + 1);
    }
    await page.waitForTimeout(300);
    await page.screenshot({ path: info.outputPath('drawer-video-narrow.png') });
    await show(page, 'c-doc.pdf');
    const b = (await body(page).locator('iframe.pdf-native').boundingBox())!;
    expect(b.x + b.width).toBeLessThanOrEqual(d.x + d.width + 1);
    expect(b.y + b.height).toBeLessThanOrEqual(d.y + d.height + 1);
    // Headless Chromium draws no native PDF, so the page-by-page renderer
    // (the viewer's own setting) shows what a PDF looks like in the drawer.
    await page.evaluate(() => localStorage.setItem('amux_pdf_viewer', 'pdfjs'));
    await show(page, 'b-clip.mp4');
    await show(page, 'c-doc.pdf');
    const canvas = body(page).locator('canvas.pdf-page').first();
    await expect(canvas).toBeVisible({ timeout: 30000 });
    const cb = (await canvas.boundingBox())!;
    expect(cb.x + cb.width).toBeLessThanOrEqual(d.x + d.width + 1);
    await page.evaluate(() => localStorage.removeItem('amux_pdf_viewer'));
    await page.screenshot({ path: info.outputPath('drawer-pdf-narrow.png') });
    await show(page, 'd-review.docx');
    await expect(body(page).locator('.office-doc')).toContainText('Quarterly review', { timeout: 30000 });
    await page.screenshot({ path: info.outputPath('drawer-docx-narrow.png') });
    await show(page, 'e-budget.xlsx');
    await expect(body(page).locator('table').first()).toBeVisible({ timeout: 30000 });
    await page.screenshot({ path: info.outputPath('drawer-xlsx-narrow.png') });
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('phone: no drawer; a video opens the full viewer, which fits 375px', async ({ page }, info) => {
  test.skip(info.project.name !== 'mobile', 'the phone case');
  test.setTimeout(60_000);
  const dir = await setup(page);
  try {
    await row(page, 'b-clip.mp4').click();
    await page.waitForTimeout(300);
    await expect(page.locator('#fe-drawer')).toBeHidden();
    await page.evaluate(p => (window as any).openFilePreview(p), join(dir, 'b-clip.mp4'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    const v = (await page.locator('#file-body video').boundingBox())!;
    expect(v.x + v.width).toBeLessThanOrEqual(376);
    await page.waitForTimeout(300);
    await page.screenshot({ path: info.outputPath('phone-video.png') });
    await page.evaluate(p => (window as any).openFilePreview(p), join(dir, 'c-doc.pdf'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await page.waitForTimeout(800);
    await page.screenshot({ path: info.outputPath('phone-pdf.png') });
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
