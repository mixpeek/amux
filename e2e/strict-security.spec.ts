// One switch for a server that has to be strict (docs/design/local-and-cloud.md): it says what it would stop before it
// does it, and an action that then needs a fresh code asks for one and goes on.
import { test, expect } from './fixtures';

const lines = [{ setting: 'AMUX_MFA_ENFORCE', says: 'Nobody gets in without it', used: true, holds: false }, { setting: 'AMUX_SSO_REQUIRED', says: 'Members sign in with their company account', used: false, holds: false }];
const base = { strict: false, exceptions: [], lines, can_turn_on: true, stops: [], changes: ['2 of 3 members have no second factor.'], not_covered: ["The owner's own access token still works."] };

async function open(page: any, state: any) {
  const puts: any[] = [];
  await page.route('**/api/security/posture', (r: any) => {
    if (r.request().method() === 'GET') return r.fulfill({ json: state });
    puts.push([r.request().postDataJSON(), r.request().headers()['x-amux-step-up'] || '']);
    if (!r.request().headers()['x-amux-step-up']) return r.fulfill({ status: 403, json: { ok: false, code: 'step_up_required', action: 'security.strict', error: 'needs a fresh second factor' } });
    state.strict = true;
    return r.fulfill({ json: state });
  });
  await page.route('**/api/mfa/step-up', (r: any) => r.fulfill({ json: r.request().postDataJSON().code === '123456' ? { ok: true, token: 'fresh' } : { ok: false, error: 'That code is wrong' } }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._loadStrict === 'function', { timeout: 20000 });
  await page.evaluate(() => { const w = window as any; if (!document.getElementById('settings-menu')!.classList.contains('open')) w.toggleSettings(); w._settingsTab('account'); return w._loadStrict(); });
  return puts;
}

test('strict says what it changes, asks for a code once, and turns on', async ({ page }) => {
  const puts = await open(page, { ...base });
  const box = page.locator('#settings-strict');
  await expect(box).toContainText('Strict security is off');
  await box.locator('summary').click();
  await expect(box).toContainText('2 of 3 members have no second factor.');
  await expect(box, 'a line that does not apply here is not claimed').not.toContainText('company account');
  await box.getByRole('button', { name: 'Turn on' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'Turn on' }).click();
  await page.locator('#step-up-code').fill('123456');
  await page.locator('#modal-btns').getByRole('button', { name: 'Continue' }).click();
  await expect(box).toContainText('Strict security is on');
  expect(puts).toEqual([[{ strict: true }, ''], [{ strict: true }, 'fresh']]);
});

test('an owner who would be shut out is told why, and cannot turn it on', async ({ page }) => {
  await open(page, { ...base, can_turn_on: false, stops: ['Set up your own second factor first.'] });
  await expect(page.locator('#settings-strict')).toContainText('Set up your own second factor first.');
  await expect(page.locator('#strict-btn')).toBeDisabled();
});
