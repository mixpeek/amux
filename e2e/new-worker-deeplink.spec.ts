// Owner, 2026-12-24: the Mac app's menus (File, the Dock, the menu bar item)
// get New Worker > Home Work (one task)… | Permanent Worker…. Each opens the
// dashboard's own flow through #new=work or #new=worker (app.js
// _handleDeeplink); desktop/test/new-worker-menu-e2e.py drives the menus.
import { test, expect, Page } from './fixtures';

async function boot(page: Page, hash: string) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_home_mode', 'chats');
    localStorage.removeItem('amux_outcome_draft');
  });
  await page.goto('/' + hash);
  await page.waitForFunction(() => typeof (window as any)._handleDeeplink === 'function' && typeof (window as any).openOutcome === 'function');
}

test('#new=work opens Home > Work with its box focused, once', async ({ page }) => {
  await boot(page, '#new=work');
  await expect(page.locator('#home-view')).toBeVisible();
  await expect(page.locator('#home-mode-work')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#peek-cmd-input'), 'the box for the one task has the caret').toBeFocused();
  await expect(page.locator('#modal-backdrop.open'), 'no New worker dialog for one task').toHaveCount(0);
  expect(await page.evaluate(() => location.hash), 'a reload does not open it again').not.toContain('new=');
});

test('#new=worker opens the New worker dialog over the view you are in', async ({ page }) => {
  await boot(page, '#view=board');
  await expect(page.locator('#board-view')).toBeVisible();
  // As the Mac app calls it: a second pick of the same kind is no hashchange.
  await page.evaluate(() => (window as any)._handleDeeplink('#new=worker'));
  await expect(page.locator('#modal-backdrop.open #modal-msg')).toContainText('New worker: describe what you want');
  await expect(page.locator('#outcome-text')).toBeVisible();
  expect(await page.evaluate(() => location.hash), 'the view underneath keeps its address').toContain('view=board');
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await expect(page.locator('#modal-backdrop.open')).toHaveCount(0);
  await page.evaluate(() => (window as any)._handleDeeplink('#new=worker'));
  await expect(page.locator('#outcome-text'), 'and again on a second pick').toBeVisible();
});

test('#new=worker on a fresh page, and an unknown kind opens nothing', async ({ page }) => {
  await boot(page, '#new=worker');
  await expect(page.locator('#outcome-text')).toBeVisible();
  expect(await page.evaluate(() => location.hash)).not.toContain('new=');
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await page.evaluate(() => (window as any)._handleDeeplink('#new=robot'));
  await page.waitForTimeout(600);
  await expect(page.locator('#modal-backdrop.open')).toHaveCount(0);
});
