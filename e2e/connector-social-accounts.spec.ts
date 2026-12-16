// Social accounts on the Connectors page (owner, 2026-12-15: "they should be
// integrated via the amux connector page"). x, linkedin and instagram keep
// their tokens in server.env, so the accounts rollup never listed them and
// these cards showed no accounts: @mixpeekai posted with no token and nothing
// here said so. The cards now list GET /api/social/tokens: each stored token,
// and each account that posts without one, with Connect or Reconnect. Every
// project, the 375px phone included.
import { test, expect } from './fixtures';

const TOKENS = {
  measured: true, n_considered: 3, refreshed: false,
  tokens: [
    { platform: 'x', account: 'owner', key: 'X_ACCESS_TOKEN_OWNER', expires_at: null, days_left: 0.1, refreshable: true, result: 'not_checked' },
    { platform: 'x', account: 'mixpeek', key: 'X_ACCESS_TOKEN_MIXPEEK', expires_at: null, days_left: 0.1, refreshable: true, result: 'not_checked' },
    { platform: 'linkedin', account: 'mixpeek', key: 'LINKEDIN_ACCESS_TOKEN_MIXPEEK', expires_at: null, days_left: 3, refreshable: false, result: 'not_checked' },
  ],
  warn: [
    { platform: 'instagram', account: 'mixpeek', reconnect: 'POST /api/connectors/instagram/auth?account=mixpeek',
      problem: 'posted 9 times in the last 30 days (last 2026-12-11) with no stored API token' },
  ],
};

test('social cards list every account with its state, and Connect starts that account\'s grant', async ({ page }) => {
  const starts: string[] = [];
  await page.route(/\/api\/social\/tokens$/, r => r.fulfill({ json: TOKENS }));
  await page.route(/\/api\/connectors\/instagram\/auth\?/, r => {
    starts.push(new URL(r.request().url()).searchParams.get('account') || '');
    return r.fulfill({ json: { ok: true, auth: 'oauth2', authorize_url: '/#consent-opened' } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/#view=connectors');

  const ig = page.locator('.cx-card').filter({ hasText: 'Instagram' }).first();
  await expect(ig).toContainText('mixpeek', { timeout: 15_000 });
  await expect(ig).toContainText('Not connected');
  const x = page.locator('.cx-card').filter({ has: page.getByText('X', { exact: true }) }).first();
  await expect(x).toContainText('owner');
  await expect(x).toContainText('Active');
  // A LinkedIn token with no refresh token and 3 days left needs the owner.
  const li = page.locator('.cx-card').filter({ hasText: 'LinkedIn' }).first();
  await expect(li).toContainText('Expires in 3d');
  await expect(li.getByRole('button', { name: 'Reconnect' })).toBeVisible();

  const connect = ig.getByRole('button', { name: 'Connect', exact: true });
  const box = await connect.boundingBox();
  expect(box!.height, 'tappable on a phone').toBeGreaterThanOrEqual(24);
  // The rows fit the card: no sideways overflow at any width.
  const overflow = await ig.evaluate(el => el.scrollWidth - el.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);
  const popup = page.waitForEvent('popup', { timeout: 5_000 }).catch(() => null);
  await connect.click();
  await expect.poll(() => starts).toEqual(['mixpeek']);
  const p = await popup;
  if (!p) await expect.poll(() => page.url()).toContain('#consent-opened');

  // A re-render keeps the rows (the page reloads its connector data).
  await page.goto('/#view=connectors');
  await expect(page.locator('.cx-card').filter({ hasText: 'Instagram' }).first()).toContainText('Not connected', { timeout: 15_000 });
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});

// Owner, 2026-12-15: "all connectors should support multiple". A connected
// social card keeps an Add account button, which names the new account and
// starts its grant beside the ones already there.
test('a connected X card adds a second account by name', async ({ page }) => {
  const starts: string[] = [];
  await page.route(/\/api\/social\/tokens$/, r => r.fulfill({ json: TOKENS }));
  await page.route(/\/api\/connectors\/x\/auth\?/, r => {
    starts.push(new URL(r.request().url()).searchParams.get('account') || '');
    return r.fulfill({ json: { ok: true, auth: 'oauth2', authorize_url: '/#consent-opened' } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/#view=connectors');
  const x = page.locator('.cx-card').filter({ has: page.getByText('X', { exact: true }) }).first();
  await expect(x).toContainText('mixpeek', { timeout: 15_000 });
  const add = x.getByRole('button', { name: /Add account/ });
  await expect(add).toBeVisible();
  const overflow = await x.evaluate(el => el.scrollWidth - el.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);
  await add.click();
  const input = page.locator('input:focus');
  await input.fill('amux');
  await page.getByRole('button', { name: 'OK', exact: true }).click();
  await expect.poll(() => starts).toEqual(['amux']);
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});
