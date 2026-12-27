// "Your view" (owner, 2026-12-16: "the view + resources, usage, etc. via yaml", "I can't
// configure a skin/view", "no dark mode"). The same settings from the dialog and from YAML: a
// check changes nothing, an apply shows at once and after a reload, a mistake names itself.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import { ownView } from './view-prefs';
import * as fs from 'fs';
import * as path from 'path';

test('a view whose first screen is an app opens that app', async ({ page }) => {
  await ownView(page, { home: 'intent', tabs_shown: '["pages","sessions"]', view_home: 'app:Front desk' });
  const id = 'f'.repeat(32), link = { id, kind: 'internal', title: 'Front desk', port: 8900, pending: false, path: `/i/${id}/`, worker: 'desk', api_allow: [], aliases: [] };
  await page.route('**/api/page-links', async r => { await new Promise(done => setTimeout(done, 400)); return r.fulfill({ json: { links: [link], public_url: 'https://amux.example.test', measured: true, n_considered: 1 } }); });
  await page.route(`**/api/page-links/${id}/open`, r => r.fulfill({ json: { url: new URL(`/i/${id}/`, r.request().url()).href } }));
  await page.route(`**/i/${id}/**`, r => r.fulfill({ contentType: 'text/html', body: '<h1>The front desk</h1>' }));
  await page.goto('/');
  await expect(page.locator('#pages-open')).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('#pages-title')).toHaveText('Front desk');
  await expect(page.locator('#pages-list-wrap')).toBeHidden();
});

test('the view is checked as YAML before it is applied, and a mistake names itself', async ({ page }) => {
  await ownView(page, { home: 'fleet' });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._viewOpen === 'function' && !!(window as any)._AMUX_AUTH_TOKEN);
  await page.evaluate(() => (window as any)._viewOpen());
  await page.getByRole('button', { name: 'Edit as YAML' }).click();
  const yaml = page.locator('#view-yaml'), plan = page.locator('#view-plan');
  await expect(yaml).toHaveValue(/^# What people see[\s\S]*\nview:[\s\S]*\nresources:[\s\S]*\nfactories:/);

  await yaml.fill('version: 1\nview:\n  home: nowhere\n');
  await page.getByRole('button', { name: 'Check' }).click();
  await expect(plan.locator('.ui-error')).toContainText('nowhere');
  await yaml.fill('version: 1\nview:\n  people:\n    Nobody Here: results\n');
  await page.getByRole('button', { name: 'Check' }).click();
  await expect(plan.locator('.ui-error')).toContainText('nobody here is called');

  // Applying it says the same: the part that was skipped comes back as an error, never as done.
  const skipped = await page.evaluate(async () => (await fetch('/api/env/apply', { method: 'POST', headers: { ...(window as any)._authHeaders(), 'Content-Type': 'text/yaml' },
    body: 'version: 1\nview:\n  people:\n    Nobody Here: results\n' })).json());
  expect(JSON.stringify(skipped.errors)).toContain('nobody here is called');

  // One person's layer, written for real: it changes nobody else's screen on this shared server.
  const who = 'e2e-' + Math.random().toString(36).slice(2, 8) + '@example.com';
  await yaml.fill(`version: 1\nview:\n  people:\n    ${who}: builder\n`);
  await page.getByRole('button', { name: 'Check' }).click();
  await expect(plan).toContainText('This would change');
  const now = () => page.evaluate(async () => (await fetch('/api/env/export', { headers: (window as any)._authHeaders() })).text());
  expect(await now(), 'a check changes nothing').not.toContain(who);
  await page.getByRole('button', { name: 'Apply' }).click();
  await expect(plan).toContainText('Changed');
  expect(await now()).toContain(who + ': builder');
});

test('a server set to one view, with no dark mode, opens on it and stays light', async ({ page }, info) => {
  // A view saved while Factories was a tab (it left the bar 2026-12-26): it opens on Workers.
  await ownView(page, { home: 'intent', tabs_shown: '["factories","files"]', view_home: 'factories', view_dark_mode: 'off', ui_theme: 'amux-light' });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await expect(page.locator('#session-view')).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('#tab-sessions')).toHaveClass(/active/);
  await expect(page.locator('#tab-factories')).toHaveCount(0);
  await expect(page.locator('#tab-files')).toBeVisible();
  await expect(page.locator('#tab-home')).toBeHidden();
  await expect(page.locator('#tab-board')).toBeHidden();
  await page.evaluate(() => (window as any).themeActivate('amux-dark', { local: true }));
  await expect(page.locator('body'), 'no dark mode means none').toHaveClass(/(^| )light( |$)/);
  await page.screenshot({ path: info.outputPath('yaml-view.png') });
});

