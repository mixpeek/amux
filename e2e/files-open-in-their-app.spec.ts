// A FILE OPENS IN THE APP MADE FOR IT (owner, 2026-12-22: "CSVs should open up
// via craft excel thing (if it's installed) if not just the native CSV editor ...
// go thru all file extensions and see which craft makes the most sense").
// Excel and Word have their own specs. This one: CSV, which must come back with
// the values it had, and which app each other format goes to.
//
// The spreadsheet stand-in has the two things about the real gridcraft build
// (8011cdda74a8, checked by hand) that a CSV depends on: opened plainly it turns
// 01234 into 1234, and its Save hands back a workbook named .xlsx.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import fs from 'fs';
import path from 'path';
import { fakeApp } from './craft-fixture';

const tool = (id: string, also: string[]) => ({ id, label: id, native: ['.' + id], also, web: true, web_url: `/tools/${id}/`, web_tag: 'v1' });
const APPS = [
  tool('gridcraft', ['.xlsx', '.xls', '.csv', '.tsv', '.ods']), tool('wordcraft', ['.docx', '.doc', '.rtf', '.odt']),
  tool('deckcraft', ['.pptx', '.ppt']), tool('pdfcraft', ['.pdf']), tool('photocraft', ['.psd', '.png']),
  tool('vectorcraft', ['.svg', '.ai']), tool('cadcraft', ['.dxf', '.dwg']),
];
// `lossy`: even as text the app would write other values.
const sheet = (lossy = false) => fakeApp('gridcraft') + `<script>
const enc = t => btoa(String.fromCharCode(...new TextEncoder().encode(t))), dec = b => new TextDecoder().decode(Uint8Array.from(atob(b), c => c.charCodeAt(0)));
window.gridcraft = { execute: async (cmd, p) => {
  if (cmd === 'file.open') { let t = dec(p.base64); if (!p.csvAsText || ${lossy}) t = t.replace(/(^|,)0+(\\d)/gm, '$1$2'); doc.value = t; say('opened ' + p.name + (p.csvAsText ? ' as text' : '')); }
  if (cmd === 'file.saveBytes') return { base64: enc(doc.value.replace(/\\r?\\n/g, '\\r\\n')), warnings: window.warn || [] };
  return {};
} };
save.onclick = () => { post('save', { name: 'sales.xlsx', bytes: new TextEncoder().encode('a workbook').buffer, saveAs: false, export: false, id: 's' + (++n) }); };
</script>`;

async function install(page: Page, apps = APPS, lossy = false) {
  await page.route(/\/api\/tools(\?.*)?$/, r => r.fulfill({ json: { tools: apps, registry: true, mcp_registered: false, checked_at: Date.now(), measured: true, n_considered: apps.length } }));
  if (apps.length) await page.route(/\/tools\/([a-z]+)\/index\.html/, r => {
    const id = /\/tools\/([a-z]+)\//.exec(r.request().url())![1];
    return r.fulfill({ contentType: 'text/html', body: id === 'gridcraft' ? sheet(lossy) : fakeApp(id) });
  });
  await page.goto('/');
}
function folder(info: any, tag: string, files: Record<string, string>) {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const dir = path.join(home, `their-app-${info.project.name}-${tag}`);
  fs.mkdirSync(dir, { recursive: true });
  for (const [n, c] of Object.entries(files)) fs.writeFileSync(path.join(dir, n), c);
  return dir;
}
const open = (page: Page, p: string) => page.evaluate(x => (window as any).openFilePreview(x), p);
// Office files open in amux's preview first (owner, 2026-12-24); this is "Open in <app>" from the menu.
const openInApp = async (page: Page, p: string) => {
  await page.evaluate(x => (window as any).openFilePreview(x), p);
  await page.evaluate(x => (window as any)._toolViewSwitch(x, false), p);
};
const frame = (page: Page) => page.locator('#file-body iframe.file-tool-frame');
const inside = (page: Page) => page.frameLocator('#file-body iframe.file-tool-frame');

test('a CSV opens in the spreadsheet app and a save writes the same CSV back', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  const dir = folder(info, 'csv', { 'plain.csv': 'Region,Revenue\nNorth,12\n', 'sales.csv': 'Region,ZIP\nNorth,01234\nSouth,00501\n' });
  await install(page);
  await openInApp(page, path.join(dir, 'plain.csv'));
  await expect(inside(page).locator('#status')).toHaveText('opened plain.csv');   // numbers stay numbers

  const f = path.join(dir, 'sales.csv');
  await openInApp(page, f);
  await expect(inside(page).locator('#status')).toHaveText('opened sales.csv as text');
  await inside(page).locator('#doc').fill('Region,ZIP\nNord,01234\nSouth,00501\n');
  await inside(page).locator('#save').click();
  await expect.poll(() => fs.readFileSync(f, 'utf8')).toBe('Region,ZIP\nNord,01234\nSouth,00501\n');
  expect(fs.readdirSync(dir).sort(), 'no workbook beside it').toEqual(['plain.csv', 'sales.csv']);

  // What CSV cannot hold is said, and an Excel copy is offered.
  await expect(inside(page).locator('#status')).toHaveText(/^saved /);
  await page.evaluate(() => { (document.querySelector('.file-tool-frame') as any).contentWindow.warn = ['bold']; });
  await inside(page).locator('#save').click();
  await page.getByRole('button', { name: 'Keep an Excel copy' }).click();
  await expect.poll(() => fs.existsSync(path.join(dir, 'sales.xlsx'))).toBe(true);
  expect(fs.readFileSync(path.join(dir, 'sales.xlsx'), 'utf8')).toBe('a workbook');
});

