// Screens whose data nothing announces keep themselves current while they are open
// (docs/design/live-views.md, "Data with no change signal"): the page asks again with
// the tag of what it holds and redraws only when something is new.
import { test, expect, Page } from './fixtures';

const ev = (page: Page, code: string): Promise<any> => page.evaluate(c => (0, eval)(c), code);
const boot = async (page: Page) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._liveTick === 'function' && (window as any)._AMUX_AUTH_TOKEN !== undefined);
};
// The gap has passed. The page's own clock and rule decide the rest.
const due = (page: Page, view: string) => ev(page, `_pacer.state('${view}').at = 0`);
const json = (path: string) => new RegExp(path.replace(/[/?]/g, '\\$&') + '(\\?|$)');

test('a file added to the open folder shows by itself, and the list never blinks', async ({ page }, info) => {
  const tag = info.project.name + '-' + Math.random().toString(36).slice(2, 8);
  await boot(page);
  await ev(page, `switchView('scratchpad')`);
  await page.waitForFunction(() => (0, eval)('_spPath'));
  const dir = (await ev(page, `_spPath`)) + '/live-' + tag;
  const put = (name: string) => page.request.put('/api/file', { data: { path: `${dir}/${name}`, content: 'x' }, headers: { Authorization: 'Bearer ' + tokens } });
  const tokens = await ev(page, `_AMUX_AUTH_TOKEN`);
  expect((await put('first.md')).ok()).toBe(true);
  await ev(page, `switchView('files')`); await ev(page, `loadFiles(${JSON.stringify(dir)})`);
  await expect(page.locator('#files-body')).toContainText('first.md');
  await page.evaluate(() => { (window as any).__blinks = 0; new MutationObserver(() => { if (/Loading/.test(document.getElementById('files-body')!.textContent || '')) (window as any).__blinks++; }).observe(document.getElementById('files-body')!, { childList: true, subtree: true }); });
  expect((await put('second.md')).ok()).toBe(true);
  // A slow machine is asked less often, so this does not wait for the page's own gap.
  await expect(async () => { await due(page, 'files'); await expect(page.locator('#files-body')).toContainText('second.md', { timeout: 5000 }); }).toPass({ timeout: 25000 });
  expect(await page.evaluate(() => (window as any).__blinks)).toBe(0);
});

test('metrics move while the tab is open, a hidden tab asks nothing, and the same answer is not redrawn', async ({ page }) => {
  let cpu = 110, asked = 0;
  await page.route(json('/api/metrics/workers'), r => r.fulfill({ json: { workers: [] } }));
  await page.route(json('/api/metrics/workers/live'), r => { asked++; return r.fulfill({ json: { measured: true, total_rss_mb: 6000, total_cpu_pct: cpu,
    workers: Array.from({ length: 3 }, (_, i) => ({ session: 'w' + i, rss_kb: 1e6, cpu_pct: cpu / 3 })) } }); });
  await boot(page);
  await ev(page, `switchView('metrics'); _metricsSetMode('resources')`);
  const view = 'metrics-resources', head = page.locator('#resources-content .metrics-hdr');
  await expect(head).toContainText('1.1 CPU cores');
  await page.waitForFunction(() => (0, eval)(`_liveViews['metrics-resources'].open`));
  cpu = 470; await due(page, view);
  await expect(head).toContainText('4.7 CPU cores', { timeout: 8000 });
  // The same answer again: asked for, not redrawn.
  const drawn = await ev(page, `_liveViewStats['metrics-resources timer']`), n = asked;
  await due(page, view); await expect.poll(() => asked, { timeout: 8000 }).toBeGreaterThan(n);
  await page.waitForTimeout(300);
  expect(await ev(page, `_liveViewStats['metrics-resources timer']`)).toBe(drawn);
  await page.evaluate(() => { Object.defineProperty(document, 'hidden', { value: true, configurable: true }); });
  const quiet = asked; await due(page, view); await page.waitForTimeout(4500);
  expect(asked).toBe(quiet);
  cpu = 800;
  await page.evaluate(() => { Object.defineProperty(document, 'hidden', { value: false, configurable: true }); (0, eval)(`_liveViewResume()`); });
  await expect(head).toContainText('8.0 CPU cores', { timeout: 8000 });
});

