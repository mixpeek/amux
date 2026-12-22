import { test, expect, Page } from './fixtures';

// MSG-99658 (2026-10-28): tailspin-parity read idle for 16 minutes while
// `bash etl_rest2.sh` had been running for 1h02m. The worker card's badge now
// names the job and its age, and a watch loop alone does not count as a job.
const base = { running: true, pinned: false, dir: '/tmp/', provider: 'claude', tags: [], status: 'active', activity: 'background_shell', turn_state: 'completed' };
const workers = [
  { ...base, name: 'etl-lane', last_activity: 200, idle_reason: 'own_job_running',
    background_jobs: [{ pid: '102', label: 'etl_rest2.sh', elapsed_s: 3725, waiting: false },
                      { pid: '103', label: 'until grep -q done log; do sleep 15; done', elapsed_s: 900, waiting: true },
                      { pid: '104', label: 'cargo build', elapsed_s: 300, waiting: false }] },
  { ...base, name: 'plain-lane', last_activity: 100 },
];

async function prepare(page: Page) {
  await page.addInitScript(w => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_sessions_cache', JSON.stringify(w));
  }, workers);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: workers }));
  await page.goto('/');
  await expect(page.locator('#cards .card[data-session]')).toHaveCount(workers.length);
}

// The badge says what the worker waits on and for how long (owner, 2026-12-22:
// "for these statuses like background I dont think its accurate"). A script
// shows as its name; a raw command line (a label like "cd /Users/... && VAR=...
// python3 ...") never does, only "a job", and stays in the tooltip (owner,
// 2026-10-28: "these status names are wrong").
test('a background job shows what it waits on and its age, and the tooltip names every job', async ({ page }) => {
  await prepare(page);
  const badge = page.locator('#cards .card[data-session="etl-lane"] .status-badge.background');
  await expect(badge).toHaveText('waiting on etl_rest2 · 1h02m +1');
  await expect(badge).not.toHaveClass(/\blong\b/);
  const tip = await badge.getAttribute('title');
  expect(tip).toContain('etl_rest2.sh (1h02m)');
  expect(tip).toContain('cargo build (5m)');
  expect(tip).not.toContain('until grep');
  // A lane whose row carries no job list still says it waits.
  await expect(page.locator('#cards .card[data-session="plain-lane"] .status-badge.background')).toHaveText('waiting on a job');
});

// On 2026-12-22 eight of eleven such lanes sat on a land or a watch loop for 3
// to 7 hours and read exactly like a five-minute build. Past two hours the
// badge turns amber and says to check it; a command line still never shows.
test('a job running for hours is flagged as possibly stuck', async ({ page }) => {
  const rows = [
    { ...base, name: 'old-land', last_activity: 20, background_jobs: [{ pid: '301', label: 'cd $W && amux land --detach', elapsed_s: 6 * 3600 + 18 * 60, waiting: false }] },
    { ...base, name: 'raw-cmd', last_activity: 10, background_jobs: [{ pid: '302', label: 'export for i in $(seq 1 45); do kubectl get x; done', elapsed_s: 240, waiting: false }] },
  ];
  await page.addInitScript(w => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_sessions_cache', JSON.stringify(w));
  }, rows);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: rows }));
  await page.goto('/');
  const card = (n: string) => page.locator(`#cards .card[data-session="${n}"]`);
  const old = card('old-land').locator('.status-badge.background');
  await expect(old).toHaveText('waiting on a land · 6h18m');
  await expect(old).toHaveClass(/\blong\b/);
  expect(await old.getAttribute('title')).toContain('check it is not stuck');
  await expect(card('raw-cmd').locator('.status-badge.background')).toHaveText('waiting on a job · 4m');
});

// Owner, 2026-12-15: a card read "idle" and "waiting" while the same worker's
// view listed its background jobs running, beside an inferred status. A row
// the server left idle, waiting or unattributed shows the job instead, an
// owner question still shows as one, and a guessed status says so.
test('a worker whose own job runs is not shown idle, and an inferred status is labelled', async ({ page }) => {
  const job = [{ pid: '201', label: 'amux land', elapsed_s: 600, waiting: false }];
  const rows = [
    { ...base, name: 'idle-with-job', status: 'idle', activity: 'none', background_jobs: job, last_activity: 50 },
    { ...base, name: 'waiting-with-job', status: 'waiting', activity: 'waiting_for_input', background_jobs: job, last_activity: 40 },
    { ...base, name: 'unattributed-with-job', status: 'unattributed', activity: 'working', background_jobs: job,
      runtime_board: { runtime_status: 'idle', verdict: 'active-without-card' }, last_activity: 30 },
    { ...base, name: 'asks-owner-with-job', status: 'waiting', waiting_reason: 'owner', background_jobs: job, last_activity: 20 },
    { ...base, name: 'idle-watch-only', status: 'idle', activity: 'none',
      background_jobs: [{ pid: '202', label: 'until test -f x; do sleep 5; done', elapsed_s: 60, waiting: true }], last_activity: 10 },
    { ...base, name: 'guessed', status: 'idle', activity: 'none', status_authority: 'inferred', background_jobs: [], last_activity: 5 },
    { ...base, name: 'reported', status: 'idle', activity: 'none', status_authority: 'authoritative', background_jobs: [], last_activity: 4 },
  ];
  await page.addInitScript(w => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_sessions_cache', JSON.stringify(w));
  }, rows);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: rows }));
  await page.goto('/');
  await expect(page.locator('#cards .card[data-session]')).toHaveCount(rows.length);
  const card = (n: string) => page.locator(`#cards .card[data-session="${n}"]`);
  for (const n of ['idle-with-job', 'waiting-with-job', 'unattributed-with-job']) {
    await expect(card(n).locator('.status-badge.background'), n).toHaveText('waiting on a land · 10m');
    await expect(card(n).locator('.status-badge.idle'), n).toHaveCount(0);
  }
  await expect(card('asks-owner-with-job').locator('.status-badge.background')).toHaveCount(0);
  await expect(card('idle-watch-only').locator('.status-badge.background'), 'a watch loop is not a job').toHaveCount(0);
  await expect(card('guessed').locator('.status-badge.status-inferred')).toHaveText('inferred');
  await expect(card('reported').locator('.status-badge.status-inferred')).toHaveCount(0);
});

// Owner, 2026-12-22: backend's header read "Working · agents · Ca", three pills
// for one state with the last one cut off. Working with live subagents is one
// pill; board bookkeeping is not a pill at all.
test('a working lane with subagents shows one pill', async ({ page }) => {
  const rows = [{ ...base, name: 'delegating', activity: 'subagents', turn_state: 'running', agents_working: true, last_activity: 10 }];
  await page.addInitScript(w => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_sessions_cache', JSON.stringify(w));
  }, rows);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: rows }));
  await page.goto('/');
  const card = page.locator('#cards .card[data-session="delegating"]');
  await expect(card.locator('.status-badge.active')).toHaveCount(1);
  await expect(card.locator('.status-badge.active')).toHaveText('working · agents');
  await expect(card.locator('.status-badge', { hasText: 'cardless' })).toHaveCount(0);
});
