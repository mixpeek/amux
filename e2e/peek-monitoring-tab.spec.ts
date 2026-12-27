// A worker's Monitoring tab (monitoring.js, api/worker_monitor.rs): its graphs,
// what failed, and what it was running at a moment somebody clicks.
import { test, expect, allowUnusedRoute, Page } from './fixtures';
import { cleanup } from './teardown';

test.use({ serviceWorkers: 'block' });

const STEP = 600, N = 144, to = Math.floor(Date.now() / 1000), from = to - N * STEP, SPIKE = 100;
const wave = (base: number, spike: number) => Array.from({ length: N }, (_, i) => (i === SPIKE ? spike : base + (i % 3)));
const full = (h: number) => ({
  measured: true, n_considered: 900, since_h: h, from, to, step_s: STEP, ts: Array.from({ length: N }, (_, i) => from + i * STEP), levels: {},
  series: { cores: wave(1, 9.5), memory_gb: wave(2, 6), processes: wave(20, 80), cost_usd: wave(0.1, 4), output_tokens: wave(1000, 42000), tool_calls: wave(3, 40), tool_failed: wave(0, 7), model_wait_s: wave(4, 30) },
  totals: { cost_usd: 12.5, cost_from: 'cli', output_tokens: 345678, tool_calls: 500, tool_failed: 12, model_requests: 210, model_errors: 2, model_wait_s: 6.1 },
  sources: { resources: { measured: true }, spend: { measured: true }, activity: { measured: true } },
  problems: [
    { ts: to - 60, kind: 'model', tool: null, error: 'OAuth access token has been revoked.', ms: 10256, status: 401 },
    { ts: to - 90, kind: 'tool', tool: 'Bash', error: 'Shell <b>command</b> failed', ms: 4000, status: null }], problems_unread: null,
});

let made: { request: any; auth: any; ui: string; name: string } | null = null;
test.afterEach(async () => {
  if (!made) return;
  const m = made; made = null;
  await cleanup('delete fixture worker', () => m.request.post(`/api/sessions/${m.name}/delete`, { headers: { ...m.auth, 'X-Amux-UI-Token': m.ui }, data: {} }));
});

