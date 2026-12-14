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
import { seedCraftFixture } from './craft-fixture';

test('an app opens its own file, saves it, and sees a worker\'s edit', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  seedCraftFixture(home);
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
