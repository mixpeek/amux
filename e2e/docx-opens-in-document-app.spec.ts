// WORD OPENS IN THE DOCUMENT APP (owner, 2026-12-21: "make sure docx files open
// as the craft docx editor"). Same rule as Excel
// (excel-opens-in-spreadsheet-app.spec.ts): a .docx opens in the installed app
// that takes it (wordcraft). The built-in viewer stays for when the app never
// answers and for the ⋯ menu's Quick view.
//
// The app is a stand-in speaking craft-web-host, added in this page only: the
// specs of the built-in Word viewer share this server.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';
import fs from 'fs';
import path from 'path';
import { fakeApp } from './craft-fixture';

const WORD = { id: 'wordcraft', label: 'WordCraft', native: ['.wordcraft'], also: ['.docx', '.odt', '.rtf'],
  web: true, web_url: '/tools/wordcraft/', web_tag: 'v1' };

async function withWordcraft(page: Page, loads = true) {
  await page.route(/\/api\/tools(\?.*)?$/, r => r.fulfill({ json: {
    tools: [WORD], registry: true, mcp_registered: false, checked_at: Date.now(), measured: true, n_considered: 1 } }));
  if (loads) await page.route(/\/tools\/wordcraft\/index\.html/, r => r.fulfill({ contentType: 'text/html', body: fakeApp('wordcraft') }));
}

function samples(home: string, tag: string) {
  const dir = path.join(home, 'word-' + tag);
  fs.mkdirSync(dir, { recursive: true });
  for (const f of ['review.docx', 'deck.pptx']) fs.copyFileSync(path.join(__dirname, 'fixtures/office', f), path.join(dir, f));
  return dir;
}
const open = (page: Page, p: string) => page.evaluate(x => (window as any).openFilePreview(x), p);
// Office files open in amux's preview first (owner, 2026-12-24); this is "Open in <app>" from the menu.
const openInApp = async (page: Page, p: string) => {
  await page.evaluate(x => (window as any).openFilePreview(x), p);
  await page.evaluate(x => (window as any)._toolViewSwitch(x, false), p);
};
const frameOf = (page: Page) => page.locator('#file-body iframe.file-tool-frame');
const menuTool = async (page: Page, name: string) => {
  await page.locator('#file-menu-btn').click();
  await expect(page.locator('#file-actions .file-tab-tool')).toHaveText([name]);
  await page.locator('#file-actions .file-tab-tool').click();
};

test('a Word file opens in the preview, and in the document app from the menu; Quick view and back; slides with no app stay built in', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  test.setTimeout(90_000);
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const dir = samples(home, info.project.name), doc = path.join(dir, 'review.docx');
  await withWordcraft(page);
  await page.goto('/');
  const app = page.frameLocator('#file-body iframe.file-tool-frame');
  await open(page, doc);
  await expect(page.locator('#file-body .office-doc')).toContainText('Quarterly review', { timeout: 30_000 });
  await expect(frameOf(page), 'the preview comes first').toHaveCount(0);
  await menuTool(page, 'Open in Documents');
  await expect(frameOf(page)).toHaveAttribute('src', /\/tools\/wordcraft\/index\.html\?host=parent/);
  await expect(app.locator('#status')).toHaveText('opened review.docx');

  await menuTool(page, 'Quick view');
  await expect(frameOf(page)).toHaveCount(0);
  await expect(page.locator('#file-body .office-doc')).toContainText('Quarterly review', { timeout: 30_000 });
  await menuTool(page, 'Open in Documents');
  await expect(app.locator('#status')).toHaveText('opened review.docx');

  // No installed app takes PowerPoint here: the built-in slides.
  await open(page, path.join(dir, 'deck.pptx'));
  await expect(page.locator('#file-body')).toHaveClass(/file-office/);
  await expect(frameOf(page)).toHaveCount(0);
});