// The three layers (owner, 2026-12-16): one person wants outcomes, one tweaks the parts, one runs it
// all. A part opened from the simplest layer shows while it is open and never joins the bar.
test('a factory over existing parts shows what is inside it, and opening one leaves the layer as it was', async ({ page, request }, info) => {
  test.setTimeout(120_000);
  await ownView(page, { home: 'fleet' });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => (window as any)._homeChoiceSettled && !!(window as any)._AMUX_AUTH_TOKEN);
  const auth = { Authorization: 'Bearer ' + await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string) };
  const w = 'parts-' + info.project.name + Math.random().toString(36).slice(2, 6), dir = info.outputPath('work');
  fs.mkdirSync(path.join(dir, 'fac', 'units'), { recursive: true }); fs.mkdirSync(path.join(dir, 'reports'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'reports', 'weekly.md'), '# Weekly\n');
  fs.writeFileSync(path.join(dir, 'fac', 'units', 'factory.json'), JSON.stringify({ name: 'Unit turnover', about: 'Every unit, from notice to current', workers: [w], lead: w, results: path.join(dir, 'reports'), checks: 'Every step has its evidence', apps: [] }));
  try {
    expect((await request.post('/api/sessions', { headers: auth, data: { name: w, dir, desc: 'Turnover desk: moves units along' } })).ok()).toBeTruthy();
    await page.addInitScript(r => localStorage.setItem('amux_factory_root', r), path.join(dir, 'fac'));
    await page.reload();
    await page.waitForFunction(() => (window as any)._homeChoiceSettled && !!(window as any)._AMUX_AUTH_TOKEN);
    // Factories has no tab (owner, 2026-12-26); its view still opens, under Workers, with the bar there.
    await page.evaluate(() => (window as any)._viewSave({ home: 'sessions', tabs: ['sessions'] }));
    await page.evaluate(() => (window as any).switchView('factories'));
    await expect(page.locator('#tab-sessions')).toHaveClass(/active/);
    await expect(page.locator('#tab-sessions')).toBeVisible();
    // Home shows the outcome as a line a person can follow: five steps, each opening the real part.
    const out = page.locator('.fac-out[data-factory="units"]');
    await expect(out.locator('.fac-st-h')).toHaveText(['Reads', 'Does the work', 'Checks it', 'Asks you', 'Delivers']);
    await expect(out.locator('.fac-st-checks')).toContainText('Every step has its evidence');
    // A folder a run filled is a result, its summary leads, and a worker's scratch folder is not shown.
    expect(await page.evaluate(() => (window as any)._facMade([{ name: 'leads', dir: true, modified: 1000 }, { name: 'table.csv', modified: 1010 }, { name: 'summary.md', modified: 990 }, { name: 'state', dir: true, modified: 1020 }, { name: '.run', modified: 1030 }]).map((e: any) => e.name))).toEqual(['summary.md', 'table.csv', 'leads']);
    // A request that never answers ends in a message and a way to try again, never "Loading…" for good.
    // With a copy saved on this device it opens from that; this is the device that has none.
    await page.evaluate(() => (window as any).eval('_readCache.clear()'));
    await page.route('**/api/fs/list**', () => {});
    await page.evaluate(() => { const w = window as any; w.eval('_fac.loaded = false'); w.__t = window.AbortSignal.timeout; (window.AbortSignal as any).timeout = () => w.__t.call(window.AbortSignal, 300); w._facEnter(); });
    await expect(page.locator('#factories-view .ui-error')).toContainText('did not answer in time');
    await page.evaluate(() => { (window.AbortSignal as any).timeout = (window as any).__t; });
    await page.unroute('**/api/fs/list**');
    await page.locator('#factories-view').getByRole('button', { name: 'Try again' }).click();
    await expect(page.locator('.fac-out[data-factory="units"]')).toBeVisible();
    // A task opens on its question and where it comes from; the rest is one click away.
    const card = await request.post('/api/board', { headers: auth, data: { title: 'Move 4B to Notice', session: w, status: 'needsyou', ask_actor: 'APM', ask_type: 'decision', ask_question: '4B gave notice. Move to Notice?', ask_unblocks: 'The turn starts.' } });
    const cid = (await card.json()).id;
    await page.evaluate(i => (window as any).openBoardDetail(i), cid);
    await expect(page.locator('#board-detail-overlay')).toHaveClass(/bd-simple/);
    await expect(page.locator('#bd-context')).toContainText('From Unit turnover');
    await expect(page.locator('#bd-answer-to')).toHaveText('Your answer goes to Unit turnover.');
    await expect(page.locator('#board-detail-overlay .board-detail-tabs')).toBeHidden();
    await page.waitForTimeout(700);
    await page.screenshot({ path: info.outputPath('task-simple.png') });
    await page.locator('#bd-context').getByRole('button', { name: 'Show every detail' }).click();
    await expect(page.locator('#board-detail-overlay .board-detail-tabs')).toBeVisible();
    await page.evaluate(() => (window as any).closeBoardDetail());
    // An app with its own link opens there, not the Apps list.
    expect(await page.evaluate(() => {
      const w = window as any, f = w.eval('_fac'), was = f.links, open = window.open; let got = '';
      f.links = [{ id: 'pub1', kind: 'app', url: 'https://example.test/pub/pub1/' }];
      window.open = ((u: string) => { got = u; return null; }) as any;
      try { w._facAppOpen('pub1'); } finally { window.open = open; f.links = was; }
      return got;
    })).toBe('https://example.test/pub/pub1/');
    // One that lives inside amux opens by the route a direct link takes, so it works before Apps has loaded.
    expect(await page.evaluate(() => {
      const w = window as any, f = w.eval('_fac'), was = f.links, sw = w.switchView; let got = '';
      f.links = [{ id: 'abc123', kind: 'internal', port: 1 }];
      w.switchView = (v: string) => { got = v + ' ' + w._viewParams; w._viewParams = null; };
      try { w._facAppOpen('abc123'); } finally { w.switchView = sw; f.links = was; }
      return got;
    })).toBe('pages #view=apps&open=abc123');
    // When it runs is said in words, whatever its schedule is written as.
    expect(await page.evaluate(() => ['every 1m', 'every 5m', 'every 2h', 'daily at 2am', '0 14 * * 1'].map(e => (window as any)._facWhen({ runs: [e] })))).toEqual(['Every minute', 'Every 5 minutes', 'Every 2 hours', 'Every night', 'On a schedule']);
    await expect(out.locator('.fac-st-makes')).toContainText('weekly.md');
    await expect(out.locator('.fac-st-asks')).toContainText('Nothing right now');
    await page.screenshot({ path: info.outputPath('outcomes.png') });
    await out.locator('.fac-st-checks button').click();
    await expect(page.locator('.fac-inside'), 'a step opens the parts behind it').toHaveJSProperty('open', true);
    await page.evaluate(() => (window as any)._facHome());
    await out.locator('.fac-out-open').click();
    await expect(page.locator('.fac-talk')).toContainText('Every unit, from notice to current');
    await expect(page.locator('#fac-results')).toContainText('weekly.md');
    const b = page.locator('.fac-side-btn');
    if (await b.isVisible()) await b.click();
    const inside = page.locator('.fac-inside');
    await expect(inside, 'closed for someone who wants the result').toHaveJSProperty('open', false);
    await inside.locator('summary').click();
    await expect(inside).toContainText(w);
    await expect(inside).toContainText('Turnover desk');
    await inside.getByRole('button', { name: /reports/ }).click();
    await expect(page.locator('#tab-files')).toBeVisible();
    await expect(page.locator('#tab-sessions'), 'the way back').toBeVisible();
    await page.locator('#tab-sessions').click();
    await expect(page.locator('#session-view')).toBeVisible();
    expect(await page.evaluate(() => (window as any).eval('[..._tabsShown]'))).toEqual(['sessions']);
  } finally {
    await cleanup('delete the worker', async () => { await request.delete('/api/sessions/' + encodeURIComponent(w), { headers: auth }); }, info);
  }
});

test('a person limited to one group is not kept on an empty page or told of a sync error', async ({ page }) => {
  await ownView(page);
  let asked = 0;
  await page.route('**/api/intent/home', r => { asked++; return r.fulfill({ status: 403, json: { error: 'outside local member access scope' } }); });
  await page.route('**/api/sync?*', r => r.fulfill({ status: 403, json: { error: 'outside local member access scope', scope_level: 'group', scope_name: 'ops' } }));
  await page.goto('/');
  await expect.poll(() => page.evaluate(() => (window as any)._homeChoiceSettled === true), { timeout: 20_000 }).toBe(true);
  expect(await page.evaluate(() => document.documentElement.classList.contains('boot-home-pending'))).toBe(false);
  expect(asked, 'a refusal is not asked again').toBe(1);
  await page.evaluate(() => (window as any)._runDeltaSync());
  await expect(page.locator('#conn-status')).not.toHaveText('Sync error');
});
