// Background operations (docs/design/background-operations.md): work that goes on
// after its press shows its progress, retries and failure on every open page, from
// the real server through the ops:all room. Ollama is pointed at a closed port, so a
// model download is a real operation that fails and waits to be tried again.
import { test, expect, Page } from './fixtures';

const boot = async (page: Page) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => (window as any)._AMUX_AUTH_TOKEN !== undefined && typeof (window as any).runOp === 'function');
  await page.waitForFunction(() => (0, eval)('_opsRoom.joined && _ops.loaded'), null, { timeout: 20000 });
};
const openPanel = async (page: Page) => {
  if (!await page.locator('#notif-panel').isVisible()) await page.getByRole('button', { name: 'Notifications', exact: true }).click();
  await expect(page.locator('#notif-panel')).toBeVisible();
};

test('a failing download says so on two pages, is retried by itself, and is cancelled from the other one', async ({ page, context }, info) => {
  const model = 'e2e-ops-' + info.project.name;
  const other = await context.newPage();
  await boot(page);
  await boot(other);
  await page.evaluate(m => { (window as any).runOp('/api/inference/ollama/pull', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ model: m }) }).then((r: any) => { (window as any).__ended = r; }); }, model);
  for (const p of [page, other]) {
    await openPanel(p);
    const row = p.locator('#ops-panel .op-row', { hasText: 'Download ' + model });
    await expect(row).toContainText('Trying again', { timeout: 15000 });
    await expect(row).toContainText('Ollama is not reachable');
    await expect(row).toHaveAttribute('data-phase', 'waiting');
  }
  // The retry is the server's: nobody presses anything.
  const row = other.locator('#ops-panel .op-row', { hasText: 'Download ' + model });
  await expect.poll(() => other.evaluate(m => (0, eval)('_ops').find('model.pull:' + m)?.attempt, model), { timeout: 20000 }).toBeGreaterThanOrEqual(2);
  const box = await row.getByRole('button', { name: /^Cancel/ }).boundingBox();
  if (info.project.name !== 'desktop') expect(box!.height, '44 px touch target').toBeGreaterThanOrEqual(44);
  expect(await other.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'nothing pushed sideways').toBe(true);
  await other.screenshot({ path: info.outputPath('ops-panel.png') });
  await row.getByRole('button', { name: /^Cancel/ }).click();
  await expect(page.locator('#ops-panel .op-row', { hasText: 'Download ' + model })).toHaveAttribute('data-phase', 'cancelled');
  await expect.poll(() => page.evaluate(() => (window as any).__ended?.ok)).toBe(false);
});

test('a gesture with no button shows it is working and says when it failed', async ({ page }) => {
  await boot(page);
  await page.route('**/api/e2e-gesture', async route => { await new Promise(r => setTimeout(r, 900)); await route.fulfill({ status: 409, json: { error: 'the folder is locked' } }); });
  await page.evaluate(() => document.addEventListener('keydown', e => { if (e.key === 'F9') fetch('/api/e2e-gesture', { method: 'POST', _skipOutbox: true } as any); }));
  await expect(page.locator('#activity-bar')).toBeHidden();
  await page.keyboard.press('F9');
  await expect(page.locator('#activity-bar')).toBeVisible();
  await expect(page.locator('#toast')).toContainText('the folder is locked');
  await expect(page.locator('#activity-bar')).toBeHidden();
});

