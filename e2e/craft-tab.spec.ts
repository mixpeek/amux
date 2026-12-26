// The Craft tab (docs/design/external-tools.md, owner 2026-12-18: "it shouldn't
// think about the different craft apps, just the type of asset ur making each one
// should have a icon/description"). A tile per kind of asset, each kind's folder
// as cards or a list, and New, whose first save lands in that folder. Fake builds
// stand in for the editors. Runs on desktop and mobile.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';
import { inApp, seedCraftFixture } from './craft-fixture';

// Every project's workers share one Craft folder, so each test names its files.
async function openCraft(page: any, info: any, files: Record<string, string> = {}) {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const { craft } = seedCraftFixture(home);
  for (const [f, text] of Object.entries(files)) {
    const p = path.join(craft('figcraft'), f);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, text);
  }
  await page.goto('/');
  await page.evaluate(() => (window as any).switchView('craft'));
  await expect(page.locator('#craft-body .craft-kind')).toHaveCount(7);   // four seeded, and Signatures, Draw and Scheduling, which are part of amux
  return craft('figcraft');
}
// An app's own format opens in its app. On a phone the built-in viewer comes
// first (owner, 2026-12-23) and the owner switches to the app.
async function inItsApp(page: any) {
  const frame = page.locator('#file-body iframe.file-tool-frame');
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  const file = await page.locator('#file-overlay').getAttribute('data-path');
  expect(file, 'the viewer names its file').toBeTruthy();
  if (page.viewportSize()!.width > 700) { await expect(frame, 'its own app opens it').toHaveCount(1); return; }
  await expect(frame, 'the built-in viewer comes first').toHaveCount(0);
  await page.evaluate((x: string) => (window as any)._toolViewSwitch(x, false), file);
}
const kind = (page: any, name: string) => page.locator('#craft-body .craft-kind', { hasText: name });
const card = (page: any, name: string) => page.locator('#craft-files .craft-card', { hasText: name });

test('home offers kinds of asset with an icon and a description, never an app', async ({ page }, info) => {
  await openCraft(page, info, { 'home-landing.figcraft': 'a', 'home-deep/inside.svg': '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"><path d="M0 0h9v9z"/></svg>' });
  const tiles = page.locator('#craft-body .craft-kind');
  await expect(tiles.locator('b')).toHaveText(['Slides', 'Signatures', 'Draw', 'Apps and websites', 'Logos and illustrations', 'Music', 'Scheduling']);
  for (const t of await tiles.all()) {
    await expect(t.locator('.craft-ico svg')).toHaveCount(1);
    await expect(t.locator('.craft-kind-text .craft-dim')).not.toHaveText('');
  }
  await expect(kind(page, 'Slides')).toContainText('Not ready yet');
  await expect(kind(page, 'Apps and websites')).not.toContainText('Not ready yet');
  // Files from every kind's folder and the folders inside it, with a preview.
  await expect(card(page, 'home-landing.figcraft')).toHaveCount(1);
  await expect(card(page, 'inside.svg').locator('img')).toHaveCount(1);
  expect(await page.locator('#craft-view').innerText()).not.toMatch(/(Fig|Deck|Vector|Loop)Craft|storytold|MCP/);
  await page.locator('#craft-bar .craft-q').fill('inside');
  await expect(page.locator('#craft-files .craft-card')).toHaveCount(1);
  await expect(page.locator('#craft-bar .craft-q')).toBeFocused();

  // A kind whose editor is not built says so and offers no New.
  await page.evaluate(() => (window as any)._craftGo('deckcraft'));
  await expect(page.locator('#craft-body .craft-head')).toContainText('not ready yet');
  await expect(page.locator('#craft-bar .craft-new')).toHaveCount(0);
  await expect(page.locator('#craft-bar .craft-upload')).toBeVisible();
});