test('a second draw of the open Word file keeps the app and its unsaved edits; leaving asks first', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  const home = String(info.project.metadata?.home || '');
  const doc = path.join(samples(home, info.project.name + '-edits'), 'review.docx');
  await withWordcraft(page);
  await page.goto('/');
  const app = page.frameLocator('#file-body iframe.file-tool-frame');
  await openInApp(page, doc);
  await expect(app.locator('#status')).toHaveText('opened review.docx');
  await app.locator('#doc').fill('my unsaved words');
  // What the server's copy arriving after this device's copy does.
  await page.evaluate(() => (0, eval)('_renderFileBody(_fileData, _fileViewMode)'));
  await expect(app.locator('#doc')).toHaveValue('my unsaved words');

  await expect.poll(() => page.evaluate(() => (0, eval)('_toolSess.dirty'))).toBe(true);
  await menuTool(page, 'Quick view');
  await expect(page.getByText('This file has unsaved changes. Switch without saving?')).toBeVisible();
  await expect(app.locator('#doc')).toHaveValue('my unsaved words');
  await page.getByRole('button', { name: 'Discard changes', exact: true }).click();
  await expect(frameOf(page)).toHaveCount(0);
  await expect(page.locator('#file-body')).toHaveClass(/file-office/);
});

test('a Word file falls back to the built-in viewer when the app never answers', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  test.setTimeout(90_000);
  const home = String(info.project.metadata?.home || '');
  const doc = path.join(samples(home, info.project.name + '-silent'), 'review.docx');
  await withWordcraft(page, false);
  await page.addInitScript(() => localStorage.setItem('amux_tool_silent_2', JSON.stringify({ wordcraft: 'v1' })));
  await page.goto('/');
  await openInApp(page, doc);
  await expect.poll(() => page.evaluate(() => (0, eval)('_fileQuickView')), { message: 'the app was tried and given up on', timeout: 45_000 }).toBe(doc);
  await expect(page.locator('#file-body .office-doc')).toContainText('Quarterly review', { timeout: 30_000 });
  await expect(frameOf(page)).toHaveCount(0);
  await expect(page.locator('#file-body .file-tool-note')).toHaveCount(0);
});

test('a slow first download of the app is waited for; one that fails is not held against the app', async ({ page }, info) => {
  test.skip(page.viewportSize()!.width <= 700, 'the phone default is the built-in viewer (owner, 2026-12-23); tools-file-editor.spec.ts covers the switch');
  test.setTimeout(120_000);
  const home = String(info.project.metadata?.home || '');
  const doc = path.join(samples(home, info.project.name + '-slow'), 'review.docx');
  await withWordcraft(page, false);
  await page.goto('/');
  const state = (html: string, entries: any[]) => page.evaluate(([h, es]) => {
    const w = { document: { readyState: 'complete', documentElement: { innerHTML: h } }, location: { href: 'x' },
      performance: { getEntriesByType: () => es } };
    return (0, eval)('_toolLoadState')({ contentWindow: w });
  }, [html, entries] as const);
  const html = 'init("./app_bg.wasm")';
  expect(await state(html, [])).toBe('loading');
  expect(await state(html, [{ name: 'https://x/app_bg.wasm', decodedBodySize: 9 }])).toBe('loaded');
  expect(await state(html, [{ name: 'https://x/app_bg.wasm', decodedBodySize: 0 }])).toBe('failed');
  expect(await state('no program', [])).toBe('loaded');

  // Through the page: an app still downloading past the 15 s is not given up on.
  let release = () => {};
  const held = new Promise<void>(r => { release = r; });
  await page.route(/\/tools\/wordcraft\/app_bg\.wasm/, async r => { await held; await r.fulfill({ body: 'x' }); });
  await page.route(/\/tools\/wordcraft\/index\.html/, r => r.fulfill({ contentType: 'text/html',
    body: '<!doctype html><div id="s">Loading</div><script>fetch("./app_bg.wasm").then(() => { document.getElementById("s").textContent = "arrived"; })</script>' }));
  await openInApp(page, doc);
  await expect(page.frameLocator('#file-body iframe.file-tool-frame').locator('#s')).toHaveText('Loading');
  await page.waitForTimeout(18_000);
  await expect(frameOf(page)).toHaveCount(1);
  expect(await page.evaluate(() => localStorage.getItem('amux_tool_silent_2'))).toBeNull();
  release();
  await expect(page.frameLocator('#file-body iframe.file-tool-frame').locator('#s')).toHaveText('arrived');
  // Arrived and still says nothing: now the built-in viewer takes over.
  await expect(page.locator('#file-body .office-doc')).toContainText('Quarterly review', { timeout: 40_000 });
});