test('with no bell on screen the operation floats, inside the screen, and can be hidden', async ({ page }, info) => {
  await boot(page);
  await page.evaluate(() => {
    const at = Date.now();
    (0, eval)('_ops').put({ id: 'e2e-float', kind: 'worker.start', key: 'e2e', title: 'Start e2e', open: '', note: '', attempt: 1, max_attempts: 1, phase: 'failed',
      error: 'out of memory', can_retry: true, created_at: at, updated_at: at, finished_at: at + 1 });
  });
  await expect(page.locator('#ops-float')).toBeHidden();
  await page.evaluate(() => { (document.querySelector('.header-row') as HTMLElement).style.display = 'none'; });
  await expect(page.locator('#activity-bar'), 'nothing is running').toBeHidden();
  const float = page.locator('#ops-float');
  await expect(float).toContainText('out of memory');
  await expect(float.getByRole('button', { name: /^Retry/ })).toBeVisible();
  const b = (await float.boundingBox())!;
  expect(b.x >= 0 && b.x + b.width <= page.viewportSize()!.width, 'inside the screen').toBe(true);
  await page.screenshot({ path: info.outputPath('ops-float.png') });
  await page.waitForTimeout(5);
  await float.getByRole('button', { name: 'Hide' }).click();
  await expect(float).toBeHidden();
  await page.evaluate(() => {
    const at = Date.now();
    (0, eval)('_ops').put({ id: 'e2e-float-2', kind: 'worker.start', key: 'e2e2', title: 'Start e2e2', open: '', note: '', attempt: 1, max_attempts: 1, phase: 'running', created_at: at, updated_at: at, finished_at: null });
  });
  await expect(page.locator('#activity-bar')).toBeVisible();
  await expect(float, 'running work covers nothing').toBeHidden();
});

test('a row in place follows its operation, and a failure stays on the bell until it is looked at', async ({ page }, info) => {
  await boot(page);
  const put = (o: any) => page.evaluate(o => {
    const at = Date.now();
    (0, eval)('_ops').put({ id: 'e2e-inline', kind: 'tool.install', key: 'e2e', title: 'Install e2e', open: '', note: '', attempt: 1, max_attempts: 3, created_at: 1, updated_at: at, finished_at: null, ...o });
  }, o);
  await page.evaluate(() => { const d = document.createElement('div'); d.id = 'e2e-inline'; d.dataset.op = 'tool.install:e2e'; document.body.append(d); });
  await put({ phase: 'running', done: 1, total: 4 });
  await expect(page.locator('#e2e-inline')).toContainText('25%');
  await expect(page.locator('#notif-btn')).toHaveAttribute('data-ops', 'running');
  const badge = () => page.locator('#notif-badge').textContent().then(t => Number(t) || 0);
  const before = await badge();
  await put({ phase: 'failed', error: 'no space left', finished_at: Date.now() + 1000, updated_at: Date.now() + 1000, can_retry: true });
  await expect(page.locator('#e2e-inline')).toContainText('Failed: no space left');
  await expect(page.locator('#e2e-inline').getByRole('button', { name: /^Retry/ })).toBeVisible();
  await expect(page.locator('#notif-btn')).toHaveAttribute('data-ops', 'failed');
  await expect.poll(badge).toBe(before + 1);
  await page.waitForTimeout(1100);
  await openPanel(page);
  await expect(page.locator('#notif-btn')).not.toHaveAttribute('data-ops', 'failed');
  await page.screenshot({ path: info.outputPath('ops-failed.png') });
});

test('a change made offline waits in the same list, says so, and is sent when the connection is back', async ({ page, context }, info) => {
  await boot(page);
  await context.setOffline(true);
  await page.evaluate(() => { void fetch('/api/prefs', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ key: 'e2e_offline_row', value: '1' }) }); });
  await openPanel(page);
  const panel = page.locator('#ops-panel');
  await expect(panel).toContainText('This device is offline', { timeout: 10000 });
  await expect(panel.locator('.op-row', { hasText: 'Saved on this device' })).toHaveCount(1);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: info.outputPath('offline.png') });
  await context.setOffline(false);
  await expect(panel).not.toContainText('This device is offline', { timeout: 20000 });
  await expect(panel).not.toContainText('Saved on this device', { timeout: 20000 });
});

test('a change the server refused for good says why, and can be discarded from the list', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (0, eval)(`_mutateQueue(q => q.push({ id: 'e2e-blocked', url: '/api/board/E2E-1', options: { method: 'PATCH', body: '{}' }, state: 'blocked', error: 'the card is archived', attempts: 5, timestamp: Date.now() }))`));
  await openPanel(page);
  const row = page.locator('#ops-panel .op-row', { hasText: 'Change card E2E-1' });
  await expect(row).toContainText('Failed: the card is archived', { timeout: 10000 });
  await expect(row.getByRole('button', { name: /^Retry/ })).toBeVisible();
  await row.getByRole('button', { name: /^Discard/ }).click();
  await page.locator('#modal-backdrop.open').getByRole('button', { name: 'Discard' }).click();
  await expect(row).toHaveCount(0);
});
