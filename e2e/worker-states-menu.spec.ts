// The worker menu offers only what fits the worker's state, a stopped worker
// says why it is stopped, and a start refused for memory offers a way forward
// (owner, 2026-12-20). States: docs/reference/worker-states.md.
import { test, expect } from './fixtures';

const base = { provider: 'claude', model: 'm', dir: '/tmp', lifecycle: 'active', running: true, status: 'idle', tags: [] };
const at = Math.floor(Date.now() / 1000) - 600;
const WORKERS: Record<string, any> = {
  'w-working': { ...base, status: 'active' },
  'w-job': { ...base, background_jobs: [{ label: 'build', elapsed_s: 60, waiting: false }] },
  'w-idle': { ...base },
  'w-stopped': { ...base, running: false, status: '' },
  'w-slept': { ...base, running: false, status: '', idle_stopped_at: at, idle_stop_reason: 'idle' },
  'w-failed': { ...base, running: false, status: '', start_failure: { code: 'too_many_open_files', message: 'The terminal server (tmux) has reached its open-file limit.', at } },
  'w-paused': { ...base, running: false, status: 'idle', lifecycle: 'paused' },
  'w-half-paused': { ...base, lifecycle: 'paused' },
  'w-expired': { ...base, running: false, status: '', lifecycle: 'expired' },
  'w-archived': { ...base, running: false, status: '', archived: true, lifecycle: 'archived' },
};
const list = () => Object.entries(WORKERS).map(([name, w]) => ({ name, ...w }));

async function boot(page: any, rows: () => any[] = list) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.fulfill({ json: rows() }));
  // Open the Workers view by name: a restored tab from an earlier test on the
  // same server can otherwise land on another view with no cards.
  await page.goto('/#view=sessions');
  await page.waitForFunction(() => typeof (window as any).fetchSessions === 'function');
  await page.evaluate(() => (window as any).fetchSessions());
}

test('each state offers only the lifecycle actions that fit it', async ({ page }) => {
  await boot(page);
  const got = await page.evaluate((rows: any[]) => Object.fromEntries(rows.map(s => [s.name,
    (window as any)._workerActionDefinitions(s).map((a: any) => a.key)
      .filter((k: string) => ['start', 'stop', 'restart', 'pause', 'resume', 'wake', 'archive'].includes(k))])), list());
  expect(got).toEqual({
    'w-working': ['restart', 'stop', 'pause', 'archive'],
    'w-job': ['restart', 'stop', 'pause', 'archive'],
    'w-idle': ['restart', 'stop', 'archive'],
    'w-stopped': ['start', 'archive'],
    'w-slept': ['start', 'archive'],
    'w-failed': ['start', 'archive'],
    'w-paused': ['resume', 'archive'],
    'w-half-paused': ['restart', 'stop', 'pause', 'archive'],
    'w-expired': ['resume', 'archive'],
    'w-archived': ['wake'],
  });
  const bulk = await page.evaluate((rows: any[]) => rows.filter(s => (window as any)._workerActionEligible(s, 'archive')).map(s => s.name), list());
  expect(bulk).toEqual(['w-stopped', 'w-slept', 'w-failed', 'w-paused', 'w-half-paused', 'w-expired']);
});

test('a stopped worker says why it is stopped', async ({ page }, info) => {
  await boot(page);
  const badge = (n: string) => page.locator(`.card[data-session="${n}"] .status-badge`).locator('visible=true').first();
  await expect(badge('w-stopped')).toHaveText('idle · closed');
  await expect(badge('w-slept')).toHaveText(/^idle · closed/);
  await expect(badge('w-slept')).toHaveAttribute('title', /because it was idle.*conversation is kept/i);
  // Stopped to free memory says so, not only "idle" (owner, 2026-12-22).
  const reason = (r: string | null) => page.evaluate(r => { (0, eval)('sessions').find((x: any) => x.name === 'w-slept').idle_stop_reason = r; (0, eval)('render()'); }, r);
  await reason('memory_pressure');
  await expect(badge('w-slept')).toHaveText(/closed, low memory/);
  await expect(badge('w-slept')).toHaveAttribute('title', /to free memory/);
  await reason('idle');
  await expect(badge('w-slept')).toHaveText(/^idle · closed/);
  await expect(badge('w-failed')).toHaveText(/start failed/);
  await expect(badge('w-failed')).toHaveAttribute('title', /open-file limit/);
  // The menu on a real card, after a re-render.
  await page.evaluate(() => eval('render()'));
  const card = page.locator('.card[data-session="w-idle"]').locator('visible=true').first();
  await card.locator('.card-menu-btn').click();
  await expect(page.locator('.card-menu.open [data-worker-action="stop"]')).toHaveCount(1);
  await expect(page.locator('.card-menu.open [data-worker-action="pause"]')).toHaveCount(0);
  await page.screenshot({ path: info.outputPath('idle-menu.png') });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});

const REFUSED = { ok: false, code: 'out_of_memory', error: 'w-stopped was not started: this machine is out of memory (pressure critical, 12.0 GB swapped to disk).',
  idle: [{ name: 'w-idle', idle_s: 7500, holds: [] }, { name: 'w-old', idle_s: 5400, holds: [] }], idle_total: 2 };

