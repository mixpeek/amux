// The dictation dock (owner, 2026-12-12: dictation "as smooth as" Athena's).
// In a desktop browser a pill sits docked at the bottom edge; hovering says
// how to dictate; a click dictates into the box you were last typing in;
// dragging it snaps it to the nearest of three edges and the place is kept.
// A phone gets no floating control, so it is not rendered there.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';

async function open(page: Page) {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); if (!sessionStorage.getItem('dock_seeded')) { localStorage.removeItem('amux_dict_dock'); sessionStorage.setItem('dock_seeded', '1'); } });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._dockInit === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
}

test('the dock: docked, hover hint, click dictates into the last box, drag snaps', async ({ page }, info) => {
  await open(page);
  const dock = page.locator('#dict-dock');
  if (info.project.name !== 'desktop') {
    await page.waitForTimeout(500);
    await expect(dock, 'a phone gets no floating control').toHaveCount(0);
    return;
  }
  await expect(dock).toBeVisible();
  const vw = page.viewportSize()!;
  let b = (await dock.locator('.dict-dock-pill').boundingBox())!;
  expect(Math.abs(b.x + b.width / 2 - vw.width / 2), 'centred').toBeLessThan(2);
  expect(vw.height - (b.y + b.height), 'at the bottom edge').toBeLessThan(12);
  expect(b.height, 'idle it is a thin handle').toBeLessThanOrEqual(12);

  await dock.hover();
  await expect(dock.locator('.dict-dock-hint')).toBeVisible();
  await expect(dock.locator('.dict-dock-hint')).toHaveText('Dictate');

  // A click dictates into the box last typed in, and that box keeps its focus.
  await page.evaluate(() => {
    const t = document.createElement('textarea');
    t.id = 'dock-box';
    t.className = 'input';
    document.body.appendChild(t);
    t.focus();
    (window as any).__dockAsked = [];
    (window as any)._hkDictate = (el: any) => (window as any).__dockAsked.push(el ? el.id : null);
  });
  await dock.click();
  expect(await page.evaluate(() => (window as any).__dockAsked)).toEqual(['dock-box']);
  expect(await page.evaluate(() => document.activeElement?.id)).toBe('dock-box');

  // Drag to the left edge: the zones show while dragging, then it snaps there.
  b = (await dock.locator('.dict-dock-pill').boundingBox())!;
  await page.mouse.move(b.x + b.width / 2, b.y + b.height / 2);
  await page.mouse.down();
  await page.mouse.move(200, vw.height / 2, { steps: 8 });
  await page.mouse.move(40, vw.height / 2 + 30, { steps: 6 });
  await expect(page.locator('.dict-dock-zones span.hot')).toHaveAttribute('data-p', 'left');
  await page.mouse.up();
  await expect(dock).toHaveClass(/dock-left/);
  await expect(page.locator('.dict-dock-zones')).toHaveCount(0);
  await page.mouse.move(vw.width / 2, 100);
  await page.waitForTimeout(300);
  b = (await dock.locator('.dict-dock-pill').boundingBox())!;
  expect(b.x, 'at the left edge').toBeLessThan(12);
  expect(Math.abs(b.y + b.height / 2 - vw.height / 2), 'middle of the side').toBeLessThan(2);
  expect(await page.evaluate(() => (window as any).__dockAsked.length), 'a drag is not a click').toBe(1);

  // The place is kept across a reload.
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._dockInit === 'function');
  await expect(page.locator('#dict-dock')).toHaveClass(/dock-left/);
});
