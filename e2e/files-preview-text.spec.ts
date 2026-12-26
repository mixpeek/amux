// amux-files-preview, owner 2026-12-05 (via amux-file-ux): "Markdown, JSON,
// .txt and generally any text file should open in the preview, nicely
// formatted." The Files drawer showed images only and closed for anything else.
// Now a click on any file shows it there: text formatted with the viewer's own
// renderers (markdown rendered, JSON pretty-printed with a note when it does not
// parse, code highlighted, CSV as a table, .txt/.log as wrapped monospace), only
// the head of a big file (a Range request, with a bar to open it all), and the
// viewer's own renderers for anything else (files-drawer-every-type.spec.ts).
// Up/Down and Left/Right always step through every file;
// Space, PgUp/PgDn, Home/End and the wheel scroll a text preview. The full
// viewer keeps its arrow keys for text and gets no ‹ › there. Phones: no drawer.
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const PNG = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==', 'base64');
const BIG = 2 * 1024 * 1024;
const LINE = (i: number) => `line ${String(i).padStart(8, '0')} of the big log\n`;
const FILES: Record<string, string | Buffer> = {
  'a.png': PNG,
  'b.md': '---\ntitle: Plan\n---\n# The plan\n\nSome **bold** text and a [link](c.json).\n',
  'c.json': '{"name":"amux","n":1,"list":[1,2]}',
  'd.json': '{"name": "amux", oops}',
  'e.txt': 'plain words\nsecond line\n',
  'g.py': 'def f(x):\n    return x + 1\n',
  'h.csv': 'city,n\nParis,1\nRome,2\nOslo,3\n',
  'big.log': Array.from({ length: Math.ceil(BIG / LINE(0).length) }, (_, i) => LINE(i)).join(''),
  'k.zip': Buffer.concat([Buffer.from('PK\x03\x04'), Buffer.alloc(64)]),
  'page.html': '<!doctype html><title>x</title><p>hi</p>',
  'LICENSE': 'MIT License\n\nPermission is hereby granted\n',
  'blob.dat': Buffer.from([1, 2, 0, 0, 3, 4, 0, 5]),
};
const drawer = (page: Page) => page.locator('#fe-drawer');
const name = (page: Page) => page.locator('#fe-drawer-name');
const text = (page: Page) => page.locator('#fe-drawer-body .fe-drawer-text');
const row = (page: Page, n: string) => page.locator('#files-body .fe-row').filter({ has: page.locator('.fe-cell-name', { hasText: new RegExp('^' + n.replace('.', '\\.') + '$') }) });
// Every file in the list, in the order shown.
const shownFiles = (page: Page) => page.evaluate(() =>
  Array.from(document.querySelectorAll('#files-body .fe-row[data-type="file"]')).map(r => (r as HTMLElement).dataset.path!.split('/').pop()!));

async function setup(page: Page) {
  const dir = await mkdtemp(join(tmpdir(), 'amux-preview-text-'));
  for (const [n, c] of Object.entries(FILES)) await writeFile(join(dir, n), c);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
  await page.locator('#tab-files').click();
  await page.evaluate(p => (window as any).loadFiles(p), dir);
  await expect(page.locator('#files-body .fe-row[data-type="file"]')).toHaveCount(Object.keys(FILES).length);
  return dir;
}
async function show(page: Page, n: string) {
  await row(page, n).click();
  await expect(name(page)).toHaveText(n);
}

