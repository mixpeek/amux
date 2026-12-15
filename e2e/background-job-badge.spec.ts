import { test, expect, Page } from './fixtures';

// MSG-99658 (2026-10-28): tubescience-parity read idle for 16 minutes while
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

// The badge is a status name with the job's age; the job's command line
// (a label like "cd /Users/... && VAR=... python3 ...") is only in the tooltip
// (Ethan, 2026-10-28: "these status names are wrong").
test('a background job shows as a status with its age, and the tooltip names the job', async ({ page }) => {
  await prepare(page);
  const badge = page.locator('#cards .card[data-session="etl-lane"] .status-badge.background');
  await expect(badge).toHaveText('background job 1h02m +1');
  await expect(badge).not.toContainText('etl_rest2');
  const tip = await badge.getAttribute('title');
  expect(tip).toContain('etl_rest2.sh (1h02m)');
  expect(tip).toContain('cargo build (5m)');
  expect(tip).not.toContain('until grep');
  // A lane whose row carries no job list keeps the old wording.
  await expect(page.locator('#cards .card[data-session="plain-lane"] .status-badge.background')).toHaveText('background job');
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
    await expect(card(n).locator('.status-badge.background'), n).toHaveText('background job 10m');
    await expect(card(n).locator('.status-badge.idle'), n).toHaveCount(0);
  }
  await expect(card('asks-owner-with-job').locator('.status-badge.background')).toHaveCount(0);
  await expect(card('idle-watch-only').locator('.status-badge.background'), 'a watch loop is not a job').toHaveCount(0);
  await expect(card('guessed').locator('.status-badge.status-inferred')).toHaveText('inferred');
  await expect(card('reported').locator('.status-badge.status-inferred')).toHaveCount(0);
});
