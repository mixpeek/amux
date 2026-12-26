// An app on another website, and counted without anyone setting it up
// (docs/design/apps-platform.md). The other website is a real server on localhost.
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('an app is embedded where it is allowed, and its visits are in the Analytics tab', async ({ page, request, browser }, info) => {
  test.setTimeout(120_000);
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `embed-${info.project.name}-${Date.now() % 100000}`.toLowerCase();
  const html = `<!doctype html><title>Repair desk ${name}</title><h1>Repairs</h1><button onclick="amuxAnalytics.capture('photo_sent')">Send</button><p id="own"></p>
    <script>document.getElementById('own').textContent = 'amux is ' + typeof window.amux;</script></body>`;
  const made = await request.post('/api/pages', { headers: auth, data: { name, html, worker: 'apps-embed-none' } });
  expect(made.ok(), await made.text()).toBe(true);
  let frame = '';
  const shop = http.createServer((_q, r) => { r.setHeader('content-type', 'text/html'); r.end(`<!doctype html><title>Site</title>${frame}`); });
  await new Promise<void>(r => shop.listen(0, '127.0.0.1', () => r()));
  const site = `http://localhost:${(shop.address() as AddressInfo).port}`;
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, userAgent: 'Mozilla/5.0 (Macintosh) AppleWebKit/537.36 Chrome/140.0 Safari/537.36' });
  let id = '';
  try {
    const l = await (await request.post('/api/page-links', { headers: auth, data: { kind: 'page', path: name, title: 'Repairs' } })).json();
    const link = l.link || l; id = link.id;
    if (link.pending) await page.evaluate(x => (window as any)._pubAsPerson('approve', () => (window as any)._pubFetch('/' + x + '/approve', { method: 'POST' })), id);

    await page.goto(`/#view=apps&app=${name}&tab=settings`);
    const box = page.locator('#apps-detail');
    await expect(box.locator('.ax-embed')).toContainText('<iframe src=');
    frame = `<iframe src="${new URL(`/pub/${id}/`, page.url()).href}" width="100%" height="400"></iframe>`;
    const visitor = await ctx.newPage(), app = visitor.frameLocator('iframe');
    const sent = () => visitor.waitForResponse(r => r.url().includes(`/pub/${id}/_amux/t/batch/`) && r.status() === 200);
    let got = sent(); await visitor.goto(site); await got;
    await expect(app.locator('#own'), 'window.amux stays the app\'s own').toHaveText('amux is undefined');
    got = sent(); await app.getByRole('button', { name: 'Send' }).click(); await got;

    // Named websites only: this one is not named, then it is.
    const rule = async () => (await request.get(`/pub/${id}/`)).headers()['content-security-policy'];
    const allow = async (v: string) => {
      await box.locator('[data-ax-embed]').fill(v);
      await box.getByRole('button', { name: 'Save websites' }).click();
      await expect.poll(rule).toMatch(new RegExp(`^sandbox .*; frame-ancestors ${v.replace(/[.]/g, '\\.')}$`));
    };
    await allow('https://someone-else.example');
    await visitor.goto(site);
    await expect(app.locator('#own')).toHaveCount(0);
    await allow(site);
    await visitor.goto(site);
    await expect(app.locator('#own')).toBeVisible();
    await info.attach('settings', { body: await page.screenshot({ fullPage: true }), contentType: 'image/png' });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'no sideways scroll').toBe(true);

    await box.getByRole('button', { name: 'Open analytics' }).click();
    const an = page.locator('#analytics-view');
    await expect(an.locator('h1')).toHaveText('Analytics');
    await expect(an.locator('select[aria-label="Project"] option:checked')).toHaveText(new RegExp(name));
    await expect(an.locator('.ck-stat', { hasText: 'Visitors' }).locator('b')).not.toHaveText('0');
    await info.attach('analytics', { body: await page.screenshot({ fullPage: true }), contentType: 'image/png' });

    const other = await request.post(`/pub/${id}/_amux/t/batch/`, { data: { api_key: 'amx_not_this_app', batch: [{ event: 'x', distinct_id: 'y' }] } });
    expect(other.status(), 'another project\'s key is not taken here').toBe(401);
    await request.put(`/api/page-api/${name}/site`, { headers: auth, data: { analytics: false } });
    expect(await (await request.get(`/pub/${id}/`)).text(), 'turned off, nothing is added to the page').not.toContain('_amux/t/a.js');
  } finally {
    shop.close();
    await cleanup('close the visitor', () => ctx.close());
    if (id) await cleanup('turn off fixture link', () => request.delete(`/api/page-links/${id}`, { headers: auth }));
    await cleanup('trash fixture app', () => request.delete(`/api/pages/${name}`, { headers: auth }));
  }
});