test('Edit on a CSV in the app shows the saved text and asks before dropping changes', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  const dir = folder(info, 'edit', { 'sales.csv': 'a,b\n1,2\n' }), f = path.join(dir, 'sales.csv');
  await install(page);
  await openInApp(page, f);
  await expect(inside(page).locator('#status')).toHaveText('opened sales.csv');
  await inside(page).locator('#doc').fill('a,b\n1,3\n');
  await inside(page).locator('#save').click();
  await expect.poll(() => fs.readFileSync(f, 'utf8')).toBe('a,b\n1,3\n');
  await expect.poll(() => page.evaluate(() => (0, eval)('_toolSess.dirty'))).toBe(false);
  await inside(page).locator('#doc').fill('a,b\n1,4\n');
  await expect.poll(() => page.evaluate(() => (0, eval)('_toolSess.dirty'))).toBe(true);
  await page.evaluate(() => { (window as any).setFileViewMode('edit'); });
  await page.getByRole('button', { name: 'Discard changes', exact: true }).click();
  await expect(page.locator('#file-edit-ta')).toBeVisible();
  await expect(page.locator('#file-edit-ta')).toHaveValue('a,b\n1,3\n');
  await page.evaluate(() => { (window as any).setFileViewMode('preview'); });
  await expect(frame(page)).toBeVisible();
  await expect(page.locator('#file-edit-ta')).toBeHidden();
});

test('a CSV shows in the built-in table with no app, or when the app would change its values', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  const dir = folder(info, 'builtin', { 'zip.csv': 'Region,ZIP\nNorth,01234\n' });
  await install(page, APPS, true);
  await openInApp(page, path.join(dir, 'zip.csv'));
  await expect(page.locator('#file-body')).toHaveClass(/file-csv/);
  await expect(page.locator('#file-body')).toContainText('01234');
  await expect(frame(page)).toHaveCount(0);

  await page.unrouteAll({ behavior: 'ignoreErrors' });
  await install(page, []);
  await openInApp(page, path.join(dir, 'zip.csv'));
  await expect(page.locator('#file-body')).toHaveClass(/file-csv/);
  await expect(frame(page)).toHaveCount(0);
});

test('each format goes to its app; pictures, code and a phone\'s PDFs stay in the built-in viewer', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  test.setTimeout(120_000);
  const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==', 'base64');
  const to: Record<string, string> = { 'b.tsv': 'gridcraft', 'c.ods': 'gridcraft', 'd.doc': 'wordcraft', 'e.rtf': 'wordcraft',
    'f.pptx': 'deckcraft', 'g.psd': 'photocraft', 'h.ai': 'vectorcraft', 'i.dxf': 'cadcraft', 'j.dwg': 'cadcraft' };
  const dir = folder(info, 'every', { ...Object.fromEntries(Object.keys(to).map(n => [n, 'x\ty\n'])), 'k.pdf': '%PDF-1.4\n%%EOF\n', 'm.svg': '<svg xmlns="http://www.w3.org/2000/svg"/>', 'n.md': '# Hi\n' });
  fs.writeFileSync(path.join(dir, 'l.png'), png);
  await install(page);
  for (const [n, app] of Object.entries(to)) {
    await open(page, path.join(dir, n));
    if (/^[b-f]\./.test(n)) {   // Office: the preview first, the app when asked
      await expect(page.locator('#file-title')).toContainText(n);
      await expect(frame(page), n + ' opens in the preview').toHaveCount(0);
      await page.evaluate(x => (window as any)._toolViewSwitch(x, false), path.join(dir, n));
    }
    await expect(frame(page), n).toHaveAttribute('src', new RegExp(`/tools/${app}/`));
    await expect(inside(page).locator('#status'), n).toHaveText('opened ' + n);
  }
  for (const n of ['l.png', 'm.svg', 'n.md']) {
    await open(page, path.join(dir, n));
    await expect(page.locator('#file-title')).toContainText(n === 'n.md' ? /n\.md|Hi/ : n);
    await expect(frame(page), n).toHaveCount(0);
  }
  await open(page, path.join(dir, 'k.pdf'));
  if (page.viewportSize()!.width <= 700) {
    await expect(page.locator('#file-body')).toHaveClass(/file-pdf/);
    await expect(frame(page)).toHaveCount(0);
    await page.locator('#file-menu-btn').click();
    await page.locator('#file-actions .file-tab-tool', { hasText: 'Open in PDFs' }).click();
  }
  await expect(inside(page).locator('#status')).toHaveText('opened k.pdf');
});
