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
import { inApp, seedCraftFixture } from './craft-fixture';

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
  // A phone shows a card first (test below); its button opens the app.
  if (await page.evaluate(() => (window as any)._toolPhone())) {
    await page.locator('#file-body').getByRole('button', { name: /^Open in / }).click();
  }
  const app = inApp(page);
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

// The owner, 2026-12-23: "on mobile it should use the lightweight non craft
// version of everything with an option to switch". On a phone-width screen a
// file in an app's own format shows a card, and its button opens the app.
test('on a phone an app\'s own file opens as a card that offers the app', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'sets its own phone width; one project is enough');
  const home = String(info.project.metadata?.home || '');
  seedCraftFixture(home);
  const work = path.join(home, 'work-phone-' + info.project.name);
  fs.mkdirSync(work, { recursive: true });
  const file = path.join(work, 'doc.fakecraft');
  fs.writeFileSync(file, 'hello from disk');

  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  await page.evaluate(() => (window as any)._toolsList());
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  // Nothing here draws an app's own format: a card, never the file's insides unasked.
  const body = page.locator('#file-body');
  await expect(body).toContainText('This file has no preview');
  await expect(body).not.toContainText('hello from disk');
  await expect(page.locator('#file-body iframe.file-tool-frame')).toHaveCount(0);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await body.getByRole('button', { name: 'Show file contents' }).click();
  await expect(body).toContainText('hello from disk');

  // Opened afresh, the card is back, and its button opens the app.
  await page.goto('/');
  await page.evaluate(() => (window as any)._toolsList());
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  await body.getByRole('button', { name: /^Open in / }).click();
  const app = inApp(page);
  await expect(app.locator('#doc')).toHaveValue('hello from disk');
});
