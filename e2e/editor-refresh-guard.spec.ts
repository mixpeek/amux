// Owner, 2026-12-24: "When I use craft excel it keeps refreshing when I do shit".
// Two refreshes amux starts by itself reached an open Craft editor:
// - a new server build (and a new service worker) reloads every shown page;
// - the Mac app reloads a page whose web process ended on the same #path=,
//   which opened the spreadsheet again: seven reloads in 17 s.
// Pinned: a build reload waits while a Craft app has focus or unsaved edits,
// and while the file editor has unsaved text, then runs once that ends; and a
// file whose app was open when the page ended twice in a row opens in the
// built-in viewer instead of looping.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';
import { seedCraftFixture } from './craft-fixture';

function seed(info: any, name: string, body: string) {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  seedCraftFixture(home);
  const work = path.join(home, 'work-refresh-' + info.project.name);
  fs.mkdirSync(work, { recursive: true });
  const file = path.join(work, name);
  fs.writeFileSync(file, body);
  return file;
}

async function openInApp(page: any, file: string) {
  await page.goto('/');
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  if (await page.evaluate(() => (window as any)._toolPhone())) {
    await page.evaluate(p => (window as any)._toolViewSwitch(p, false), file);
  }
  const app = page.frameLocator('#file-body iframe.file-tool-frame');
  await expect(app.locator('#status')).toHaveText(/^opened /);
  return app;
}

test('a new server build does not reload a Craft app someone is editing', async ({ page }, info) => {
  const file = seed(info, 'grid.fakecraft', 'A1 hello');
  const app = await openInApp(page, file);
  const logs: string[] = [];
  page.on('console', m => logs.push(m.text()));

  await app.locator('#doc').fill('typed but not saved');
  await page.evaluate(() => {
    (window as any).__samePage = true;
    (window as any).__frame = document.querySelector('#file-body iframe.file-tool-frame');
  });
  // The ping that carries a newer build, as the stream delivers it.
  await page.evaluate(() => (window as any)._reloadForServerVersion('test-build-' + Date.now(), 0));
  await page.waitForTimeout(4500);

  const after = await page.evaluate(() => ({
    same: (window as any).__samePage === true,
    frame: document.querySelector('#file-body iframe.file-tool-frame') === (window as any).__frame,
    editing: (window as any)._editingNow(),
  }));
  expect(after, 'no reload, the same editor node').toEqual({ same: true, frame: true, editing: 'craft_unsaved' });
  await expect(app.locator('#doc')).toHaveValue('typed but not saved');
  expect(logs.some(l => /verdict=editor_refresh_deferred source=version editing=craft_unsaved/.test(l)), logs.join('\n')).toBe(true);

  // Saved and out of the app: the waiting reload runs. Its once-per-build
  // throttle is kept in sessionStorage, which the ios-safari project has none of.
  if (!await page.evaluate(() => { try { sessionStorage.setItem('x', '1'); return true; } catch (e) { return false; } })) return;
  await app.locator('#save').click();
  await expect(app.locator('#status')).toHaveText('saved save-1');
  // Focus back on this page (WebKit keeps an iframe focused through blur()).
  await page.evaluate(() => { const b = document.createElement('button'); document.body.appendChild(b); b.focus(); b.remove(); });
  expect(await page.evaluate(() => (window as any)._editingNow())).toBe('');
  await page.waitForFunction(() => (window as any).__samePage !== true, null, { timeout: 15000 });
});

test('a new server build does not reload the file editor with unsaved text', async ({ page }, info) => {
  const file = seed(info, 'notes.txt', 'first line');
  await page.goto('/');
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  await expect(page.locator('#file-body')).toContainText('first line');
  await page.evaluate(() => (window as any).setFileViewMode('edit'));
  const ta = page.locator('#file-edit-ta');
  await expect(ta).toBeVisible();
  await ta.fill('first line\nsecond line, unsaved');
  await page.evaluate(() => { (window as any).__samePage = true; });
  await page.evaluate(() => (window as any)._reloadForServerVersion('test-build-' + Date.now(), 0));
  await page.waitForTimeout(4500);
  expect(await page.evaluate(() => (window as any).__samePage === true)).toBe(true);
  await expect(ta).toHaveValue('first line\nsecond line, unsaved');
  expect(await page.evaluate(() => (window as any)._editingNow())).toBe('file_unsaved');
});

test('a file whose app was up when the page ended twice opens in the built-in viewer', async ({ page }, info) => {
  const file = seed(info, 'loop.fakecraft', 'crash loop body');
  await page.goto('/');
  // The mark lives in localStorage; a browser with no storage has no loop memory.
  test.skip(!await page.evaluate(() => { try { localStorage.setItem('x', '1'); return true; } catch (e) { return false; } }), 'no localStorage in this project');
  // A phone opens the built-in viewer anyway, and its switch is an explicit ask.
  test.skip(await page.evaluate(() => (window as any)._toolPhone()), 'phone width opens the built-in viewer first');
  // One end is not a loop: the app opens.
  await page.evaluate(p => localStorage.setItem('amux_tool_open_mark', JSON.stringify({ app: 'fakecraft', path: p, at: Date.now(), n: 1 })), file);
  const app = await openInApp(page, file);
  await expect(app.locator('#doc')).toHaveValue('crash loop body');

  // The page ended twice with it open (the mark survives an end with no pagehide).
  await page.evaluate(() => (window as any).closeFilePreview());
  await page.evaluate(p => localStorage.setItem('amux_tool_open_mark', JSON.stringify({ app: 'fakecraft', path: p, at: Date.now(), n: 2 })), file);
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  await expect(page.locator('#file-body')).toContainText('crash loop body');
  await expect(page.locator('#file-body iframe.file-tool-frame')).toHaveCount(0);
  expect(await page.evaluate(() => localStorage.getItem('amux_tool_open_mark'))).toBeNull();
});
