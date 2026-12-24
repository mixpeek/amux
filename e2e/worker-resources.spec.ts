// Per-worker resources in the Configurations tab, and what the Host page says about who waits
// for the CPU (owner, 2026-12-24: per-worker limits "configurable in an intuitive way", and
// full profiling of the host).
import { test, expect } from './fixtures';
import { answerPrompt, appDialog } from './app-dialogs';

const NAME = 'resource-worker';
const worker = { name: NAME, dir: '/tmp/', tags: ['team'], running: true, status: 'idle', provider: 'claude', flags: '', active_model: 'claude-opus-5-5' };
const share = (name: string, cores: number, wanted: number) => ({ name, cores, wanted_cores: wanted, waiting_percent: Math.round(100 * (1 - cores / wanted)),
  read_mb_s: 1, write_mb_s: 0.5, memory_mb: 3500, processes: 9 });

async function open(page: import('@playwright/test').Page) {
  const own: Record<string, string> = {};
  const writes: any[] = [];
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route('**/api/sessions', r => r.fulfill({ json: [worker] }));
  await page.route('**/api/resources?*', r => r.fulfill({ json: { worker: { name: NAME, measured: true, cpu_percent: 130, rss_mb: 3400, waited: share(NAME, 1.3, 2.8),
    profile: {
      priority: own.AMUX_WORKER_PRIORITY || 'low', cpus_in_force: Number(own.AMUX_WORKER_CPUS || 7), mem_limit_gb: own.AMUX_WORKER_MEM_LIMIT_GB ? Number(own.AMUX_WORKER_MEM_LIMIT_GB) : null,
      own_group: own.AMUX_WORKER_OWN_GROUP !== '0', own_group_supported: true,
      from: { priority: own.AMUX_WORKER_PRIORITY ? 'worker' : 'group team', cpus: own.AMUX_WORKER_CPUS ? 'worker' : null, mem_limit_gb: own.AMUX_WORKER_MEM_LIMIT_GB ? 'worker' : null, own_group: null },
    } } } }));
  await page.route('**/api/scope', async r => {
    if (r.request().method() !== 'PUT') return r.fallback();
    const b = r.request().postDataJSON();
    writes.push(b);
    for (const [k, v] of Object.entries(b.value)) { if (v === null) delete own[k]; else own[k] = String(v); }
    return r.fulfill({ json: { ok: true } });
  });
  await page.goto('/#peek=' + NAME);
  await expect(page.locator('#peek-overlay')).toBeVisible();
  await page.evaluate(() => (window as any).setPeekTab('scope'));
  const section = page.locator('#peek-scope-body [data-config-section="resources"]');
  await expect(section).toContainText('CPU priority', { timeout: 20_000 });
  return { section, writes };
}

