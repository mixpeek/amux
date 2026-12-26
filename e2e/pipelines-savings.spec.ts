import { test, expect } from '@playwright/test';
import * as fs from 'node:fs';
import * as path from 'node:path';

// Pipelines > Savings: where CI/CD time or money can be cut, and one press that starts a worker on
// it (docs/design/pipeline-opportunities.md). The list, dismissing and bringing back are the real
// server's; starting is answered here, since a real start needs a signed-in model.
test('Savings lists each one with its estimate, starts a worker with one press, and dismisses with a reason', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const dir = path.join(home, 'cicd-audit'), file = path.join(dir, 'opportunities.json'), now = Math.floor(Date.now() / 1000);
  const tag = Math.random().toString(36).slice(2, 7), a = `slow-${tag}`, b = `flaky-${tag}`;
  const one = (id: string, rank: number, title: string, saving: object, checkout: string | null) => ({
    id, rank, kind: 'slow_test', repository: 'acme/shop', title, evidence: [`${title}, measured on 40 runs.`], links: [], population: { n: 40, what: 'runs', from: now - 86400, to: now },
    saving: { seconds_per_land: null, usd_per_month: null, runner_minutes_per_month: null, how: 'Assumes half can go.', estimate: true, ...saving }, risk: { level: 'low', why: 'Same checks.' }, confidence: 'high',
    goal: 'Make the check quicker and keep every assertion.', files: [], subjects: [id], protected: false, owner: null, measure: { name: 'x', args: {}, unit: 's', value: 10, n: 40, why: null }, still_true: true, still_true_why: null, checkout,
  });
  const before = fs.existsSync(file) ? fs.readFileSync(file) : null;
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(file, JSON.stringify({
    measured: true, n_considered: 1234, window_days: 14, at: now - 60, after: {},
    detectors: [{ detector: 'slow_tests', measured: true, n_considered: 40, found: 2, why_unmeasured: null }, { detector: 'idle_runners', measured: false, n_considered: 0, found: 0, why_unmeasured: 'nothing records how busy a runner was' }],
    opportunities: [one(a, 1, `The till check is slow ${tag}`, { seconds_per_land: 782, usd_per_month: 1141 }, '/tmp'), one(b, 2, `The door check is flaky ${tag}`, { usd_why: 'no rate is known' }, null)],
  }));
  let started = 0;
  await page.route(`**/api/pipelines/opportunities/${a}/start`, r => { started++; return r.fulfill({ json: { ok: true, id: a, worker: `fix-till-${tag}`, title: 'x', repeated: false, state: 'in_progress' } }); });
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._pipeEnter === 'function', { timeout: 20_000 });
    const tab = page.locator('#tab-pipelines');
    await tab.scrollIntoViewIfNeeded();
    await tab.click();
    await page.locator('#pipelines-filters').getByRole('tab', { name: 'Savings' }).click();
    const body = page.locator('#pipelines-body'), row = (id: string) => body.locator(`.pipe-save[data-id="${id}"]`);
    await expect(row(a)).toContainText('Could save about 13 min a land, $1,141.00 a month', { timeout: 30_000 });
    await expect(row(b), 'an unknown saving is said, with its reason').toContainText('Not estimated: no rate is known');
    await expect(row(b).getByRole('button', { name: 'Fix it' }), 'nothing here to work in').toHaveCount(0);
    await expect(body).toContainText('nothing records how busy a runner was');
    await row(a).locator('summary').click();
    await expect(row(a)).toContainText('Make the check quicker and keep every assertion.');
    await page.screenshot({ path: info.outputPath('savings.png') });
    if (info.project.name !== 'desktop') {
      const h = await row(a).getByRole('button', { name: 'Fix it' }).evaluate(e => e.getBoundingClientRect().height);
      expect(h, 'a finger can hit it').toBeGreaterThanOrEqual(44);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth), 'nothing is wider than the screen').toBeLessThanOrEqual(0);

    // Dismiss needs a reason, and it is kept.
    await row(b).getByRole('button', { name: 'Dismiss' }).click();
    const sheet = page.locator('#pipe-dismiss');
    await sheet.getByRole('button', { name: 'Dismiss', exact: true }).click();
    await expect(sheet.locator('#pipe-dismiss-err')).toHaveText('Say why, so it is known when it comes back.');
    await sheet.getByLabel('Why not').fill('We are removing it');
    await sheet.getByRole('button', { name: 'Dismiss', exact: true }).click();
    await expect(sheet).toHaveCount(0);
    await body.locator('summary', { hasText: '1 dismissed' }).click();
    await expect(row(b)).toContainText('Dismissed: We are removing it');
    expect(JSON.parse(fs.readFileSync(path.join(dir, 'opportunity-state.json'), 'utf8')).items[b].dismissed.reason).toBe('We are removing it');
    await row(b).getByRole('button', { name: 'Bring back' }).click();
    await expect(row(b).getByRole('button', { name: 'Dismiss' })).toBeVisible();

    // One press, one worker.
    await row(a).getByRole('button', { name: 'Fix it' }).click();
    await expect(page.locator('#toast, .toast').first()).toContainText(`fix-till-${tag} started on it.`);
    expect(started).toBe(1);
  } finally {
    if (before) fs.writeFileSync(file, before); else fs.rmSync(file, { force: true });
  }
});