test('a start refused for memory says so, stops the longest idle and starts', async ({ page }, info) => {
  let running = false;
  await boot(page, () => list().map(w => (w.name === 'w-stopped' && running ? { ...w, running: true, status: 'idle' } : w)));
  const starts: any[] = []; let stopped: any = null;
  await page.route('**/api/sessions/w-stopped/start', (r: any) => {
    starts.push(r.request().postDataJSON());
    if (!stopped) return r.fulfill({ status: 409, json: REFUSED });
    running = true;
    return r.fulfill({ status: 202, json: { ok: true, message: 'starting' } });
  });
  await page.route('**/api/idle-workers/stop', (r: any) => { stopped = r.request().postDataJSON(); return r.fulfill({ json: { ok: true, stopped: stopped.names, kept: [] } }); });
  const done = page.evaluate(() => (window as any).doStart('w-stopped'));
  const modal = page.locator('#modal-backdrop');
  await expect(modal).toContainText('out of memory');
  await expect(modal).toContainText('w-idle, 2h05m');
  await expect(modal).toContainText('keeps their conversations');
  await page.screenshot({ path: info.outputPath('out-of-memory.png') });
  expect(await modal.locator('button').evaluateAll(b => b.every(x => { const r = x.getBoundingClientRect(); return r.left >= 0 && r.right <= innerWidth; }))).toBe(true);
  await modal.getByRole('button', { name: 'Stop 2 idle workers and start' }).click();
  await done;
  expect(stopped).toEqual({ names: ['w-idle', 'w-old'] });
  expect(starts).toEqual([{ force: false }, { force: false }]);
});

test('Start anyway forces it, and Cancel sends nothing more', async ({ page }) => {
  let running = false;
  await boot(page, () => list().map(w => (w.name === 'w-stopped' && running ? { ...w, running: true, status: 'idle' } : w)));
  const starts: any[] = [];
  await page.route('**/api/sessions/w-stopped/start', (r: any) => {
    const b = r.request().postDataJSON(); starts.push(b);
    if (!b.force) return r.fulfill({ status: 409, json: REFUSED });
    running = true;
    return r.fulfill({ status: 202, json: { ok: true } });
  });
  const modal = page.locator('#modal-backdrop');
  let done = page.evaluate(() => (window as any).doStart('w-stopped'));
  await modal.getByRole('button', { name: 'Cancel' }).click();
  await done;
  expect(starts).toEqual([{ force: false }]);
  done = page.evaluate(() => (window as any).doStart('w-stopped'));
  await modal.getByRole('button', { name: 'Start anyway' }).click();
  await done;
  expect(starts).toEqual([{ force: false }, { force: false }, { force: true }]);
});

test('a launch that fails after the 202 tells the owner why', async ({ page }) => {
  let failed = false;
  await boot(page, () => list().map(w => (w.name === 'w-stopped' && failed
    ? { ...w, start_failure: { code: 'too_many_open_files', message: 'The terminal server (tmux) has reached its open-file limit.', at: at + 500 } } : w)));
  await page.route('**/api/sessions/w-stopped/start', (r: any) => { failed = true; return r.fulfill({ status: 202, json: { ok: true } }); });
  await page.route('**/api/idle-workers', (r: any) => r.fulfill({ json: { measured: true, n_considered: 2, settings: { AMUX_IDLE_STOP_PRESSURE_MIN: 5 },
    workers: [{ name: 'w-idle', idle_s: 7500, holds: [{ code: 'turned_off', text: 'idle stop is off for it' }] }, { name: 'w-pinned', idle_s: 9000, holds: [{ code: 'pinned', text: 'it is pinned' }] }] } }));
  const done = page.evaluate(() => (window as any).doStart('w-stopped'));
  const modal = page.locator('#modal-backdrop');
  await expect(modal).toContainText('open-file limit');
  await expect(modal.getByRole('button', { name: 'Stop w-idle and start' })).toBeVisible();
  await expect(modal).not.toContainText('w-pinned');
  await expect(modal.getByRole('button', { name: 'Start anyway' })).toHaveCount(0);
  await modal.getByRole('button', { name: 'Cancel' }).click();
  await done;
});

test('Resume and Wake offer the same way forward', async ({ page }) => {
  await boot(page);
  const hits: string[] = [];
  await page.route(/\/api\/(workers\/w-paused\/resume|sessions\/w-archived\/wake)/, (r: any) => {
    hits.push(r.request().url().replace(/^.*\/api\//, ''));
    return r.fulfill({ status: 409, json: REFUSED });
  });
  const modal = page.locator('#modal-backdrop');
  for (const call of ["resumeWorker('w-paused')", "wakeSession('w-archived')"]) {
    const done = page.evaluate(c => eval(c), call);
    await expect(modal).toContainText('out of memory');
    await modal.getByRole('button', { name: 'Cancel' }).click();
    await done;
  }
  expect(hits).toEqual(['workers/w-paused/resume', 'sessions/w-archived/wake']);
});