test('a kind is its folder: cards, sizes, list, folders, the menu, and opening a file', async ({ page }, info) => {
  await openCraft(page, info, { 'kind-page.figcraft': 'a worker made this', 'kind-set/logo.svg': '<svg xmlns="http://www.w3.org/2000/svg"/>' });
  await kind(page, 'Apps and websites').click();
  await expect(page.locator('#craft-body h1')).toContainText('Apps and websites');
  const c = card(page, 'kind-page.figcraft');
  await expect(c.locator('.craft-card-sub')).toContainText('Modified');

  const width = async () => (await c.boundingBox())!.width;
  await page.locator('#craft-bar [data-v="s"]').click();
  const small = await width();
  await page.locator('#craft-bar [data-v="l"]').click();
  expect(await width()).toBeGreaterThan(small);

  await page.locator('#craft-bar [data-v="list"]').click();
  await expect(page.locator('#craft-files .fe-row', { hasText: 'kind-page.figcraft' })).toHaveCount(1);
  await page.reload();
  await page.evaluate(() => (window as any).switchView('craft'));
  await expect(page.locator('#craft-files .fe-row').first()).toBeVisible();   // the layout is kept
  await page.locator('#craft-bar [data-v="grid"]').click();
  // A reload may put back the folder that was open, or show the Craft home: both
  // are right, so go home and in again, until the kind's own page is the one shown.
  await expect(async () => {
    await page.evaluate(() => (window as any)._craftGo(''));
    await kind(page, 'Apps and websites').click({ timeout: 3_000 });
    await expect(page.locator('#craft-body h1')).toContainText('Apps and websites', { timeout: 3_000 });
  }).toPass({ timeout: 30_000 });

  // Into a folder and back up.
  await card(page, 'kind-set').locator('.art-open').click();
  await expect(card(page, 'logo.svg')).toHaveCount(1);
  await expect(page.locator('#craft-body h1')).toContainText('kind-set');
  await page.locator('#craft-bar [aria-label="Back"]').click();
  await expect(page.locator('#craft-body h1')).toContainText('Apps and websites');

  // The menu is its own control, and the rest of the card opens the file to edit.
  await c.locator('.craft-more').click();
  await expect(page.locator('.explore-menu-popup')).toContainText('Rename');
  await page.keyboard.press('Escape');
  await page.evaluate(() => document.querySelectorAll('.explore-menu-popup').forEach(e => e.remove()));
  await c.locator('.art-open').click();
  await inItsApp(page);
  await expect(inApp(page).locator('#doc')).toHaveValue('a worker made this');
});

