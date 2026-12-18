// Velocity audit, 2026-12-18. A message to a paused worker waited 22 hours with
// nothing saying so, and a /goal over Claude Code's 4000 characters was refused
// by Claude four times while amux read each one as sent. The composer asks first.
import { test, expect } from './fixtures';

async function open(page: any, worker: any, calls: string[], resumes = true) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: [worker] }));
  await page.route('**/api/sessions/nap-probe/peek?*', (r: any) => r.fulfill({ json: { name: worker.name, live: 'Saved', pane_cols: 80 } }));
  // The harness fails a stub nothing calls, and an active worker is never resumed.
  if (worker.lifecycle === 'paused') await page.route(/\/api\/workers\/nap-probe\/resume$/, async (r: any) => {
    calls.push('resume');
    if (resumes) Object.assign(worker, { lifecycle: 'active', running: true });
    await r.fulfill({ json: { applied: resumes, name: worker.name, lifecycle: worker.lifecycle, running: worker.running } });
  });
  await page.route(/\/api\/sessions\/nap-probe\/(send|steer)$/, async (r: any) => {
    if (r.request().method() !== 'POST') return r.fulfill({ json: [] });
    calls.push('send:' + r.request().postDataJSON().text);
    await r.fulfill({ json: { ok: true, message: 'sent', id: 'msg-1', submitted: true, submission: 'confirmed' } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  await page.evaluate((w: any) => {
    eval('sessions=[' + JSON.stringify(w) + ']; render();');
    (window as any).openPeek(w.name); (window as any)._stopPeekPoll();
  }, worker);
}
const paused = () => ({ name: 'nap-probe', provider: 'claude', running: false, status: 'idle', lifecycle: 'paused', dir: '/tmp' });
const press = (page: any) => page.evaluate(() => { void (window as any).sendPeekCmd(); });
const input = (page: any) => page.locator('#peek-cmd-input');

test('a message to a paused worker offers to resume it first, and Cancel keeps the draft', async ({ page }, info) => {
  const calls: string[] = [];
  await open(page, paused(), calls);
  await input(page).fill('review the open PRs');
  await press(page);
  await expect(page.locator('#modal-msg')).toContainText('nap-probe is paused');
  await page.screenshot({ path: info.outputPath('paused-choice.png') });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.locator('#modal-btns').getByRole('button', { name: 'Cancel' }).click();
  await expect(input(page)).toHaveValue('review the open PRs');
  expect(calls).toEqual([]);

  await press(page);
  await page.locator('#modal-btns').getByRole('button', { name: 'Resume and send' }).click();
  await expect.poll(() => calls.length).toBe(2);
  expect(calls[0]).toBe('resume');
  expect(calls[1]).toContain('review the open PRs');
  await expect(input(page)).toHaveValue('');
});

test('it can be sent to a worker that stays paused, and a failed resume sends nothing', async ({ page }) => {
  const calls: string[] = [];
  await open(page, paused(), calls, false);
  await input(page).fill('for later');
  await press(page);
  await page.locator('#modal-btns').getByRole('button', { name: 'Resume and send' }).click();
  await expect.poll(() => calls.length).toBe(1);
  await expect(page.locator('#toast, .toast').first()).toContainText('did not resume');
  await expect(input(page)).toHaveValue('for later');
  expect(calls).toEqual(['resume']);

  await press(page);
  await page.locator('#modal-btns').getByRole('button', { name: 'Send, keep it paused' }).click();
  await expect.poll(() => calls.length).toBe(2);
  expect(calls[1]).toContain('for later');
});

test('an over-long /goal is stopped with its count, and an active worker is asked nothing', async ({ page }) => {
  const calls: string[] = [];
  await open(page, { ...paused(), lifecycle: 'active', running: true }, calls);
  const goal = '/goal ' + 'x'.repeat(4026);
  await input(page).fill(goal);
  await press(page);
  await expect(page.locator('#modal-msg')).toContainText('4026 characters');
  await page.locator('#modal-btns').getByRole('button', { name: 'OK' }).click();
  await expect(input(page)).toHaveValue(goal);
  expect(calls).toEqual([]);

  await input(page).fill('/goal ' + 'x'.repeat(4000));
  await press(page);
  await expect.poll(() => calls.length).toBe(1);
  await expect(page.locator('#modal-backdrop')).not.toHaveClass(/open/);
});
