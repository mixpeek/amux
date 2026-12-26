// Metrics is four tabs in one page (owner, 2026-12-25: "let me switch between
// them easily without them changing ... put the disk free inventory analyzer
// thing at the top of the disk thing so I can drill in understand delete, see
// patterns"). The reclaim API is stubbed: a real one would walk, and could
// move, the developer's own home directory.
import { test, expect, allowUnusedRoute, Page } from './fixtures';
import { answerConfirm, appDialog } from './app-dialogs';

test.use({ serviceWorkers: 'block' });

const GB = 1024 ** 3, HOME = '/Users/x', now = Math.floor(Date.now() / 1000);
const row = (path: string, gb: number, prev: number | null, more = {}) => ({ path, bytes: gb * GB, prev_bytes: prev == null ? null : prev * GB, file_count: 9, kind: 'other', guard: null, ...more });
const TREES: Record<string, any> = {
  '': { root: row(HOME, 300, 200), children: [row(HOME + '/Dev', 200, 90, { kind: 'build', guard: 'top-level home directory (~/Dev)' }), row(HOME + '/.cache', 80, 90)], gone: 1, gone_bytes: 5 * GB },
  [HOME + '/Dev']: { root: row(HOME + '/Dev', 200, 90), children: [row(HOME + '/Dev/app', 150, 60), row(HOME + '/Dev/old', 40, 30)] },
  // Below what the scan keeps.
  [HOME + '/Dev/app']: { root: row(HOME + '/Dev/app', 150, 60), children: [] },
};
const scanRow = (id: string, status: string, more = {}) => ({ id, status, roots: [HOME, '/private/tmp'], started_at: now - 9 * 86400, finished_at: now - 7 * 86400,
  snapshot_count: 0, df_free: 300 * GB, df_total: 1800 * GB, bytes_seen: 300 * GB, dirs_walked: 5, files_walked: 5, error: null, ...more });
const findings = [{ category: 'build', bytes: 60 * GB, file_count: 9, path: HOME + '/Dev/app/target', detail: 'target', regenerable: true }];
const volume = { measured: true, df_free: 90 * GB, df_total: 1800 * GB, staged_bytes: 0, staged_batches: 0 };

/** The state of 2026-12-25: the newest scan was cut off, an older one has the map. */
async function stub(page: Page, opts: { holdOwnership?: Promise<void> } = {}) {
  const calls: string[] = [];
  const skipped = { measured: false, n_considered: 0, why_unmeasured: 'skipped by ownership=0' };
  await page.route('**/api/tiering', r => r.fulfill({ json: { measured: false, why_unmeasured: 'fixture' } }));
  await page.route('**/api/reclaim/**', async r => {
    const req = r.request(), u = new URL(req.url()), p = u.pathname.replace('/api/reclaim', '');
    calls.push(req.method() + ' ' + p + (u.searchParams.get('path') || ''));
    if (req.method() === 'POST' && p === '/quarantine') { calls.push('BODY ' + req.postData()); return r.fulfill({ json: { ok: true, batch_id: 'B1', moved: 1, bytes: 70 * GB, refused: [] } }); }
    if (req.method() !== 'GET') return r.fulfill({ status: 409, json: { error: 'this fixture permits reads only' } });
    const map_scan = { id: 'FULL', started_at: now - 9 * 86400, finished_at: now - 7 * 86400 };
    const quick = u.searchParams.get('ownership') === '0';
    if (p === '/scan/latest') return r.fulfill({ json: { scan: scanRow('CUT', 'interrupted', { started_at: now - 3600, error: 'server restarted mid-scan' }), findings: [], totals: [], skipped: [], ownership: skipped, volume_now: volume, map_scan } });
    if (p === '/scan/FULL') {
      if (!quick) await opts.holdOwnership;
      return r.fulfill({ json: { scan: scanRow('FULL', 'interrupted'), findings, totals: [], skipped: [], ownership: quick ? skipped : { measured: true, n_considered: 1 }, volume_now: volume, map_scan } });
    }
    if (p === '/tree/latest') return r.fulfill({ json: { scan_id: 'FULL', compared_with: { id: 'OLD', finished_at: now - 30 * 86400 }, ...(TREES[u.searchParams.get('path') || ''] || { root: null, children: [] }) } });
    if (p === '/growth/latest') return r.fulfill({ json: { measured: true, n_considered: 4, compared_with: { id: 'OLD', finished_at: now - 30 * 86400 }, grew: [{ path: HOME + '/Dev/app', bytes: 150 * GB, prev_bytes: 60 * GB, grew: 90 * GB, guard: null }] } });
    if (p === '/folder') return r.fulfill({ json: { measured: true, n_considered: 2, complete: true, unmeasured: 0, at: now, path: u.searchParams.get('path'), root: { bytes: 150 * GB, file_count: 9 }, more: 0, stepped_over: [],
      children: [{ path: HOME + '/Dev/app/data', dir: true, measured: true, bytes: 70 * GB, file_count: 3, mtime: now - 86400, kind: 'data', guard: null }, { path: HOME + '/Dev/app/notes.md', dir: false, measured: true, bytes: GB, file_count: 1, mtime: now, kind: 'doc', guard: null }] } });
    if (p === '/quarantine') return r.fulfill({ json: { batches: [], items: [], volume_now: volume } });
    throw new Error('Unexpected reclaim GET: ' + p);
  });
  for (const re of ['**/api/tiering', '**/api/reclaim/**']) allowUnusedRoute(page, re);
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  return calls;
}
const openAt = async (page: Page, hash: string) => { await page.goto('/#view=' + hash, { waitUntil: 'domcontentloaded' }); await expect(page.locator('.metrics-modebar')).toBeVisible(); };