test('New saves into the folder under the typed name and never replaces a file', async ({ page }, info) => {
  const tag = 'new-' + info.project.name + '-' + info.workerIndex + '-' + Date.now();
  const folder = await openCraft(page, info, { [tag + '.figcraft']: 'already here' });
  await kind(page, 'Apps and websites').click();
  await page.locator('#craft-bar .craft-new').click();
  const app = inApp(page, '#craft-body');
  await expect(app.locator('#status')).toHaveText('app home');
  await expect(page.locator('#craft-state')).toHaveText('Not saved yet');
  // The editor fills the window below the bar: a frame with no height set draws 150px tall.
  const box = (await page.locator('#craft-body iframe.file-tool-frame').boundingBox())!;
  const screen = page.viewportSize()!;
  expect(box.height).toBeGreaterThan(screen.height * 0.55);
  expect(box.y + box.height).toBeLessThanOrEqual(screen.height + 1);
  await page.locator('#craft-name').fill(tag);
  await app.locator('#doc').fill('first version');
  await expect(page.locator('#craft-state')).toHaveText('Unsaved changes');
  await app.locator('#save').click();
  await expect(app.locator('#status')).toHaveText('saved save-1');
  await expect(page.locator('#craft-name')).toHaveValue(tag + ' 2.figcraft');
  expect(fs.readFileSync(path.join(folder, tag + '.figcraft'), 'utf8')).toBe('already here');
  expect(fs.readFileSync(path.join(folder, tag + ' 2.figcraft'), 'utf8')).toBe('first version');

  // The next save is the same file.
  await app.locator('#doc').fill('second version');
  await app.locator('#save').click();
  await expect(app.locator('#status')).toHaveText('saved save-2');
  expect(fs.readFileSync(path.join(folder, tag + ' 2.figcraft'), 'utf8')).toBe('second version');
  expect(fs.existsSync(path.join(folder, tag + ' 3.figcraft'))).toBe(false);

  // Opening another file in the viewer, or another tab, leaves this editor working.
  await page.evaluate(p => (window as any).openFilePreview(p), path.join(folder, tag + '.figcraft'));
  await inItsApp(page);
  await expect(inApp(page).locator('#doc')).toHaveValue('already here');
  await page.evaluate(() => { (window as any).closeFilePreview(); (window as any).switchView('files'); (window as any).switchView('craft'); });
  await app.locator('#doc').fill('third version');
  await app.locator('#save').click();
  await expect(app.locator('#status')).toHaveText('saved save-3');   // typing before this ack would be marked saved by it
  expect(fs.readFileSync(path.join(folder, tag + ' 2.figcraft'), 'utf8')).toBe('third version');

  // Leaving with unsaved work asks; keeping it keeps the editor.
  await app.locator('#doc').fill('not saved');
  await expect(page.locator('#craft-state')).toHaveText('Unsaved changes');
  await page.locator('#craft-bar [aria-label="Back"]').click();
  await page.locator('#modal-btns button', { hasText: 'Cancel' }).click();
  await expect(app.locator('#doc')).toHaveValue('not saved');
  await page.locator('#craft-bar [aria-label="Back"]').click();
  await page.locator('#modal-btns button', { hasText: 'Discard' }).click();
  await expect(card(page, tag + ' 2.figcraft')).toHaveCount(1);
});

test('an editor that cannot take files says so', async ({ page }, info) => {
  await openCraft(page, info);
  await kind(page, 'Music').click();
  await page.locator('#craft-bar .craft-new').click();
  const note = page.locator('#craft-body .file-tool-note');
  await expect(note).toBeHidden();
  await expect(note).toContainText('cannot save into amux yet', { timeout: 25000 });
  // The next open says so at once.
  await page.locator('#craft-bar [aria-label="Back"]').click();
  await page.locator('#craft-bar .craft-new').click();
  await expect(note).toBeVisible({ timeout: 2000 });
});

test('the controls are one row with room to tap', async ({ page }, info) => {
  test.skip(!/mobile|ios/.test(info.project.name), 'phone layout');
  await openCraft(page, info, { 'row-a.figcraft': 'a' });
  for (const where of ['home', 'kind', 'editor']) {
    if (where === 'kind') await kind(page, 'Apps and websites').click();
    if (where === 'editor') await page.locator('#craft-bar .craft-new').click();
    const bar = (await page.locator('#craft-bar').boundingBox())!;
    expect(bar.height, where).toBeLessThanOrEqual(56);
    for (const b of await page.locator('#craft-bar button').all()) {
      const r = (await b.boundingBox())!;
      expect(r.height, where).toBeGreaterThanOrEqual(43.5);
      expect(r.y + r.height / 2 > bar.y && r.y + r.height / 2 < bar.y + bar.height, where).toBeTruthy();
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), where).toBe(true);
  }
});

test('Draw is a kind here: its folder lists drawings, and New starts one in the Draw editor', async ({ page }, info) => {
  await openCraft(page, info);
  await kind(page, 'Draw').click();
  await expect(page.locator('#craft-body h1')).toContainText('Draw');
  await page.locator('#craft-bar .craft-new').click();
  await expect(page.locator('#draw-view')).toBeVisible();
  await expect(page.locator('#draw-title')).toHaveValue(/^Untitled/, { timeout: 30000 });
  // Draw has no tab of its own: Craft's stands for it.
  await expect(page.locator('#tab-draw')).toHaveCount(0);
  await expect(page.locator('#tab-craft')).toHaveClass(/active/);
  // Back in Craft, the kind is where it was left.
  await page.locator('#draw-back').click();
  await expect(page.locator('#craft-body h1')).toContainText('Draw');
});

