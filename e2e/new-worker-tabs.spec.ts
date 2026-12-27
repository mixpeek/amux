// Owner, 2026-12-25: "for the new worker button it should be 3 tabs at the top";
// 2026-12-27: "remove guided it should jst be describe and manual". Describe and
// Manual carry one tab row; the guided wizard, opened from search, shows it too.
import { test, expect } from './fixtures';
import type { Page } from '@playwright/test';

declare const _navModal: { pushed: boolean };

const FORM = '#create-overlay.active', PLAN = '#modal-backdrop.open', GUIDE = '#wfw-overlay.active';
const tab = (page: Page, root: string, name: string) => page.locator(`${root} [data-nw-tab="${name}"]`);

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openNewWorker === 'function');
}
async function openFromMenu(page: Page) {
  await page.locator('#add-btn').click();
  await page.locator('#add-menu .card-menu-item', { hasText: 'New worker' }).click();
}

test('New worker has Describe and Manual tabs, and switching keeps what was typed', async ({ page }) => {
  await boot(page);
  await openFromMenu(page);
  await expect(page.locator('#outcome-text')).toBeVisible();
  await expect(tab(page, PLAN, 'plan')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator(`${PLAN} [role="tab"]`)).toHaveText(['Describe', 'Manual']);
  await page.locator('#outcome-text').fill('Fix the login page');
  const planRow = (await tab(page, PLAN, 'form').boundingBox())!;
  await page.screenshot({ path: test.info().outputPath('tab-plan.png') });
  // With its settings open, Describe is taller than the window; its box still ends inside it.
  await page.locator('.outcome-settings > summary').click();
  const box = (await page.locator(`${PLAN} .modal-box`).boundingBox())!;
  expect(box.y + box.height, 'the box ends on screen').toBeLessThanOrEqual(page.viewportSize()!.height);
  await page.locator('.outcome-settings > summary').click();

  await tab(page, PLAN, 'form').click();
  await expect(page.locator(FORM)).toBeVisible();
  await expect(page.locator(PLAN)).toHaveCount(0);
  await expect(tab(page, FORM, 'form')).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('#create-prompt')).toHaveValue('Fix the login page');
  const formRow = (await tab(page, FORM, 'form').boundingBox())!;
  const vw = page.viewportSize()!.width;
  for (const b of [planRow, formRow]) {
    expect(b.x).toBeGreaterThanOrEqual(0);
    expect(b.x + b.width).toBeLessThanOrEqual(vw);
    if (vw <= 600) expect(b.height, 'a phone tap target').toBeGreaterThanOrEqual(44);
  }
  if (vw > 600) expect(Math.abs(formRow.y - planRow.y), 'the tab row stays put on a desktop').toBeLessThan(4);
  const create = (await page.locator(`${FORM} .edit-actions .btn.primary`).boundingBox())!;
  expect(create.y + create.height, 'Create is on screen').toBeLessThanOrEqual(page.viewportSize()!.height);
  await page.screenshot({ path: test.info().outputPath('tab-form.png') });

  // Every form field survives a look at the other tab; the text goes along.
  await page.locator('#create-name').fill('login-fix');
  await expect(page.locator('#create-isolated'), 'not isolated by default').not.toBeChecked();
  await page.locator('#create-isolated').check();
  await page.locator('#create-prompt').fill('Fix the login page on phones');
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toHaveValue('Fix the login page on phones');
  await expect(page.locator(FORM)).toHaveCount(0);
  await tab(page, PLAN, 'form').click();
  await expect(page.locator('#create-name')).toHaveValue('login-fix');
  await expect(page.locator('#create-isolated')).toBeChecked();
});

test('the + menu opens the tab picked last, and a closed form starts fresh', async ({ page }) => {
  await boot(page);
  await openFromMenu(page);
  await tab(page, PLAN, 'form').click();
  await page.locator('#create-name').fill('abandoned');
  await page.locator(`${FORM} .edit-actions .btn`, { hasText: 'Cancel' }).click();
  await expect(page.locator(FORM)).toHaveCount(0);

  // Closing a dialog pops its history entry a moment later, which would abort a reload.
  await page.waitForFunction(() => !(history.state && history.state.amuxModal));
  await page.reload();
  await page.waitForFunction(() => typeof (window as any).openNewWorker === 'function');
  await openFromMenu(page);
  await expect(page.locator(FORM), 'Manual was picked last').toBeVisible();
  await expect(page.locator('#create-name')).toHaveValue('');
  await page.locator('#create-name').fill('left-behind');

  // Cancelled from Describe: the form it was opened from is not kept either.
  await tab(page, FORM, 'plan').click();
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await openFromMenu(page);
  await expect(page.locator('#outcome-text'), 'Describe was picked last').toBeVisible();
  await tab(page, PLAN, 'form').click();
  await expect(page.locator('#create-name')).toHaveValue('');
});