test('the four tabs share one row that stays put, and each keeps its place', async ({ page }) => {
  await stub(page);
  await openAt(page, 'metrics');
  const bar = page.locator('.metrics-modebar'), ids = ['host', 'resources', 'velocity', 'disk'];
  await expect(bar.getByRole('tab')).toHaveText(['Computer', 'Workers', 'Usage', 'Disk']);
  const first = (await bar.boundingBox())!;
  for (const id of [...ids, ...ids.slice().reverse()]) {
    await page.locator('#metricsmode-' + id).click();
    await expect(page.locator('#metricsmode-' + id)).toHaveAttribute('aria-selected', 'true');
    // Exactly one pane, under the same row, at the same width.
    await expect(page.locator('.metrics-pane:visible')).toHaveCount(1);
    await expect(page.locator('#metrics-pane-' + id)).toBeVisible();
    const b = (await bar.boundingBox())!, pane = (await page.locator('#metrics-pane-' + id).boundingBox())!;
    expect([b.x, b.y, b.width, b.height].map(Math.round), id + ' moved the tabs').toEqual([first.x, first.y, first.width, first.height].map(Math.round));
    expect(Math.round(pane.width)).toBe(Math.round(first.width));
  }
  // A tab left scrolled is where it was left.
  await page.locator('#metricsmode-disk').click();
  await expect(page.locator('#dsk-actions')).toContainText('Safe cleanup');
  const pane = page.locator('#metrics-pane-disk');
  await pane.evaluate(el => { el.scrollTop = 300; });
  const at = await pane.evaluate(el => el.scrollTop);
  expect(at).toBeGreaterThan(100);
  await page.locator('#metricsmode-host').click();
  await expect(page).toHaveURL(/view=metrics/);
  await page.locator('#metricsmode-disk').click();
  await expect(page).toHaveURL(/view=disk/);
  expect(await pane.evaluate(el => el.scrollTop)).toBe(at);
});

test('a map that did not load says so and retries, apart from a scan with no map (vision review of b6d22ffe A5)', async ({ page }) => {
  await stub(page);
  let fail = true, beacons: string[] = [];
  await page.route('**/api/reclaim/tree/**', r => fail ? r.fulfill({ status: 500, json: { error: 'down' } }) : r.fallback());
  await page.route('**/api/client-debug', r => { const b = r.request().postData() || ''; if (b.includes('disk-map')) beacons.push(b); return r.fulfill({ json: { ok: true } }); });
  await openAt(page, 'disk');
  const c = page.locator('#reclaim-content');
  await expect(c.locator('[data-disk-map="failed"]')).toContainText('The map did not load');
  await expect(c).not.toContainText('This scan has no map');
  await expect.poll(() => beacons.join()).toContain('disk_map_not_loaded');
  fail = false;
  await c.locator('[data-disk-map="failed"] button').click();
  await expect(c.locator('.reclaim-map .tm-cell')).toHaveCount(2);
});

