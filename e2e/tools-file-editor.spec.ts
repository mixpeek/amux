// Outside apps in the Files view (docs/design/external-tools.md): a file in an
// installed app's own format opens in that app's browser build inside the
// viewer, over craft-web-host. A fake app stands in for a real Craft build: it
// speaks the same messages (<app>:ready/open/save/saved/dirty).
//
// Pinned: the file's bytes reach the app; the app's save writes the file and is
// acknowledged; a worker's save while the owner has no unsaved edits reaches the
// open app; and a save over a worker's newer version is refused, not written.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';

const FAKE_APP = `<!doctype html><meta charset="utf-8"><textarea id="doc"></textarea><button id="save">Save</button><div id="status"></div>
<script>
const app = 'fakecraft'; let n = 0;
const post = (k, f) => parent.postMessage(Object.assign({ type: app + ':' + k }, f || {}), location.origin);
addEventListener('message', e => {
  const m = e.data || {};
  if (m.type === app + ':open') { doc.value = new TextDecoder().decode(m.bytes); status.textContent = 'opened ' + m.name; post('dirty', { dirty: false }); }
  if (m.type === app + ':saved') { status.textContent = 'saved ' + m.id; post('dirty', { dirty: false }); }
});
doc.addEventListener('input', () => post('dirty', { dirty: true }));
save.onclick = () => post('save', { name: 'doc.fakecraft', bytes: new TextEncoder().encode(doc.value).buffer, id: 'save-' + (++n) });
post('ready', { version: '1' });
</script>`;

test('an app opens its own file, saves it, and sees a worker\'s edit', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const build = path.join(home, 'tools', 'fakecraft', 'web', 'aaaaaaaaaaaa');
  fs.mkdirSync(build, { recursive: true });
  fs.writeFileSync(path.join(build, 'index.html'), FAKE_APP);
  const cur = path.join(home, 'tools', 'fakecraft', 'web', 'current');
  if (!fs.existsSync(cur)) fs.symlinkSync('aaaaaaaaaaaa', cur);
  fs.writeFileSync(path.join(home, 'tools', 'state.json'), JSON.stringify({ measured: true, tools: {
    fakecraft: { label: 'FakeCraft', native: ['.fakecraft'], also: [], web: { tag: 'v1', sha: 'a'.repeat(40) } } } }));
  const work = path.join(home, 'work-' + info.project.name);
  fs.mkdirSync(work, { recursive: true });
  const file = path.join(work, 'doc.fakecraft');
  fs.writeFileSync(file, 'hello from disk');

  await page.goto('/');
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  const app = page.frameLocator('#file-body iframe.file-tool-frame');
  await expect(app.locator('#doc')).toHaveValue('hello from disk');
  await expect(app.locator('#status')).toHaveText('opened doc.fakecraft');

  // The owner's save is written and acknowledged.
  await app.locator('#doc').fill('edited by the owner');
  await app.locator('#save').click();
  await expect(app.locator('#status')).toHaveText('saved save-1');
  expect(fs.readFileSync(file, 'utf8')).toBe('edited by the owner');

  // A worker's save while nothing is unsaved here reaches the open app.
  await page.waitForTimeout(1100); // the ETag carries whole seconds
  fs.writeFileSync(file, 'a worker wrote this');
  await expect(app.locator('#doc')).toHaveValue('a worker wrote this', { timeout: 15000 });

  // With unsaved edits here, a worker's newer save is kept and the owner is told.
  await app.locator('#doc').fill('owner edit over stale copy');
  await page.waitForTimeout(1100);
  fs.writeFileSync(file, 'the worker saved again');
  await app.locator('#save').click();
  await expect(page.locator('#file-body .file-tool-note')).toContainText(/saved|changed on disk/);
  expect(fs.readFileSync(file, 'utf8')).toBe('the worker saved again');
});