async function open(page: Page, request: any, project: string, answer: (h: number) => any) {
  const asked: string[] = [];
  await page.route('**/api/sessions/*/monitoring?*', r => {
    const h = Number(new URL(r.request().url()).searchParams.get('since_h'));
    asked.push('range ' + h);
    return r.fulfill({ json: answer(h) });
  });
  await page.route('**/api/sessions/*/monitoring/moment?*', r => {
    const q = new URL(r.request().url()).searchParams;
    asked.push('moment ' + q.get('from'));
    return r.fulfill({ json: { measured: true, n_considered: 2, from: 0, to: 0, calls: [
      { ended: to, tool: 'Bash', ms: 96925, ok: false, error: 'Shell command failed' }, { ended: to, tool: 'Read', ms: 12, ok: true, error: null }] } });
  });
  allowUnusedRoute(page, '**/api/sessions/*/monitoring/moment?*');
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}`, 'Content-Type': 'application/json' };
  const name = `mon-${project}-${Date.now()}`.replace(/[^a-zA-Z0-9-]/g, '-');
  expect((await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp', start: false } })).status()).toBe(201);
  made = { request, auth, name, ui: await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string) };
  await expect.poll(() => page.evaluate(async n => {
    await (window as any).fetchSessions();
    return (0, eval)('sessions').some((x: any) => x.name === n);
  }, name), { timeout: 30_000 }).toBe(true);
  await page.evaluate(n => (window as any).openPeek(n), name);
  const tab = page.locator('#peek-tab-monitoring');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  return asked;
}

test('it shows the graphs, the totals and what failed, and fits the screen', async ({ page, request }, info) => {
  await open(page, request, info.project.name, full);
  const panel = page.locator('#peek-monitoring-panel');
  await expect(panel.locator('.ht-card')).toHaveCount(7);
  await expect(panel.locator('[data-host-spark="CPU cores"]')).toContainText('peak 9.5');
  await expect(panel.locator('[data-mon="Spent"]')).toContainText('$12.50');
  await expect(panel.locator('[data-mon="Tool calls"]')).toContainText('12 failed');
  await expect(panel.locator('.metrics-todo')).toContainText('2 model requests failed. The latest said: OAuth access token has been revoked.');
  // What a tool said is text, never markup.
  await expect(panel.locator('[data-problem="tool"]')).toContainText('Shell <b>command</b> failed');
  await expect(panel.locator('[data-worker-resources] [data-worker-config="resource_priority"]')).toBeVisible();
  const wide = await panel.evaluate(e => e.scrollWidth - e.clientWidth);
  expect(wide, 'nothing runs off the side').toBeLessThanOrEqual(1);
  await panel.locator('[data-problem="tool"]').scrollIntoViewIfNeeded();
  await expect(panel.locator('[data-problem="tool"]')).toBeInViewport();
  // The reason is the point of the row, so a phone shows it without scrolling sideways.
  const over = await panel.locator('.metrics-table-wrap').first().evaluate(e => e.scrollWidth - e.clientWidth);
  expect(over, 'the table fits').toBeLessThanOrEqual(1);
});

test('a click on a graph says what it was running then, and a refresh keeps it', async ({ page, request }, info) => {
  const asked = await open(page, request, info.project.name, full);
  const svg = page.locator('#peek-monitoring-panel [data-host-spark="CPU cores"] svg');
  await svg.scrollIntoViewIfNeeded();
  const b = (await svg.boundingBox())!;
  await svg.click({ position: { x: b.width * SPIKE / N, y: b.height / 2 } });
  const moment = page.locator('#peek-monitoring-panel .ht-moment');
  await expect(moment.locator('[data-call="Bash"]')).toContainText('Shell command failed');
  await expect(moment.locator('[data-call="Read"]')).toContainText('Done');
  await expect(page.locator('#peek-monitoring-panel .ht-sel')).toHaveCount(7);
  await page.evaluate(() => (window as any)._peekMonitoringEnter());
  await expect.poll(() => asked.filter(a => a.startsWith('range')).length).toBeGreaterThan(1);
  await expect(moment.locator('[data-call="Bash"]')).toBeVisible();
  await moment.getByRole('button', { name: 'Close' }).click();
  await expect(moment).toHaveCount(0);
  expect(asked.filter(a => a.startsWith('moment'))).toHaveLength(1);
});

test('the range is asked for and remembered', async ({ page, request }, info) => {
  const asked = await open(page, request, info.project.name, full);
  const week = page.locator('#peek-monitoring-panel').getByRole('button', { name: 'Week' });
  await week.click();
  await expect.poll(() => asked).toContain('range 168');
  await expect(week).toHaveAttribute('aria-pressed', 'true');
  expect(await page.evaluate(() => localStorage.getItem('amux_worker_monitoring_range'))).toBe('168');
});

test('a worker whose CLI reports nothing is not said to be fine', async ({ page, request }, info) => {
  await open(page, request, info.project.name, h => {
    const d: any = full(h);
    return { ...d, problems: [], totals: {}, series: { cores: d.series.cores, memory_gb: d.series.memory_gb, processes: d.series.processes },
      sources: { resources: { measured: true }, spend: { measured: false, why_unmeasured: 'no model use recorded in this range' }, activity: { measured: false, why_unmeasured: 'its CLI reported no tool calls or model requests in this range' } } };
  });
  const panel = page.locator('#peek-monitoring-panel');
  await expect(panel.locator('.ht-card')).toHaveCount(3);
  await expect(panel).toContainText('Not shown: no model use recorded in this range; its CLI reported no tool calls');
  await expect(panel.locator('.metrics-todo')).toHaveCount(0);
  await expect(panel.locator('[data-mon]')).toHaveCount(0);
});
