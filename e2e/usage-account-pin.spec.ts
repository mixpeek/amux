// Pin the Claude account (owner, 2026-12-15: "Provide a way to pin an account so
// it doesnt auto rotate"). The Claude card offers "Keep this account" next to
// Switch; pressed, the server holds the pin the rotator reads and the button
// says it is kept; pressed again, it rotates. The spend cap reads as an amount,
// never "[object Object]".
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

const report = { cache_age_s: 0, cache_ttl_s: 60, providers: [
  { id: 'claude', label: 'Claude', available: true, metered: true, account: 'owner@mixpeek.com',
    windows: [{ label: 'Weekly · all models', remaining_percent: 0, used_percent: 100 }],
    spend: { enabled: true, used: { amount_minor: 31482, exponent: 2, currency: 'USD' }, cap: { credits: { amount_minor: 4000, exponent: 2 }, money: null } } },
] };

async function pinned(page: Page) {
  return page.evaluate(async () => (await (await fetch('/api/usage/accounts/pin', { headers: (window as any)._authHeaders() })).json()).pinned);
}

test('the Claude account can be kept, so the rotator does not switch away', async ({ page }, info) => {
  await page.route(/\/api\/usage$/, r => r.fulfill({ json: report }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_settings_tab', 'account'); });
  await page.goto('/');
  try {
    await page.locator('#settings-btn').click();
    const card = page.locator('.usage-provider[data-provider="claude"]');
    await expect(card).toHaveCount(1);
    // Open, unless it already is (the card nearest its limit opens by itself).
    if (!(await card.evaluate(e => (e as HTMLDetailsElement).open))) await card.locator('summary').click();
    await expect(card.locator('.usage-pin')).toBeVisible();
    const keep = card.locator('.usage-pin');
    await expect(keep).toHaveText('Keep this account');
    await expect(card).toContainText('spend cap 40.00 credits');
    await expect(card).not.toContainText('[object Object]');
    const box = await keep.boundingBox();
    expect(box && box.height, 'a touch target').toBeGreaterThanOrEqual(page.viewportSize()!.width <= 600 ? 44 : 34);

    await keep.click();
    await expect(card.locator('.usage-pin')).toHaveText('Kept · let it rotate');
    expect(await pinned(page), 'the pin the rotator reads').toBe('owner@mixpeek.com');

    await card.locator('.usage-pin').click();
    await expect(card.locator('.usage-pin')).toHaveText('Keep this account');
    expect(await pinned(page)).toBeNull();
  } finally {
    await cleanup('unpin', () => page.evaluate(() => fetch('/api/usage/accounts/pin', { method: 'POST', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ email: null }) })), info);
  }
});
