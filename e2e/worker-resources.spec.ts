// Per-worker resources in the Configurations tab, and what the Host page says about who waits
// for the CPU (owner, 2026-12-24: per-worker limits "configurable in an intuitive way", and
// full profiling of the host).
import { test, expect } from './fixtures';
import { answerPrompt, appDialog } from './app-dialogs';

const NAME = 'resource-worker';
const worker = { name: NAME, dir: '/tmp/', tags: ['team'], running: true, status: 'idle', provider: 'claude', flags: '', active_model: 'claude-opus-5-5' };
const share = (name: string, cores: number, wanted: number) => ({ name, cores, wanted_cores: wanted, waiting_percent: Math.round(100 * (1 - cores / wanted)),
  read_mb_s: 1, write_mb_s: 0.5, memory_mb: 3500, processes: 9 });

const UNREACHED = 'Not reaching this worker yet. It started before amux could give it its own share; restart it when it has a break.';
const priorityOf = (own: Record<string, string>) => ({ measured: true, n_considered: 1, priority: own.AMUX_WORKER_PRIORITY || 'low',
  priority_from: own.AMUX_WORKER_PRIORITY ? 'worker' : 'group team', priority_until: Number(own.AMUX_WORKER_PRIORITY_UNTIL) || null,
  priority_in_force: false, priority_in_force_why: UNREACHED,
  turns: own.AMUX_WORKER_PRIORITY === 'high' ? { slowed: false, slowed_now: false } : { slowed: true, slowed_now: false, only_while_high_works: true, step_s: 10, every_s: 900 } });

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
  await page.route('**/api/metrics/workers/priority?*', r => r.fulfill({ json: priorityOf(own) }));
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
  await expect(section).toContainText('Memory limit', { timeout: 20_000 });
  return { section, writes };
}

