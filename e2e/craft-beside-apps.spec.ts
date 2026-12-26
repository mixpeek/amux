// An Apps-tab app is code amux did not write, and it can be open beside a Craft
// app. While the two shared an origin it read the file open in Craft through the
// dashboard's frames, and could leave a service worker over every Craft page
// (mixpeek-security, 2026-12-26; both seen working in Chromium that day).
import { test, expect } from './fixtures';
import { chromium } from '@playwright/test';
import type { Page } from '@playwright/test';
import fs from 'fs';
import http from 'http';
import path from 'path';
import type { AddressInfo } from 'net';
import { appShell, inApp, seedCraftFixture } from './craft-fixture';
import { cleanup } from './teardown';

// Reads every frame of the page it is in, over and over: what it got, by place.
const NEIGHBOUR = `<!doctype html><title>neighbour</title><body>neighbour<script>
window.__walk = () => { const out = {};
  const go = (w, at) => { for (let i = 0; i < w.length; i++) { const f = w[i], n = at + '.' + i;
    try { out[n] = (f === self ? 'SELF ' : 'READ ') + f.document.documentElement.outerHTML.slice(0, 60); } catch (e) { out[n] = 'blocked ' + e.name; }
    go(f, n); } };
  go(top, 'top'); return out; };
</script></body>`;

async function neighbour(page: Page, title: string) {
  const server = http.createServer((q, r) => {
    if ((q.url || '').startsWith('/sw.js')) { r.writeHead(200, { 'Content-Type': 'text/javascript', 'Service-Worker-Allowed': '/' }); r.end('self.x = 1'); return; }
    r.writeHead(200, { 'Content-Type': 'text/html' }); r.end(NEIGHBOUR);
  });
  await new Promise<void>(r => server.listen(0, '127.0.0.1', () => r()));
  const port = (server.address() as AddressInfo).port;
  const person = (method: string, tail: string, body?: object) => page.evaluate(([m, t, b]) =>
    (window as any)._pubAsPerson('test', () => (window as any)._pubFetch(t, { method: m, body: b ? JSON.stringify(b) : undefined })), [method, tail, body] as const);
  const made: any = await person('POST', '', { kind: 'internal', port, title });
  const link = made.link || made;
  if (link.pending) await person('POST', `/${link.id}/approve`);
  const { url } = await person('POST', `/${link.id}/open`) as { url: string };
  // The address apps share when one has no port of its own, not its own port.
  const base = new URL(page.url());
  const shared = `https://${base.hostname}:${Number(base.port) + 1}/app/${link.id}/?amux_t=${new URL(url).searchParams.get('amux_t')}`;
  return { shared, close: async () => { server.close(); await person('DELETE', `/${link.id}`); } };
}

const ready = (page: Page) => page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any)._pubAsPerson === 'function');

test('an app open beside a Craft app cannot read it through the page\'s frames', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  seedCraftFixture(home);
  const dir = path.join(home, 'beside', info.project.name);
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, 'doc.figcraft');
  fs.writeFileSync(file, 'a private note');
  await page.goto('/');
  await ready(page);
  const app = await neighbour(page, `beside-${info.project.name}-${Date.now()}`);
  try {
    await page.evaluate(() => (window as any)._toolsList(true));
    await page.evaluate(p => (window as any).openFilePreview(p), file);
    if (await page.evaluate(() => (window as any)._toolPhone())) await page.evaluate(p => (window as any)._toolViewSwitch(p, false), file);
    await expect(appShell(page)).toBeAttached();
    await expect(inApp(page).locator('body')).toBeAttached();
    await page.evaluate(u => { const f = document.createElement('iframe'); f.id = 'neighbour'; f.src = u; document.body.append(f); }, app.shared);
    const at = page.frameLocator('#neighbour').locator('body');
    await expect(at).toContainText('neighbour');
    const got = Object.values(await at.evaluate(() => (window as any).__walk()) as Record<string, string>);
    expect(got.filter(v => v.startsWith('SELF')).length, 'premise: it can read a frame of its own origin').toBe(1);
    expect(got.length, 'premise: Craft\'s wrapper, shell and app were there to read').toBeGreaterThanOrEqual(4);
    expect(got.filter(v => v.startsWith('READ')), 'it read another frame').toEqual([]);
  } finally { await cleanup('remove the stand-in app', app.close); }
});

test('an app cannot leave a service worker over its neighbours or over Craft', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'needs a Chromium that runs service workers behind a self-signed certificate');
  const home = String(info.project.metadata?.home || '');
  seedCraftFixture(home);
  await page.goto('/');
  await ready(page);
  const app = await neighbour(page, `worker-${Date.now()}`);
  const browser = await chromium.launch({ args: ['--ignore-certificate-errors'] });
  try {
    const ctx = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: 'allow' });
    const p = await ctx.newPage();
    await p.goto(app.shared);
    const register = (o: object) => p.evaluate(o => navigator.serviceWorker.register('sw.js', o).then(() => 'registered', e => e.name), o);
    expect(await register({ scope: '/' }), 'the whole origin is refused').toBe('SecurityError');
    expect(await register({}), 'premise: service workers run here, in its own folder').toBe('registered');
    const list: any = await page.evaluate(async () => (await fetch('/api/tools', { headers: (window as any)._authHeaders() })).json());
    const craft = list.tools.find((t: any) => t.id === 'figcraft').web_url as string;
    expect(new URL(craft).origin).not.toBe(new URL(app.shared).origin);
    await p.goto(craft + 'index.html');
    expect(await p.evaluate(() => navigator.serviceWorker.register('index.html').then(() => 'registered', e => e.message)), 'the server gives no worker its script').toContain('403');
    expect(await p.evaluate(() => navigator.serviceWorker.controller), 'nothing sits between Craft and its files').toBeNull();
  } finally {
    await cleanup('close the second browser', () => browser.close());
    await cleanup('remove the stand-in app', app.close);
  }
});