test('Disk opens on the map of the last complete scan, before the slow safety check answers', async ({ page }, info) => {
  let release = () => {};
  await stub(page, { holdOwnership: new Promise<void>(r => { release = r; }) });
  await openAt(page, 'disk');
  const c = page.locator('#reclaim-content');
  // A newer scan was cut off: the page says so and still has a map.
  await expect(c.locator('#dsk-notes')).toContainText('did not finish. This is the one from');
  await expect(c.locator('#dsk-notes')).not.toContainText('partial');
  await expect(c.locator('.reclaim-map .tm-cell')).toHaveCount(2);
  const vp = page.viewportSize()!, map = (await c.locator('.reclaim-map').boundingBox())!;
  expect(map.y + 100, 'the map starts in the first screen').toBeLessThanOrEqual(vp.height);
  const order = await page.evaluate(() => ['.reclaim-map', '.reclaim-recs', '#dsk-actions', '#dsk-findings'].map(s => document.querySelector(s)!.compareDocumentPosition(document.querySelector('.reclaim-map')!) & 2));
  expect(order.slice(1).every(Boolean), 'the map comes first').toBe(true);
  // Nothing is offered as safe until the check has run.
  await expect(c.locator('.reclaim-rec input').first()).toBeDisabled();
  await expect(c.locator('#reclaim-clean-safe')).toBeDisabled();
  release();
  await expect(c.locator('.reclaim-rec input').first()).toBeEnabled();
  await expect(c.locator('#reclaim-clean-safe')).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
  const shot = info.outputPath('disk.png');
  await page.screenshot({ path: shot });
  await info.attach('disk', { path: shot, contentType: 'image/png' });
});

test('drill in, see what changed, go Back, and remove what you ticked', async ({ page }) => {
  const calls = await stub(page);
  await openAt(page, 'disk');
  const c = page.locator('#reclaim-content'), line = (p: string) => c.locator(`.dsk-row[data-path="${p}"]`);
  await expect(line(HOME + '/Dev')).toContainText('+110 GB');
  await expect(line(HOME + '/.cache')).toContainText('−10 GB');
  await expect(line(HOME + '/Dev').locator('input')).toBeDisabled();   // a top-level home folder
  await expect(c.locator('.reclaim-split-main')).toContainText('1 folder (5.00 GB) went away since the scan');

  await line(HOME + '/Dev').locator('.dsk-name').click();
  await expect(line(HOME + '/Dev/app')).toBeVisible();
  await expect(page).toHaveURL(/at=.*Dev/);
  // Deeper than the scan kept: measured now, files included.
  await line(HOME + '/Dev/app').locator('.dsk-name').click();
  await expect(line(HOME + '/Dev/app/data')).toContainText('70 GB');
  await expect(line(HOME + '/Dev/app/notes.md')).toBeVisible();
  expect(calls).toContain('GET /folder' + HOME + '/Dev/app');
  // A place is recorded once it settles (_navSoon), and the address says when.
  await expect(page).toHaveURL(/at=.*Dev%2Fapp/);
  await page.goBack();
  await expect(line(HOME + '/Dev/old')).toBeVisible();

  // What grew names the cause, and opens it.
  await c.getByRole('button', { name: 'What grew' }).click();
  await expect(line(HOME + '/Dev/app')).toContainText('+90 GB');
  await expect(c.locator('.dsk-asof')).toContainText('Another 210 GB has filled up since then');
  await line(HOME + '/Dev/app').locator('.dsk-name').click();
  const tick = line(HOME + '/Dev/app/data').locator('input');
  await tick.check();
  const bar = page.locator('#dsk-bar .reclaim-actionbar');
  await expect(bar).toContainText('1 selected · about 70');
  await expect(bar).toBeInViewport();
  // A redraw keeps the tick.
  await page.evaluate(() => (window as any)._reclaimRender());
  await expect(tick).toBeChecked();
  await bar.getByRole('button', { name: 'Move to quarantine…' }).click();
  await expect(appDialog(page)).toContainText('Nothing is deleted yet');
  expect(calls.some(x => x.startsWith('POST'))).toBe(false);
  await answerConfirm(page, true, 'Move to quarantine');
  await expect(appDialog(page)).toContainText('still uses the disk');
  await answerConfirm(page, false);
  expect(JSON.parse(calls.find(x => x.startsWith('BODY'))!.slice(5)).paths).toEqual([HOME + '/Dev/app/data']);
  expect(calls.some(x => x.startsWith('DELETE'))).toBe(false);
  await expect(page.locator('#dsk-bar .reclaim-actionbar')).toHaveCount(0);
});

test('a reload lands on the same folder', async ({ page }) => {
  await stub(page);
  await openAt(page, 'disk&at=' + encodeURIComponent(HOME + '/Dev'));
  await expect(page.locator(`.dsk-row[data-path="${HOME}/Dev/old"]`)).toBeVisible();
});
