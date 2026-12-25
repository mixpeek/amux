// EXCEL OPENS IN THE SPREADSHEET APP (owner, 2026-12-19: "replace how we view
// them ... with the corresponding craft app", then "only do excel"). An .xlsx or
// .xls file opens in the installed app that takes it (gridcraft), not in amux's
// own spreadsheet viewer. The built-in viewer is still there: when the app never
// answers, and from the ⋯ menu's Quick view. CSV: files-open-in-their-app.spec.ts.
//
// The app is a stand-in speaking craft-web-host (craft-fixture.ts), added in
// this page only: the project's home is shared with specs that open .xlsx in the
// built-in editor, so it is never installed on the server. The real gridcraft
// build was checked by hand against .xlsx (two sheets, chart, 2000 rows) and .xls.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import fs from 'fs';
import path from 'path';
import { fakeApp } from './craft-fixture';

const GRID = { id: 'gridcraft', label: 'GridCraft', native: ['.gridcraft'], also: ['.xlsx', '.xls', '.csv'],
  web: true, web_url: '/tools/gridcraft/', web_tag: 'v1' };

async function withGridcraft(page: Page, loads = true) {
  // Answered here rather than forwarded: a forwarded call can hang up on a
  // loaded runner, and this spec needs only the one app.
  await page.route(/\/api\/tools(\?.*)?$/, r => r.fulfill({ json: {
    tools: [GRID], registry: true, mcp_registered: false, checked_at: Date.now(), measured: true, n_considered: 1 } }));
  // A build known to be silent is never loaded, so its page is not stubbed.
  if (loads) await page.route(/\/tools\/gridcraft\/index\.html/, r => r.fulfill({ contentType: 'text/html', body: fakeApp('gridcraft') }));
}

function samples(home: string, tag: string) {
  const dir = path.join(home, 'excel-' + tag);
  fs.mkdirSync(dir, { recursive: true });
  fs.copyFileSync(path.join(__dirname, 'fixtures/office/budget.xlsx'), path.join(dir, 'budget.xlsx'));
  fs.writeFileSync(path.join(dir, 'old.xls'), 'an old workbook');
  fs.writeFileSync(path.join(dir, 'notes.txt'), 'plain words\n');
  return dir;
}

// Office files open in amux's preview first (owner, 2026-12-24); this is "Open in <app>" from the menu.
const openInApp = async (page: Page, p: string) => {
  await page.evaluate(x => (window as any).openFilePreview(x), p);
  await page.evaluate(x => (window as any)._toolViewSwitch(x, false), p);
};

test('an Excel file opens in the preview, and in the spreadsheet app from the menu; Quick view and back', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const dir = samples(home, info.project.name);
  await withGridcraft(page);
  await page.goto('/');
  const frame = page.locator('#file-body iframe.file-tool-frame');
  const app = page.frameLocator('#file-body iframe.file-tool-frame');

  await page.evaluate(p => (window as any).openFilePreview(p), path.join(dir, 'budget.xlsx'));
  await expect.poll(() => page.evaluate(() => {
    const b = document.getElementById('file-body')!;
    return b.classList.contains('file-xlsx-editor') || !!b.querySelector('table');
  }), { timeout: 45_000 }).toBe(true);
  await expect(frame, 'the preview comes first').toHaveCount(0);

  for (const name of ['budget.xlsx', 'old.xls']) {
    await openInApp(page, path.join(dir, name));
    await expect(frame).toHaveAttribute('src', /\/tools\/gridcraft\/index\.html\?host=parent/);
    await expect(app.locator('#status')).toHaveText('opened ' + name);
  }
  await expect(app.locator('#doc')).toHaveValue('an old workbook');

  // ⋯ Quick view shows the built-in viewer; "Open in Spreadsheets" goes back.
  await page.locator('#file-menu-btn').click();
  await expect(page.locator('#file-actions .file-tab-tool')).toHaveText(['Quick view']);
  await page.locator('#file-actions .file-tab-tool', { hasText: 'Quick view' }).click();
  await expect(frame).toHaveCount(0);
  await page.locator('#file-menu-btn').click();
  await expect(page.locator('#file-actions .file-tab-tool')).toHaveText(['Open in Spreadsheets']);
  await page.locator('#file-actions .file-tab-tool', { hasText: 'Open in Spreadsheets' }).click();
  await expect(app.locator('#status')).toHaveText('opened old.xls');

  // A text file is not a spreadsheet: amux's own view, no app.
  await page.evaluate(p => (window as any).openFilePreview(p), path.join(dir, 'notes.txt'));
  await expect(page.locator('#file-body')).toHaveClass(/file-code|file-raw/);
  await expect(frame).toHaveCount(0);

  // The app was asked for that one opening: after another file, the preview comes first again.
  await openInApp(page, path.join(dir, 'old.xls'));
  await expect(app.locator('#status')).toHaveText('opened old.xls');
  await page.evaluate(p => (window as any).openFilePreview(p), path.join(dir, 'notes.txt'));
  await expect(page.locator('#file-body')).toHaveClass(/file-code|file-raw/);
  await page.evaluate(p => (window as any).openFilePreview(p), path.join(dir, 'old.xls'));
  await expect(page.locator('#file-title')).toContainText('old.xls');
  await expect(frame).toHaveCount(0);
});

test('an Excel file falls back to the built-in viewer when the app never answers', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  const dir = samples(home, info.project.name + '-silent');
  await withGridcraft(page, false);
  // This build already came up once without answering (_toolSilentSet).
  await page.addInitScript(() => localStorage.setItem('amux_tool_silent_2', JSON.stringify({ gridcraft: 'v1' })));
  await page.goto('/');
  await openInApp(page, path.join(dir, 'budget.xlsx'));
  // The app's turn comes once the preview has finished drawing: over 5 s on a slow iPhone page.
  await expect.poll(() => page.evaluate(() => (0, eval)('_fileQuickView')), { message: 'the app was tried and given up on', timeout: 45_000 }).toBe(path.join(dir, 'budget.xlsx'));
  // The built-in viewer: its editor, or on a slow page its read-only table.
  await expect.poll(() => page.evaluate(() => {
    const b = document.getElementById('file-body')!;
    return b.classList.contains('file-xlsx-editor') || !!b.querySelector('table');
  }), { timeout: 45_000 }).toBe(true);
  await expect(page.locator('#file-body iframe.file-tool-frame')).toHaveCount(0);
  await expect(page.locator('#file-body .file-tool-note')).toHaveCount(0);
});
