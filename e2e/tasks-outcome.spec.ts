import { test, expect } from './fixtures';

/**
 * The owner, 2026-12-10, on a task in the Tasks tab: "These tasks need to have a
 * sense of exactly what was created, done, answered etc." A task's detail now
 * opens with "What came of it": what the owner asked, what the worker answered,
 * what it landed or closed, and the cards and schedules it created. A part that
 * could not be read says why instead of disappearing.
 */
test('a task says what was asked, answered, done and created', async ({ page }, info) => {
  const worker = 'e2e-outcome-' + info.project.name;
  const now = Date.now() / 1000;
  const ask = 'Whats the status on the alternative email connections';
  const reply = 'Only usemixpeek is connected. The other five forward to owner@ and need a sign-in.';
  await page.route('**/api/task-history?**', route => {
    const u = new URL(route.request().url());
    if (u.searchParams.get('session') !== worker) return route.continue();
    return route.fulfill({ json: { measured: true, n_considered: 1, total: 1, offset: 0, limit: 100, order: 'desc', tasks: [
      { session: worker, task: 'Check the email connections', previous: '', card: '', source: 'generated_title', ts: now - 600, ended: now - 60, messages: 1, board_off: false },
    ] } });
  });
  await page.route('**/api/history?**', route => {
    const u = new URL(route.request().url());
    if (u.searchParams.get('session') !== worker) return route.continue();
    return route.fulfill({ json: [{ id: 135001, text: ask, type: 'human', session: worker, ts: (now - 590) * 1000 }] });
  });
  await page.route('**/api/task-history/links?**', route => route.fulfill({ json: {
    measured: true, n_considered: 2, session: worker, ts: now - 600, ended: now - 60,
    commits: [{ sha: '42e729938aaaaaaa', ts: now - 120, subject: 'fix(social): a headed publisher browser', requests: ['MSG-135697'] }],
    commits_measured: true, requests: [{ id: 'MSG-135697', how: 'landed', sha: '42e729938aaaaaaa', at: now - 120, text: 'fix the social tab' }],
    outcome: {
      reply: { measured: true, at: now - 60, text: reply },
      cards: [{ id: 'AMUX-9001', title: 'Connect the five alternate mailboxes', status: 'todo' }],
      schedules: [{ id: 'SCHED-77', title: 'Check the mailboxes', when: 'daily at 9am', kind: 'shell', enabled: true }],
    },
  } }));

  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
  await page.evaluate((w) => (window as any).openPeek(w), worker);
  const tasksTab = page.locator('#peek-tab-tasks');
  await expect(async () => {
    await tasksTab.click();
    await expect(tasksTab).toHaveClass(/active/, { timeout: 1000 });
  }).toPass({ timeout: 15_000 });
  const item = page.locator('#peek-tasks-panel .task-item').first();
  await item.locator('.task-row .task-title').click();
  const box = item.locator('.task-outcome');
  await expect(box).toBeVisible({ timeout: 10000 });
  const row = (label: string) => box.locator('.task-outcome-row').filter({ has: page.locator('.tasks-dim', { hasText: new RegExp('^' + label + '$') }) });
  await expect(row('Asked')).toContainText(ask);
  await expect(row('Answered')).toContainText(reply);
  await expect(row('Done')).toContainText('1 commit on main');
  await expect(row('Done')).toContainText('MSG-135697 landed in 42e729938');
  await expect(row('Created')).toContainText('AMUX-9001');
  await expect(row('Created')).toContainText('SCHED-77');
  await expect(row('Created')).toContainText('daily at 9am');

  // It fits the screen: nothing runs off the side on a phone.
  const vw = page.viewportSize()!.width;
  const b = await box.boundingBox();
  expect(b!.x + b!.width, 'the outcome box stays inside the screen').toBeLessThanOrEqual(vw + 1);
  await page.screenshot({ path: info.outputPath('task-outcome-' + info.project.name + '.png') });
});