test('Draw has no tab, and a link to it or a reload on it still opens it', async ({ page }, info) => {
  await openCraft(page, info);
  expect(await page.evaluate(() => (window as any).eval("ALL_TABS.some(t => t.id === 'draw')"))).toBe(false);
  await page.goto('/#view=draw');
  await page.reload();
  await expect(page.locator('#draw-view')).toBeVisible({ timeout: 15000 });
  await expect(page.locator('#tab-craft')).toHaveClass(/active/);
  // From a link, Back lands on the drawings rather than Craft's home.
  await page.locator('#draw-back').click();
  await expect(page.locator('#craft-body h1')).toContainText('Draw');
});

test('Scheduling and Analytics are tabs too, with an address, and leave Craft as it was', async ({ page }, info) => {
  await openCraft(page, info);
  await kind(page, 'Draw').click();
  for (const [id, name] of [['scheduling', 'Scheduling'], ['analytics', 'Analytics']]) {
    expect(await page.evaluate((x: string) => (window as any).eval(`ALL_TABS.some(t => t.id === '${x}')`), id)).toBe(true);
    await page.evaluate((x: string) => document.getElementById('tab-' + x)!.click(), id);
    // The tab itself names the page; its own content is drawn once a control of it shows.
    await expect(page.locator(`#tab-${id} .tab-lbl`)).toHaveText(name);
    await expect(page.locator(`#${id}-view .ck`).getByRole('button').first()).toBeVisible({ timeout: 15000 });
    await expect(page.locator('#tab-' + id)).toHaveClass(/active/);
    await expect(page.locator('#craft-view')).toBeHidden();
    // A section is in the address, and a reload stays on it. (Analytics has none before its first project.)
    if (id === 'scheduling') {
      const tab = page.locator(`#${id}-view .ck-tabs button`).nth(1);
      await tab.click();
      await expect.poll(() => page.evaluate(() => location.hash)).toMatch(new RegExp('^#view=' + id + '&at='));
      await page.reload();
      await expect(tab).toHaveAttribute('aria-pressed', 'true', { timeout: 15000 });
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);
    await page.screenshot({ path: info.outputPath(id + '-tab.png') });
  }
  // Craft still offers Scheduling, and draws its own copy.
  await page.evaluate(() => { (window as any).switchView('craft'); (window as any)._craftGo('scheduling'); });
  await expect(page.locator('#craft-view .ck h1')).toHaveText('Scheduling');
  await expect(page.locator('#craft-view .ck')).toHaveCount(1);
});

test('Draw lists the folder the owner keeps drawings in, before Draw was ever opened', async ({ page }, info) => {
  const dir = path.join(String(info.project.metadata?.home || ''), 'my-drawings');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'plan.excalidraw'), '{"type":"excalidraw","version":2,"elements":[]}');
  await page.route(/\/api\/prefs\?key=draw_dir$/, r => r.fulfill({ json: { key: 'draw_dir', value: dir } }));
  await openCraft(page, info);
  await kind(page, 'Draw').click();
  await expect(card(page, 'plan.excalidraw')).toHaveCount(1);
});

test('home finds a kind by what it is for, and offers what is not installed', async ({ page }, info) => {
  await openCraft(page, info);
  await page.locator('#craft-bar .craft-q').fill('signed');
  await expect(page.locator('#craft-body .craft-kind b')).toHaveText(['Signatures']);
  await page.locator('#craft-bar .craft-q').fill('');
  // An app nobody chose is offered beside the ones it belongs with.
  await page.evaluate(() => { (window as any).eval("_toolsCache.find(a => a.id === 'deckcraft').chosen = false; _craftRender()"); });
  const docs = page.locator('#craft-body .craft-group', { has: page.locator('h2', { hasText: 'Documents' }) });
  await expect(docs.locator('.craft-add-btn')).toHaveText(['Slides']);
  await expect(docs.locator('.craft-kind b')).toHaveText(['Signatures']);
});
