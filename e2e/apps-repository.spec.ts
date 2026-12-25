import { test, expect } from './fixtures';
import { cleanup } from './teardown';

// An App's git repository, from its menu in Apps (api/app_cicd.rs, app-cicd.js). Linking fetches
// nothing, so the address here is never contacted; releasing is covered by tests/app_cicd.rs.
test('the owner links an App to a repository, sees it on the card and unlinks it', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `repo-${testInfo.project.name}-${Date.now() % 100000}`.toLowerCase().replace(/[^a-z0-9-]/g, '-');
  const created = await request.post('/api/pages', { headers: auth, data: { name, html: '<h1>desk</h1>', worker: 'pages-e2e-none' } });
  expect(created.status(), await created.text()).toBe(201);
  const field = (k: string) => page.locator(`#modal-msg [data-cicd="${k}"]`);
  const openDialog = async () => {
    await page.locator(`#pages-list [data-page="${name}"] .pub-more`).click();
    await page.getByRole('menuitem', { name: 'Repository and releases' }).click();
    await expect(field('repo')).toBeVisible();
  };
  try {
    await page.goto('/#view=apps');
    await openDialog();
    await field('repo').fill('https://github.com/acme/desk');
    await page.locator('#modal-btns').getByRole('button', { name: 'Link' }).click();
    // Refused without checks: the reason shows and what was typed stays.
    await expect(page.locator('#modal-msg [role="alert"]')).toContainText('checks is required');
    await expect(field('repo')).toHaveValue('https://github.com/acme/desk');
    await field('checks').fill('npm test');
    await page.locator('#modal-btns').getByRole('button', { name: 'Link' }).click();
    const line = page.locator(`[data-app-repo="${name}"]`);
    await expect(line).toHaveText('acme/desk · nothing released yet', { timeout: 15_000 });
    // The bearer alone is what a worker holds: it releases nothing.
    const asBearer = await request.fetch(`/api/app-cicd/${name}/release`, { method: 'POST', headers: { ...auth, Cookie: '' }, data: {} });
    expect(asBearer.status()).toBe(403);
    await openDialog();
    await expect(field('branch')).toHaveValue('main');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways page').toBe(true);
    await page.locator('#modal-msg').getByRole('button', { name: 'Unlink' }).click();
    await expect(line).toHaveCount(0);
    // The same dialog from the app's Manage view.
    await page.locator(`#pages-list [data-page="${name}"] .pages-manage`).click();
    await page.getByRole('tab', { name: 'Settings' }).click();
    await page.getByRole('button', { name: 'Repository and releases' }).click();
    await expect(field('repo')).toHaveValue('');
  } finally {
    await cleanup('trash fixture page', () => request.delete(`/api/pages/${name}`, { headers: auth }), testInfo);
  }
});
