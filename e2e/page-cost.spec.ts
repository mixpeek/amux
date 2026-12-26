// What an open page costs (docs/perf/client-hillclimb-2026-12-26.md). Every tab
// read the whole fleet about every 2.3 s, all prefs twice and all schedules once
// at load, and built every worker's card behind whatever tab was showing.
import { test, expect } from './fixtures';

const row = (name: string, extra: object = {}) => ({ name, dir: '/tmp', status: 'idle', running: true, tags: [], ...extra });
const ready = (page: any) => page.waitForFunction(() => typeof (window as any).switchView === 'function' && (window as any)._sessReads?.full > 0);

test('a page on another tab loads no schedules and no full prefs, and draws worker cards only when Workers opens', async ({ page }) => {
  const asked: string[] = [];
  page.on('request', r => { const u = new URL(r.url()); if (r.method() === 'GET' && u.pathname.startsWith('/api/')) asked.push(u.pathname + u.search); });
  await page.route(u => u.pathname === '/api/sessions', r => r.request().method() === 'GET'
    ? r.fulfill({ json: [row('cost-a'), row('cost-b')], headers: { ETag: '"cost-1"' } }) : r.fallback());
  await page.goto('/#view=board');
  await ready(page);
  await page.waitForTimeout(1500);
  expect(asked.filter(u => u === '/api/schedules')).toEqual([]);
  expect(asked.filter(u => u === '/api/prefs')).toEqual([]);
  expect(await page.locator('#cards .card').count()).toBe(0);
  await page.evaluate(() => (window as any).switchView('sessions'));
  await expect(page.locator('#cards .card[data-session="cost-a"]')).toBeVisible();
  await expect(page.locator('#cards .card[data-session="cost-b"]')).toBeVisible();
});

test('a change to one worker arrives as a patch, and a patch for a list the page does not hold is never applied', async ({ page }) => {
  let answer: (asked: string | undefined) => { json: any; headers: Record<string, string> } =
    () => ({ json: [row('p-a', { desc: 'one' }), row('p-b'), row('p-c')], headers: { ETag: '"p-1"' } });
  const bases: (string | undefined)[] = [];
  await page.route(u => u.pathname === '/api/sessions', r => {
    if (r.request().method() !== 'GET') return r.fallback();
    const h = r.request().headers();
    expect(h['x-amux-delta']).toBe('1');
    bases.push(h['if-none-match']);
    const a = answer(h['if-none-match']);
    // The page also reads on its own (the live stream). An unchanged list is a 304 from the server;
    // WebKit cannot be given one here, so it gets a patch with nothing in it.
    if (h['if-none-match'] === a.headers.ETag) return r.fulfill({ json: { base: a.headers.ETag, order: null, rows: [] }, headers: { ETag: a.headers.ETag, 'X-Amux-Delta': '1' } });
    return r.fulfill({ json: a.json, headers: a.headers });
  });
  await page.goto('/#view=sessions');
  await ready(page);
  const names = () => page.evaluate(() => (0, eval)('sessions').map((s: any) => s.name + ':' + (s.desc || '')));
  const read = () => page.evaluate(() => (window as any).fetchSessions());
  await expect.poll(names).toEqual(['p-a:one', 'p-b:', 'p-c:']);

  // A page's own unconfirmed change to a row must not outlive the server's next word on the list.
  await page.evaluate(() => { (0, eval)('sessions')[1].desc = 'unconfirmed'; });
  answer = () => ({ json: { base: '"p-1"', order: ['p-c', 'p-a', 'p-b', 'p-d'], rows: [row('p-a', { desc: 'two' }), row('p-d')] },
    headers: { ETag: '"p-2"', 'X-Amux-Delta': '1' } });
  await read();
  await expect.poll(names).toEqual(['p-c:', 'p-a:two', 'p-b:', 'p-d:']);
  await expect(page.locator('#cards .card[data-session="p-d"]')).toBeVisible();

  // Removed by the order alone.
  answer = () => ({ json: { base: '"p-2"', order: ['p-a', 'p-b'], rows: [] }, headers: { ETag: '"p-3"', 'X-Amux-Delta': '1' } });
  await read();
  await expect.poll(names).toEqual(['p-a:two', 'p-b:']);

  // Built on a list this page never had: the whole list is read instead.
  bases.length = 0;
  answer = asked => asked && asked !== '"p-4"'
    ? { json: { base: '"someone-elses"', order: null, rows: [row('p-a', { desc: 'wrong' })] }, headers: { ETag: '"p-9"', 'X-Amux-Delta': '1' } }
    : { json: [row('p-a', { desc: 'whole' })], headers: { ETag: '"p-4"' } };
  await read();
  await expect.poll(names).toEqual(['p-a:whole']);
  expect(bases).toContain(undefined);
});

test('coming back to a page reads what changed on the board, not the board again', async ({ page }) => {
  await page.goto('/#view=board');
  await ready(page);
  // Settled: the stream is open and its own catch-up is over. Asked during that one, a
  // catch-up joins it and sends nothing new.
  await page.waitForFunction(() => (0, eval)('_liveSSE && _boardFullReadAt > 0'));
  await page.waitForTimeout(1500);
  await page.waitForFunction(() => (0, eval)('!_boardReadInFlight && !_boardCatchUpInFlight'));
  // A new server has no change yet, so its feed has no position to resume from.
  await page.evaluate(() => { (0, eval)('_cdcSeq = _cdcSeq || 1'); });
  const asked: string[] = [];
  page.on('request', r => { const u = new URL(r.url()); if (u.pathname.startsWith('/api/board')) asked.push(u.pathname + u.search); });
  await page.evaluate(() => (0, eval)('_boardCatchUp()'));
  expect(asked.some(u => u.startsWith('/api/board/changes?since_seq='))).toBe(true);
  const whole = () => asked.filter(u => u.startsWith('/api/board?archived=0') && !u.includes('ids='));
  expect(whole()).toEqual([]);
  // A card made offline is a placeholder until the whole list replaces it; the
  // feed alone put the real card beside it (golden_offline_queue_and_replay).
  await page.evaluate(() => { (0, eval)('boardItems').push({ id: 'abc123', placeholder: true, title: 'made offline', status: 'todo', tags: [] }); });
  await page.evaluate(() => (0, eval)('_boardCatchUp()'));
  expect(whole().length).toBeGreaterThan(0);
});

test('the Settings window reads no board and shows no dictation handle', async ({ page }) => {
  const asked: string[] = [];
  page.on('request', r => { const u = new URL(r.url()); if (u.pathname.startsWith('/api/board')) asked.push(u.pathname + u.search); });
  await page.goto('/?settings_window=1');
  await expect(page.locator('#settings-menu')).toBeVisible();
  await page.waitForTimeout(1500);
  expect(asked.filter(u => u.startsWith('/api/board?archived=0'))).toEqual([]);
  await expect(page.locator('.dict-dock')).toBeHidden();
});