test('a worker\'s resources are read, set and reset in its Configurations tab', async ({ page }, info) => {
  const { section, writes } = await open(page);
  const row = (k: string) => section.locator('[data-worker-config="' + k + '"]');
  await expect(row('resource_now')).toContainText('Using 1.3 of the 2.8 cores it could use, 3.5 GB of memory');
  await expect(row('resource_priority')).toContainText('From group team.');
  await expect(row('resource_priority').getByRole('button', { name: 'Low', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(row('resource_priority').getByRole('button', { name: 'Reset' })).toHaveCount(0);
  await expect(row('resource_turns')).toContainText('Slowed while a starred worker works');
  await expect(row('resource_turns')).toContainText('Waits 10 s after each step.');
  await expect(row('resource_turns')).toContainText('every 15 min. Yours always go straight through.');

  await row('resource_priority').getByRole('button', { name: 'High', exact: true }).click();
  await expect(row('resource_turns')).toContainText('Full speed');
  await expect(row('resource_priority')).toContainText('Starred. Goes ahead of other workers, and shares the guaranteed part. Set for this worker. ' + UNREACHED);
  expect(writes.at(-1)).toEqual({ level: 'worker', name: NAME, capability: 'env', value: { AMUX_WORKER_PRIORITY: 'high', AMUX_WORKER_PRIORITY_UNTIL: null } });
  await row('resource_priority').getByRole('button', { name: 'End time' }).click();
  await page.locator('#wprio-until').selectOption({ label: '2 hours' });
  await appDialog(page).getByRole('button', { name: 'Save' }).click();
  await expect(row('resource_priority')).toContainText('High until ');
  const left = Number(writes.at(-1).value.AMUX_WORKER_PRIORITY_UNTIL) - Date.now() / 1000;
  expect(left).toBeGreaterThan(7000);
  expect(left).toBeLessThanOrEqual(7200);
  await row('resource_priority').getByRole('button', { name: 'Reset' }).click();
  await expect(row('resource_priority')).toContainText('From group team.');
  expect(writes.at(-1).value).toEqual({ AMUX_WORKER_PRIORITY: null, AMUX_WORKER_PRIORITY_UNTIL: null });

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

test('Metrics > Resources shows and sets each worker\'s priority', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const own: Record<string, string> = {};
  const writes: any[] = [];
  const usage = { cpu_pct: 10, n_procs: 4, n_threads: 0 };
  await page.route('**/api/metrics/workers?*', r => r.fulfill({ json: { measured: true, workers: [] } }));
  await page.route('**/api/metrics/workers/live', r => r.fulfill({ json: { measured: true, n_considered: 3, total_rss_mb: 6000, total_cpu_pct: 30, workers: [
    { session: 'big-worker', rss_kb: 4_000_000, ...usage, priority: 'normal', priority_from: null, priority_until: null, priority_in_force: false, priority_in_force_why: UNREACHED },
    { session: 'raised-worker', rss_kb: 1000, ...usage, priority: 'high', priority_from: 'worker', priority_until: null, priority_in_force: true, priority_in_force_why: null },
    { session: NAME, rss_kb: 2_000_000, ...usage, ...priorityOf(own) },
  ] } }));
  await page.route('**/api/metrics/workers/priority?*', r => r.fulfill({ json: priorityOf(own) }));
  await page.route('**/api/resources?*', r => r.fulfill({ json: { worker: { name: NAME, measured: true, cpu_percent: 1, rss_mb: 1, profile: { priority: 'low', from: {} } } } }));
  await page.route('**/api/scope', async r => {
    if (r.request().method() !== 'PUT') return r.fallback();
    const b = r.request().postDataJSON();
    writes.push(b);
    for (const [k, v] of Object.entries(b.value)) { if (v === null) delete own[k]; else own[k] = String(v); }
    return r.fulfill({ json: { ok: true } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._metricsSetMode === 'function');
  await page.evaluate(() => { const el = document.getElementById('resources-content')!; document.body.prepend(el); (window as any)._metricsSetMode('resources'); });
  const rows = page.locator('#resources-content [data-resource-worker]');
  await expect(rows.first()).toHaveAttribute('data-resource-worker', 'raised-worker');
  const row = page.locator('[data-resource-worker="' + NAME + '"]');
  await expect(row).toContainText('From group team');
  await expect(page.locator('[data-priority-unreached="' + NAME + '"]')).toContainText(UNREACHED);
  await expect(page.locator('[data-priority-unreached]')).toHaveCount(1);   // not for a normal worker, nor a reached one

  // Owner, 2026-12-26: "i wanna b able to click and open these workers". The name opens it.
  await expect(row.locator('.res-worker .res-open')).toHaveText(NAME);

  // On a phone the choice is in view without scrolling sideways, and big enough to tap.
  const button = row.locator('.res-priority button');
  const box = (await button.boundingBox())!;
  expect(box.x + box.width).toBeLessThanOrEqual(page.viewportSize()!.width);
  if (info.project.name !== 'desktop') expect(box.height).toBeGreaterThanOrEqual(43);

  await button.click();
  await page.locator('#wprio-level').selectOption('high');
  await appDialog(page).getByRole('button', { name: 'Save' }).click();
  await expect(row).toContainText('From worker');
  expect(writes.at(-1)).toEqual({ level: 'worker', name: NAME, capability: 'env', value: { AMUX_WORKER_PRIORITY: 'high', AMUX_WORKER_PRIORITY_UNTIL: null } });
  await row.locator('.res-priority button').click();
  await page.locator('#wprio-level').selectOption({ label: 'Same as its group or the global setting' });
  await appDialog(page).getByRole('button', { name: 'Save' }).click();
  await expect(row).toContainText('From group team');
  expect(writes.at(-1).value).toEqual({ AMUX_WORKER_PRIORITY: null, AMUX_WORKER_PRIORITY_UNTIL: null });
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
  // The third reading is missing the CPU: a gap, not a zero.
  const flat = (v: number) => [v, v, v, v];
  await page.route('**/api/metrics/host/series?*', r => r.fulfill({ json: { measured: true, n_considered: 4, since_h: 24, from: 1_000_000, to: 1_000_900, step_s: 300, ts: [0, 300, 600, 900].map(s => 1_000_000 + s),
    series: { cpu_busy_percent: [60, 61, null, 63], workers_cores: flat(6), workers_wanted_cores: flat(28), load_per_core: flat(5), mem_percent: flat(90) }, levels: {}, disk_forecast: { measured: false } } }));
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

// The table is drawn again when a reading arrives, and a box read in that moment is null.
async function boxOf(l: import('@playwright/test').Locator) {
  let box: { x: number; y: number; width: number; height: number } | null = null;
  await expect.poll(async () => (box = await l.boundingBox())).not.toBeNull();
  return box!;
}

test('Metrics > Workers: a row opens to its settings, a star and the share are set there, and Reset all clears every scope', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const own: Record<string, Record<string, string>> = { global: { AMUX_WORKER_PRIORITY: 'low' }, [NAME]: {}, other: { AMUX_WORKER_CPUS: '2' } };
  const writes: any[] = [];
  const starred = () => Object.keys(own).filter(w => own[w].AMUX_WORKER_PRIORITY === 'high');
  await page.route('**/api/metrics/workers?*', r => r.fulfill({ json: { measured: true, workers: [] } }));
  await page.route('**/api/metrics/workers/live', r => r.fulfill({ json: { measured: true, n_considered: 2, total_rss_mb: 1, total_cpu_pct: 1,
    workers: [NAME, 'other'].map(session => ({ session, rss_kb: 1000, cpu_pct: 1, n_procs: 1, n_threads: 0, priority: starred().includes(session) ? 'high' : 'low', priority_from: 'global', priority_until: null, priority_in_force: true })),
    star: { share_default: 60, share_percent: Number(own.global.AMUX_STAR_SHARE || 60), starred: starred(), cores: { supported: true, measured: true, n_considered: 9, moved: 0, waiting_cores: 0 }, tokens: { measured: true, starred_percent_24h: 8.3, tight: 0 },
      overrides: Object.entries(own).filter(([, v]) => Object.keys(v).length).map(([k, values]) => ({ level: k === 'global' ? 'global' : 'worker', name: k === 'global' ? '' : k, values })) } } }));
  await page.route('**/api/metrics/workers/priority?*', r => r.fulfill({ json: { priority: 'low', priority_from: 'global' } }));
  await page.route('**/api/resources?*', r => r.fulfill({ json: { worker: { name: NAME, measured: true, cpu_percent: 1, rss_mb: 1, profile: { priority: 'low', from: {}, cpus_in_force: 7 } } } }));
  await page.route('**/api/scope', async r => {
    if (r.request().method() !== 'PUT') return r.fallback();
    const b = r.request().postDataJSON();
    writes.push(b);
    const at = own[b.level === 'global' ? 'global' : b.name];
    for (const [k, v] of Object.entries(b.value)) { if (v === null) delete at[k]; else at[k] = String(v); }
    return r.fulfill({ json: { ok: true } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._metricsSetMode === 'function');
  await page.evaluate(() => { const el = document.getElementById('resources-content')!; document.body.prepend(el); (window as any)._metricsSetMode('resources'); });
  const view = page.locator('#resources-content');
  const width = page.viewportSize()!.width;

  // A name is read, not cut to its first letters or stacked one per line.
  const name = (await boxOf(view.getByRole('button', { name: NAME, exact: true })));
  expect(name.height).toBeLessThanOrEqual(66);
  expect(name.width).toBeGreaterThan(100);
  // Closed until asked for; open, it is the settings a worker's own page has.
  await expect(view.locator('[data-worker-detail]')).toHaveCount(0);
  await view.getByRole('button', { name: 'Settings of ' + NAME }).click();
  const detail = view.locator('[data-worker-detail="' + NAME + '"]');
  await expect(detail.locator('[data-worker-config="resource_cpus"]')).toContainText('7');
  const box = (await boxOf(detail.locator('[data-worker-resources]')));
  expect(box.x + box.width).toBeLessThanOrEqual(width + 1);
  await expect(view.locator('[data-resource-worker="' + NAME + '"] .res-open')).toHaveText(NAME);   // the name still opens the worker
  await view.getByRole('button', { name: 'Settings of ' + NAME }).click();
  await expect(view.locator('[data-worker-detail]')).toHaveCount(0);

  await expect(view.locator('.star-split')).toContainText('No worker is starred');
  await view.getByRole('button', { name: 'Star ' + NAME }).click();
  await expect(view.locator('.star-split')).toContainText(NAME + ' is starred. It used 8.3% of the tokens spent in the last day.');
  expect(writes.at(-1)).toEqual({ level: 'worker', name: NAME, capability: 'env', value: { AMUX_WORKER_PRIORITY: 'high', AMUX_WORKER_PRIORITY_UNTIL: null } });

  await view.locator('#star-share').fill('70');
  await view.locator('#star-share').press('Tab');
  await expect.poll(() => writes.at(-1)).toEqual({ level: 'global', name: '', capability: 'env', value: { AMUX_STAR_SHARE: '70' } });
  await expect(view.locator('#star-share')).toHaveValue('70');

  for (const b of await view.locator('.star-split .btn, .star-btn').all()) {
    const r = (await boxOf(b));
    expect(r.x + r.width).toBeLessThanOrEqual(width + 1);
    if (info.project.name !== 'desktop') expect(r.height).toBeGreaterThanOrEqual(43);
  }

  await view.getByRole('button', { name: 'Reset all' }).click();
  await expect(appDialog(page)).toContainText('on 2 workers and the settings for everyone');
  await expect(appDialog(page)).toContainText('goes back to 60%');
  await appDialog(page).getByRole('button', { name: 'Reset all' }).click();
  await expect(view.locator('.star-split')).toContainText('No worker is starred');
  expect(own).toEqual({ global: {}, [NAME]: {}, other: {} });
  await expect(view.locator('#star-share')).toHaveValue('60');
  await expect(view.getByRole('button', { name: 'Reset all' })).toBeDisabled();
});
