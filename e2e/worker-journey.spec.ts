// Where a worker's work has got, drawn by one component on the worker card and the
// worker-details header as on Home (owner, 2026-12-26). Home's own rows are covered
// by home-chats-work.spec.ts, which reads the same marks.
import { test, expect } from './fixtures';

const base = { name: 'journey', provider: 'claude', model: 'claude-sonnet-5', running: true, status: 'idle', dir: '/tmp' };

test('a worker card and its details show how far its change has got', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [base] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._workerJourneyHtml === 'function');
  const show = (extra: object) => page.evaluate(w => {
    const win = window as any;
    eval('sessions=[' + JSON.stringify(w) + '];');
    win.render();
    return win._workerExecutionBadge(w, {}, { inspect: false }) as string;
  }, { ...base, ...extra });
  const card = page.locator('#cards .card[data-session="journey"]');

  const header = await show({ landing: 1, landing_step: { step: 'merging' } });
  await expect(card.locator('.status-badge').first(), 'a change still on its way counts as working').toContainText('working');
  await expect(card.locator('.worker-journey')).toHaveText('Merging');
  await expect(card.locator('.stage-strip i')).toHaveCount(3);
  await expect(card.locator('.stage-strip i.done')).toHaveCount(2);
  await expect(card.locator('.stage-strip')).toHaveAttribute('aria-label', 'Step 3 of 3: checks, line, merge');
  expect(header, 'the details header draws the same marks').toContain('class="stage-strip"');
  await page.screenshot({ path: info.outputPath('card-merging.png') });

  await show({ status: 'active', landing: 2, landing_step: { step: 'in_line', place: 4 } });
  await expect(card.locator('.status-badge').first()).toContainText('working');
  await expect(card.locator('.worker-journey')).toHaveText('In line to merge, 3 ahead · 2 changes');

  expect(await show({ landing: 0 })).not.toContain('stage-strip');
  await expect(card.locator('.worker-journey')).toHaveCount(0);
});

test('the strip draws any number of steps and folds a long one around the current step', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._stageStripHtml === 'function');
  const marks = (count: number, n: number) => page.evaluate(([count, n]) => {
    const d = document.createElement('div');
    d.innerHTML = (window as any)._stageStripHtml(Array.from({ length: count }, (_, i) => 's' + (i + 1)), n);
    return { all: d.querySelectorAll('i').length, done: d.querySelectorAll('i.done').length, now: d.querySelectorAll('i.now').length, label: d.firstElementChild!.getAttribute('aria-label') };
  }, [count, n]);
  expect(await marks(1, 0)).toMatchObject({ all: 1, done: 0, now: 1 });
  expect(await marks(5, 5), 'all done').toMatchObject({ all: 5, done: 5, now: 0 });
  for (const n of [0, 6, 11]) {
    const m = await marks(12, n);
    expect(m, 'step ' + (n + 1) + ' of 12').toMatchObject({ all: 8, now: 1 });
    expect(m.label).toContain('Step ' + (n + 1) + ' of 12: s1, s2');
  }
  const hostile = await page.evaluate(() => {
    const d = document.createElement('div');
    d.innerHTML = (window as any)._stageStripHtml(['"><img src=x>', 'b'], 0);
    return { imgs: d.querySelectorAll('img').length, label: d.firstElementChild!.getAttribute('aria-label') };
  });
  expect(hostile, 'a stage name is text, never markup').toEqual({ imgs: 0, label: 'Step 1 of 2: "><img src=x>, b' });
});

const stage = (id: string, name: string, state: string, check: object, more: object = {}) => ({ id, name, state, check, attempt: 1, say: '', waited_s: 0, ran_s: null, judged: false, ...more });
test('work set out as stages shows on the card, opens stage by stage, and a person answers for the version shown', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const pipeline = { id: 'run-1', title: 'Close November', steps: ['Workbook', 'Totals match', 'Emailed', 'Approved', 'Closed'], n: 3, text: 'Approved, waiting for the boss', health: 'waiting_on', needs_worker: false, open: 1 };
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ ...base, pipeline }] }));
  let run: any = { id: 'run-1', title: 'Close November', at: 3, done: false, closed: null, text: pipeline.text, stages: [
    stage('workbook', 'Workbook', 'passed', { by: 'file', path: 'nov.xlsx' }, { version: 'v2' }),
    stage('totals', 'Totals match', 'passed', { by: 'command', run: './tie-out.sh' }, { attempt: 2, ran_s: 125 }),
    stage('emailed', 'Emailed', 'passed', { by: 'event', event: 'email.sent', fields: { to: 'boss@' } }),
    stage('approved', 'Approved', 'ready', { by: 'approve', who: 'the boss', of: 'workbook' }, { waited_s: 7200 }),
    stage('closed', 'Closed', 'todo', { by: 'judge' })] };
  const sent: any[] = [];
  await page.route('**/api/pipelines/runs/run-1', r => r.fulfill({ json: run }));
  await page.route('**/api/pipelines/runs/run-1/decide', r => {
    sent.push(r.request().postDataJSON());
    if (sent.length === 1) return r.fulfill({ status: 409, json: { ok: false, error: 'the yes is for version v2, and Workbook is now v3' } });
    run = { ...run, at: 4, text: 'Closed', stages: run.stages.map((s: any) => s.id === 'approved' ? { ...s, state: 'passed' } : s.id === 'closed' ? { ...s, state: 'ready' } : s) };
    return r.fulfill({ json: run });
  });
  await page.goto('/');
  const card = page.locator('#cards .card[data-session="journey"]');
  await expect(card.locator('.stage-strip i')).toHaveCount(5);
  await expect(card.locator('.stage-strip i.done')).toHaveCount(3);
  await card.locator('.worker-journey').click();
  const d = page.locator('#pipe-run-dialog');
  await expect(d.locator('h2')).toHaveText('Close November');
  await expect(d.locator('li')).toHaveCount(5);
  await expect(d.locator('li[aria-current]')).toContainText('Done when the boss says yes');
  await expect(d.locator('li').nth(1)).toContainText('ran 2 min · try 2');
  await expect(d.getByRole('button', { name: 'Approve' })).toHaveCount(1);
  expect(await d.evaluate(e => e.scrollWidth <= e.clientWidth + 1), 'nothing runs off the side').toBe(true);
  await page.screenshot({ path: info.outputPath('work-stages.png') });
  await d.getByRole('button', { name: 'Approve' }).click();
  await expect(page.locator('body')).toContainText('Workbook is now v3');
  await expect(d.getByRole('button', { name: 'Approve' })).toBeEnabled();
  await d.getByRole('button', { name: 'Approve' }).click();
  await expect(d.locator('li[aria-current]')).toContainText('Closed');
  expect(sent).toEqual([{ stage: 'approved', yes: true, say: '', version: 'v2' }, { stage: 'approved', yes: true, say: '', version: 'v2' }]);
});
