import { test, expect } from './fixtures';

// A page pop-up stops the page (measured 2026-12-23), so the Browser tab has to
// say what it asks and take the answer. The server's half is tested in
// integrations/browser_keeper.rs.
test('a pop-up on the page is shown with its words, and answered from the Browser tab', async ({ page }) => {
  let open: any = { type: 'prompt', message: 'Name this <b>file</b>', default_text: 'draft' };
  const actions: any[] = [];
  await page.route('**/api/browser/routing/request', async route => {
    const { verb, body } = route.request().postDataJSON();
    if (verb === 'action') actions.push(body);
    if (verb === 'action' && body.action === 'dialog') {
      open = null;
      return route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true }) });
    }
    if (open && (verb === 'action' || verb === 'screenshot'))
      return route.fulfill({ status: 409, contentType: 'application/json', body: JSON.stringify({ error: 'the page is showing a pop-up', code: 'dialog_blocking', dialog: open }) });
    await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, running: true }) });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._bwDialogShow === 'function');
  await page.evaluate(() => (window as any).switchView('browser'));
  const box = page.locator('#bw-dialog'), input = page.locator('#bw-dialog-input');
  await expect(box).toBeHidden();

  await page.evaluate(() => (window as any)._bwKey('Enter'));
  await expect(box).toBeVisible();
  await expect(page.locator('#bw-dialog-text')).toHaveText('Name this <b>file</b>');
  await expect(page.locator('#bw-status')).toContainText('Answer it to go on');
  await expect(input).toHaveValue('draft');
  await page.screenshot({ path: test.info().outputPath('dialog.png') });

  // The live view keeps asking; what is being typed stays.
  await input.fill('report');
  await page.evaluate(() => (window as any)._bwScreenshot(0, true));
  await expect(input).toHaveValue('report');
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);

  await page.locator('#bw-dialog-ok').click();
  await expect(box).toBeHidden();
  expect(actions.pop()).toMatchObject({ action: 'dialog', accept: true, text: 'report' });

  // An alert has nothing to cancel and nothing to type.
  open = { type: 'alert', message: 'Saved', default_text: '' };
  await page.evaluate(() => (window as any)._bwKey('Enter'));
  await expect(box).toBeVisible();
  await expect(page.locator('#bw-dialog-cancel')).toBeHidden();
  await expect(input).toBeHidden();
});
