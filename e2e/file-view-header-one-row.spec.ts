// The file view's header is one row on a phone (owner, 2026-12-02 screenshot:
// a title row, then a second bar of Preview / Edit / Diff / History and Copy).
// The view switch is one control in the title row, Copy is in the ⋯ menu, and
// the note starts right under the header; switching views still works.
import { test, expect } from './fixtures';
import fs from 'node:fs';
import path from 'node:path';
import { scratchpadDir } from './scratchpad-dir';
import { cleanup } from './teardown';

test('a markdown file on a phone has a one-row header with the view switch in it', async ({ page, request }) => {
  test.setTimeout(60_000);
  test.skip((page.viewportSize()?.width || 0) > 600, 'phone layout only');
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}` };
  const file = path.join(await scratchpadDir(request, auth), `one-row-${Date.now()}-${Math.random().toString(36).slice(2, 7)}.md`);
  fs.writeFileSync(file, '# One row\n\nBODY-START text of the note.\n');
  try {
    await page.evaluate((f) => (window as any).openFilePreview(f), file);
    await expect(page.locator('#file-body')).toContainText('BODY-START');
    const header = page.locator('#file-overlay .file-overlay-header');
    const sel = page.locator('#mdx-mode-sel');
    await expect(sel).toBeVisible();
    await expect(sel).toHaveValue('preview');
    await expect(page.locator('#mdx-view-bar')).toBeHidden();
    const hb = (await header.boundingBox())!;
    for (const id of ['#mdx-mode-sel', '#file-menu-btn']) {
      const b = (await page.locator(id).boundingBox())!;
      const cy = b.y + b.height / 2;
      expect(cy, `${id} sits in the header row`).toBeGreaterThan(hb.y);
      expect(cy, `${id} sits in the header row`).toBeLessThan(hb.y + hb.height);
      expect(b.height, `${id} is a 44px touch target`).toBeGreaterThanOrEqual(44);
    }
    // Nothing but the header above the note: its text starts within 40px of the header's bottom.
    const tb = (await page.locator('#file-body h1').first().boundingBox())!;
    expect(tb.y - (hb.y + hb.height)).toBeLessThan(40);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
    // Copy is reachable from the ⋯ menu.
    await page.locator('#file-menu-btn').click();
    await expect(page.locator('#file-tab-mdxcopy')).toBeVisible();
    await page.keyboard.press('Escape');
    // The switch drives the view and follows it.
    await sel.selectOption('edit');
    await expect(page.locator('#mdx')).toHaveAttribute('data-mode', 'edit');
    await sel.selectOption('history');
    await expect(sel).toHaveValue('history');
    await sel.selectOption('preview');
    await expect(page.locator('#mdx')).toHaveAttribute('data-mode', 'preview');
    await expect(page.locator('#mdx-view-bar')).toBeHidden();
  } finally {
    await cleanup('remove fixture note', () => fs.rmSync(file, { force: true }));
  }
});
