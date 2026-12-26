// Domains (static_files/shared_domains.rs, domains.js): one list in Settings that
// Scheduling and Analytics share. This server has no domain service, so a domain here is
// the owner's own proxy: the requests a proxy would send go straight to the apps listener.
import fs from 'node:fs';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

/** What a visitor gets at https://<host><path>, sent the way a proxy or a tunnel sends it. */
function visit(base: string, host: string, path: string, init: { method?: string; body?: string | Buffer | null; type?: string } = {}) {
  const u = new URL(base);
  return new Promise<{ status: number; headers: Record<string, string>; body: Buffer }>((resolve, reject) => {
    const r = https.request({ hostname: 'localhost', port: Number(u.port) + 1, path, method: init.method || 'GET', rejectUnauthorized: false,
      headers: { host, ...(init.body ? { 'content-type': init.type || 'application/json', 'content-length': Buffer.byteLength(init.body) } : {}) } }, (res) => {
      const parts: Buffer[] = [];
      res.on('data', (d) => parts.push(d));
      res.on('end', () => resolve({ status: res.statusCode!, headers: res.headers as Record<string, string>, body: Buffer.concat(parts) }));
    });
    r.on('error', reject); r.end(init.body || undefined);
  });
}

test('a domain is added once in Settings and opens the booking page or the analytics address', async ({ page, browser }, info) => {
  test.setTimeout(90_000);
  const tag = info.project.name.replace(/[^a-z]/g, '') + Date.now().toString(36), cal = `cal-${tag}.example.com`, ev = `e-${tag}.example.com`, asked = `ask-${tag}.example.com`;
  await page.goto('/');
  const base = page.url();
  const api = (path: string, method: string, body?: unknown, headers: Record<string, string> = {}) => page.evaluate(async ([p, m, b, h]) => {
    const r = await fetch(p as string, { method: m as string, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', ...(h as object) }), body: b ? JSON.stringify(b) : undefined });
    return { status: r.status, body: await r.json().catch(() => null) };
  }, [path, method, body, headers] as const);
  const slug = 'd' + tag;
  const type = await api('/api/bookings/types', 'POST', { name: 'Call ' + tag, slug, minutes: 30, place: 'phone', active: true });
  expect(type.status).toBe(200);
  const settings = async () => {
    await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('domains'); });
    await expect(page.locator('#settings-domains form').first()).toBeVisible();
  };
  const panel = page.locator('#settings-domains'), row = (host: string) => panel.locator(`[data-domain="${host}"]`);
  try {
    await settings();
    await panel.locator('[name=host]').fill(cal);
    await panel.locator('[name=name]').fill('ada');
    await panel.getByRole('button', { name: 'Add domain' }).click();
    await expect(row(cal)).toContainText('Waiting for your proxy');
    await expect(row(cal)).toContainText(cal + '/ada');
    await panel.locator('[name=host]').fill(ev);
    await panel.locator('[name=use]').selectOption('analytics');
    await expect(panel.locator('[name=name]')).toBeHidden();
    await panel.getByRole('button', { name: 'Add domain' }).click();
    await expect(row(ev)).toContainText('Analytics');
    // A bad name says why, and is not added.
    await panel.locator('[name=host]').fill('not a domain');
    await panel.getByRole('button', { name: 'Add domain' }).click();
    await expect(panel.locator('form [role=alert]').first()).toContainText('hostname');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);
    await page.screenshot({ path: info.outputPath('domains.png') });

    // Each opens its own thing at the top of the domain, and nothing else of amux.
    expect((await visit(base, cal, '/ada/' + slug)).body.toString()).toContain('/pub/book/a/book.js');
    expect((await visit(base, cal, '/ada')).status).toBe(307);
    for (const p of ['/bob/' + slug, '/pub/t/a.js', '/api/bookings', '/app/x/']) expect((await visit(base, cal, p)).status, p).toBe(404);
    expect((await visit(base, ev, '/a.js')).headers['content-type']).toContain('javascript');
    for (const p of ['/api/analytics', '/pub/book/', '/']) expect((await visit(base, ev, p)).status, p).toBe(404);

    // The booking page works in a browser there: its times load and its links stay on the domain.
    const ctx = await browser.newContext({ viewport: page.viewportSize()! });
    const guest = await ctx.newPage();
    await guest.route(`https://${cal}/**`, async (r) => {
      const u = new URL(r.request().url()), got = await visit(base, cal, u.pathname + u.search, { method: r.request().method(), body: r.request().postDataBuffer() });
      await r.fulfill({ status: got.status, headers: { 'content-type': got.headers['content-type'] || 'text/plain', ...(got.headers.location ? { location: got.headers.location } : {}) }, body: got.body });
    });
    await guest.goto(`https://${cal}/ada/${slug}`);
    await expect(guest.locator('h1')).toHaveText('Call ' + tag);
    await expect(guest.locator('[role=status]')).not.toHaveText('Checking the calendar…');
    await ctx.close();

    // A worker can ask; it opens nothing until a person says yes.
    const ask = await api('/api/domains', 'POST', { host: asked, use: 'scheduling' }, { 'X-Amux-Session': 'domains-e2e' });
    expect([201, 403]).toContain(ask.status);
    if (ask.status === 201 && ask.body.asked) {
      expect((await visit(base, asked, '/')).status).toBe(404);
      await page.evaluate(() => (window as any)._settingsTab('domains'));
      await expect(row(asked)).toContainText('Waiting for you');
      await row(asked).getByRole('button', { name: 'Add ' + asked }).click();
      await expect(row(asked)).toContainText('Waiting for your proxy');
    }

    // The same panel, in Scheduling and in Analytics, showing only their own.
    await page.evaluate(() => { (window as any).closeSettings(); (window as any).switchView('scheduling'); });
    await page.locator('#scheduling-view .ck-tabs button', { hasText: 'Settings' }).click();
    await expect(page.locator(`#scheduling-view [data-domain="${cal}"]`)).toHaveCount(1);
    await expect(page.locator(`#scheduling-view [data-domain="${ev}"]`)).toHaveCount(0);

    await settings();
    await row(ev).getByRole('button', { name: 'Remove ' + ev }).click();
    await page.locator('#modal-backdrop button', { hasText: 'Remove' }).click();
    await expect(row(ev)).toHaveCount(0);
    expect((await visit(base, ev, '/a.js')).status, 'a removed domain opens nothing').toBe(404);
  } finally {
    await cleanup('remove the domains and the event type', async () => {
      for (const h of [cal, ev, asked]) await api('/api/domains/' + h, 'DELETE');
      await api('/api/bookings/types/' + type.body.type.id, 'DELETE');
    }, info);
  }
});