test('a worker\'s resources are read, set and reset in its Configurations tab', async ({ page }, info) => {
  const { section, writes } = await open(page);
  const row = (k: string) => section.locator('[data-worker-config="' + k + '"]');
  await expect(row('resource_now')).toContainText('Using 1.3 of the 2.8 cores it could use, 3.5 GB of memory');
  await expect(row('resource_priority')).toContainText('From group team.');
  await expect(row('resource_priority').getByRole('button', { name: 'Low', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(row('resource_priority').getByRole('button', { name: 'Reset' })).toHaveCount(0);

  await row('resource_priority').getByRole('button', { name: 'High', exact: true }).click();
  await expect(row('resource_priority')).toContainText('Goes ahead of other workers. Set for this worker.');
  expect(writes.at(-1)).toEqual({ level: 'worker', name: NAME, capability: 'env', value: { AMUX_WORKER_PRIORITY: 'high' } });
  await row('resource_priority').getByRole('button', { name: 'Reset' }).click();
  await expect(row('resource_priority')).toContainText('From group team.');
  expect(writes.at(-1).value).toEqual({ AMUX_WORKER_PRIORITY: null });

  await expect(row('resource_memory')).toContainText('No limit');
  await row('resource_memory').getByRole('button', { name: 'Edit' }).click();
  await answerPrompt(page, '12');
  await expect(row('resource_memory')).toContainText('12 GB');
  expect(writes.at(-1).value).toEqual({ AMUX_WORKER_MEM_LIMIT_GB: '12' });
  // Opened again, it holds the value in force, so OK changes nothing.
  await row('resource_memory').getByRole('button', { name: 'Edit' }).click();
  await expect(page.locator('#modal-prompt-input')).toHaveValue('12');
  await answerPrompt(page, null);
  await expect(appDialog(page)).toHaveCount(0);

  await row('resource_group').getByRole('switch').click();
  await expect(row('resource_group').getByRole('switch')).toHaveAttribute('aria-checked', 'false');
  expect(writes.at(-1).value).toEqual({ AMUX_WORKER_OWN_GROUP: '0' });

  // Nothing runs off a phone's screen, and every control there is big enough to tap.
  const width = page.viewportSize()!.width;
  for (const b of await section.locator('button').all()) {
    const r = (await b.boundingBox())!;
    expect(r.x + r.width).toBeLessThanOrEqual(width + 1);
    if (info.project.name !== 'desktop') expect(r.height).toBeGreaterThanOrEqual(43);
  }
});

test('the Host page says who waits for the CPU, and draws the day', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const held = '60 workers sharing one group got 6.2 of the 27.8 cores it could use while 25% of the CPU was idle';
  let squeezed: string | null = held;
  await page.route('**/api/metrics/host', r => r.fulfill({ json: { measured: true, host: 'mac', cpu: { count: 28, load_avg: [168, 160, 142], load_per_core: 5.7 }, memory: {}, swap: {}, disk: {}, process_counts: {}, verdicts: { cpu: 'critical' } } }));
  await page.route('**/api/metrics/host/pressure', r => r.fulfill({ json: { measured: true, level: 'critical', reasons: ['load 5.71/core over 5 min'], readings: { load5: 160, ncpu: 28 },
    process_starts: { per_s: 298 }, profile: { measured: true, cpu: { busy_percent: 75.3, system_percent: 26.7, idle_percent: 24.7, performance_busy_percent: 69.2, efficiency_busy_percent: 90.7, cores: 28 },
      groups: [share('60 workers sharing one group', 6.2, 27.8)], workers: [share('busy-lane', 3, 6.7), share('idle-lane', 0, 0.01)], short_lived_cores: 12, squeezed,
      io: { disk_ops_s: 10877, disk_mb_s: 150, net_in_mb_s: 0.2, net_out_mb_s: 0.3, top_disk: [] }, database: { size_mb: 25217, wal_mb: 913 } } } }));
  await page.route('**/api/metrics/host/history?*', r => r.fulfill({ json: { measured: true, samples: [3, 2, 1, 0].map(i => ({ ts: 1_000_000 + 300 * i, load_per_core: i, mem_percent: 90,
    rates: i === 1 ? {} : { cpu_busy_percent: 60 + i, workers_cores: 6, workers_wanted_cores: 28 } })) } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._hostLoad === 'function');
  await page.evaluate(() => { const el = document.getElementById('host-content')!; document.body.appendChild(el); el.style.display = ''; (window as any)._hostLoad(); });
  const host = page.locator('#host-content');
  await expect(host.locator('[data-host-squeezed]')).toContainText(held);
  await expect(host).toContainText('fast cores 69% \u00b7 slow cores 91%');
  await expect(host).toContainText('write log file 913 MB');
  await expect(host.locator('tr', { hasText: 'busy-lane' })).toContainText('6.7');
  await expect(host).not.toContainText('idle-lane');
  // The missing reading breaks the line in two; the count of moves says so.
  const path = await host.locator('[data-host-spark="CPU in use"] path').getAttribute('d');
  expect(path!.match(/M/g)).toHaveLength(2);
  await expect(host.locator('[data-host-spark="Cores workers got"] path')).toHaveCount(2);
  squeezed = null;
  await page.evaluate(() => (window as any)._hostLoad());
  await expect(host.locator('[data-host-squeezed]')).toHaveCount(0);
});
