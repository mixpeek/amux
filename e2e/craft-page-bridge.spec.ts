// An app whose browser build cannot take files from a page still opens, saves
// and reloads them in amux (docs/design/external-tools.md, "The page bridge";
// owner, 2026-12-24: "make sure opening their files opens that craft app").
// The stand-in only knows drops, downloads and "leave site?", as those apps do.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';
import { seedCraftFixture } from './craft-fixture';

test('a file opens in an app that only takes drops, and its download saves back', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  seedCraftFixture(home);
  const dir = path.join(home, 'bridge-' + info.project.name);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, 'ball.tcraft');
  fs.writeFileSync(file, 'from disk');

  await page.goto('/');
  await page.evaluate(() => (window as any)._toolsList(true));
  await page.evaluate(p => (window as any).openFilePreview(p), file);
  if (await page.evaluate(() => (window as any)._toolPhone())) await page.evaluate(p => (window as any)._toolViewSwitch(p, false), file);
  const app = page.frameLocator('#file-body iframe.file-tool-frame');
  await expect(app.locator('#status')).toHaveText('opened ball.tcraft x1');
  await expect(app.locator('#doc')).toHaveValue('from disk');

  // Changes are known to amux, and a save goes to the same file.
  const dirty = () => page.evaluate(() => (window as any).eval('!!(_toolSess && _toolSess.dirty)'));
  await app.locator('#doc').click();   // a person's press: only then can there be changes
  await app.locator('#doc').fill('edited here');
  await expect.poll(dirty).toBe(true);
  await app.locator('#save').click();
  await expect.poll(() => fs.readFileSync(file, 'utf8')).toBe('edited here');
  await expect.poll(dirty).toBe(false);

  // An export is a new file beside it, never over it.
  await app.locator('#export').click();
  await expect.poll(() => fs.readdirSync(dir).sort()).toEqual(['ball.png', 'ball.tcraft']);
  expect(fs.readFileSync(file, 'utf8')).toBe('edited here');

  // A worker's save reaches the open app once, in a clean start.
  await page.waitForTimeout(1100); // the ETag carries whole seconds
  fs.writeFileSync(file, 'a worker wrote this');
  await expect(app.locator('#doc')).toHaveValue('a worker wrote this', { timeout: 15000 });
  await expect(app.locator('#status')).toHaveText('opened ball.tcraft x1');
});