test('Scheduling shows what changed elsewhere, and leaves an unsaved form alone', async ({ page }, info) => {
  const tag = info.project.name + Math.random().toString(36).slice(2, 8);
  await boot(page);
  const token = await ev(page, `_AMUX_AUTH_TOKEN`), made: string[] = [];
  const add = async (name: string) => {
    const r = await page.request.post('/api/bookings/types', { data: { name, place: 'phone', active: true, notice: 0 }, headers: { Authorization: 'Bearer ' + token } });
    expect(r.ok()).toBe(true); made.push((await r.json()).type.id);
  };
  await ev(page, `switchView('scheduling')`);
  const body = page.locator('#scheduling-body');
  await expect(body.getByRole('heading', { name: 'Scheduling' })).toBeVisible();
  await add('First ' + tag);
  await expect(body).toContainText('First ' + tag, { timeout: 15000 });
  await body.getByRole('tab', { name: 'Settings' }).or(body.getByRole('button', { name: 'Settings', exact: true })).first().click();
  await body.getByPlaceholder('Your name').fill('Typed ' + tag);
  await body.getByPlaceholder('Your name').blur();
  await add('Second ' + tag);
  await page.waitForTimeout(3000);
  await expect(body.getByPlaceholder('Your name')).toHaveValue('Typed ' + tag);
  for (const id of made) await page.request.delete('/api/bookings/types/' + id, { headers: { Authorization: 'Bearer ' + token } });
});

test('new mail and a new reply appear by themselves, and neither takes away what is being written', async ({ page }) => {
  const mail = (id: string, subject: string) => ({ id, subject, snippet: 's', from: 'Ann <ann@example.com>', senders: [{ name: 'Ann', unread: true }], count: 1, unread: true, labels: ['INBOX', 'UNREAD'], internal_date: Date.now() });
  let threads = [mail('t1', 'First one')], messages = [{ gmail_id: 'm1', from: 'Ann <ann@example.com>', to: 'me@example.com', subject: 'First one', text_body: 'hello there', date: new Date().toUTCString() }];
  await page.route(json('/api/gmail/accounts'), r => r.fulfill({ json: { accounts: ['me@example.com'], health: {} } }));
  await page.route(json('/api/gmail/counts'), r => r.fulfill({ json: { labels: [], counts: { INBOX: { threads_unread: threads.length } } } }));
  await page.route(json('/api/gmail/threads'), r => r.fulfill({ json: { threads, result_size_estimate: threads.length } }));
  await page.route(json('/api/gmail/thread/t1'), r => r.fulfill({ json: { messages } }));
  await boot(page);
  await ev(page, `switchView('email')`);
  await expect(page.locator('#email-list')).toContainText('First one');
  threads = [mail('t2', 'Second one'), ...threads];
  await ev(page, `_liveViewOnKey('email')`);   // what the event stream calls
  await expect(page.locator('#email-list .gm-row').first()).toContainText('Second one', { timeout: 10000 });
  await expect(page.locator('#email-folders')).toContainText('2');

  await ev(page, `_gmOpen(1)`);
  await expect(page.locator('#email-thread')).toContainText('First one');
  messages = [...messages, { gmail_id: 'm2', from: 'Ann <ann@example.com>', to: 'me@example.com', subject: 'Re: First one', text_body: 'one more thing', date: new Date().toUTCString() }];
  await page.waitForTimeout(3000); await ev(page, `_liveViewOnKey('email')`);
  await expect(page.locator('#email-thread')).toContainText('one more thing', { timeout: 10000 });

  // Something being written in the conversation holds the refresh back.
  await page.evaluate(() => { const t = document.createElement('textarea'); t.id = 'e2e-reply'; document.getElementById('email-thread')!.append(t); t.focus(); });
  await page.locator('#e2e-reply').fill('half a sentence');
  messages = [...messages, { ...messages[1], gmail_id: 'm3', text_body: 'a third' }];
  await page.waitForTimeout(3000); await ev(page, `_liveViewOnKey('email')`); await page.waitForTimeout(2500);
  await expect(page.locator('#e2e-reply')).toHaveValue('half a sentence');
});

