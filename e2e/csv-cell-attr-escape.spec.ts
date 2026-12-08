// mixpeek/amux#523 review: CSV header and cell text is written into title="..."
// attributes, in the Files drawer and in the full viewer. A " in a cell must not
// close the attribute and add one (an onmouseover handler would run signed in).
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test, expect, type Page } from './fixtures';
import { cleanup } from './teardown';

const HEAD = 'x" onmouseover="window.__pwned=1';
const CELL = 'y" data-pwned="1';
// RFC 4180 quoting: a field with " is wrapped in quotes and its " doubled.
const q = (v: string) => '"' + v.replace(/"/g, '""') + '"';
const CSV = `${q(HEAD)},n\n${q(CELL)},2\n`;

// No th/td/span in the table carries an attribute beyond the ones it is built with.
const extraAttrs = (page: Page, table: string) => page.locator(table).evaluate(t =>
  Array.from(t.querySelectorAll('*')).flatMap(el => Array.from(el.attributes).map(a => a.name))
    .filter(n => n.startsWith('on') && n !== 'onclick' || n.startsWith('data-pwned')));

async function check(page: Page, table: string) {
  await expect(page.locator(table)).toBeVisible();
  expect(await extraAttrs(page, table), 'a " in a cell added an attribute').toEqual([]);
  await expect(page.locator(table).locator('th', { hasText: 'onmouseover' }).first().locator('[title]').first()).toHaveAttribute('title', HEAD);
  await expect(page.locator(table).locator('td[title]', { hasText: 'data-pwned' }).first()).toHaveAttribute('title', CELL);
  await page.locator(table).locator('th', { hasText: 'onmouseover' }).first().hover();
  expect(await page.evaluate(() => (window as any).__pwned)).toBeUndefined();
}

test('a " in a CSV cell stays text in the drawer and in the viewer', async ({ page }, info) => {
  const dir = await mkdtemp(join(tmpdir(), 'amux-csv-escape-'));
  const file = join(dir, 'evil.csv');
  await writeFile(file, CSV);
  try {
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).loadFiles === 'function');
    if (info.project.name === 'desktop') {
      await page.locator('#tab-files').click();
      await page.evaluate(p => (window as any).loadFiles(p), dir);
      await page.locator('#files-body .fe-row').filter({ hasText: 'evil.csv' }).click();
      await check(page, '#fe-drawer-body table.csv-table');
    }
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    await check(page, '#file-body table.csv-table');
  } finally {
    await cleanup('remove the fixture folder', () => rm(dir, { recursive: true, force: true }));
  }
});