test('desktop: every kind of file shows in the drawer, formatted', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only; phones are below');
  test.setTimeout(90_000);
  const ranges: Record<string, string> = {};
  page.on('request', r => { const u = r.url(); if (u.includes('/api/file/raw')) ranges[decodeURIComponent(u.split('path=')[1] || '').split('/').pop()!] = r.headers()['range'] || ''; });
  const dir = await setup(page);
  try {
    // Markdown is rendered, frontmatter and all.
    await show(page, 'b.md');
    await expect(text(page).locator('h1')).toHaveText('The plan');
    await expect(text(page).locator('strong')).toHaveText('bold');
    await expect(text(page)).toHaveClass(/md-content/);
    await expect(text(page)).toContainText('Plan');
    await page.waitForTimeout(300);   // the drawer's slide-in
    await page.screenshot({ path: info.outputPath('text-markdown.png') });

    // JSON is pretty-printed and highlighted.
    await show(page, 'c.json');
    await expect(text(page)).toHaveClass(/file-code/);
    await expect(text(page).locator('code.hljs')).toContainText('"name": "amux",\n  "n": 1');
    await expect(text(page).locator('.hljs-attr').first()).toBeVisible();
    await expect(text(page).locator('.file-json-invalid')).toHaveCount(0);
    await page.screenshot({ path: info.outputPath('text-json.png') });
    // JSON that does not parse is still shown, with a note that says so.
    await show(page, 'd.json');
    await expect(text(page).locator('.file-json-invalid')).toContainText('Not valid JSON');
    await expect(text(page).locator('code.hljs')).toContainText('oops');

    // Plain text is monospace and wrapped, not guessed at by the highlighter.
    await show(page, 'e.txt');
    await expect(text(page)).toHaveClass(/file-raw/);
    await expect(text(page)).toHaveText('plain words\nsecond line\n');
    expect(await text(page).locator('[class^="hljs"]').count()).toBe(0);
    // A file with no extension that reads as text is text too.
    await show(page, 'LICENSE');
    await expect(text(page)).toContainText('Permission is hereby granted');

    // Code is highlighted.
    await show(page, 'g.py');
    await expect(text(page).locator('.hljs-keyword').first()).toHaveText('def');

    // CSV is a table, read-only, and leaves the viewer's one interactive table alone.
    await show(page, 'h.csv');
    await expect(text(page).locator('table.csv-table tbody tr')).toHaveCount(3);
    await expect(text(page).locator('table.csv-table')).toContainText('Rome');
    await expect(page.locator('#fe-drawer #csv-tbl, #fe-drawer #csv-body, #fe-drawer .csv-search')).toHaveCount(0);

    // A big file: only its head is fetched (a Range request), with a bar to open it all.
    await show(page, 'big.log');
    await expect(page.locator('.fe-drawer-cut')).toContainText(/Showing the first 256(\.0)? KB of 2(\.0)? MB/);
    expect(ranges['big.log']).toBe('bytes=0-262143');
    const shownLen = await text(page).evaluate(e => e.textContent!.length);
    expect(shownLen).toBeLessThanOrEqual(256 * 1024);
    expect(shownLen).toBeGreaterThan(200 * 1024);
    // Cut at a whole line.
    expect(await text(page).evaluate(e => e.textContent!.endsWith(' of the big log\n'))).toBe(true);
    await page.screenshot({ path: info.outputPath('text-cut.png') });
    await page.locator('.fe-drawer-cut-open').click();
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toHaveText('big.log');
    await page.keyboard.press('Escape');
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);

    // Anything else is drawn by the viewer's own renderer (owner, 2026-12-08:
    // "the preview always shows a preview for every file type"): an archive
    // lists its entries, with the viewer one Enter away.
    await show(page, 'k.zip');
    await expect(page.locator('#fe-drawer-body .file-binprev')).toBeVisible();
    await expect(page.locator('#fe-drawer-body .fe-drawer-card')).toHaveCount(0);
    await page.screenshot({ path: info.outputPath('archive.png') });
    await page.keyboard.press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toHaveText('k.zip');
    await page.keyboard.press('Escape');
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    // HTML is the page itself, in the viewer's sandboxed frame.
    await show(page, 'page.html');
    await expect(page.locator('#fe-drawer-body iframe')).toHaveCount(1);
    // An unknown extension whose bytes are binary shows its bytes, not garbage
    // text (after Quick Look, where the server has it, declines).
    await show(page, 'blob.dat');
    await expect(page.locator('#fe-drawer-body .binprev-hex')).toBeVisible({ timeout: 20000 });
    await expect(page.locator('#fe-drawer-meta .fe-drawer-keys')).not.toContainText('PgUp');
    await expect(text(page)).toHaveCount(0);
    // The image is still an image.
    await show(page, 'a.png');
    await expect(page.locator('#fe-drawer-body img.fe-drawer-img')).toBeVisible();
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('desktop: the arrows always step through every file; the page keys and the wheel scroll text', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'the drawer is desktop only');
  test.setTimeout(90_000);
  const dir = await setup(page);
  try {
    const all = await shownFiles(page);
    // A slow answer for a file already stepped past does not replace the one shown.
    let release!: () => void;
    const held = new Promise<void>(r => { release = r; });
    await page.route(/\/api\/file\/raw\?path=[^&]*big\.log/, async r => { await held; await r.continue(); });
    await row(page, 'big.log').click();
    await expect(page.locator('#fe-drawer-body .fe-drawer-empty')).toHaveText('Loading…');
    await show(page, 'e.txt');
    await expect(text(page)).toHaveText('plain words\nsecond line\n');
    release();
    await page.waitForTimeout(800);
    await expect(name(page)).toHaveText('e.txt');
    await expect(text(page)).toHaveText('plain words\nsecond line\n');
    await expect(page.locator('.fe-drawer-cut')).toHaveCount(0);
    await page.unroute(/\/api\/file\/raw\?path=[^&]*big\.log/);

    await show(page, all[0]);
    await expect(page.locator('#fe-drawer-count')).toHaveText('1 / ' + all.length);
    // Down and Right step forward, Up and Left back, through every kind, in list order.
    for (let i = 1; i < all.length; i++) {
      await page.keyboard.press(i % 2 ? 'ArrowDown' : 'ArrowRight');
      await expect(name(page)).toHaveText(all[i]);
    }
    await expect(page.locator('#fe-drawer-next')).toBeDisabled();
    await page.keyboard.press('ArrowUp');
    await expect(name(page)).toHaveText(all[all.length - 2]);
    await page.keyboard.press('ArrowLeft');
    await expect(name(page)).toHaveText(all[all.length - 3]);
    // The single selection follows.
    await expect(page.locator('#files-body .fe-row.fsel-selected')).toHaveCount(1);
    await expect(page.locator('#files-body .fe-row.fsel-selected')).toContainText(all[all.length - 3]);

    // On a long text file the page keys scroll it and the arrows still step.
    await show(page, 'big.log');
    const top = () => text(page).evaluate(e => e.scrollTop);
    await expect(page.locator('#fe-drawer-meta .fe-drawer-keys')).toContainText('Space, PgUp/PgDn, Home/End scroll');
    await expect(page.locator('#fe-drawer-next')).toHaveAttribute('title', /↓/);
    await page.keyboard.press('PageDown');
    await expect.poll(top).toBeGreaterThan(100);
    const t1 = await top();
    await page.keyboard.press('Space');
    await expect.poll(top).toBeGreaterThan(t1 + 50);
    const t2 = await top();
    await page.keyboard.press('Shift+Space');
    await expect.poll(top).toBeLessThan(t2 - 50);
    await page.keyboard.press('End');
    await expect.poll(() => text(page).evaluate(e => e.scrollHeight - e.clientHeight - e.scrollTop)).toBeLessThan(2);
    await page.keyboard.press('Home');
    await expect.poll(top).toBe(0);
    await page.keyboard.press('PageUp');
    await expect(name(page)).toHaveText('big.log');
    // The wheel over it scrolls it.
    const box = (await text(page).boundingBox())!;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.wheel(0, 400);
    await expect.poll(top).toBeGreaterThan(100);
    const i = all.indexOf('big.log');
    await page.keyboard.press('ArrowDown');
    await expect(name(page)).toHaveText(all[i + 1] || 'big.log');
    // The page itself did not scroll from the page keys.
    expect(await page.evaluate(() => document.scrollingElement!.scrollTop)).toBe(0);

    // An image says what its keys do.
    await show(page, 'a.png');
    await expect(page.locator('#fe-drawer-meta .fe-drawer-keys')).toContainText('wheel zooms');

    // The full viewer keeps its arrow keys for text, and shows no ‹ › for it.
    await show(page, 'e.txt');
    await page.keyboard.press('Enter');
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await expect(page.locator('#file-title')).toHaveText('e.txt');
    await expect(page.locator('#file-nav-prev')).toBeHidden();
    await expect(page.locator('#file-nav-count')).toBeHidden();
    await page.keyboard.press('ArrowRight');
    await page.keyboard.press('ArrowDown');
    await page.waitForTimeout(300);
    await expect(page.locator('#file-title')).toHaveText('e.txt');
    await page.keyboard.press('Escape');
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
    await expect(name(page)).toHaveText('e.txt');
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});

test('phone: a text file never opens a drawer; the viewer formats it with no ‹ ›', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'desktop is above');
  const dir = await setup(page);
  try {
    await row(page, 'c.json').click();
    if (info.project.name === 'ios-safari') {
      await expect(page.locator('#file-overlay')).toHaveClass(/active/);
      await expect(page.locator('#file-body code.hljs')).toContainText('"name": "amux",\n  "n": 1');
      await expect(page.locator('#file-nav-next')).toBeHidden();
      await page.screenshot({ path: info.outputPath('phone-json.png') });
      await page.locator('#file-overlay .file-overlay-header button[aria-label="Close"]').click();
    }
    await page.waitForTimeout(300);
    await expect(drawer(page)).toBeHidden();
    expect(await page.evaluate(() => eval('_fd.path')), 'the drawer opened on a phone').toBe('');
    const list = (await page.locator('#fe-scroll').boundingBox())!;
    const view = (await page.locator('#files-view').boundingBox())!;
    expect(list.width).toBeGreaterThanOrEqual(view.width - 1);
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