test('Settings gives signatures, shared links and one app a domain, and holds how amux is reached', async ({ page }, info) => {
  test.setTimeout(90_000);
  const tag = info.project.name.replace(/[^a-z]/g, '') + Date.now().toString(36), sign = `sign-${tag}.example.com`, share = `share-${tag}.example.com`, own = `app-${tag}.example.com`;
  await page.goto('/');
  const base = page.url(), dir = fs.mkdtempSync(path.join(os.homedir(), 'domainsite-')); // amux's own folder is never published
  fs.writeFileSync(path.join(dir, 'index.html'), '<!doctype html><title>Site</title><h1>Site ' + tag + '</h1>');
  const call = (p: string, m: string, body?: unknown) => page.evaluate(([a, b, c]) => (window as any)._pubAsPerson('e2e', () => (window as any).AmuxKit.call(a, b, c)), [p, m, body] as const);
  const panel = page.locator('#settings-domains'), row = (host: string) => panel.locator(`[data-domain="${host}"]`);
  await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('domains'); });
  await expect(panel.locator('form').first()).toBeVisible();
  const link = await call('/api/page-links', 'POST', { kind: 'file', path: dir, title: 'Site ' + tag }) as any, made = link.link || link, id = made.id;
  if (made.pending) await call(`/api/page-links/${id}/approve`, 'POST', {});
  const was = await call('/api/domains/connection', 'GET') as any;
  try {
    // Opened again, so the new site is among the things a domain can open.
    // Settings is in the address, so a reload opens it by itself.
    await page.goto('/#settings=domains');
    await page.reload();
    await expect(panel.locator('form').first()).toBeVisible({ timeout: 15_000 });
    const add = async (host: string, use: string) => {
      await panel.locator('[name=host]').fill(host);
      await panel.locator('[name=use]').selectOption(use);
      await panel.getByRole('button', { name: 'Add domain' }).click();
      await expect(row(host)).toBeVisible();
      await expect(panel.locator('[name=host]')).toHaveValue('');
    };
    await expect(panel.locator(`[name=use] option[value="app:${id}"]`)).toHaveCount(1);
    await add(sign, 'signatures');
    await add(share, 'links');
    await add(own, 'app:' + id);
    await expect(row(own)).toContainText('App: Site ' + tag);

    expect((await visit(base, sign, '/')).status).toBe(200);
    expect((await visit(base, own, '/')).body.toString()).toContain('Site ' + tag);
    expect((await visit(base, share, `/pub/${id}/`)).body.toString()).toContain('Site ' + tag);
    expect((await visit(base, share, '/' + id)).headers.location).toBe(`/pub/${id}/`);
    for (const [host, p] of [[sign, '/api/signatures'], [sign, `/pub/${id}/`], [share, '/'], [share, '/api/board'], [share, '/pub/sign/'], [own, '/api/board']]) expect((await visit(base, host, p)).status, host + p).toBe(404);

    // Connection: saved here, and a wrong one says why. This server has no tunnel to turn on.
    await panel.locator('[data-connection] summary').click();
    // The list looks again every 8 s while a domain is on its way, and must not close what is open.
    await expect(panel.locator('[name=address]')).toBeVisible();
    await page.waitForResponse(r => new URL(r.url()).pathname === '/api/domains' && r.request().method() === 'GET', { timeout: 20_000 });
    await page.waitForTimeout(300);
    await expect(panel.locator('[name=address]')).toBeVisible();
    await panel.locator('[name=address]').fill('amux.example.com');
    await panel.locator('[data-connection]').getByRole('button', { name: 'Save' }).click();
    await expect(panel.locator('[data-connection] [role=alert]')).toContainText('https://');
    await panel.locator('[name=address]').fill('https://amux.example.com');
    await panel.locator('[data-connection]').getByRole('button', { name: 'Save' }).click();
    await expect.poll(async () => ((await call('/api/domains/connection', 'GET')) as any).address).toBe('https://amux.example.com');
    await expect(panel.locator('[data-tunnel]')).toHaveCount(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'nothing pushes the page sideways').toBe(true);
    await page.screenshot({ path: info.outputPath('outbound.png'), fullPage: true });

    // An app's domain is removed here too, not only on the app.
    await row(own).getByRole('button', { name: 'Remove ' + own }).click();
    await page.locator('#modal-backdrop button', { hasText: 'Remove' }).click();
    await expect(row(own)).toHaveCount(0);
    expect((await visit(base, own, '/')).body.toString()).not.toContain('Site ' + tag);
  } finally {
    await cleanup('remove the domains, the site and the address', async () => {
      for (const h of [sign, share]) await call('/api/domains/' + h, 'DELETE').catch(() => {});
      await call('/api/domains/connection', 'POST', { address: was.address || '' });
      await call('/api/page-links/' + id, 'DELETE');
      fs.rmSync(dir, { recursive: true, force: true });
    }, info);
  }
});