test('a change not saved yet is not replaced by a refresh', async ({ page }) => {
  let effect = 'allow';
  await page.route(json('/api/policy'), r => r.fulfill({ json: { policy: { version: 'v', default_effect: effect, combining: 'first_match', rules: [] }, path: '/x' } }));
  await boot(page);
  await ev(page, `switchView('policies')`);
  await page.waitForFunction(() => (0, eval)(`!!_pol.policy && _liveViews.policies.open`));
  effect = 'deny'; await due(page, 'policies');
  await expect.poll(() => ev(page, `_pol.policy.default_effect`), { timeout: 8000 }).toBe('deny');
  await ev(page, `_pol.policy.version = 'being edited'`);
  effect = 'allow'; await due(page, 'policies'); await ev(page, `_liveViewOnKey('policies')`); await page.waitForTimeout(4500);
  expect(await ev(page, `_pol.policy.version`)).toBe('being edited');
});

test('a schedule that changed or went is read by itself, not with the thousands that did not', async ({ page }) => {
  const row = (id: string, title: string, tag: string) => ({ id, title, session: 'w', command: 'true', kind: 'shell', enabled: 0, schedule_expr: 'daily at 3am', cadence_class: 'routine', row_tag: tag });
  let rows = [row('S-1', 'keeps', 'a'), row('S-2', 'old name', 'b'), row('S-3', 'paused then deleted', 'c')];
  const asked: string[] = [];
  await page.route(json('/api/schedules'), r => {
    const q = new URL(r.request().url()).searchParams; asked.push(q.toString());
    if (q.get('index')) return r.fulfill({ json: { index: Object.fromEntries(rows.map(x => [x.id, x.row_tag])) } });
    const ids = q.get('ids')?.split(',');
    return r.fulfill({ json: ids ? rows.filter(x => ids.includes(x.id)) : rows });
  });
  await boot(page);
  await ev(page, `switchView('scheduler')`);
  const titles = () => ev(page, `schedules.map(x => x.title).sort().join('|')`);
  await expect.poll(titles).toBe('keeps|old name|paused then deleted');
  asked.length = 0;
  rows = [row('S-1', 'keeps', 'a'), row('S-2', 'new name', 'b2'), row('S-4', 'brand new', 'd')];
  await ev(page, `_schedRefresh()`);
  expect(await titles()).toBe('brand new|keeps|new name');
  expect(asked.sort()).toEqual(['ids=S-2%2CS-4', 'index=1']);
  asked.length = 0; await ev(page, `_schedRefresh()`);
  expect(asked, 'nothing changed: the index alone').toEqual(['index=1']);
});

test('a visit to a site shows in Analytics by itself, and the dates chosen stay chosen', async ({ page }, info) => {
  await boot(page);
  await ev(page, `switchView('analytics')`);
  await expect(page.locator('.ck h1')).toHaveText('Analytics');
  const p = await page.evaluate(async (n: string) => {
    const { project } = await (window as any).AmuxKit.call('/api/analytics', 'POST', { name: n, tz: 'UTC' });
    localStorage.setItem('amux_analytics_project', project.id);
    return project;
  }, 'Live ' + info.project.name + Date.now().toString(36));
  const visit = async (who: string) => {
    const r = await page.request.post('/pub/t/e/', { headers: { 'User-Agent': 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' },
      data: { api_key: p.key, event: '$pageview', distinct_id: who, properties: { distinct_id: who, $pathname: '/', $session_id: 's-' + who } } });
    expect(r.ok()).toBe(true);
  };
  await visit('ann');
  await boot(page);
  await ev(page, `switchView('analytics')`);
  const visitors = page.locator('.ck-stat', { hasText: 'Visitors' }).locator('b');
  await expect(visitors).toHaveText('1');
  await page.locator('.ck select[name=days]').selectOption('30');
  await expect(visitors).toHaveText('1');
  await page.locator('.ck select[name=days]').blur();
  await visit('bob'); await due(page, 'analytics');
  await expect(visitors).toHaveText('2', { timeout: 15000 });
  await expect(page.locator('.ck select[name=days]')).toHaveValue('30');
});
