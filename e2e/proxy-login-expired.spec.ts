// A login proxy (Cloudflare Access, oauth2-proxy) sits in front of amux and its
// session expires. It answers every request with a redirect to a sign-in page on
// another origin. A fetch cannot follow that (no CORS there), and the service
// worker serves '/' from its cache, so a reload never shows the sign-in page
// either: the dashboard said "Network error" on a healthy server, for good
// (2026-12-14). Real proxy, real server, real service worker: page.route cannot
// answer a fetch with a cross-origin redirect on WebKit.
import { test, expect } from './fixtures';
import * as http from 'http';
import * as https from 'https';
import type { AddressInfo } from 'net';
import { cleanup } from './teardown';

test.use({ serviceWorkers: 'allow' });

const listen = (s: http.Server) => new Promise<number>(r =>
  s.listen(0, '127.0.0.1', () => r((s.address() as AddressInfo).port)));

test('an expired proxy login opens the login page by itself, and Sign in reaches it when that just ran', async ({ page, baseURL }, info) => {
  test.setTimeout(150_000);
  const upstream = new URL(baseURL!);
  let signedIn = true, origin = '';
  const login = http.createServer((req, res) => {
    const to = new URL(req.url!, 'http://login').searchParams.get('to') || '/';
    if (req.url!.startsWith('/done')) { signedIn = true; res.writeHead(302, { Location: origin + to }); return res.end(); }
    res.writeHead(200, { 'Content-Type': 'text/html' });
    res.end(`<h1>Proxy login</h1><a href="/done?to=${encodeURIComponent(to)}">Continue</a>`);
  });
  const loginPort = await listen(login);
  const proxy = http.createServer((req, res) => {
    if (!signedIn) {
      res.writeHead(302, { Location: `http://127.0.0.1:${loginPort}/login?to=${encodeURIComponent(req.url!)}` });
      return res.end();
    }
    const out = https.request({ host: upstream.hostname, port: upstream.port, path: req.url, method: req.method,
      headers: { ...req.headers, host: upstream.host }, rejectUnauthorized: false }, r => {
      res.writeHead(r.statusCode!, r.headers); r.pipe(res);
    });
    out.on('error', () => res.destroy());
    res.on('close', () => out.destroy());
    req.pipe(out);
  });
  origin = `http://localhost:${await listen(proxy)}`;
  try {
    await page.addInitScript(() => {
      localStorage.setItem('amux_walkthrough_done', '1');
      localStorage.setItem('amux_cloud_offer', '{"dismissed":1}');
    });
    await page.goto(origin + '/#view=workers');
    const pill = page.locator('#conn-status').first();
    await expect(pill).toHaveText(/Live|Polling/, { timeout: 45000 });
    // The precondition that hid the login page: '/' is in the worker's cache.
    await expect.poll(() => page.evaluate(async () => !!navigator.serviceWorker?.controller
      && !!(await caches.match('/'))), { timeout: 15000 }).toBe(true);

    // The worker sees the redirect and the app goes to the login page with no
    // click. That navigation replaces the reload, so do not wait for its load.
    const expire = async () => {
      signedIn = false;
      proxy.closeAllConnections();
      // Safari reports the reload that the login page replaced as interrupted.
      await page.reload({ waitUntil: 'commit' }).catch(e => { if (!/Frame load interrupted/.test(String(e))) throw e; });
    };
    const heading = page.getByRole('heading', { name: 'Proxy login' });
    await expire();
    await expect(heading).toBeVisible({ timeout: 15000 });
    await page.getByRole('link', { name: 'Continue' }).click();
    await expect(pill).toHaveText(/Live|Polling/, { timeout: 45000 });

    // It goes by itself at most once a minute. Inside that minute the app
    // says so and offers the button.
    await page.evaluate(() => sessionStorage.setItem('amux_front_door_signin', String(Date.now())));
    await expire();
    await expect(pill).toHaveText('Sign in again', { timeout: 15000 });
    // Still the cached shell: the reload did not reach the login page.
    expect(new URL(page.url()).origin).toBe(origin);
    await pill.click();
    const notice = page.locator('#conn-modal-read-notice');
    await expect(notice).toContainText('Your sign-in has expired');
    await expect(notice).not.toContainText('Network error');
    await expect(notice).not.toContainText('Open your owner access link');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.screenshot({ path: info.outputPath('sign-in-again.png') });

    // The notice re-renders on each automatic retry, so hold the button.
    const button = await notice.getByRole('button', { name: 'Sign in', exact: true }).elementHandle();
    await button!.evaluate((b: HTMLElement) => b.click());
    await expect(heading).toBeVisible({ timeout: 15000 });
    await page.getByRole('link', { name: 'Continue' }).click();
    await expect(pill).toHaveText(/Live|Polling/, { timeout: 45000 });
  } finally {
    await cleanup('leave the proxied page', () => page.goto('about:blank'), info);
    await cleanup('stop the proxy and login servers', () => { for (const s of [proxy, login]) { s.closeAllConnections(); s.close(); } }, info);
  }
});

test('signing in from another tab recovers without a click', async ({ page }) => {
  // The retry rides the worker-list read already in flight. On a loaded host
  // that read can take well over 15 s (the list waits on tmux).
  test.setTimeout(120_000);
  // The state is set directly: the test above covers detection, this one only
  // that it keeps the automatic retry a 401 does not have.
  await page.goto('/#view=workers');
  const pill = page.locator('#conn-status').first();
  await expect(pill).toHaveText(/Live|Polling/, { timeout: 45000 });
  // Read in the same turn: a list read already in flight can recover at once.
  expect(await page.evaluate(() => {
    (window as any)._sessionReadFailed(0, 'proxy_login');
    return document.getElementById('conn-status')!.textContent;
  })).toBe('Sign in again');
  // The automatic retry backs off up to 10 s (_scheduleSessionReadRetry), so
  // a retry already backed off plus a slow fetch can pass 15 s on a busy host.
  await expect(pill).toHaveText(/Live|Polling/, { timeout: 45000 });
});