test('Back closes the dialog after a switch, in each direction', async ({ page }) => {
  await boot(page);
  // amux's own record that Back closes the dialog. history.state.amuxModal is not
  // it: any replaceState under an open dialog drops that mark, and Back still works.
  const inDialog = () => page.waitForFunction(() => _navModal.pushed);
  const view = await page.evaluate(() => location.hash);
  await openFromMenu(page);
  await tab(page, PLAN, 'form').click();
  await expect(page.locator(FORM)).toBeVisible();
  await inDialog();
  await page.waitForTimeout(400);   // a late pop from the closed tab would land here
  await expect(page.locator(FORM), 'the tab just opened stays open').toBeVisible();
  await page.goBack();
  await expect(page.locator(FORM)).toHaveCount(0);

  await openFromMenu(page);
  await expect(page.locator(FORM)).toBeVisible();
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toBeVisible();
  await inDialog();
  await page.waitForTimeout(400);
  await expect(page.locator('#outcome-text')).toBeVisible();
  await page.goBack();
  await expect(page.locator(PLAN)).toHaveCount(0);
  expect(await page.evaluate(() => location.hash), 'the view underneath is where it was').toBe(view);
});

test('text cleared in one tab stays cleared in the other, and an untouched form keeps the saved draft', async ({ page }) => {
  await boot(page);
  await openFromMenu(page);
  await page.locator('#outcome-text').fill('Build a scraper');
  await tab(page, PLAN, 'form').click();
  await expect(page.locator('#create-prompt')).toHaveValue('Build a scraper');
  await page.locator('#create-prompt').fill('');
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toBeVisible();
  await expect(page.locator('#outcome-text')).toHaveValue('');

  await page.locator('#outcome-text').fill('Second try');
  await tab(page, PLAN, 'form').click();
  await expect(page.locator('#create-prompt')).toHaveValue('Second try');
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toHaveValue('Second try');
  await page.locator('#outcome-text').fill('');
  await tab(page, PLAN, 'form').click();
  await expect(page.locator(FORM)).toBeVisible();
  await expect(page.locator('#create-prompt')).toHaveValue('');
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toBeVisible();
  await expect(page.locator('#outcome-text')).toHaveValue('');

  // A draft saved earlier is not wiped by a form opened on its own.
  await page.locator('#outcome-text').fill('Keep me');
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await page.evaluate(() => (window as any).openCreate());
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toHaveValue('Keep me');
});

test('the guided wizard, opened from search, hands its text to Describe and Manual', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).openWorkflowWizard());
  await expect(page.locator(GUIDE)).toBeVisible();
  await expect(page.locator(`${GUIDE} [role="tab"]`)).toHaveText(['Describe', 'Manual']);
  await page.locator('#wfw-answer').fill('Match payments weekly');
  await tab(page, GUIDE, 'form').click();
  await expect(page.locator('#create-prompt')).toHaveValue('Match payments weekly');
  await tab(page, FORM, 'plan').click();
  await expect(page.locator('#outcome-text')).toHaveValue('Match payments weekly');
});

test('a stale Guided pick opens Describe from the + menu', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_new_worker_tab', 'guide'));
  await boot(page);
  await openFromMenu(page);
  await expect(page.locator('#outcome-text')).toBeVisible();
  await expect(page.locator(GUIDE)).toHaveCount(0);
});

test('a brief planned from Guided is not replaced by its first answer, nor a draft by an empty one', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => { localStorage.setItem('amux_outcome_draft', 'Kept draft'); (window as any).openWorkflowWizard(); });
  await tab(page, GUIDE, 'plan').click();
  await expect(page.locator('#outcome-text')).toHaveValue('Kept draft');
  await page.locator('#modal-btns .btn', { hasText: 'Cancel' }).click();
  await page.evaluate(() => {
    localStorage.setItem('amux-workflow-wizard', JSON.stringify({ step: 0, answers: { outcome: 'Short answer' }, chips: {}, name: '' }));
    (window as any).openWorkflowWizard(); (window as any)._wfwCreateWorker();
  });
  await expect(page.locator('#outcome-text')).toHaveValue(/# Workflow[\s\S]*Short answer/);
});
