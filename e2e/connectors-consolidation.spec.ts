// Connectors is the one place a third-party connection lives (MSG-165372,
// docs/design/connectors-consolidation.md). Every third party the audit lists
// has a card with a status, every feature that uses one links to its card,
// and a key pasted or a grant forgotten round-trips through the real
// isolated server. Every project, the 375px phone included.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import type { Page } from '@playwright/test';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';

// The audit's inventory, as each card is labelled.
const AUDITED = [
  'Google', 'YouTube', 'X', 'LinkedIn', 'Instagram', 'TikTok', 'Threads', 'Facebook Page', 'Bluesky', 'Reddit', 'dev.to',
  'Phone calls', 'Slack', 'Slack bot', 'Discord', 'Telegram', 'Mattermost', 'WhatsApp', 'WhatsApp (your account)',
  'Apple Health', 'Granola',
];

async function open(page: Page, view = '') {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof switchView === 'function' && typeof _connGoto === 'function'");
  if (view) await page.evaluate(v => (window as any).switchView(v), view);
}
const card = (page: Page, label: string) => page.locator('.cx-card').filter({ has: page.locator('.cx-name').getByText(label, { exact: true }) });
const drawer = (page: Page, label: string) => page.locator(`.cx-drawer[aria-label="${label}"]`);

test('every audited third party has a Connectors card with a status, and the registry names who uses it', async ({ page, request }) => {
  await open(page, 'connectors');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const d = await (await request.get('/api/connectors', { headers: { Authorization: `Bearer ${token}` } })).json();
  for (const c of d.connectors.filter((c: any) => !c.custom)) {
    expect(c.status, c.id + ' has a status').toBeTruthy();
    expect(c.used_by.length, c.id + ' names a feature that uses it').toBeGreaterThan(0);
  }
  const ids = d.connectors.map((c: any) => c.id);
  for (const id of ['tiktok', 'threads', 'google-youtube', 'phone', 'whatsapp-native']) expect(ids).toContain(id);
  // TikTok and Threads report their browser route, measured, beside the key.
  for (const id of ['tiktok', 'threads']) {
    const b = d.connectors.find((c: any) => c.id === id).browser;
    expect(b, id + ' has a browser leg').toBeTruthy();
    expect(typeof b.measured).toBe('boolean');
  }

  for (const label of AUDITED) {
    const c = card(page, label).first();
    await expect(c, label + ' card').toBeVisible({ timeout: 15_000 });
    // A status: a pill, a connection count, or a Connect button (not connected).
    await expect(c.locator('.cx-pill, .cx-count, .cx-connect').first(), label + ' shows a status').toBeVisible();
  }
  // YouTube is a Social card of its own, not a service inside Google.
  await expect(card(page, 'YouTube').locator('.cx-cat')).toHaveText('Social');
  await expect(card(page, 'Google').locator('.cx-cat')).not.toContainText('YouTube');
  const overflow = await page.locator('.cx-grid').evaluate(el => el.scrollWidth - el.clientWidth);
  expect(overflow, 'no sideways scroll').toBeLessThanOrEqual(1);
});

test('each feature links to its connector card, and the card links back', async ({ page }) => {
  // Social: the Accounts section lists each platform with its connector.
  await open(page, 'social');
  await page.evaluate(() => (window as any)._sqSectionSet('accounts'));
  const tiktok = page.locator('.sq-conn[data-platform="tiktok"]');
  await expect(tiktok).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('.sq-conn[data-platform="youtube"]')).toHaveAttribute('data-conn', 'google-youtube');
  await expect(tiktok.locator('.cx-pill')).toBeVisible();
  await tiktok.getByRole('button', { name: 'Open in Connectors' }).click();
  await expect(drawer(page, 'TikTok')).toBeVisible({ timeout: 15_000 });
  // The drawer names the feature that uses it, as a link back.
  const back = drawer(page, 'TikTok').locator('[data-test="conn-used-by"]').getByRole('button', { name: 'Social' });
  await expect(back).toBeVisible();
  await back.click();
  await expect(page.locator('#social-view')).toBeVisible();

  // Calls: an unconfigured bridge links to the phone card.
  await page.route(/\/api\/calls(\?|$)/, r => r.fulfill({ json: { calls: [], measured: true, n_considered: 0, bridge_configured: false, missing: ['TWILIO_ACCOUNT_SID'] } }));
  await page.evaluate(() => (window as any).switchView('calls'));
  await page.locator('[data-test="calls-connector"]').first().click();
  await expect(drawer(page, 'Phone calls')).toBeVisible({ timeout: 15_000 });
  await page.unroute(/\/api\/calls(\?|$)/);

  // Email with no account links to the Google card.
  await page.route(/\/api\/gmail\/accounts$/, r => r.fulfill({ json: { accounts: [], health: {} } }));
  await page.evaluate(() => (window as any).switchView('email'));
  await page.locator('[data-test="email-connector"]').click();
  await expect(drawer(page, 'Google')).toBeVisible({ timeout: 15_000 });

  // Calendar's account panel links to the Google card.
  await page.evaluate(() => (window as any).switchView('calendar'));
  await page.evaluate(() => (window as any)._calPanelToggle());
  await page.locator('[data-test="calendar-connector"]').click();
  await expect(drawer(page, 'Google')).toBeVisible({ timeout: 15_000 });

  // The owner's WhatsApp link is a card, with Link WhatsApp in it.
  await page.evaluate(() => (window as any)._connGoto('whatsapp-native'));
  await expect(drawer(page, 'WhatsApp (your account)')).toBeVisible({ timeout: 15_000 });
  await expect(drawer(page, 'WhatsApp (your account)').getByRole('button', { name: /Link (WhatsApp|again)/ })).toBeVisible();
});

