// Prepaid AI credits in Settings (amux Cloud servers): the owner sees the balance and the switch, an
// invited teammate and a self-hosted server see nothing, and the first-run screen offers credits.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const view = (over = {}) => ({ ok: true, measured: true, status: 'open', balance: 12_340_000_000, spent_today: 660_000_000, on: true, config_error: null, ...over });
async function open(page: Page, identity: object, credits: object | null, posts: any[] = []) {
  await page.route('**/api/identity', async route => {
    const real = await (await route.fetch({ maxRetries: 2 })).json().catch(() => ({}));
    await route.fulfill({ json: { ...real, has_any_model: true, has_api_key: true, ai_credits: null, ...identity } });
  });
  let state: any = credits;
  await page.route('**/api/ai-credits', async route => {
    if (route.request().method() === 'POST') { const b = route.request().postDataJSON(); posts.push(b); state = { ...state, on: b.on }; return route.fulfill({ json: { ok: true, on: b.on } }); }
    return state ? route.fulfill({ json: state }) : route.fulfill({ status: 502, json: { error: 'timed out', measured: false } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._initIdentity === 'function');
  await page.evaluate(() => (window as any)._initIdentity());
}

for (const width of [1280, 375]) {
  test(`the owner sees the balance and can switch credits off and on (${width}px)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 800 });
    const posts: any[] = [];
    await open(page, { ai_credits: true }, view(), posts);
    await page.evaluate(() => { const m = document.getElementById('settings-menu')!; m.classList.add('open'); document.getElementById('settings-ai-credits')!.scrollIntoView(); });
    const body = page.locator('#ai-credits-body'), sw = page.locator('#ai-credits-switch');
    await expect(body).toContainText('$12.34 left');
    await expect(body).toContainText('$0.66 spent today');
    await expect(sw).toHaveText('Stop using credits');
    await sw.evaluate((b: HTMLElement) => b.click());
    await expect(sw).toHaveText('Use credits for Codex');
    await expect(body).toContainText('your own ChatGPT account or key');
    expect(posts).toEqual([{ on: false }]);
    const box = await page.locator('#ai-credits-add').evaluate(b => b.getBoundingClientRect().height);
    if (box) expect(box).toBeGreaterThanOrEqual(44);
    // The button opens the account page in a new tab, at the address this server was given.
    await page.route('**/api/ai-credits/portal', route => route.fulfill({ json: { url: '/health?credits-portal=1' } }));
    const popup = page.waitForEvent('popup');
    await page.locator('#ai-credits-add').evaluate((b: HTMLElement) => b.click());
    await expect(await popup).toHaveURL(/credits-portal=1/);
  });
}
test('a server without credits, and a teammate, see no credits section', async ({ page }) => {
  await open(page, { ai_credits: null }, view());
  allowUnusedRoute(page, '**/api/ai-credits');   // the balance is never asked for: that is the point
  await expect(page.locator('#settings-ai-credits')).toHaveCSS('display', 'none');
});
test('an unreadable balance is said to be unreadable, never shown as zero', async ({ page }) => {
  await open(page, { ai_credits: true }, null);
  await expect(page.locator('#ai-credits-body')).toContainText('could not be read');
  await expect(page.locator('#ai-credits-body')).not.toContainText('$0.00');
});
test('first run offers credits, and a funded server is not asked to connect a model', async ({ page }) => {
  await open(page, { ai_credits: true, has_any_model: false, has_api_key: false, account_url: 'https://amux.io/start/billing/' }, view({ balance: 0 }));
  await expect(page.locator('#apikey-setup-modal')).toBeVisible();
  await expect(page.locator('#apikey-setup-credits')).toBeVisible();
  const p2 = await page.context().newPage();
  await open(p2, { ai_credits: true, has_any_model: false, has_api_key: false, account_url: 'https://amux.io/start/billing/' }, view());
  await expect(p2.locator('#ai-credits-body')).toContainText('$12.34 left');
  await expect(p2.locator('#apikey-setup-modal')).toBeHidden();
});

// The page where credit is bought: site/start/credits/, with the signup service faked.
test('the credits page shows spending as text, sells a top-up and waits for the payment', async ({ page }) => {
  const html = readFileSync(resolve(__dirname, '../site/start/credits/index.html'), 'utf8');
  let funded = false;
  const asked: any[] = [];
  await page.route('https://amux.io/**', r => r.request().resourceType() === 'document' ? r.fulfill({ contentType: 'text/html', body: html }) : r.abort());
  await page.route('https://fonts.*/**', r => r.abort());
  await page.route('https://cloud.amux.io/api/credits', r => r.fulfill({ json: { ok: true, status: 'open', server: 'acme.amux.io', email: 'a@x.co', balance: funded ? 25e9 : 0, spent_today: 0, day_cap: 50e9,
    allowance: 0, included: 0, topups: [{ amount: 25, fee: 1.43 }], by_worker: [{ name: '<img src=x onerror=alert(1)>', calls: 1, cost: 3_000_000 }], by_model: [],
    entries: funded ? [{ ts: Date.now(), kind: 'topup', amount: 25e9 }] : [] } }));
  await page.route('https://cloud.amux.io/api/credits/topup', r => { asked.push(r.request().postDataJSON()); return r.fulfill({ json: { url: 'https://amux.io/start/credits/?t=tok&paid=1' } }); });
  await page.setViewportSize({ width: 375, height: 800 });
  await page.goto('https://amux.io/start/credits/?t=tok');
  await expect(page.locator('#bal')).toHaveText('$0.00 left');
  await expect(page.locator('#workers')).toContainText('<img src=x');
  await expect(page.locator('#workers')).toContainText('$0.0030');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.locator('#amts button').click();
  await expect(page.locator('#note')).toContainText('Adding your credit');
  funded = true;
  await expect(page.locator('#note')).toContainText('Your credit is added', { timeout: 10_000 });
  await expect(page.locator('#bal')).toHaveText('$25.00 left');
  expect(asked).toEqual([{ t: 'tok', amount: 25 }]);
});
