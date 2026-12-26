// The Computer tab's graphs: one range, one line across all of them, and a
// click that says what was running then (api/host_series.rs).
import { test, expect, allowUnusedRoute, Page } from './fixtures';

test.use({ serviceWorkers: 'block' });

const to = Math.floor(Date.now() / 1000), N = 288, from = to - 86400;
const SPIKE = 200;
const wave = (base: number, spike: number) => Array.from({ length: N }, (_, i) => (i === SPIKE ? spike : base + (i % 5)));

async function open(page: Page, hours_left: number | null = 9) {
  const asked: string[] = [];
  await page.route('**/api/metrics/host', r => r.fulfill({ json: { measured: true, host: 'mac', cpu: { count: 28, load_avg: [1, 1, 1], load_per_core: 1 }, memory: {}, swap: {}, disk: { free_gb: 90, total_gb: 1800, used_gb: 1710, percent: 95 }, process_counts: {}, verdicts: { cpu: 'ok', disk: 'ok' } } }));
  await page.route('**/api/metrics/host/pressure', r => r.fulfill({ json: { measured: true, level: 'ok', reasons: [], readings: {} } }));
  await page.route('**/api/metrics/host/series?*', r => {
    const h = Number(new URL(r.request().url()).searchParams.get('since_h'));
    asked.push('series ' + h);
    return r.fulfill({ json: { measured: true, n_considered: N, since_h: h, from, to, step_s: 300, ts: Array.from({ length: N }, (_, i) => from + i * 300),
      series: { cpu_busy_percent: wave(20, 98), load_per_core: wave(0.2, 6), mem_percent: wave(60, 62), disk_free_gb: wave(120, 90), process_starts_s: wave(50, 900) },
      levels: { load_per_core: { warn: 1.5, critical: 4, high_is_bad: true, warn_share: 0.6, critical_share: 0.1 } },
      disk_forecast: { measured: true, n_considered: 72, gb_per_h: -10, steady: hours_left != null, hours_left, over_h: 6 } } });
  });
  await page.route('**/api/metrics/host/moment?*', r => {
    const q = new URL(r.request().url()).searchParams;
    asked.push('moment ' + q.get('from') + ' ' + q.get('to'));
    return r.fulfill({ json: { measured: true, n_considered: 1, from: Number(q.get('from')), to: Number(q.get('to')), compared_from: Number(q.get('from')) - 3600, compared_readings: 12,
      used: [{ name: 'rustc', cores: 14.2, memory_mb: 9000, disk_mb_s: 80, was_cores: 0.4, was_memory_mb: 100, was_disk_mb_s: 1 }, { name: 'late-worker', cores: 2, memory_mb: 900, disk_mb_s: 0, was_cores: null }] } });
  });
  allowUnusedRoute(page, '**/api/metrics/host/moment?*');
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/#view=metrics', { waitUntil: 'domcontentloaded' });
  await expect(page.locator('.ht-card')).toHaveCount(5);   // a graph with no readings is not drawn
  return asked;
}
const card = (page: Page, title: string) => page.locator(`[data-host-spark="${title}"]`);

test('a click on a spike says what was running, and Back closes it', async ({ page }) => {
  const asked = await open(page);
  const svg = card(page, 'CPU in use').locator('svg');
  await svg.scrollIntoViewIfNeeded();
  const b = (await svg.boundingBox())!;
  const x = b.width * (SPIKE * 300) / 86400;
  await svg.click({ position: { x, y: b.height / 2 } });
  const moment = page.locator('.ht-moment');
  await expect(moment.locator('[data-moment="rustc"]')).toContainText('14.2');
  await expect(moment.locator('[data-moment="rustc"]')).toContainText('up from 0.4');
  await expect(moment.locator('[data-moment="late-worker"]')).toContainText('new');
  // The other graph that moved then is named, the steady one is not.
  await expect(moment).toContainText('Unusual then:');
  await expect(moment).toContainText('Programs started 900/s');
  await expect(page.locator('.ht-sel')).toHaveCount(5);
  // A refresh of the page around the graphs keeps the answer.
  await page.evaluate(() => (window as any)._hostRender());
  await expect(moment).toBeVisible();
  await expect(page).toHaveURL(/at=24%3A/);
  await page.goBack();
  await expect(moment).toHaveCount(0);
  expect(asked.filter(a => a.startsWith('moment'))).toHaveLength(1);
});

test('one line crosses every graph, by pointer or by arrow keys', async ({ page }) => {
  await open(page);
  const svg = card(page, 'CPU in use').locator('svg');
  await svg.focus();
  await page.keyboard.press('ArrowLeft');
  await page.keyboard.press('ArrowLeft');
  await expect(page.locator('.ht-cursor[visibility="visible"]')).toHaveCount(5);
  const xs = await page.locator('.ht-cursor').evaluateAll(ls => ls.map(l => l.getAttribute('x1')));
  expect(new Set(xs).size, 'the same moment on every graph').toBe(1);
  await expect(card(page, 'Load per core')).toContainText('over 4 for 10% of it');
});

test('the range applies to every graph and is remembered', async ({ page }) => {
  const asked = await open(page);
  await page.getByRole('button', { name: 'Week' }).click();
  await expect.poll(() => asked).toContain('series 168');
  await expect(page.locator('.ht-card')).toHaveCount(5);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await expect(page.getByRole('button', { name: 'Week' })).toHaveAttribute('aria-pressed', 'true');
  const box = (await page.locator('#host-time').boundingBox())!;
  expect(box.x + box.width).toBeLessThanOrEqual(page.viewportSize()!.width + 1);
});

test('a steady fall in free space gives a date, a swing gives none', async ({ page }) => {
  await open(page, 9);
  await expect(page.locator('.metrics-todo')).toContainText('At that rate the disk is full in 9 hours');
});
test('no date is shown when the disk only swings', async ({ page }) => {
  await open(page, null);
  await expect(page.locator('.metrics-todo')).toContainText('The disk has 90 GB free');
  await expect(page.locator('.metrics-todo')).not.toContainText('the disk is full in');
});
