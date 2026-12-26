// Domains (static_files/shared_domains.rs, domains.js): one list in Settings that
// Scheduling and Analytics share. This server has no domain service, so a domain here is
// the owner's own proxy: the requests a proxy would send go straight to the apps listener.
import https from 'node:https';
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
    await expect(page.locator('#settings-domains form')).toBeVisible();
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
    await expect(panel.locator('form [role=alert]')).toContainText('hostname');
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
