// The Craft tab (docs/design/external-tools.md, owner 2026-12-14): every app in
// tools/registry.json gets a sub-tab with its install state, the app itself when
// its browser build is installed, and its shared folder's files. An app not
// built yet says so plainly. A fake craft-web-host app stands in for a real
// build. Runs on desktop and mobile; on a phone the bar is one row.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';

const FAKE_APP = `<!doctype html><meta charset="utf-8"><textarea id="doc"></textarea><div id="status">app home</div>
<script>
const app = 'figcraft';
addEventListener('message', e => {
  const m = e.data || {};
  if (m.type === app + ':open') { doc.value = new TextDecoder().decode(m.bytes); status.textContent = 'opened ' + m.name; }
});
if (new URLSearchParams(location.search).get('host') === 'parent') parent.postMessage({ type: app + ':ready', version: '1' }, location.origin);
</script>`;

function seed(home: string) {
  const reg = { schema: 1, defaults: {}, tools: {
    figcraft: { about: 'Interface design and prototyping.', repo: 'storytold/figcraft', label: 'FigCraft', group: 'design', native: ['.figcraft'], also: [] },
    deckcraft: { about: 'Presentations.', repo: 'storytold/deckcraft', label: 'DeckCraft', group: 'docs', native: ['.deckcraft'], also: ['.pptx'] },
    vectorcraft: { about: 'Vector art.', repo: 'storytold/vectorcraft', label: 'VectorCraft', group: 'design', native: ['.vectorcraft'], also: ['.svg'] },
  } };
  fs.mkdirSync(path.join(home, 'tools', 'lib'), { recursive: true });
  fs.writeFileSync(path.join(home, 'tools', 'lib', 'registry.json'), JSON.stringify(reg));
  const build = path.join(home, 'tools', 'figcraft', 'web', 'bbbbbbbbbbbb');
  fs.mkdirSync(build, { recursive: true });
  fs.writeFileSync(path.join(build, 'index.html'), FAKE_APP);
  const cur = path.join(home, 'tools', 'figcraft', 'web', 'current');
  if (!fs.existsSync(cur)) fs.symlinkSync('bbbbbbbbbbbb', cur);
  fs.writeFileSync(path.join(home, 'tools', 'state.json'), JSON.stringify({ measured: true, tools: {
    figcraft: { label: 'FigCraft', group: 'design', repo: 'storytold/figcraft', native: ['.figcraft'], also: [],
      web: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40) }, cli: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40), mcp_tools: 31, path: '/nonexistent' },
      upstream: { tag: 'v0.20.0-nightly', sha: 'b'.repeat(40) } },
    deckcraft: { label: 'DeckCraft', group: 'docs', repo: 'storytold/deckcraft', native: ['.deckcraft'], also: ['.pptx'],
      cli: { tag: 'v0.20.0-nightly', sha: 'c'.repeat(40), mcp_tools: 26, path: '/nonexistent' }, web_pending: 'tool-deckcraft-ccc-web' },
  } }));
  const folder = path.join(home, 'craft', 'figcraft');
  fs.mkdirSync(folder, { recursive: true });
  fs.writeFileSync(path.join(folder, 'landing.figcraft'), 'a worker made this');
  return folder;
}

test('every app has a sub-tab, an unbuilt one says so, and an installed one opens with its files', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const folder = seed(home);

  await page.goto('/');
  await page.evaluate(() => (window as any).switchView('craft'));
  const tabs = page.locator('#craft-tabs .craft-tab');
  await expect(tabs).toHaveText(['DeckCraft', 'FigCraft', 'VectorCraft']);
  await expect(page.locator('#craft-body .craft-intro')).toContainText('storytold');

  // Every sub-tab renders, and says plainly what is not built.
  await tabs.filter({ hasText: 'VectorCraft' }).click();
  await expect(page.locator('#craft-body .craft-name')).toContainText('VectorCraft');
  await expect(page.locator('#craft-body .craft-app')).toContainText('In amux: not built yet');
  await expect(page.locator('#craft-body .craft-app')).toContainText('For workers: not built yet');
  await expect(page.locator('#craft-body .craft-actions button')).toHaveCount(0);

  await tabs.filter({ hasText: 'DeckCraft' }).click();
  await expect(page.locator('#craft-body .craft-app')).toContainText('For workers: installed, v0.20.0-nightly, 26 tools');
  await expect(page.locator('#craft-body .craft-app')).toContainText('In amux: not built yet');

  // The installed app: its file is listed, opens in the app, and the app opens on its own.
  await tabs.filter({ hasText: 'FigCraft' }).click();
  await expect(page.locator('#craft-body .craft-app')).toContainText('In amux: installed');
  await expect(page.locator('#craft-body .craft-files-head')).toContainText(folder);
  const row = page.locator('#craft-files .fe-row', { hasText: 'landing.figcraft' });
  await expect(row).toHaveCount(1);
  await row.click();
  const inApp = page.frameLocator('#file-body iframe.file-tool-frame');
  await expect(inApp.locator('#doc')).toHaveValue('a worker made this');
  await page.evaluate(() => (window as any).closeFilePreview());

  await page.locator('#craft-body .craft-actions button', { hasText: 'Open FigCraft' }).click();
  await expect(page.frameLocator('#craft-body iframe.craft-frame').locator('#status')).toHaveText('app home');

  // A phone: the bar is one row, every sub-tab inside it (it scrolls sideways).
  if (info.project.name.includes('mobile') || info.project.name.includes('ios')) {
    await page.evaluate(() => (window as any)._craftRender((window as any)._toolsCache));
    const bar = await page.locator('#craft-bar').boundingBox();
    expect(bar && bar.height).toBeLessThanOrEqual(56);
    for (const t of await tabs.all()) {
      const b = await t.boundingBox();
      expect(b && bar && b.y >= bar.y && b.y + b.height <= bar.y + bar.height + 1).toBeTruthy();
    }
  }
});
