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
  // A CDN script that hangs holds the tab restore back; past 4s the page draws the Workers list
  // it is still showing, which is right and not what this test is about.
  await page.route(u => u.hostname !== new URL(test.info().project.use.baseURL!).hostname, r => r.abort());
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
  // A card made elsewhere is announced to this window too, and is not a reason to read the board.
  const headers = await page.evaluate(() => ({ Authorization: 'Bearer ' + (window as any)._AMUX_AUTH_TOKEN }));
  const made = await page.request.post('/api/board', { headers, data: { title: 'Settings window reads no board ' + Date.now(), status: 'todo' } });
  expect(made.ok()).toBe(true);
  await page.waitForTimeout(2500);
  expect(asked.filter(u => u.startsWith('/api/board?archived=0'))).toEqual([]);
  await expect(page.locator('.dict-dock')).toBeHidden();
});

test('worker cards under an open terminal are left alone, then drawn as it closes', async ({ page }) => {
  let desc = 'one', tag = 1;
  await page.route(u => u.pathname === '/api/sessions', r => r.request().method() === 'GET'
    ? r.fulfill({ json: [row('cov-a', { desc }), row('cov-b')], headers: { ETag: `"cov-${tag}"` } }) : r.fallback());
  await page.goto('/#view=sessions');
  await ready(page);
  const card = page.locator('#cards .card[data-session="cov-a"]');
  await expect(card).toBeVisible();
  await page.evaluate(() => (window as any).openPeek('cov-b'));
  await expect(page.locator('#peek-overlay')).toBeVisible();
  const before = await card.evaluate(el => { (el as any)._same = true; return el.textContent; });
  desc = 'two words'; tag++;
  await page.evaluate(() => (window as any).fetchSessions());
  await expect.poll(() => page.evaluate(() => (0, eval)('sessions').find((s: any) => s.name === 'cov-a').desc)).toBe('two words');
  expect(await page.evaluate(() => (0, eval)('_cardsStale'))).toBe(true);
  expect(await card.evaluate(el => [(el as any)._same, el.textContent])).toEqual([true, before]);
  await page.evaluate(() => (window as any).closePeek());
  expect(await page.evaluate(() => (0, eval)('_cardsStale'))).toBe(false);
  await expect(card).toBeVisible();
});

test('a page reports what it cost the device, in counts and times only', async ({ page }) => {
  test.setTimeout(90_000);   // it stays in front for 20s before a page has anything to report
  const sent: any[] = [];
  await page.route('**/api/client-debug', r => { const b = r.request().postDataJSON(); if (b.kind === 'page-vitals') sent.push(b); return r.fulfill({ json: {} }); });
  await page.goto('/#view=sessions');
  await ready(page);
  await page.waitForTimeout(22000);
  // A real stall: the page's one thread held for 1.6 s, so a 1 s timer is at least 0.6 s late.
  await page.evaluate(() => { const t = performance.now(); while (performance.now() - t < 1600); });
  await page.waitForTimeout(1500);
  await page.evaluate(() => {
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  await expect.poll(() => sent.length).toBe(1);
  const v = sent[0];
  // Where the first worker list's time went, so a slow launch names its cause.
  for (const k of ['boot_list_ask_ms', 'boot_list_wait_ms', 'boot_list_body_ms', 'boot_kb']) expect(v[k], k).toBeGreaterThanOrEqual(0);
  expect(v.boot_reads).toBeGreaterThan(0);
  expect(v).toMatchObject({ verdict: 'page_vitals', why: 'hidden', measured: true, view: 'sessions', terminal: 0 });
  expect(v.front_s).toBeGreaterThanOrEqual(20);
  expect(v.requests).toBeGreaterThan(5);
  expect(v.nodes).toBeGreaterThan(500);
  expect(v.stall_max_ms).toBeGreaterThan(500);
  expect(v.boot_list_ms).toBeGreaterThan(0);
  expect(Object.values(v).some(x => typeof x === 'string' && x.includes('/'))).toBe(false);
});