test('a browser-posting platform reads connected through the browser, and says so', async ({ page }) => {
  // The isolated server has no signed-in profile, so the measured leg is
  // patched into the loaded catalog to drive the display; the server's own
  // leg is unit-tested (connectors.rs browser_leg).
  await open(page, 'connectors');
  await expect(card(page, 'TikTok').first()).toBeVisible({ timeout: 15_000 });
  // A top-level `let`, so read by name in the page's global scope.
  await page.evaluate(`(() => {
    const t = _connectorsData.connectors.find(c => c.id === 'tiktok');
    Object.assign(t, { status: 'connected', via: 'browser',
      browser: { profile: 'ethan', site: 'tiktok.com', measured: true, signed_in: true, login_cookies: 2, days_left: 30 } });
    _connectorsRender(_connectorsData);
  })()`);
  const t = card(page, 'TikTok').first();
  await expect(t).toContainText('Posts through the amux browser');
  await expect(t).toContainText('signed in to tiktok.com');
  await t.click();
  await expect(drawer(page, 'TikTok').locator('[data-test="conn-route"]')).toContainText('API key: not set');
});

test('connect and disconnect round-trip through the isolated server', async ({ page, request }, info) => {
  await open(page, 'connectors');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}` };
  // One retry-safe read: a request that meets a busy server is retried by the poll, not failed.
  const catalog = async (): Promise<any[]> => {
    try { return (await (await request.get('/api/connectors', { headers: auth, timeout: 20_000 })).json()).connectors; } catch { return []; }
  };

  // Connect a key: paste a fake key in the card's Configuration, and the status flips.
  await card(page, 'Granola').first().click();
  await drawer(page, 'Granola').getByRole('button', { name: 'Configuration', exact: true }).click();
  await drawer(page, 'Granola').locator('input[data-env="GRANOLA_API_KEY"]').fill('grn_fake_e2e_' + info.project.name);
  await drawer(page, 'Granola').getByRole('button', { name: 'Save keys' }).click();
  await expect.poll(async () => (await catalog()).find(c => c.id === 'granola')?.status, { timeout: 30_000 }).toBe('connected');

  // Connect a grant: a declared OAuth connector, a real authorize/callback
  // exchange against a fake provider, then Disconnect from its card.
  let exchanges = 0;
  const provider = createServer((req, res) => {
    if ((req.url || '').startsWith('/token')) exchanges++;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ access_token: 'synthetic-token', refresh_token: 'synthetic-refresh', expires_in: 3600 }));
  });
  await new Promise<void>(resolve => provider.listen(0, '127.0.0.1', resolve));
  const port = (provider.address() as AddressInfo).port;
  const id = 'rt-' + info.project.name.replace(/[^a-z0-9]/g, '') + '-' + (Date.now() % 100000);
  const def = { id, label: 'Round trip ' + info.project.name, kind: 'oauth2', client_id_env: 'RT_FIXTURE_ID', client_secret_env: 'RT_FIXTURE_SECRET',
    authorize_url: 'https://example.test/authorize', token_url: `http://127.0.0.1:${port}/token`, scopes: 'fixture:read' };
  try {
    expect((await request.post('/api/connectors', { headers: auth, data: def })).status()).toBe(200);
    expect((await request.post(`/api/connectors/${id}/credentials`, { headers: auth, data: { RT_FIXTURE_ID: 'fixture-client', RT_FIXTURE_SECRET: 'fixture-secret' } })).status()).toBe(200);
    const begun = await request.post(`/api/connectors/${id}/auth?account=alice`, { headers: auth });
    expect(begun.status(), await begun.text()).toBe(200);
    const state = new URL((await begun.json()).authorize_url).searchParams.get('state');
    expect(state).toBeTruthy();
    const cb = await request.get(`/api/connectors/${id}/callback?code=fixture-code&state=${encodeURIComponent(state!)}`);
    expect(cb.status(), await cb.text()).toBe(200);
    expect(exchanges).toBe(1);
    await expect.poll(async () => (await catalog()).find(c => c.id === id)?.accounts, { timeout: 30_000 }).toContain('alice');

    await page.evaluate(() => { (window as any)._connClose(); return (window as any)._connectorsTabLoad(); });
    await card(page, def.label).first().click();
    await drawer(page, def.label).getByRole('button', { name: /^Connections/ }).click();
    await expect(drawer(page, def.label)).toContainText('alice', { timeout: 15_000 });
    await drawer(page, def.label).getByRole('button', { name: 'Disconnect' }).click();
    await page.locator('#modal-btns').getByRole('button', { name: 'Confirm' }).click();
    await expect.poll(async () => (await catalog()).find(c => c.id === id)?.accounts || ['unread'], { timeout: 30_000 }).toEqual([]);
  } finally {
    await cleanup('the stand-in provider and its connector', async () => { provider.close(); await request.delete(`/api/connectors/${id}`, { headers: auth }); }, info);
  }
});
