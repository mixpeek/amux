// A person limited to a group opens the apps that group's workers built, and nothing else. Before
// this they could open no app at all, and the only other choice was the whole server (the first
// AWS rehearsal of a customer's server, 2026-12-25). The app learns who they are from amux.
import { test, expect } from './fixtures';
import { request as playwrightRequest } from '@playwright/test';
import { cleanup } from './teardown';
import * as http from 'http';
import type { AddressInfo } from 'net';

test('a group member sees and opens their group\'s approved app, and the app knows their name', async ({ page: owner, browser }, testInfo) => {
  test.setTimeout(120_000);
  const seen: string[] = [];
  const app = http.createServer((req, res) => {
    const who = String(req.headers['x-amux-viewer'] || 'nobody');
    if ((req.url || '/').split('?')[0].endsWith('/')) seen.push(who);
    res.writeHead(200, { 'Content-Type': 'text/html' });
    res.end(`<!doctype html><title>desk</title><h1>Turnover desk</h1><p id="who">${who}</p>`);
  });
  await new Promise<void>(r => app.listen(0, '127.0.0.1', () => r()));
  const port = (app.address() as AddressInfo).port;
  const tag = `${testInfo.project.name}-${Date.now()}`.toLowerCase().replace(/[^a-z0-9-]/g, '');
  const [group, mine, other] = [`g-${tag}`, `desk-${tag}`, `else-${tag}`];
  await owner.goto('/');
  await owner.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20000 });
  const [token, ui, origin] = await owner.evaluate(() => [(window as any)._AMUX_AUTH_TOKEN, (window as any)._AMUX_UI_TOKEN, location.origin]);
  // Naming an app's worker takes a person: the owner's browser session, not the token alone.
  await owner.goto('/?_token=' + encodeURIComponent(token));
  await owner.waitForURL(/_fresh=1/, { timeout: 20000 });
  const api = await playwrightRequest.newContext({ baseURL: origin, ignoreHTTPSErrors: true, storageState: await owner.context().storageState(), extraHTTPHeaders: { Authorization: `Bearer ${token}`, 'X-Amux-UI-Token': ui } });
  const must = async (r: any, code: number) => { expect(r.status(), await r.text()).toBe(code); return r.json(); };
  const links: string[] = [];
  const guestContext = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: 'block' });
  try {
    for (const [w, g] of [[mine, group], [other, `x-${tag}`]])
      await must(await api.post('/api/sessions', { data: { name: w, dir: '/tmp', provider: 'claude', tags: [g], start: false } }), 201);
    const add = async (title: string, worker: string) => {
      const l = await must(await api.post('/api/page-links', { data: { kind: 'internal', port, title } }), 201);
      links.push(l.id);
      await must(await api.patch(`/api/page-links/${l.id}`, { data: { worker } }), 200);
      return l.id as string;
    };
    const ours = await add(`Turnover ${tag}`, mine);
    // An installer adds an app with the owner's credential and leaves the approval to a click.
    const left = await must(await api.post('/api/page-links', { data: { kind: 'app', port: 65001, title: `Waiting ${tag}`, waiting: true, api: ['GET /api/health'] } }), 201);
    links.push(left.id);
    expect(left.pending, 'waits for the owner').toBe(true);
    // One port has one entry, so the outsider's app is a second listener.
    const second = http.createServer((_q, r) => { r.writeHead(200, { 'Content-Type': 'text/html' }); r.end('finance'); });
    await new Promise<void>(r => second.listen(0, '127.0.0.1', () => r()));
    const theirs = await must(await api.post('/api/page-links', { data: { kind: 'internal', port: (second.address() as AddressInfo).port, title: `Finance ${tag}` } }), 201);
    links.push(theirs.id);
    await must(await api.patch(`/api/page-links/${theirs.id}`, { data: { worker: other } }), 200);

    const invite = await must(await api.post('/api/org/invites', { data: { email: `pat-${tag}@example.com`, scope_level: 'group', scope_name: group } }), 201);
    const guest = await guestContext.newPage();
    await guest.goto(`/invite/${invite.token || String(invite.url).split('/').pop()}`);
    await guest.locator('#name').fill('Pat Kim');
    await Promise.all([guest.waitForURL(u => u.pathname === '/'), guest.getByRole('button', { name: 'Join workspace' }).click()]);
    await guest.goto('/?direct=1#view=apps');   // a whole load, as from a link somebody sent them
    await guest.locator('#wt-tooltip .wt-skip').click({ timeout: 8000 }).catch(() => {});
    const card = guest.locator(`[data-pub="${ours}"]`);
    await expect(card).toContainText(`Turnover ${tag}`);
    await expect(card).toContainText('Your team');
    await expect(guest.locator(`[data-pub="${theirs.id}"]`)).toHaveCount(0);
    // Nothing only the owner can do is drawn, and nothing says it failed to load.
    for (const name of ['Add a running app', 'Share an app', 'Ask a worker for an app', 'Share a file']) await expect(guest.getByRole('button', { name })).toBeHidden();
    await expect(card.locator('.pub-more')).toBeHidden();
    await expect(guest.locator('#pages-view .ui-error')).toHaveCount(0);
    await testInfo.attach('apps as a group member', { body: await guest.screenshot(), contentType: 'image/png' });

    await guest.evaluate(id => (window as any)._pubOpenInternal(id), ours);
    await expect(guest.locator('#pages-title')).toHaveText(`Turnover ${tag}`);
    await expect(guest.locator('#pages-status')).not.toContainText('null');
    // They read the calendar: nothing there offers a change the server would refuse.
    await guest.evaluate(() => (window as any).switchView('calendar'));
    await expect(guest.locator('.fc-toolbar').first()).toBeVisible({ timeout: 20000 });
    for (const c of ['.cal-create', '.cal-accounts', '.fc-addEvent-button', '.fc-subscribe-button']) await expect(guest.locator(c).filter({ visible: true }), c).toHaveCount(0);
    await guest.evaluate(() => (window as any)._calEditorOpen({}));
    await expect(guest.locator('.modal-overlay.active')).toHaveCount(0);
    await testInfo.attach('calendar as a group member', { body: await guest.screenshot(), contentType: 'image/png' });

    // What the server says, whatever the page draws.
    const as = (method: string, path: string, data?: unknown) => guest.evaluate(async ([m, p, d]) => {
      const r = await (window as any).eval('_origFetch')(p, { method: m, headers: { 'Content-Type': 'application/json' }, body: d ? JSON.stringify(d) : undefined });
      return { status: r.status, body: await r.json().catch(() => null) };
    }, [method, path, data] as any);
    const list = await as('GET', '/api/page-links');
    expect(list.body.links.map((l: any) => l.id)).toEqual([ours]);
    expect([list.body.links[0].port, list.body.links[0].approved_by]).toEqual([null, null]);
    for (const [m, p, d] of [['POST', `/api/page-links/${theirs.id}/open`], ['POST', `/api/page-links/${ours}/approve`], ['DELETE', `/api/page-links/${ours}`], ['PATCH', `/api/page-links/${ours}`, { title: 'x' }],
      ['POST', '/api/page-links', { kind: 'app', port }], ['GET', '/api/prefs?key=yolo_default'], ['POST', '/api/prefs', { key: 'yolo_default', value: '1' }], ['GET', '/api/pages']] as any)
      expect((await as(m, p, d)).status, `${m} ${p}`).toBe(403);
    expect(Object.keys((await as('GET', '/api/prefs')).body).filter(k => !['home', 'tabs_shown', 'view_home', 'ui_chips', 'peek_tab_layout'].includes(k))).toEqual([]);

    const opened = await as('POST', `/api/page-links/${ours}/open`);
    expect(opened.status).toBe(200);
    await owner.goto('about:blank'); seen.length = 0;   // the owner's own previews name the owner, rightly
    const inApp = await guestContext.newPage();
    await inApp.goto(opened.body.url);
    await expect(inApp.locator('#who')).toHaveText(`pat-${tag}@example.com`);
    await inApp.setExtraHTTPHeaders({ 'X-Amux-Viewer': 'owner' });
    await inApp.reload();
    await expect(inApp.locator('#who')).toHaveText(`pat-${tag}@example.com`);
    expect(seen).not.toContain('owner');
    second.close();
  } finally {
    await cleanup('the links, workers and app this test made', async () => {
      for (const id of links) await api.delete(`/api/page-links/${id}`);
      for (const w of [mine, other]) await api.delete(`/api/sessions/${w}`);
    }, testInfo);
    await cleanup('the guest, the API client and the app server', async () => { await guestContext.close(); await api.dispose(); app.close(); }, testInfo);
  }
});
